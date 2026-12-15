import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:talkee_app/agents.dart';

const _methods = MethodChannel('net.talkee/capture');

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final calls = <Map>[];
  var status = 'idle';
  var mode = 'read_only';

  Map session() => {
    'id': 'ab12',
    'agent': 'claude',
    'cwd': r'E:\work\site',
    'title': 'Fix the header',
    'mode': mode,
    'status': status,
    'last': 'I could not edit it.',
  };

  setUp(() {
    calls.clear();
    status = 'idle';
    mode = 'read_only';
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.setMockMethodCallHandler(_methods, (call) async {
      final args = call.arguments as Map;
      if (call.method == 'attachFile') {
        calls.add({'op': 'attachFile', 'id': args['id']});
        return r'C:\Users\me\Talkee\Received\notes.txt';
      }
      final op = args['op'] as String;
      final body = args['body'] == null ? const {} : jsonDecode(args['body'] as String) as Map;
      calls.add({'op': op, ...body});
      switch (op) {
        case 'agents.sessions':
          return jsonEncode([session()]);
        case 'agents.list':
          return jsonEncode([
            {'id': 'claude', 'name': 'Claude Code', 'version': '2'},
            {'id': 'codex', 'name': 'Codex', 'version': '1'},
          ]);
        case 'agents.approve':
          return jsonEncode({});
        case 'agents.start':
          return jsonEncode({'id': 'ab12'});
        case 'agents.send':
          status = 'working';
          if (body['mode'] != null) mode = body['mode'] as String;
          return jsonEncode({});
        case 'agents.events':
          final after = body['after'] as int;
          final all = [
            {'seq': 1, 'at': 0, 'kind': 'user', 'text': 'Fix the header', 'from': 'phone'},
            {'seq': 2, 'at': 0, 'kind': 'tool', 'id': 't1', 'name': 'Edit', 'detail': 'header.html'},
            {'seq': 3, 'at': 0, 'kind': 'tool_done', 'id': 't1', 'ok': false, 'output': 'not allowed'},
            {'seq': 4, 'at': 0, 'kind': 'text', 'text': 'I could not edit it.'},
            {'seq': 5, 'at': 0, 'kind': 'denied', 'what': 'Edit header.html'},
            {'seq': 6, 'at': 0, 'kind': 'done'},
          ];
          return jsonEncode({
            'events': all.where((e) => (e['seq'] as int) > after).toList(),
            'more': false,
            'session': session(),
            'pending': status == 'asking'
                ? [
                    {'rid': 'r1', 'tool': 'Bash', 'detail': 'npm test', 'at': 0},
                  ]
                : [],
          });
      }
      return null;
    });
  });

  tearDown(() => TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.setMockMethodCallHandler(_methods, null));

  testWidgets('lists the sessions on a device', (tester) async {
    await tester.pumpWidget(const MaterialApp(home: AgentsScreen(device: 'pc', name: 'PC')));
    await tester.pumpAndSettle();
    expect(find.text('Agents on PC'), findsOneWidget);
    expect(find.text('Fix the header'), findsOneWidget);
    expect(find.textContaining('Claude Code · Done · site'), findsOneWidget);
  });

  testWidgets('a new session sends the agent, folder, prompt and mode', (tester) async {
    await tester.pumpWidget(const MaterialApp(home: NewSessionScreen(device: 'pc', name: 'PC')));
    await tester.pumpAndSettle();
    await tester.tap(find.byKey(const Key('agent-codex')));
    await tester.enterText(find.byKey(const Key('folder')), r'E:\work\site');
    await tester.enterText(find.byKey(const Key('prompt')), 'Fix the header');
    await tester.tap(find.byKey(const Key('start')));
    await tester.pumpAndSettle();
    final start = calls.singleWhere((c) => c['op'] == 'agents.start');
    expect(start['agent'], 'codex');
    expect(start['cwd'], r'E:\work\site');
    expect(start['prompt'], 'Fix the header');
    expect(start['mode'], 'ask');
  });

  testWidgets('a session shows the transcript and can be allowed to edit', (tester) async {
    await tester.pumpWidget(const MaterialApp(home: SessionScreen(device: 'pc', id: 'ab12')));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 100));
    expect(find.text('Fix the header'), findsWidgets);
    expect(find.text('I could not edit it.'), findsOneWidget);
    expect(find.textContaining('Edit header.html'), findsWidgets);
    await tester.tap(find.byKey(const Key('allow-5')));
    await tester.pump(const Duration(milliseconds: 100));
    final send = calls.singleWhere((c) => c['op'] == 'agents.send');
    expect(send['mode'], 'edit');
    expect(send['id'], 'ab12');
    await tester.pumpWidget(const SizedBox());
    await tester.pump(const Duration(seconds: 2));
  });

  testWidgets('a question from the agent can be allowed from the phone', (tester) async {
    status = 'asking';
    await tester.pumpWidget(const MaterialApp(home: SessionScreen(device: 'pc', id: 'ab12')));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 100));
    expect(find.text('Bash npm test'), findsOneWidget);
    await tester.ensureVisible(find.byKey(const Key('allow-ask-r1')));
    await tester.tap(find.byKey(const Key('allow-ask-r1')));
    await tester.pump(const Duration(milliseconds: 100));
    final approve = calls.singleWhere((c) => c['op'] == 'agents.approve');
    expect(approve, {'op': 'agents.approve', 'id': 'ab12', 'rid': 'r1', 'allow': true});
    await tester.pumpWidget(const SizedBox());
    await tester.pump(const Duration(seconds: 2));
  });

  testWidgets('a file picked on the phone is sent and named in the message', (tester) async {
    await tester.pumpWidget(const MaterialApp(home: SessionScreen(device: 'pc', id: 'ab12')));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 100));
    await tester.enterText(find.byKey(const Key('message')), 'Read this');
    await tester.tap(find.byKey(const Key('attach')));
    await tester.pump(const Duration(milliseconds: 100));
    expect(calls.where((c) => c['op'] == 'attachFile').single['id'], 'pc');
    final box = tester.widget<TextField>(find.byKey(const Key('message')));
    expect(box.controller!.text, 'Read this\nAttached file: C:\\Users\\me\\Talkee\\Received\\notes.txt');
    await tester.pumpWidget(const SizedBox());
    await tester.pump(const Duration(seconds: 2));
  });
}
