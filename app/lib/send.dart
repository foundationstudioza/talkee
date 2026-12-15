import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'devices.dart';

const MethodChannel _ch = MethodChannel('net.talkee/capture');

/// Names of files shared to Talkee from another app (Share > Talkee), or empty.
Future<List<String>> sharedFiles() async {
  try {
    final raw = await _ch.invokeMethod<List<Object?>>('sharedFiles') ?? const [];
    return [for (final r in raw) r.toString()];
  } on PlatformException {
    return const [];
  } on MissingPluginException {
    return const [];
  }
}

/// "12 KB", "3.4 MB".
String sizeText(int n) {
  if (n < 1024) return '$n B';
  if (n < 1024 * 1024) return '${(n / 1024).round()} KB';
  if (n < 1024 * 1024 * 1024) return '${(n / 1048576).toStringAsFixed(1)} MB';
  return '${(n / 1073741824).toStringAsFixed(2)} GB';
}

/// Pick one of your devices and send it the shared files.
class SendFilesScreen extends StatefulWidget {
  const SendFilesScreen({super.key, required this.names});

  final List<String> names;

  @override
  State<SendFilesScreen> createState() => _SendFilesScreenState();
}

class _SendFilesScreenState extends State<SendFilesScreen> {
  List<MeshDevice>? _devices;
  Map<Object?, Object?>? _state;
  Timer? _poll;
  bool _started = false;

  @override
  void initState() {
    super.initState();
    _load();
  }

  @override
  void dispose() {
    _poll?.cancel();
    super.dispose();
  }

  Future<void> _load() async {
    List<MeshDevice> found = const [];
    try {
      final raw = await _ch.invokeMethod<List<Object?>>('meshPeers') ?? const [];
      found = [for (final r in raw) ?MeshDevice.parse(r)];
    } on PlatformException {
      // Shown as an empty list.
    } on MissingPluginException {
      // Tests.
    }
    if (mounted) setState(() => _devices = found);
  }

  Future<void> _send(MeshDevice d) async {
    try {
      await _ch.invokeMethod<bool>('sendShared', {'id': d.id});
    } on PlatformException catch (e) {
      setState(() => _state = {'error': e.message ?? 'could not start'});
      return;
    }
    setState(() => _started = true);
    _poll = Timer.periodic(const Duration(milliseconds: 300), (_) async {
      final s = await _ch.invokeMethod<Map<Object?, Object?>>('sendState');
      if (!mounted) return;
      setState(() => _state = s);
      if (s?['running'] != true) _poll?.cancel();
    });
  }

  Future<void> _close() async {
    await _ch.invokeMethod<void>('sharedClear');
    if (mounted) Navigator.of(context).pop();
  }

  @override
  Widget build(BuildContext context) {
    final names = widget.names;
    final title = names.length == 1 ? 'Send ${names.first}' : 'Send ${names.length} files';
    return Scaffold(
      appBar: AppBar(
        title: Text(title, overflow: TextOverflow.ellipsis),
        backgroundColor: Colors.transparent,
        elevation: 0,
        leading: IconButton(icon: const Icon(Icons.close_rounded), onPressed: _close),
      ),
      body: SafeArea(
        child: Padding(
          padding: const EdgeInsets.all(20),
          child: _started || _state != null ? _progress() : _picker(),
        ),
      ),
    );
  }

  /// Text shared from another app, rather than files: it goes to the other device's clipboard.
  bool get _isText => widget.names.length == 1 && widget.names.first.startsWith('Text: ');

  Widget _picker() {
    final devices = _devices;
    if (devices == null) return const SizedBox.shrink();
    return ListView(
      children: [
        if (widget.names.length > 1)
          for (final n in widget.names.take(6))
            Text(n, style: const TextStyle(color: Colors.white54, fontSize: 13)),
        const SizedBox(height: 16),
        const Text('To which device?', style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600)),
        const SizedBox(height: 8),
        if (devices.isEmpty)
          const Text(
            'No devices yet. Pair one first: in the Talkee window on your PC, Devices > '
            'Pair a new device, and scan the code.',
            style: TextStyle(color: Colors.white54, height: 1.5),
          ),
        for (final d in devices)
          ListTile(
            key: Key('send-to-${d.id}'),
            contentPadding: EdgeInsets.zero,
            leading: Icon(d.icon, color: Colors.white54),
            title: Text(d.name),
            subtitle: Text(d.kind, style: const TextStyle(color: Colors.white38, fontSize: 12)),
            trailing: FilledButton(onPressed: () => _send(d), child: const Text('Send')),
          ),
      ],
    );
  }

  Widget _progress() {
    final s = _state ?? const {};
    final error = s['error'] as String?;
    final done = (s['done'] as num?)?.toInt() ?? 0;
    final size = (s['size'] as num?)?.toInt() ?? 0;
    final count = (s['count'] as num?)?.toInt() ?? 1;
    final index = (s['index'] as num?)?.toInt() ?? 0;
    final to = s['to'] as String? ?? '';
    if (error != null) {
      return Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(error, style: const TextStyle(color: Color(0xFFF87171), fontSize: 15)),
          const SizedBox(height: 16),
          Row(children: [
            FilledButton(
              // Same files; a retry continues where this one stopped.
              onPressed: () => setState(() {
                _state = null;
                _started = false;
              }),
              child: const Text('Try again'),
            ),
            const SizedBox(width: 12),
            TextButton(onPressed: _close, child: const Text('Close')),
          ]),
        ],
      );
    }
    if (s['result'] == 'sent') {
      return Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(
            _isText ? "Copied to $to's clipboard." : (count == 1 ? 'Sent to $to.' : '$count files sent to $to.'),
            style: const TextStyle(color: Color(0xFF4ADE80), fontSize: 16),
          ),
          const SizedBox(height: 6),
          Text(
            _isText ? 'Paste it there with Ctrl+V.' : "They are in Talkee's inbox there.",
            style: const TextStyle(color: Colors.white54),
          ),
          const SizedBox(height: 16),
          FilledButton(onPressed: _close, child: const Text('Done')),
        ],
      );
    }
    final preparing = s['preparing'] == true;
    final name = s['name'] as String? ?? '';
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(
          preparing ? 'Getting the file ready...' : 'Sending to $to: $name',
          style: const TextStyle(fontSize: 15),
        ),
        const SizedBox(height: 12),
        LinearProgressIndicator(value: size == 0 || preparing ? null : done / size),
        const SizedBox(height: 8),
        Text(
          [
            if (!preparing) '${sizeText(done)} of ${sizeText(size)}',
            if (count > 1) 'file ${index + 1} of $count',
          ].join('  ·  '),
          style: const TextStyle(color: Colors.white54, fontSize: 13),
        ),
        const SizedBox(height: 16),
        TextButton(
          onPressed: () => _ch.invokeMethod<void>('sendCancel'),
          child: const Text('Cancel'),
        ),
      ],
    );
  }
}

/// Puts [text] on the clipboard of the device [id]. Answers null when done, or why it failed.
Future<String?> sendClip(String id, String text) async {
  try {
    return await _ch.invokeMethod<String>('sendClip', {'id': id, 'text': text});
  } on PlatformException catch (e) {
    return e.message ?? 'could not send';
  } on MissingPluginException {
    return 'not available here';
  }
}

/// Asks every paired device for files waiting for this phone. Returns how many arrived.
Future<int> collectFiles() async {
  try {
    return await _ch.invokeMethod<int>('collectFiles') ?? 0;
  } on PlatformException {
    return 0;
  } on MissingPluginException {
    return 0;
  }
}

/// One file another device sent this phone.
@immutable
class ReceivedFile {
  const ReceivedFile({required this.name, required this.from, required this.size, required this.at, required this.uri});

  final String name;
  final String from;
  final int size;
  final int at;
  final String uri;

  static ReceivedFile? parse(Object? raw) {
    try {
      final map = jsonDecode(raw.toString());
      if (map is! Map) return null;
      return ReceivedFile(
        name: (map['name'] as String?) ?? 'file',
        from: (map['from'] as String?) ?? '',
        size: (map['size'] as num?)?.toInt() ?? 0,
        at: (map['at'] as num?)?.toInt() ?? 0,
        uri: (map['uri'] as String?) ?? '',
      );
    } catch (_) {
      return null;
    }
  }
}

/// "just now", "5 min ago", "2 h ago", "3 days ago".
String ago(int unixSeconds) {
  final s = DateTime.now().millisecondsSinceEpoch ~/ 1000 - unixSeconds;
  if (s < 60) return 'just now';
  if (s < 3600) return '${s ~/ 60} min ago';
  if (s < 86400) return '${s ~/ 3600} h ago';
  return '${s ~/ 86400} days ago';
}

/// Files your other devices sent this phone. They are in Downloads/Talkee.
class ReceivedScreen extends StatefulWidget {
  const ReceivedScreen({super.key});

  @override
  State<ReceivedScreen> createState() => _ReceivedScreenState();
}

class _ReceivedScreenState extends State<ReceivedScreen> {
  List<ReceivedFile>? _files;
  bool _checking = false;

  @override
  void initState() {
    super.initState();
    _load().then((_) => _check());
  }

  Future<void> _load() async {
    List<ReceivedFile> found = const [];
    try {
      final raw = await _ch.invokeMethod<List<Object?>>('receivedFiles') ?? const [];
      found = [for (final r in raw) ?ReceivedFile.parse(r)];
    } on PlatformException {
      // Empty list.
    } on MissingPluginException {
      // Tests.
    }
    if (mounted) setState(() => _files = found);
  }

  Future<void> _check() async {
    setState(() => _checking = true);
    await collectFiles();
    if (!mounted) return;
    setState(() => _checking = false);
    await _load();
  }

  Future<void> _open(ReceivedFile f) async {
    final ok = f.uri.isNotEmpty && (await _ch.invokeMethod<bool>('openReceived', {'uri': f.uri}) ?? false);
    if (!ok && mounted) {
      ScaffoldMessenger.of(context).showSnackBar(
        const SnackBar(content: Text('No app on this phone opens that file. It is in Downloads/Talkee.')),
      );
    }
  }

  @override
  Widget build(BuildContext context) {
    final files = _files;
    return Scaffold(
      appBar: AppBar(
        title: const Text('Received files'),
        backgroundColor: Colors.transparent,
        elevation: 0,
        actions: [
          _checking
              ? const Padding(
                  padding: EdgeInsets.all(16),
                  child: SizedBox(width: 20, height: 20, child: CircularProgressIndicator(strokeWidth: 2)),
                )
              : IconButton(
                  key: const Key('check-files'),
                  tooltip: 'Check for files',
                  icon: const Icon(Icons.refresh_rounded),
                  onPressed: _check,
                ),
        ],
      ),
      body: SafeArea(
        child: files == null
            ? const SizedBox.shrink()
            : files.isEmpty
            ? const Padding(
                padding: EdgeInsets.all(32),
                child: Text(
                  'Nothing received yet.\nOn your PC, right-click a file > Send to > Talkee device, '
                  'and pick this phone. It arrives here and in Downloads/Talkee.',
                  style: TextStyle(color: Colors.white54, height: 1.5),
                ),
              )
            : ListView(
                children: [
                  for (final f in files)
                    ListTile(
                      leading: const Icon(Icons.insert_drive_file_outlined, color: Colors.white54),
                      title: Text(f.name, overflow: TextOverflow.ellipsis),
                      subtitle: Text(
                        '${sizeText(f.size)}  ·  from ${f.from}  ·  ${ago(f.at)}',
                        style: const TextStyle(color: Colors.white38, fontSize: 12),
                      ),
                      onTap: () => _open(f),
                    ),
                ],
              ),
      ),
    );
  }
}
