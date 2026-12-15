import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'send.dart' show sizeText;

const MethodChannel _ch = MethodChannel('net.talkee/capture');

/// One entry of another device's shared folders.
@immutable
class ShareEntry {
  const ShareEntry({required this.name, required this.dir, required this.size});

  final String name;
  final bool dir;
  final int size;

  static List<ShareEntry> parseList(String raw) {
    final list = jsonDecode(raw);
    if (list is! List) return const [];
    return [
      for (final e in list)
        if (e is Map)
          ShareEntry(
            name: (e['name'] as String?) ?? '',
            dir: e['dir'] == true,
            size: (e['size'] as num?)?.toInt() ?? 0,
          ),
    ];
  }
}

/// The folders another device shares: open folders, tap a file to take it into Download/Talkee.
class BrowseScreen extends StatefulWidget {
  const BrowseScreen({super.key, required this.id, required this.name, this.path = ''});

  final String id;
  final String name;

  /// "" for the device's list of shared folders, else "Share/sub/folder".
  final String path;

  @override
  State<BrowseScreen> createState() => _BrowseScreenState();
}

class _BrowseScreenState extends State<BrowseScreen> {
  List<ShareEntry>? _entries;
  String? _error;
  String? _getting;

  @override
  void initState() {
    super.initState();
    _load();
  }

  Future<void> _load() async {
    setState(() {
      _entries = null;
      _error = null;
    });
    try {
      final raw = await _ch.invokeMethod<String>('shareList', {'id': widget.id, 'path': widget.path}) ?? '[]';
      if (mounted) setState(() => _entries = ShareEntry.parseList(raw));
    } on PlatformException catch (e) {
      if (mounted) setState(() => _error = e.message ?? 'could not list that folder');
    } on MissingPluginException {
      if (mounted) setState(() => _entries = const []);
    }
  }

  String _child(String name) => widget.path.isEmpty ? name : '${widget.path}/$name';

  Future<void> _get(ShareEntry e) async {
    final messenger = ScaffoldMessenger.of(context);
    setState(() => _getting = e.name);
    String words;
    try {
      await _ch.invokeMethod<String>('shareGet', {'id': widget.id, 'path': _child(e.name)});
      words = '${e.name} is in Downloads/Talkee.';
    } on PlatformException catch (err) {
      words = 'Not taken: ${err.message ?? 'it failed'}.';
    } on MissingPluginException {
      words = 'Not available here.';
    }
    if (!mounted) return;
    setState(() => _getting = null);
    messenger.showSnackBar(SnackBar(content: Text(words)));
  }

  @override
  Widget build(BuildContext context) {
    final entries = _entries;
    final title = widget.path.isEmpty ? widget.name : widget.path.split('/').last;
    return Scaffold(
      appBar: AppBar(
        title: Text(title, overflow: TextOverflow.ellipsis),
        backgroundColor: Colors.transparent,
        elevation: 0,
        actions: [IconButton(tooltip: 'Refresh', icon: const Icon(Icons.refresh_rounded), onPressed: _load)],
      ),
      body: SafeArea(
        child: _error != null
            ? Padding(
                padding: const EdgeInsets.all(24),
                child: Text(_error!, style: const TextStyle(color: Color(0xFFF87171), height: 1.5)),
              )
            : entries == null
            ? const Center(child: CircularProgressIndicator(strokeWidth: 2))
            : entries.isEmpty
            ? Padding(
                padding: const EdgeInsets.all(24),
                child: Text(
                  widget.path.isEmpty
                      ? '${widget.name} shares nothing yet. On it, share a folder with Talkee '
                            '(talkee mesh share <folder>, or talkeed share <folder> on a server).'
                      : 'This folder is empty.',
                  style: const TextStyle(color: Colors.white54, height: 1.5),
                ),
              )
            : ListView(
                children: [
                  for (final e in entries)
                    ListTile(
                      key: Key('entry-${e.name}'),
                      leading: Icon(
                        e.dir ? Icons.folder_rounded : Icons.insert_drive_file_outlined,
                        color: Colors.white54,
                      ),
                      title: Text(e.name, overflow: TextOverflow.ellipsis),
                      subtitle: e.dir
                          ? null
                          : Text(sizeText(e.size), style: const TextStyle(color: Colors.white38, fontSize: 12)),
                      trailing: _getting == e.name
                          ? const SizedBox(width: 20, height: 20, child: CircularProgressIndicator(strokeWidth: 2))
                          : e.dir
                          ? const Icon(Icons.chevron_right_rounded, color: Colors.white38)
                          : const Icon(Icons.download_rounded, color: Colors.white54),
                      onTap: _getting != null
                          ? null
                          : e.dir
                          ? () => Navigator.of(context).push(
                              MaterialPageRoute<void>(
                                builder: (_) => BrowseScreen(id: widget.id, name: widget.name, path: _child(e.name)),
                              ),
                            )
                          : () => _get(e),
                    ),
                ],
              ),
      ),
    );
  }
}
