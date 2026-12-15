package net.talkee.talkee_app

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import org.json.JSONObject
import io.flutter.embedding.engine.plugins.FlutterPlugin
import io.flutter.embedding.engine.plugins.activity.ActivityAware
import io.flutter.embedding.engine.plugins.activity.ActivityPluginBinding
import io.flutter.plugin.common.PluginRegistry
import io.flutter.plugin.common.EventChannel
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel

/**
 * Bridges [TalkeeEngine] to Dart.
 *
 * Deliberately tiny. The Dart side has exactly four verbs — start, stop, status, pair — because the
 * entire product promise is that the user does not configure anything. Any decision that would need
 * a fifth verb belongs in the engine.
 *
 * `pair` is the one that comes from the user rather than from the app's own lifecycle: a scanned
 * code. Everything else before a scan is machinery.
 *
 * Status is *pushed* on a 250 ms timer rather than pulled. Polling from Dart would
 * work too, but a timer here means the UI cannot accidentally leave the
 * microphone running with nothing observing it, and 4 Hz is far more than a
 * level meter needs.
 */
class TalkeePlugin : FlutterPlugin, MethodChannel.MethodCallHandler, EventChannel.StreamHandler,
    ActivityAware, PluginRegistry.ActivityResultListener {

    private lateinit var context: Context
    private lateinit var methods: MethodChannel
    private lateinit var statusChannel: EventChannel
    private var sink: EventChannel.EventSink? = null

    private val handler = Handler(Looper.getMainLooper())
    private val pump = object : Runnable {
        override fun run() {
            sink?.success(statusWithBackground())
            handler.postDelayed(this, STATUS_INTERVAL_MS)
        }
    }

    /**
     * The engine's status plus whether the system may stop the app in the background.
     *
     * Asked of the system each time rather than remembered, because the person can change it in
     * settings at any moment and the screen should follow.
     */
    private fun statusWithBackground(): Map<String, Any?> {
        val power = context.getSystemService(Context.POWER_SERVICE) as PowerManager
        val unrestricted = runCatching { power.isIgnoringBatteryOptimizations(context.packageName) }
            .getOrDefault(true)
        return TalkeeEngine.status() + ("backgroundAllowed" to unrestricted)
    }

    override fun onAttachedToEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        context = binding.applicationContext
        methods = MethodChannel(binding.binaryMessenger, METHODS)
        methods.setMethodCallHandler(this)
        statusChannel = EventChannel(binding.binaryMessenger, STATUS)
        statusChannel.setStreamHandler(this)
    }

    // The screen, for the file picker behind `attachFile`.
    private var activity: ActivityPluginBinding? = null

    /** The `attachFile` call waiting on the picker: the device to send to and the answer to give. */
    private var attaching: Pair<String, MethodChannel.Result>? = null

    override fun onAttachedToActivity(binding: ActivityPluginBinding) {
        activity = binding
        binding.addActivityResultListener(this)
    }

    override fun onDetachedFromActivity() {
        activity?.removeActivityResultListener(this)
        activity = null
    }

    override fun onReattachedToActivityForConfigChanges(binding: ActivityPluginBinding) = onAttachedToActivity(binding)

    override fun onDetachedFromActivityForConfigChanges() = onDetachedFromActivity()

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: android.content.Intent?): Boolean {
        if (requestCode != PICK_FILE) return false
        val (peerId, result) = attaching ?: return true
        attaching = null
        val uri = data?.data
        if (resultCode != android.app.Activity.RESULT_OK || uri == null) {
            result.success(null)
            return true
        }
        val all = MeshStore.peers(context)
        val peer = all.firstOrNull { it.id == peerId }
        if (peer == null) {
            result.error("unknown-device", "that device is not on this phone any more", null)
            return true
        }
        background("talkee-attach") {
            try {
                val file = MeshFiles.describe(context, uri)
                val where = MeshFiles.sendTo(context, peer, all, file, MeshStore.deviceName()) { _, _ -> true }
                handler.post { result.success(where) }
            } catch (e: Exception) {
                val why = (e as? Mesh.MeshException)?.message ?: "could not send that file"
                handler.post { result.error("send-failed", why, null) }
            }
        }
        return true
    }

    override fun onDetachedFromEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        handler.removeCallbacks(pump)
        methods.setMethodCallHandler(null)
        statusChannel.setStreamHandler(null)
        sink = null
    }

    override fun onMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            // Start goes through the service, not the engine, so the foreground
            // notification and the process-priority bump always accompany it.
            "start" -> {
                CaptureService.start(context)
                result.success(null)
            }
            "stop" -> {
                CaptureService.stop(context)
                result.success(null)
            }
            "status" -> result.success(statusWithBackground())
            // Opens the system's own "let this app run in the background?" dialog. The user decides;
            // nothing changes unless they say yes there.
            "allowBackground" -> {
                runCatching {
                    context.startActivity(
                        Intent(
                            Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
                            Uri.parse("package:${context.packageName}"),
                        ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                    )
                }
                result.success(null)
            }
            // Drop the connection and pair again now. The retry tap and the "reconnect" control.
            "reconnect" -> {
                TalkeeEngine.reconnectNow(context)
                result.success(null)
            }
            // Look for a newer build. Quiet: the answer arrives in the status stream.
            "checkUpdate" -> {
                Updater.check(context)
                result.success(null)
            }
            // The user tapped "install". The system asks again before anything changes.
            "installUpdate" -> result.success(Updater.install(context))
            // The hold-to-talk button. The PC records, transcribes, and types; see TalkeeEngine.
            "dictateStart" -> result.success(TalkeeEngine.dictateStart())
            "dictateStop" -> {
                TalkeeEngine.dictateStop(cancel = call.argument<Boolean>("cancel") == true)
                result.success(null)
            }
            // The dictation settings screen. The PC owns the settings; this only asks.
            "dictateConfigure" -> result.success(
                TalkeeEngine.dictateConfigure(
                    enabled = call.argument<Boolean>("enabled"),
                    cleanup = call.argument<Boolean>("cleanup"),
                    vocabulary = call.argument<List<String>>("vocabulary"),
                ),
            )
            // A switch the user turned on this screen. Sent to the PC, which is what decides.
            "set" -> {
                val key = call.argument<String>("key")
                val value = call.argument<Boolean>("value")
                if (key == null || value == null) {
                    result.error("bad-args", "set needs a key and a value", null)
                } else {
                    TalkeeEngine.setSetting(key, value)
                    result.success(null)
                }
            }
            // A scanned pairing link, from the Dart scanner.
            //
            // The engine decides what to do with it; this only says whether it looks like a link at
            // all, because a camera can be pointed at anything and the UI needs a yes or a no to
            // leave the scanner or explain itself.
            "pair" -> {
                val link = call.argument<String>("link")
                val parsed = link?.let { PairLink.parse(it) }
                if (parsed == null) {
                    result.error("not-a-link", "that is not a Talkee pairing code", null)
                    return
                }
                // An invite to the device mesh (port 47810) is a different thing from the mic
                // pairing link: it joins instead, and leaves the mic pairing alone.
                if (parsed.controlPort == Mesh.PORT) {
                    joinMesh(parsed, result)
                    return
                }
                PairingStore.save(context, link!!)
                // Paired off the main thread. `pairNow` does a TCP connect with a timeout, which is
                // up to ten seconds of blocking — on the main thread that is a frozen camera and an
                // unresponsive app at exactly the moment the user is looking at it.
                //
                // The answer still goes back to Dart, because a scan is the one pairing attempt that
                // is the user's business: they did something deliberate and are owed the outcome.
                val handler = Handler(Looper.getMainLooper())
                Thread({
                    val problem = TalkeeEngine.pairNow(context, parsed)
                    handler.post {
                        if (problem == null) {
                            CaptureService.start(context)
                            result.success(null)
                        } else {
                            result.error("pairing-failed", problem, null)
                        }
                    }
                }, "talkee-pair-scan").start()
            }
            // The Devices screen. Keys never cross this channel; peers are described without them.
            "meshPeers" -> result.success(
                MeshStore.peers(context).map { it.toPublicJson().toString() },
            )
            // Collect introductions to devices that joined the mesh elsewhere. Answers true.
            "meshSync" -> background("talkee-mesh-sync") {
                val ok = runCatching { MeshStore.sync(context) }.getOrDefault(false)
                handler.post { result.success(ok) }
            }
            "meshForget" -> {
                val id = call.argument<String>("id")
                if (id == null) result.error("bad-args", "meshForget needs an id", null)
                else result.success(MeshStore.forget(context, id))
            }
            // device.info / system.status and the like, answered as JSON text.
            "meshCall" -> {
                val id = call.argument<String>("id")
                val op = call.argument<String>("op")
                val all = MeshStore.peers(context)
                val peer = all.firstOrNull { it.id == id }
                if (peer == null || op == null) {
                    result.error("unknown-device", "that device is not on this phone any more", null)
                } else {
                    background("talkee-mesh-call") {
                        try {
                            // Optional request body, as JSON text.
                            val body = call.argument<String>("body")?.let { JSONObject(it) }
                            val text = MeshClient.call(peer, op, all, body)
                            handler.post { result.success(text) }
                        } catch (e: Exception) {
                            handler.post { result.error("mesh-failed", meshProblem(e), null) }
                        }
                    }
                }
            }
            // Files shared to Talkee from another app (Share > Talkee), by name.
            "sharedFiles" -> result.success(SharedFiles.names(context))
            "sharedClear" -> {
                SharedFiles.clear()
                result.success(null)
            }
            // Starts sending the shared files to a device; progress comes from "sendState".
            "sendShared" -> {
                val all = MeshStore.peers(context)
                val peer = all.firstOrNull { it.id == call.argument<String>("id") }
                if (peer == null) {
                    result.error("unknown-device", "that device is not on this phone any more", null)
                } else {
                    result.success(SharedFiles.start(context, peer, all, MeshStore.deviceName()))
                }
            }
            "sendState" -> result.success(SharedFiles.state())
            // Shared folders on another device: list {id, path} (answers the listing as JSON text,
            // or an error), and take a file {id, path} into Download/Talkee.
            "shareList", "shareGet" -> {
                val all = MeshStore.peers(context)
                val peer = all.firstOrNull { it.id == call.argument<String>("id") }
                val path = call.argument<String>("path").orEmpty()
                if (peer == null) {
                    result.error("unknown-device", "that device is not on this phone any more", null)
                } else {
                    background("talkee-share") {
                        try {
                            val answer = if (call.method == "shareList") {
                                MeshShare.list(peer, all, path).toString()
                            } else {
                                MeshShare.get(context, peer, all, path)
                            }
                            handler.post { result.success(answer) }
                        } catch (e: Mesh.MeshException) {
                            handler.post { result.error("refused", e.message ?: "the other device refused", null) }
                        } catch (e: Exception) {
                            handler.post { result.error("unreachable", "could not reach ${peer.name}. Is Talkee running there?", null) }
                        }
                    }
                }
            }
            // Shared clipboard: put {text} on the device {id}'s clipboard. Answers null when done, or
            // the reason it failed, in words.
            // Lets the person pick a file and sends it to that device; answers where it was saved there
            // (null if they backed out of the picker).
            "attachFile" -> {
                val screen = activity?.activity
                if (screen == null || attaching != null) {
                    result.error("busy", "cannot open the file picker right now", null)
                } else {
                    attaching = call.argument<String>("id").orEmpty() to result
                    val pick = android.content.Intent(android.content.Intent.ACTION_OPEN_DOCUMENT)
                        .addCategory(android.content.Intent.CATEGORY_OPENABLE).setType("*/*")
                    screen.startActivityForResult(pick, PICK_FILE)
                }
            }
            "sendClip" -> {
                val all = MeshStore.peers(context)
                val peer = all.firstOrNull { it.id == call.argument<String>("id") }
                val text = call.argument<String>("text").orEmpty()
                if (peer == null) {
                    result.success("that device is not on this phone any more")
                } else {
                    background("talkee-clip") {
                        val why = try {
                            MeshClip.send(peer, all, text, MeshStore.deviceName())
                            null
                        } catch (e: Mesh.MeshException) {
                            e.message ?: "the other device refused"
                        } catch (e: Exception) {
                            "could not reach ${peer.name}. Is Talkee running there?"
                        }
                        handler.post { result.success(why) }
                    }
                }
            }
            // Files other devices left for this phone: collect now (answers how many arrived),
            // list them, open one.
            "collectFiles" -> background("talkee-collect") {
                val n = runCatching { PhoneInbox.collectAll(context) }.getOrDefault(0)
                handler.post { result.success(n) }
            }
            "receivedFiles" -> result.success(PhoneInbox.received(context))
            "openReceived" -> {
                val uri = call.argument<String>("uri")?.takeIf { it.isNotEmpty() }
                if (uri == null) {
                    result.success(false)
                } else {
                    val ok = runCatching { context.startActivity(PhoneInbox.openIntent(Uri.parse(uri))) }.isSuccess
                    result.success(ok)
                }
            }
            "sendCancel" -> {
                SharedFiles.cancel()
                result.success(null)
            }
            else -> result.notImplemented()
        }
    }

    private fun background(name: String, work: () -> Unit) {
        Thread(work, name).start()
    }

    /** Joins the mesh an invite belongs to, off the main thread, and answers Dart with "mesh". */
    private fun joinMesh(link: PairLink, result: MethodChannel.Result) {
        background("talkee-mesh-join") {
            try {
                val (peer, intros) = MeshClient.join(link, MeshStore.deviceId(context), MeshStore.deviceName())
                if (!MeshStore.addWithIntros(context, peer, intros)) {
                    handler.post { result.error("pairing-failed", "could not store the new device safely", null) }
                } else {
                    handler.post { result.success("mesh") }
                }
            } catch (e: Exception) {
                handler.post { result.error("pairing-failed", meshProblem(e), null) }
            }
        }
    }

    /** A sentence for a failure; never the exception's own text for anything that might hold a key. */
    private fun meshProblem(e: Exception): String = when (e) {
        is Mesh.MeshException -> e.message ?: "the other device refused"
        is java.net.SocketTimeoutException -> "no answer from the other device"
        is java.net.ConnectException -> "nothing is listening there"
        is java.net.UnknownHostException -> "could not find the other device"
        else -> "could not reach the other device"
    }

    override fun onListen(arguments: Any?, events: EventChannel.EventSink?) {
        sink = events
        handler.post(pump)
    }

    override fun onCancel(arguments: Any?) {
        handler.removeCallbacks(pump)
        sink = null
    }

    private companion object {
        private const val PICK_FILE = 4712
        const val METHODS = "net.talkee/capture"
        const val STATUS = "net.talkee/status"
        const val STATUS_INTERVAL_MS = 250L
    }
}
