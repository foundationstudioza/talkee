package net.talkee.talkee_app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import org.json.JSONArray
import org.json.JSONObject

/**
 * Agents on other devices, watched while Talkee runs in the background: a notification with Allow
 * and Deny when an agent asks a question, and one when a turn this phone started has finished.
 * Asks each paired PC or server `agents.attention` (see talkee-agents/src/host.rs).
 */
object AgentWatch {
    private const val CHANNEL_ID = "talkee-agents"
    private const val PREFS = "talkee-agents"
    const val EXTRA_PEER = "peer"
    const val EXTRA_SESSION = "session"
    const val EXTRA_RID = "rid"
    const val EXTRA_ALLOW = "allow"

    /** Questions already shown, so each shows once. */
    private val shown = java.util.Collections.synchronizedSet(mutableSetOf<String>())

    /** One round over every paired device that is not a phone. Blocks on the network. */
    fun check(context: Context) {
        val all = MeshStore.peers(context)
        val me = MeshStore.deviceName()
        for (peer in all.filter { it.kind != "phone" }) {
            val text = runCatching { MeshClient.call(peer, "agents.attention", all) }.getOrNull() ?: continue
            val list = runCatching { JSONArray(text) }.getOrNull() ?: continue
            for (i in 0 until list.length()) {
                val s = list.optJSONObject(i) ?: continue
                look(context, peer, s, me)
            }
        }
    }

    private fun look(context: Context, peer: MeshPeer, s: JSONObject, me: String) {
        val id = s.optString("id")
        val name = s.optString("name", "The agent")
        val pending = s.optJSONArray("pending") ?: JSONArray()
        for (j in 0 until pending.length()) {
            val q = pending.optJSONObject(j) ?: continue
            val rid = q.optString("rid")
            if (rid.isNotEmpty() && shown.add(rid)) {
                notifyQuestion(context, peer, id, rid, "$name on ${peer.name} wants to:",
                    "${q.optString("tool")} ${q.optString("detail")}".trim(), s.optString("title"))
            }
        }
        // A finished turn, if this phone sent its last message.
        val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val updated = s.optLong("updated")
        val status = s.optString("status")
        val seen = prefs.getLong(id, 0)
        if (status == "working") {
            if (seen == 0L) prefs.edit().putLong(id, updated).apply()
            return
        }
        if (updated > seen && s.optString("from").startsWith(me)) {
            prefs.edit().putLong(id, updated).apply()
            val title = when (status) {
                "failed" -> "$name failed"
                "stopped" -> "$name stopped"
                else -> "$name finished"
            }
            val body = listOf(s.optString("title"), s.optString("last")).filter { it.isNotBlank() }.joinToString(": ")
            post(context, ("done$id").hashCode(), title, body, emptyList())
        }
    }

    private fun channel(manager: NotificationManager) {
        if (manager.getNotificationChannel(CHANNEL_ID) == null) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL_ID, "Agents", NotificationManager.IMPORTANCE_HIGH),
            )
        }
    }

    private fun notifyQuestion(context: Context, peer: MeshPeer, session: String, rid: String, title: String, what: String, task: String) {
        fun answer(allow: Boolean): PendingIntent = PendingIntent.getBroadcast(
            context,
            (rid + allow).hashCode(),
            Intent(context, ApprovalReceiver::class.java)
                .putExtra(EXTRA_PEER, peer.id).putExtra(EXTRA_SESSION, session)
                .putExtra(EXTRA_RID, rid).putExtra(EXTRA_ALLOW, allow),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val actions = listOf(
            Notification.Action.Builder(null, "Allow", answer(true)).build(),
            Notification.Action.Builder(null, "Deny", answer(false)).build(),
        )
        post(context, rid.hashCode(), title, if (task.isBlank()) what else "$what\n($task)", actions)
    }

    private fun post(context: Context, id: Int, title: String, text: String, actions: List<Notification.Action>) {
        val manager = context.getSystemService(NotificationManager::class.java) ?: return
        channel(manager)
        val open = context.packageManager.getLaunchIntentForPackage(context.packageName)?.let {
            PendingIntent.getActivity(context, 0, it, PendingIntent.FLAG_IMMUTABLE)
        }
        val b = Notification.Builder(context, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle(title)
            .setContentText(text)
            .setStyle(Notification.BigTextStyle().bigText(text))
            .setAutoCancel(true)
        if (open != null) b.setContentIntent(open)
        actions.forEach { b.addAction(it) }
        runCatching { manager.notify(id, b.build()) }
    }

    fun cancel(context: Context, rid: String) {
        context.getSystemService(NotificationManager::class.java)?.cancel(rid.hashCode())
    }
}

/** Allow or Deny pressed on an agent's question: answers it on the device that asked. */
class ApprovalReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val peerId = intent.getStringExtra(AgentWatch.EXTRA_PEER) ?: return
        val session = intent.getStringExtra(AgentWatch.EXTRA_SESSION) ?: return
        val rid = intent.getStringExtra(AgentWatch.EXTRA_RID) ?: return
        val allow = intent.getBooleanExtra(AgentWatch.EXTRA_ALLOW, false)
        AgentWatch.cancel(context, rid)
        val done = goAsync()
        Thread({
            try {
                val all = MeshStore.peers(context)
                val peer = all.firstOrNull { it.id == peerId } ?: return@Thread
                val body = JSONObject().put("id", session).put("rid", rid).put("allow", allow)
                    .put("from", MeshStore.deviceName())
                runCatching { MeshClient.call(peer, "agents.approve", all, body) }
            } finally {
                done.finish()
            }
        }, "talkee-approve").start()
    }
}
