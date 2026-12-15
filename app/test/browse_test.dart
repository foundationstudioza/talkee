import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:talkee_app/browse.dart';

const _methods = MethodChannel('net.talkee/capture');

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final calls = <MethodCall>[];

  setUp(() {
    calls.clear();
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.setMockMethodCallHandler(_methods, (call) async {
      calls.add(call);
      final path = (call.arguments as Map)['path'];
      switch (call.method) {
        case 'shareList':
          return path == ''
              ? jsonEncode([
                  {'name': 'Talkee', 'dir': true, 'size': 0},
                  {'name': 'Docs', 'dir': true, 'size': 0},
                ])
              : jsonEncode([
                  {'name': 'notes.pdf', 'dir': false, 'size': 2048},
                ]);
        case 'shareGet':
          return 'notes.pdf';
      }
      return null;
    });
  });

  tearDown(() => TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.setMockMethodCallHandler(_methods, null));

  testWidgets('opens a shared folder and takes a file from it', (tester) async {
    await tester.pumpWidget(const MaterialApp(home: BrowseScreen(id: 'pc-id', name: 'PC')));
    await tester.pumpAndSettle();
    expect(find.text('Talkee'), findsOneWidget);
    await tester.tap(find.text('Docs'));
    await tester.pumpAndSettle();
    expect(find.text('notes.pdf'), findsOneWidget);
    await tester.tap(find.text('notes.pdf'));
    await tester.pumpAndSettle();
    final get = calls.where((c) => c.method == 'shareGet').single.arguments as Map;
    expect(get['path'], 'Docs/notes.pdf');
    expect(get['id'], 'pc-id');
    expect(find.text('notes.pdf is in Downloads/Talkee.'), findsOneWidget);
  });
}
