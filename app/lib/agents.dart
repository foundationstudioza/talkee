import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'markdown.dart';

const MethodChannel _ch = MethodChannel('net.talkee/capture');

/// Asks the device [device] an `agents.*` operation and answers the decoded body.
Future<dynamic> agentCall(String device, String op, [Map<String, dynamic>? body]) async {
  final text = await _ch.invokeMethod<String>('meshCall', {
    'id': device,
    'op': op,
    if (body != null) 'body': jsonEncode(body),
  });
  return jsonDecode(text ?? 'null');
}

String _why(Object e) => e is PlatformException ? (e.message ?? 'no answer') : 'not available here';

/// A session on another device, as `agents.sessions` lists it.
@immutable
class AgentSession {
  const AgentSession({
    required this.id,
    required this.agent,
    required this.cwd,
    required this.title,
    required this.mode,
    required this.status,
    required this.last,
  });

  final String id;
  final String agent;
  final String cwd;
  final String title;
  final String mode;
  final String status;
  final String last;

  bool get working => status == 'working';
  String get agentName => agent == 'codex' ? 'Codex' : 'Claude Code';

  static AgentSession from(Map m) => AgentSession(
    id: (m['id'] as String?) ?? '',
    agent: (m['agent'] as String?) ?? '',
    cwd: (m['cwd'] as String?) ?? '',
    title: (m['title'] as String?) ?? '',
    mode: (m['mode'] as String?) ?? 'read_only',
    status: (m['status'] as String?) ?? 'idle',
    last: (m['last'] as String?) ?? '',
  );
}

Color statusColour(String status) => switch (status) {
  'working' => const Color(0xFFFBBF24),
  'idle' => const Color(0xFF4ADE80),
  'failed' => const Color(0xFFF87171),
  _ => Colors.white38,
};

String statusWord(String status) => switch (status) {
  'working' => 'Working',
  'idle' => 'Done',
  'failed' => 'Failed',
  'stopped' => 'Stopped',
  _ => status,
};

/// The agent sessions on one device: open one, or start a new one.
class AgentsScreen extends StatefulWidget {
  const AgentsScreen({super.key, required this.device, required this.name});

  final String device;
  final String name;

  @override
  State<AgentsScreen> createState() => _AgentsScreenState();
}

class _AgentsScreenState extends State<AgentsScreen> {
  List<AgentSession>? _sessions;
  String? _error;
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    _load();
    _timer = Timer.periodic(const Duration(seconds: 4), (_) {
      if (_sessions?.any((s) => s.working) ?? false) _load();
    });
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  Future<void> _load() async {
    try {
      final list = await agentCall(widget.device, 'agents.sessions');
      if (!mounted) return;
      setState(() {
        _error = null;
        _sessions = [for (final m in (list as List? ?? const [])) if (m is Map) AgentSession.from(m)];
      });
    } catch (e) {
      if (mounted) setState(() => _error = 'Could not ask ${widget.name}: ${_why(e)}.');
    }
  }

  Future<void> _open(String id) async {
    await Navigator.of(context).push(
      MaterialPageRoute<void>(builder: (_) => SessionScreen(device: widget.device, id: id)),
    );
    _load();
  }

  Future<void> _new() async {
    final id = await Navigator.of(context).push<String>(
      MaterialPageRoute(builder: (_) => NewSessionScreen(device: widget.device, name: widget.name)),
    );
    if (id != null && mounted) {
      await _open(id);
    }
  }

  @override
  Widget build(BuildContext context) {
    final sessions = _sessions;
    return Scaffold(
      appBar: AppBar(
        title: Text('Agents on ${widget.name}', overflow: TextOverflow.ellipsis),
        backgroundColor: Colors.transparent,
        elevation: 0,
        actions: [IconButton(tooltip: 'Refresh', icon: const Icon(Icons.refresh_rounded), onPressed: _load)],
      ),
      floatingActionButton: FloatingActionButton.extended(
        key: const Key('new-session'),
        onPressed: _new,
        icon: const Icon(Icons.add_rounded),
        label: const Text('New session'),
      ),
      body: SafeArea(
        child: _error != null
            ? Padding(
                padding: const EdgeInsets.all(24),
                child: Text(_error!, style: const TextStyle(color: Color(0xFFF87171), height: 1.5)),
              )
            : sessions == null
            ? const Center(child: CircularProgressIndicator(strokeWidth: 2))
            : sessions.isEmpty
            ? const Padding(
                padding: EdgeInsets.all(24),
                child: Text(
                  'No sessions yet. Start one: pick Claude Code or Codex, a folder on that device, '
                  'and say what to do.',
                  style: TextStyle(color: Colors.white54, height: 1.5),
                ),
              )
            : ListView(
                padding: const EdgeInsets.only(bottom: 88),
                children: [
                  for (final s in sessions)
                    ListTile(
                      key: Key('session-${s.id}'),
                      leading: Padding(
                        padding: const EdgeInsets.only(top: 6),
                        child: Icon(Icons.circle, size: 10, color: statusColour(s.status)),
                      ),
                      minLeadingWidth: 12,
                      title: Text(s.title, maxLines: 1, overflow: TextOverflow.ellipsis),
                      subtitle: Text(
                        [
                          '${s.agentName} · ${statusWord(s.status)} · ${s.cwd.split(RegExp(r'[\\/]')).last}',
                          if (s.last.isNotEmpty) s.last,
                        ].join('\n'),
                        maxLines: 2,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(color: Colors.white38, fontSize: 12, height: 1.4),
                      ),
                      onTap: () => _open(s.id),
                    ),
                ],
              ),
      ),
    );
  }
}

/// Folder last used per device, for the next new session (kept while the app runs).
final Map<String, String> _lastFolder = {};

/// Start a session: which agent, which folder on that device, what to do.
class NewSessionScreen extends StatefulWidget {
  const NewSessionScreen({super.key, required this.device, required this.name});

  final String device;
  final String name;

  @override
  State<NewSessionScreen> createState() => _NewSessionScreenState();
}

class _NewSessionScreenState extends State<NewSessionScreen> {
  List<Map>? _agents;
  String? _agent;
  String _mode = 'ask';
  bool _starting = false;
  String? _error;
  late final TextEditingController _folder = TextEditingController(text: _lastFolder[widget.device] ?? '');
  final TextEditingController _prompt = TextEditingController();

  @override
  void initState() {
    super.initState();
    _loadAgents();
  }

  @override
  void dispose() {
    _folder.dispose();
    _prompt.dispose();
    super.dispose();
  }

  Future<void> _loadAgents() async {
    try {
      final list = await agentCall(widget.device, 'agents.list');
      final agents = [for (final a in (list as List? ?? const [])) if (a is Map) a];
      if (!mounted) return;
      setState(() {
        _agents = agents;
        _agent = agents.isEmpty ? null : agents.first['id'] as String?;
      });
    } catch (e) {
      if (mounted) setState(() => _error = 'Could not ask ${widget.name}: ${_why(e)}.');
    }
  }

  Future<void> _start() async {
    final folder = _folder.text.trim();
    final prompt = _prompt.text.trim();
    if (_agent == null || folder.isEmpty || prompt.isEmpty) {
      setState(() => _error = 'Pick an agent, give a folder and say what to do.');
      return;
    }
    setState(() {
      _starting = true;
      _error = null;
    });
    try {
      final a = await agentCall(widget.device, 'agents.start', {
        'agent': _agent,
        'cwd': folder,
        'prompt': prompt,
        'mode': _mode,
      });
      _lastFolder[widget.device] = folder;
      if (mounted) Navigator.of(context).pop((a as Map)['id'] as String);
    } catch (e) {
      if (mounted) {
        setState(() {
          _starting = false;
          _error = 'Not started: ${_why(e)}.';
        });
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final agents = _agents;
    return Scaffold(
      appBar: AppBar(title: const Text('New session'), backgroundColor: Colors.transparent, elevation: 0),
      body: SafeArea(
        child: ListView(
          padding: const EdgeInsets.all(20),
          children: [
            if (agents == null && _error == null) const LinearProgressIndicator(),
            if (agents != null && agents.isEmpty)
              Text(
                'No agents are installed on ${widget.name}. Talkee drives Claude Code (claude) and Codex (codex).',
                style: const TextStyle(color: Colors.white54, height: 1.5),
              ),
            if (agents != null && agents.isNotEmpty) ...[
              const Text('Agent', style: TextStyle(fontWeight: FontWeight.w600)),
              const SizedBox(height: 6),
              Wrap(
                spacing: 8,
                children: [
                  for (final a in agents)
                    ChoiceChip(
                      key: Key('agent-${a['id']}'),
                      label: Text(a['name'] as String? ?? ''),
                      selected: _agent == a['id'],
                      onSelected: (_) => setState(() => _agent = a['id'] as String?),
                    ),
                ],
              ),
              const SizedBox(height: 16),
              TextField(
                key: const Key('folder'),
                controller: _folder,
                decoration: InputDecoration(
                  labelText: 'Folder on ${widget.name}',
                  hintText: r'E:\Desktop\Talkee',
                ),
              ),
              const SizedBox(height: 16),
              TextField(
                key: const Key('prompt'),
                controller: _prompt,
                minLines: 3,
                maxLines: 8,
                decoration: const InputDecoration(labelText: 'What should it do?', alignLabelWithHint: true),
              ),
              const SizedBox(height: 8),
              SegmentedButton<String>(
                key: const Key('mode'),
                segments: const [
                  ButtonSegment(value: 'read_only', label: Text('Read only')),
                  ButtonSegment(value: 'ask', label: Text('Ask me')),
                  ButtonSegment(value: 'edit', label: Text('Can edit')),
                ],
                selected: {_mode},
                onSelectionChanged: (v) => setState(() => _mode = v.first),
              ),
              const SizedBox(height: 6),
              Text(
                switch (_mode) {
                  'read_only' => 'It can read and look, nothing more.',
                  'edit' => 'It edits files in that folder without asking.',
                  _ => 'It asks you before it edits or runs anything (Claude Code only).',
                },
                style: const TextStyle(color: Colors.white38, fontSize: 12),
              ),
              const SizedBox(height: 12),
              FilledButton(
                key: const Key('start'),
                onPressed: _starting ? null : _start,
                child: Text(_starting ? 'Starting...' : 'Start'),
              ),
            ],
            if (_error != null) ...[
              const SizedBox(height: 12),
              Text(_error!, style: const TextStyle(color: Color(0xFFF87171))),
            ],
          ],
        ),
      ),
    );
  }
}

/// One session: what was said and done, a box to send the next message, Stop while it works.
class SessionScreen extends StatefulWidget {
  const SessionScreen({super.key, required this.device, required this.id});

  final String device;
  final String id;

  @override
  State<SessionScreen> createState() => _SessionScreenState();
}

class _SessionScreenState extends State<SessionScreen> {
  final List<Map> _events = [];
  List<Map> _pending = const [];
  AgentSession? _session;
  int _after = 0;
  String? _error;
  bool _sending = false;
  Timer? _timer;
  final Set<String> _open = {};
  final TextEditingController _text = TextEditingController();
  final ScrollController _scroll = ScrollController();

  @override
  void initState() {
    super.initState();
    _poll();
    _timer = Timer.periodic(const Duration(milliseconds: 1500), (_) {
      if (_session?.working ?? true) _poll();
    });
  }

  @override
  void dispose() {
    _timer?.cancel();
    _text.dispose();
    _scroll.dispose();
    super.dispose();
  }

  bool _busy = false;

  Future<void> _poll() async {
    if (_busy) return;
    _busy = true;
    try {
      while (true) {
        final a = await agentCall(widget.device, 'agents.events', {'id': widget.id, 'after': _after}) as Map;
        final fresh = [for (final e in (a['events'] as List? ?? const [])) if (e is Map) e];
        if (!mounted) return;
        final atEnd = !_scroll.hasClients || _scroll.position.extentAfter < 80;
        setState(() {
          _error = null;
          _events.addAll(fresh);
          if (fresh.isNotEmpty) _after = (fresh.last['seq'] as num).toInt();
          if (a['session'] is Map) _session = AgentSession.from(a['session'] as Map);
          _pending = [for (final q in (a['pending'] as List? ?? const [])) if (q is Map) q];
        });
        if (fresh.isNotEmpty && atEnd) {
          WidgetsBinding.instance.addPostFrameCallback((_) {
            if (_scroll.hasClients) _scroll.jumpTo(_scroll.position.maxScrollExtent);
          });
        }
        if (a['more'] != true) break;
      }
    } catch (e) {
      if (mounted) setState(() => _error = 'Could not reach the device: ${_why(e)}.');
    } finally {
      _busy = false;
    }
  }

  Future<void> _send(String text, {bool allowEdits = false}) async {
    if (text.trim().isEmpty) return;
    setState(() => _sending = true);
    try {
      await agentCall(widget.device, 'agents.send', {
        'id': widget.id,
        'prompt': text.trim(),
        if (allowEdits) 'mode': 'edit',
      });
      _text.clear();
      _session = _session == null
          ? null
          : AgentSession.from({
              'id': _session!.id,
              'agent': _session!.agent,
              'cwd': _session!.cwd,
              'title': _session!.title,
              'mode': allowEdits ? 'edit' : _session!.mode,
              'status': 'working',
              'last': _session!.last,
            });
      await _poll();
    } catch (e) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text('Not sent: ${_why(e)}.')));
      }
    } finally {
      if (mounted) setState(() => _sending = false);
    }
  }

  Future<void> _answer(Map q, bool allow) async {
    setState(() => _pending = [for (final p in _pending) if (p['rid'] != q['rid']) p]);
    try {
      await agentCall(widget.device, 'agents.approve', {'id': widget.id, 'rid': q['rid'], 'allow': allow});
    } catch (e) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text('Not answered: ${_why(e)}.')));
      }
    }
    _poll();
  }

  Widget _question(Map q) => Container(
    key: Key('ask-${q['rid']}'),
    margin: const EdgeInsets.symmetric(vertical: 6),
    padding: const EdgeInsets.all(12),
    decoration: BoxDecoration(
      border: Border.all(color: const Color(0xAAFBBF24)),
      borderRadius: BorderRadius.circular(12),
    ),
    child: Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        const Text('It wants to:', style: TextStyle(color: Colors.white54, fontSize: 12.5)),
        const SizedBox(height: 4),
        Text('${q['tool']} ${q['detail'] ?? ''}', style: const TextStyle(fontFamily: 'monospace', fontSize: 13)),
        const SizedBox(height: 8),
        Row(children: [
          FilledButton(key: Key('allow-ask-${q['rid']}'), onPressed: () => _answer(q, true), child: const Text('Allow')),
          const SizedBox(width: 8),
          OutlinedButton(key: Key('deny-ask-${q['rid']}'), onPressed: () => _answer(q, false), child: const Text('Deny')),
        ]),
      ],
    ),
  );

  bool _attaching = false;

  /// Picks a file on the phone, sends it to the agent's device, and puts where it landed into the
  /// message so the agent can open it.
  Future<void> _attach() async {
    setState(() => _attaching = true);
    try {
      final where = await _ch.invokeMethod<String>('attachFile', {'id': widget.device});
      if (where != null && where.isNotEmpty && mounted) {
        final before = _text.text.trimRight();
        _text.text = '${before.isEmpty ? '' : '$before\n'}Attached file: $where';
      }
    } on PlatformException catch (e) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text('Not sent: ${e.message ?? e.code}.')));
      }
    } finally {
      if (mounted) setState(() => _attaching = false);
    }
  }

  Future<void> _stop() async {
    try {
      await agentCall(widget.device, 'agents.stop', {'id': widget.id});
    } catch (_) {
      // The next poll shows how it stands.
    }
    _poll();
  }

  Map? _result(String id) {
    for (final e in _events) {
      if (e['kind'] == 'tool_done' && e['id'] == id) return e;
    }
    return null;
  }

  Widget _event(Map e) {
    const dim = TextStyle(color: Colors.white38, fontSize: 12.5);
    switch (e['kind']) {
      case 'user':
        return Align(
          alignment: Alignment.centerRight,
          child: Container(
            margin: const EdgeInsets.only(top: 14, bottom: 4, left: 48),
            padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
            decoration: BoxDecoration(color: const Color(0xFF1F2937), borderRadius: BorderRadius.circular(14)),
            child: SelectableText(e['text'] as String? ?? ''),
          ),
        );
      case 'text':
        return Padding(
          padding: const EdgeInsets.symmetric(vertical: 6),
          child: MarkdownText(e['text'] as String? ?? ''),
        );
      case 'tool':
        final id = e['id'] as String? ?? '';
        final done = _result(id);
        final failed = done != null && done['ok'] == false;
        final output = (done?['output'] as String?) ?? '';
        return InkWell(
          onTap: output.isEmpty ? null : () => setState(() => _open.contains(id) ? _open.remove(id) : _open.add(id)),
          child: Padding(
            padding: const EdgeInsets.symmetric(vertical: 3),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(children: [
                  Icon(
                    done == null ? Icons.more_horiz_rounded : (failed ? Icons.close_rounded : Icons.check_rounded),
                    size: 14,
                    color: failed ? const Color(0xFFF87171) : Colors.white38,
                  ),
                  const SizedBox(width: 6),
                  Expanded(
                    child: Text(
                      '${e['name']} ${e['detail'] ?? ''}',
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: dim.copyWith(fontFamily: 'monospace'),
                    ),
                  ),
                ]),
                if (_open.contains(id))
                  Container(
                    width: double.infinity,
                    margin: const EdgeInsets.only(top: 4, left: 20),
                    padding: const EdgeInsets.all(8),
                    color: const Color(0xFF111827),
                    child: SelectableText(output, style: dim.copyWith(fontFamily: 'monospace', fontSize: 11.5)),
                  ),
              ],
            ),
          ),
        );
      case 'denied':
        final canAllow = _session?.mode == 'read_only' && !(_session?.working ?? false);
        return Container(
          margin: const EdgeInsets.symmetric(vertical: 6),
          padding: const EdgeInsets.all(12),
          decoration: BoxDecoration(
            border: Border.all(color: const Color(0x66F87171)),
            borderRadius: BorderRadius.circular(12),
          ),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text('Not allowed while it can only read: ${e['what']}', style: const TextStyle(fontSize: 13.5)),
              if (canAllow) ...[
                const SizedBox(height: 8),
                FilledButton.tonal(
                  key: Key('allow-${e['seq']}'),
                  onPressed: _sending ? null : () => _send('Go ahead, you may edit files now.', allowEdits: true),
                  child: const Text('Let it edit and try again'),
                ),
              ],
            ],
          ),
        );
      case 'note':
        return Padding(
          padding: const EdgeInsets.symmetric(vertical: 3),
          child: Text(e['text'] as String? ?? '', style: dim.copyWith(fontStyle: FontStyle.italic)),
        );
      case 'done':
        return const Padding(padding: EdgeInsets.only(top: 6, bottom: 2), child: Text('Done', style: dim));
      case 'failed':
        return Padding(
          padding: const EdgeInsets.symmetric(vertical: 6),
          child: Text('Failed: ${e['message']}', style: const TextStyle(color: Color(0xFFF87171))),
        );
    }
    return const SizedBox.shrink();
  }

  @override
  Widget build(BuildContext context) {
    final s = _session;
    final working = s?.working ?? false;
    return Scaffold(
      appBar: AppBar(
        backgroundColor: Colors.transparent,
        elevation: 0,
        title: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(s?.title ?? '', maxLines: 1, overflow: TextOverflow.ellipsis, style: const TextStyle(fontSize: 16)),
            if (s != null)
              Text(
                '${s.agentName} · ${statusWord(s.status)} · ${switch (s.mode) {
                  'edit' => 'can edit',
                  'ask' => 'asks first',
                  _ => 'read only',
                }}',
                style: TextStyle(fontSize: 12, color: statusColour(s.status)),
              ),
          ],
        ),
      ),
      body: SafeArea(
        child: Column(
          children: [
            if (_error != null)
              Padding(
                padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 6),
                child: Text(_error!, style: const TextStyle(color: Color(0xFFF87171), fontSize: 12.5)),
              ),
            Expanded(
              child: ListView(
                controller: _scroll,
                padding: const EdgeInsets.fromLTRB(16, 4, 16, 12),
                children: [
                  for (final e in _events)
                    if (e['kind'] != 'tool_done') _event(e),
                  for (final q in _pending) _question(q),
                  if (working)
                    const Padding(
                      padding: EdgeInsets.symmetric(vertical: 10),
                      child: LinearProgressIndicator(minHeight: 2),
                    ),
                ],
              ),
            ),
            Padding(
              padding: const EdgeInsets.fromLTRB(12, 4, 8, 10),
              child: Row(
                crossAxisAlignment: CrossAxisAlignment.end,
                children: [
                  IconButton(
                    key: const Key('attach'),
                    tooltip: 'Send a file to it',
                    onPressed: working || _attaching ? null : _attach,
                    icon: _attaching
                        ? const SizedBox(width: 18, height: 18, child: CircularProgressIndicator(strokeWidth: 2))
                        : const Icon(Icons.attach_file_rounded),
                  ),
                  Expanded(
                    child: TextField(
                      key: const Key('message'),
                      controller: _text,
                      minLines: 1,
                      maxLines: 6,
                      enabled: !working,
                      decoration: InputDecoration(
                        hintText: working ? 'Working...' : 'Message',
                        isDense: true,
                        border: OutlineInputBorder(borderRadius: BorderRadius.circular(18)),
                      ),
                    ),
                  ),
                  const SizedBox(width: 6),
                  working
                      ? IconButton.filledTonal(
                          key: const Key('stop'),
                          tooltip: 'Stop',
                          onPressed: _stop,
                          icon: const Icon(Icons.stop_rounded),
                        )
                      : IconButton.filled(
                          key: const Key('send'),
                          tooltip: 'Send',
                          onPressed: _sending ? null : () => _send(_text.text),
                          icon: const Icon(Icons.arrow_upward_rounded),
                        ),
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}
