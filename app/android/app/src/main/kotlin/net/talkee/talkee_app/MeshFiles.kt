package net.talkee.talkee_app

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import org.json.JSONObject
import java.io.InputStream
import java.security.MessageDigest
import java.util.Base64

/**
 * Sending files from the phone to any paired device (see `talkee-mesh/src/files.rs`).
 *
 * `files.offer` {xfer, name, size, sha256, from} → {accept, offset}; `files.chunk` {xfer, offset,
 * data} → {offset}; `files.done` {xfer} → {name, path}. The receiver says how much it already holds,
 * so a second try after a dropped link carries on instead of starting again; the transfer id comes
 * from the file's hash and name, so the same file gets the same id.
 */
object MeshFiles {
    /** Bytes per chunk: about 700 KB as base64, inside the 1 MiB frame even when relayed. */
    const val CHUNK = 512 * 1024

    class Picked(val uri: Uri, val name: String, val size: Long, val sha256: String, val xfer: String)

    /** Something that makes one call to the target: directly, or through a relaying device. */
    fun interface Caller {
        /** The answer's body as it came: an object, an array, or null. */
        fun callRaw(op: String, body: JSONObject): Any?

        fun call(op: String, body: JSONObject): JSONObject = callRaw(op, body) as? JSONObject ?: JSONObject()
    }

    /** Name, size and hash of a shared file. Reads it once. */
    fun describe(context: Context, uri: Uri): Picked {
        var name = "file"
        var size = -1L
        context.contentResolver.query(uri, null, null, null, null)?.use { c ->
            if (c.moveToFirst()) {
                val n = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                val s = c.getColumnIndex(OpenableColumns.SIZE)
                if (n >= 0 && !c.isNull(n)) name = c.getString(n)
                if (s >= 0 && !c.isNull(s)) size = c.getLong(s)
            }
        }
        val digest = MessageDigest.getInstance("SHA-256")
        var counted = 0L
        open(context, uri).use { input ->
            val buf = ByteArray(256 * 1024)
            while (true) {
                val n = input.read(buf)
                if (n < 0) break
                digest.update(buf, 0, n)
                counted += n
            }
        }
        // The provider's SIZE is sometimes missing or wrong; what was read is what will be sent.
        size = counted
        val sha = hex(digest.digest())
        return Picked(uri, name, size, sha, xferId(sha, name))
    }

    fun xferId(sha256: String, name: String): String {
        val d = MessageDigest.getInstance("SHA-256")
        d.update("talkee-xfer-v1".toByteArray())
        d.update(sha256.toByteArray())
        d.update(name.toByteArray(Charsets.UTF_8))
        return hex(d.digest().copyOfRange(0, 16))
    }

    /**
     * Sends one file. [progress] gets (bytes held by the receiver, total) after every chunk and
     * returns false to cancel. Returns the name it was saved under on the other device.
     */
    fun send(
        context: Context,
        caller: Caller,
        file: Picked,
        myName: String,
        progress: (Long, Long) -> Boolean,
    ): String {
        val offer = JSONObject().put("xfer", file.xfer).put("name", file.name)
            .put("size", file.size).put("sha256", file.sha256).put("from", myName)
        val answer = caller.call("files.offer", offer)
        if (!answer.optBoolean("accept", false)) {
            throw Mesh.MeshException("the other device said no: " + answer.optString("reason", "no reason given"))
        }
        var offset = answer.optLong("offset", 0).coerceIn(0, file.size)
        var stuck = 0
        val buf = ByteArray(CHUNK)
        while (offset < file.size) {
            if (!progress(offset, file.size)) {
                runCatching { caller.call("files.cancel", JSONObject().put("xfer", file.xfer)) }
                throw Mesh.MeshException("cancelled")
            }
            val want = minOf(CHUNK.toLong(), file.size - offset).toInt()
            // Content streams cannot seek; open, skip to the offset, read one chunk.
            open(context, file.uri).use { input ->
                skipFully(input, offset)
                readFully(input, buf, want)
            }
            val data = Base64.getEncoder().encodeToString(if (want == CHUNK) buf else buf.copyOf(want))
            val held = caller.call(
                "files.chunk",
                JSONObject().put("xfer", file.xfer).put("offset", offset).put("data", data),
            ).optLong("offset", -1)
            if (held < 0) throw Mesh.MeshException("odd answer from the other device")
            stuck = if (held == offset) stuck + 1 else 0
            if (stuck > 3) throw Mesh.MeshException("the other device stopped taking data")
            offset = minOf(held, file.size)
        }
        progress(file.size, file.size)
        val done = caller.call("files.done", JSONObject().put("xfer", file.xfer))
        // Where the other device saved it (its full path), or the name it kept if it does not say.
        return done.optString("path").ifEmpty { done.optString("name", file.name) }
    }

    /**
     * Opens a caller to [peer]: directly if it answers, otherwise through the first other device
     * that can reach it. The returned closer ends the connection.
     */
    fun connect(peer: MeshPeer, all: List<MeshPeer>): Pair<Caller, AutoCloseable> {
        val ch = try {
            MeshClient.dial(peer)
        } catch (e: Exception) {
            for (via in all.filter { it.id != peer.id }) {
                val relay = try {
                    MeshClient.dial(via)
                } catch (_: Exception) {
                    continue
                }
                val works = runCatching {
                    relay.call("mesh.relay", JSONObject().put("to", peer.id).put("op", "ping").put("body", JSONObject.NULL))
                }.isSuccess
                if (!works) {
                    relay.close()
                    continue
                }
                val caller = Caller { op, body ->
                    val wrapped = JSONObject().put("to", peer.id).put("op", op).put("body", body)
                    relay.call("mesh.relay", wrapped).opt("body")
                }
                return caller to relay
            }
            throw e
        }
        return Caller { op, body -> ch.call(op, body).opt("body") } to ch
    }

    /** Sends with up to three reconnects, resuming each time. */
    fun sendTo(
        context: Context,
        peer: MeshPeer,
        all: List<MeshPeer>,
        file: Picked,
        myName: String,
        progress: (Long, Long) -> Boolean,
    ): String {
        var tries = 0
        while (true) {
            val (caller, closer) = connect(peer, all)
            try {
                return send(context, caller, file, myName, progress)
            } catch (e: java.io.IOException) {
                if (++tries >= 3) throw e
            } catch (e: Mesh.MeshException) {
                if (e.message?.contains("hung up") != true || ++tries >= 3) throw e
            } finally {
                runCatching { closer.close() }
            }
        }
    }

    private fun open(context: Context, uri: Uri): InputStream =
        context.contentResolver.openInputStream(uri) ?: throw java.io.IOException("cannot read that file")

    private fun skipFully(input: InputStream, n: Long) {
        var left = n
        while (left > 0) {
            val s = input.skip(left)
            if (s <= 0) {
                if (input.read() < 0) throw java.io.IOException("the file is shorter than before")
                left -= 1
            } else {
                left -= s
            }
        }
    }

    private fun readFully(input: InputStream, buf: ByteArray, n: Int) {
        var got = 0
        while (got < n) {
            val r = input.read(buf, got, n - got)
            if (r < 0) throw java.io.IOException("the file is shorter than before")
            got += r
        }
    }

    private fun hex(b: ByteArray) = b.joinToString("") { "%02x".format(it) }
}

/**
 * Files handed to Talkee through Android's Share menu, and the one send in progress.
 *
 * The share grant lets this process read the files while it lives, so they are sent from here
 * rather than copied anywhere first.
 */
/** Shared clipboard (`clip.*`, see talkee-mesh/src/clip.rs): text onto another device's clipboard. */
object MeshClip {
    /** Largest text sent in one go, as on the other side. */
    const val MAX_TEXT = 256 * 1024

    /** Puts [text] on [peer]'s clipboard, directly or through another device. Blocks. */
    fun send(peer: MeshPeer, all: List<MeshPeer>, text: String, myName: String) {
        if (text.isEmpty()) throw Mesh.MeshException("there is no text to send")
        if (text.toByteArray().size > MAX_TEXT) throw Mesh.MeshException("that text is too long to send")
        if (peer.kind == "phone") throw Mesh.MeshException("a phone cannot receive from another phone yet")
        val (caller, closer) = MeshFiles.connect(peer, all)
        closer.use { caller.call("clip.put", JSONObject().put("text", text).put("from", myName)) }
    }
}

object SharedFiles {
    @Volatile private var uris: List<Uri> = emptyList()
    /** Text shared from another app (no file): it goes to the other device's clipboard. */
    @Volatile private var text: String? = null
    private val lock = Any()
    private var state: Map<String, Any?> = mapOf("running" to false)
    @Volatile private var cancel = false

    fun take(intent: android.content.Intent?) {
        intent ?: return
        val got: List<Uri> = when (intent.action) {
            android.content.Intent.ACTION_SEND ->
                listOfNotNull(intent.parcelable(android.content.Intent.EXTRA_STREAM))
            android.content.Intent.ACTION_SEND_MULTIPLE ->
                intent.parcelables(android.content.Intent.EXTRA_STREAM)
            else -> return
        }
        if (got.isNotEmpty()) {
            uris = got
            text = null
        } else if (intent.action == android.content.Intent.ACTION_SEND) {
            val shared = intent.getCharSequenceExtra(android.content.Intent.EXTRA_TEXT)?.toString()
            if (!shared.isNullOrEmpty()) {
                text = shared
                uris = emptyList()
            }
        }
    }

    /** Display names of the shared files, or empty when nothing is waiting. Shared text shows as
     * one entry starting "Text: ". */
    fun names(context: Context): List<String> = text?.let { t ->
        val line = t.lineSequence().firstOrNull { it.isNotBlank() }?.trim() ?: ""
        listOf("Text: \"" + line.take(60) + (if (line.length > 60 || t.trim().lines().size > 1) "…" else "") + "\"")
    } ?: uris.map { uri ->
        var name = uri.lastPathSegment ?: "file"
        runCatching {
            context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
                if (c.moveToFirst() && !c.isNull(0)) name = c.getString(0)
            }
        }
        name
    }

    fun clear() {
        uris = emptyList()
        text = null
    }

    fun state(): Map<String, Any?> = synchronized(lock) { state }

    private fun set(update: Map<String, Any?>) = synchronized(lock) { state = state + update }

    fun cancel() {
        cancel = true
    }

    /** Sends every shared file to [peer] on a background thread. False if one is already running. */
    fun start(context: Context, peer: MeshPeer, all: List<MeshPeer>, myName: String): Boolean {
        val files = uris
        val words = text
        synchronized(lock) {
            if (state["running"] == true) return false
            state = mapOf("running" to true, "to" to peer.name, "count" to files.size, "index" to 0,
                "name" to "", "done" to 0L, "size" to 0L, "result" to null, "error" to null)
        }
        cancel = false
        Thread({
            try {
                if (words != null) {
                    set(mapOf("name" to "Text", "count" to 1))
                    MeshClip.send(peer, all, words, myName)
                    text = null
                }
                files.forEachIndexed { i, uri ->
                    set(mapOf("index" to i, "done" to 0L, "size" to 0L, "name" to "", "preparing" to true))
                    val file = MeshFiles.describe(context, uri)
                    set(mapOf("name" to file.name, "size" to file.size, "preparing" to false))
                    MeshFiles.sendTo(context, peer, all, file, myName) { done, size ->
                        set(mapOf("done" to done, "size" to size))
                        !cancel
                    }
                }
                uris = emptyList()
                set(mapOf("running" to false, "result" to "sent"))
            } catch (e: Exception) {
                val why = when {
                    e.message == "cancelled" -> "Cancelled."
                    e is Mesh.MeshException -> e.message ?: "the other device refused"
                    e is java.net.SocketTimeoutException -> "no answer from the other device"
                    e is java.net.ConnectException -> "nothing is listening there"
                    e is SecurityException -> "Talkee was not allowed to read that file"
                    else -> "could not reach the other device"
                }
                set(mapOf("running" to false, "error" to why))
            }
        }, "talkee-send").start()
        return true
    }
}

@Suppress("DEPRECATION")
private fun android.content.Intent.parcelable(key: String): Uri? =
    if (android.os.Build.VERSION.SDK_INT >= 33) getParcelableExtra(key, Uri::class.java)
    else getParcelableExtra(key) as? Uri

@Suppress("DEPRECATION")
private fun android.content.Intent.parcelables(key: String): List<Uri> =
    (if (android.os.Build.VERSION.SDK_INT >= 33) getParcelableArrayListExtra(key, Uri::class.java)
    else getParcelableArrayListExtra<Uri>(key))?.toList() ?: emptyList()
