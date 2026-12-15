import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:talkee_app/markdown.dart';

void main() {
  test('blocks: headings, lists, code and joined paragraphs', () {
    final b = parseBlocks('# Plan\n\nFirst line\nsecond line.\n\n- one\n  - nested\n2. two\n\n```rust\nfn main() {}\n```\nAfter.');
    expect(b, [
      const Block(BlockKind.heading, 'Plan', level: 1),
      const Block(BlockKind.paragraph, 'First line second line.'),
      const Block(BlockKind.bullet, 'one', marker: '•'),
      const Block(BlockKind.bullet, 'nested', level: 1, marker: '•'),
      const Block(BlockKind.bullet, 'two', marker: '2.'),
      const Block(BlockKind.code, 'fn main() {}'),
      const Block(BlockKind.paragraph, 'After.'),
    ]);
  });

  test('inline: bold, italic and code, the rest left as it is', () {
    final spans = MarkdownText.inline('Run **cargo test** in `rust/` then *check* a_b_c.', const TextStyle());
    expect(spans.map((s) => s.text).toList(), ['Run ', 'cargo test', ' in ', 'rust/', ' then ', 'check', ' a_b_c.']);
    expect(spans[1].style!.fontWeight, FontWeight.w700);
    expect(spans[3].style!.fontFamily, 'monospace');
    expect(spans[5].style!.fontStyle, FontStyle.italic);
  });

  testWidgets('renders without errors', (tester) async {
    await tester.pumpWidget(const MaterialApp(home: Scaffold(body: MarkdownText('## Done\n\n- **a**\n\n```\nx\n```'))));
    expect(find.textContaining('Done'), findsOneWidget);
  });
}
