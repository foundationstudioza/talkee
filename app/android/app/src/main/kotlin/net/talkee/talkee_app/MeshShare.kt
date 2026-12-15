package net.talkee.talkee_app

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.util.Base64

/**
 * Shared folders on other devices (`share.*`, see talkee-mesh/src/share.rs): list them, and take a
 * file into Download/Talkee. A cut-off download carries on when started again.
 */
object MeshShare {
    /** `[{name, dir, size, modified}]` of [path] on [peer]; "" lists its shared folders. Blocks. */
    fun list(peer: MeshPeer, all: List<MeshPeer>, path: String): JSONArray {
        val (caller, closer) = MeshFiles.connect(peer, all)
        closer.use {
            return caller.callRaw("share.list", JSONObject().put("path", path)) as? JSONArray ?: JSONArray()
        }
    }

    /** Downloads [path] from [peer] into Download/Talkee and lists it under Received files. Blocks. */
    fun get(context: Context, peer: MeshPeer, all: List<MeshPeer>, path: String): String {
        val name = path.replace('\\', '/').substringAfterLast('/').ifBlank { "file" }
        val tag = path.hashCode().toUInt().toString(16)
        val part = File(File(context.cacheDir, "incoming").apply { mkdirs() }, "share-$tag.part")
        val (caller, closer) = MeshFiles.connect(peer, all)
        closer.use {
            var size: Long
            FileOutputStream(part, true).use { out ->
                var offset = part.length()
                while (true) {
                    val a = caller.call("share.read", JSONObject().put("path", path).put("offset", offset))
                    size = a.optLong("size", -1)
                    if (size < 0) throw Mesh.MeshException("the other device sent no size")
                    if (offset > size) {
                        part.delete()
                        throw Mesh.MeshException("the file changed; try again")
                    }
                    val bytes = Base64.getDecoder().decode(a.optString("data"))
                    out.write(bytes)
                    offset += bytes.size
                    if (offset >= size) break
                    if (bytes.isEmpty()) throw Mesh.MeshException("the other device stopped sending")
                }
            }
            val uri = PhoneInbox.save(context, part, name)
            part.delete()
            PhoneInbox.remember(context, JSONObject().put("name", name).put("from", peer.name).put("size", size)
                .put("at", System.currentTimeMillis() / 1000).put("uri", uri?.toString() ?: ""))
            return name
        }
    }
}
