package net.talkee.talkee_app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.security.MessageDigest
import java.util.Base64

/**
 * Files other devices sent this phone.
 *
 * The phone dials and never listens, so a sender keeps a file waiting for it (`files.waiting`), and
 * the phone collects it: piece by piece (`files.read`, resumable), checks the SHA-256, saves it in
 * Download/Talkee, and tells the sender it has it (`files.taken`). Runs when the app opens and once
 * a minute while Talkee's service runs.
 */
object PhoneInbox {
    private const val CHANNEL_ID = "talkee-files"
    private const val PREFS = "talkee-inbox"
    private const val LIST = "received"
    private const val KEEP = 30

    @Volatile private var busy = false

    /** Collects from every paired device that has something waiting. Blocks on the network. */
    fun collectAll(context: Context): Int {
        if (busy) return 0
        busy = true
        try {
            val all = MeshStore.peers(context)
            val me = MeshStore.deviceId(context)
            var got = 0
            for (peer in all) {
                got += runCatching { collectFrom(context, peer, all, me) }.getOrDefault(0)
            }
            return got
        } finally {
            busy = false
        }
    }

    private fun collectFrom(context: Context, peer: MeshPeer, all: List<MeshPeer>, me: String): Int {
        val (caller, closer) = MeshFiles.connect(peer, all)
        closer.use {
            val mine = JSONObject().put("for", me)
            val list = caller.callArray("files.waiting", mine)
            var got = 0
            for (i in 0 until list.length()) {
                val item = list.optJSONObject(i) ?: continue
                val xfer = item.optString("xfer")
                val name = item.optString("name", "file")
                val size = item.optLong("size", -1)
                val sha = item.optString("sha256")
                val from = item.optString("from", peer.name)
                if (xfer.length != 32 || size < 0 || sha.length != 64) continue
                val part = File(File(context.cacheDir, "incoming").apply { mkdirs() }, "$xfer.part")
                if (part.length() > size) part.delete()
                FileOutputStream(part, true).use { out ->
                    var offset = part.length()
                    while (offset < size) {
                        val data = caller.call("files.read", JSONObject(mine.toString()).put("xfer", xfer).put("offset", offset))
                            .optString("data")
                        val bytes = Base64.getDecoder().decode(data)
                        if (bytes.isEmpty()) throw Mesh.MeshException("the other device sent nothing")
                        out.write(bytes)
                        offset += bytes.size
                    }
                }
                if (hash(part) != sha) {
                    part.delete()
                    continue
                }
                val uri = save(context, part, name)
                part.delete()
                caller.call("files.taken", JSONObject(mine.toString()).put("xfer", xfer))
                remember(context, JSONObject().put("name", name).put("from", from).put("size", size)
                    .put("at", System.currentTimeMillis() / 1000).put("uri", uri?.toString() ?: ""))
                notify(context, name, from, uri)
                got++
            }
            // Text another device put on this phone's clipboard.
            // An older device does not know clip.*: that is not an error.
            val clip = runCatching { caller.callRaw("clip.waiting", JSONObject(mine.toString())) }.getOrNull() as? JSONObject
            val text = clip?.optString("text").orEmpty()
            if (text.isNotEmpty()) {
                val from = clip?.optString("from").orEmpty().ifEmpty { peer.name }
                val board = context.getSystemService(android.content.ClipboardManager::class.java)
                runCatching { board?.setPrimaryClip(android.content.ClipData.newPlainText("Talkee", text)) }
                caller.call("clip.taken", JSONObject(mine.toString()))
                notifyClip(context, from, text)
                got++
            }
            return got
        }
    }

    private fun notifyClip(context: Context, from: String, text: String) {
        val manager = context.getSystemService(NotificationManager::class.java) ?: return
        if (manager.getNotificationChannel(CHANNEL_ID) == null) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL_ID, "Received files", NotificationManager.IMPORTANCE_DEFAULT),
            )
        }
        val line = text.lineSequence().firstOrNull { it.isNotBlank() }?.trim()?.take(80) ?: ""
        val n = Notification.Builder(context, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_menu_edit)
            .setContentTitle("Clipboard from $from")
            .setContentText("\"$line\" Long-press any text box and tap Paste.")
            .setAutoCancel(true)
            .build()
        runCatching { manager.notify(("clip" + from).hashCode(), n) }
    }

    /**
     * Download/Talkee, through MediaStore on Android 10+. Before that, the app's own folder
     * (Android/data/net.talkee.talkee_app/files/Talkee), with no link to open it from.
     */
    internal fun save(context: Context, file: File, name: String): Uri? {
        val safe = name.substringAfterLast('/').substringAfterLast('\\').ifBlank { "file" }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val values = ContentValues().apply {
                put(MediaStore.Downloads.DISPLAY_NAME, safe)
                put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/Talkee")
                put(MediaStore.Downloads.IS_PENDING, 1)
            }
            val resolver = context.contentResolver
            val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                ?: throw java.io.IOException("could not save in Downloads")
            resolver.openOutputStream(uri)?.use { out -> file.inputStream().use { it.copyTo(out) } }
            resolver.update(uri, ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }, null, null)
            return uri
        }
        val dir = File(context.getExternalFilesDir(null) ?: context.filesDir, "Talkee").apply { mkdirs() }
        var target = File(dir, safe)
        var n = 2
        while (target.exists()) {
            val dot = safe.lastIndexOf('.')
            target = if (dot > 0) File(dir, "${safe.substring(0, dot)} ($n)${safe.substring(dot)}") else File(dir, "$safe ($n)")
            n++
        }
        file.copyTo(target)
        return null
    }

    internal fun remember(context: Context, entry: JSONObject) {
        synchronized(this) {
            val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            val old = runCatching { JSONArray(prefs.getString(LIST, "[]")) }.getOrDefault(JSONArray())
            val out = JSONArray().put(entry)
            for (i in 0 until minOf(old.length(), KEEP - 1)) out.put(old.get(i))
            prefs.edit().putString(LIST, out.toString()).apply()
        }
    }

    /** Newest first, as JSON text per file: {name, from, size, at, uri}. */
    fun received(context: Context): List<String> {
        val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val list = runCatching { JSONArray(prefs.getString(LIST, "[]")) }.getOrDefault(JSONArray())
        return (0 until list.length()).mapNotNull { list.optJSONObject(it)?.toString() }
    }

    /** An intent that opens a received file in whatever app handles it. */
    fun openIntent(uri: Uri): Intent = Intent(Intent.ACTION_VIEW).apply {
        setDataAndType(uri, null)
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
    }

    private fun notify(context: Context, name: String, from: String, uri: Uri?) {
        val manager = context.getSystemService(NotificationManager::class.java) ?: return
        if (manager.getNotificationChannel(CHANNEL_ID) == null) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL_ID, "Received files", NotificationManager.IMPORTANCE_DEFAULT),
            )
        }
        val builder = Notification.Builder(context, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_sys_download_done)
            .setContentTitle(name)
            .setContentText("From $from. In Downloads/Talkee.")
            .setAutoCancel(true)
        if (uri != null) {
            builder.setContentIntent(
                PendingIntent.getActivity(
                    context, name.hashCode(), openIntent(uri),
                    PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
                ),
            )
        }
        val n = builder.build()
        runCatching { manager.notify(name.hashCode(), n) }
    }

    private fun hash(f: File): String {
        val d = MessageDigest.getInstance("SHA-256")
        f.inputStream().use { input ->
            val buf = ByteArray(256 * 1024)
            while (true) {
                val n = input.read(buf)
                if (n < 0) break
                d.update(buf, 0, n)
            }
        }
        return d.digest().joinToString("") { "%02x".format(it) }
    }

    private fun MeshFiles.Caller.callArray(op: String, body: JSONObject): JSONArray =
        callRaw(op, body) as? JSONArray ?: JSONArray()
}
