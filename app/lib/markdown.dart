import 'package:flutter/material.dart';

/// A small Markdown view for agent replies: headings, bullet and numbered lists, code blocks,
/// **bold**, *italic* and `code`. Anything else shows as plain text.
class MarkdownText extends StatelessWidget {
  const MarkdownText(this.text, {super.key, this.style});

  final String text;
  final TextStyle? style;

  static const _mono = TextStyle(fontFamily: 'monospace', fontSize: 12.5);

  @override
  Widget build(BuildContext context) {
    final base = style ?? const TextStyle(height: 1.45);
    final out = <Widget>[];
    for (final b in parseBlocks(text)) {
      switch (b.kind) {
        case BlockKind.code:
          out.add(Container(
            width: double.infinity,
            margin: const EdgeInsets.symmetric(vertical: 4),
            padding: const EdgeInsets.all(10),
            decoration: BoxDecoration(color: const Color(0xFF111827), borderRadius: BorderRadius.circular(8)),
            child: SingleChildScrollView(
              scrollDirection: Axis.horizontal,
              child: SelectableText(b.text, style: _mono),
            ),
          ));
        case BlockKind.heading:
          out.add(Padding(
            padding: const EdgeInsets.only(top: 8, bottom: 2),
            child: SelectableText.rich(
              TextSpan(children: inline(b.text, base.copyWith(fontWeight: FontWeight.w700, fontSize: b.level <= 2 ? 17 : 15))),
            ),
          ));
        case BlockKind.bullet:
          out.add(Padding(
            padding: EdgeInsets.only(left: 6.0 + b.level * 14, top: 1, bottom: 1),
            child: Row(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                SizedBox(width: 18, child: Text(b.marker, style: base)),
                Expanded(child: SelectableText.rich(TextSpan(children: inline(b.text, base)))),
              ],
            ),
          ));
        case BlockKind.paragraph:
          out.add(Padding(
            padding: const EdgeInsets.symmetric(vertical: 3),
            child: SelectableText.rich(TextSpan(children: inline(b.text, base))),
          ));
      }
    }
    return Column(crossAxisAlignment: CrossAxisAlignment.start, children: out);
  }

  /// `**bold**`, `*italic*` / `_italic_` and `` `code` `` inside one block.
  static List<TextSpan> inline(String s, TextStyle base) {
    final spans = <TextSpan>[];
    final re = RegExp(r'`([^`]+)`|\*\*(.+?)\*\*|(?<![\w*])\*(?!\s)(.+?)(?<!\s)\*(?![\w*])|(?<!\w)_(?!\s)(.+?)(?<!\s)_(?!\w)');
    var at = 0;
    for (final m in re.allMatches(s)) {
      if (m.start > at) spans.add(TextSpan(text: s.substring(at, m.start), style: base));
      if (m.group(1) != null) {
        spans.add(TextSpan(text: m.group(1), style: base.merge(_mono).copyWith(backgroundColor: const Color(0xFF1F2937))));
      } else if (m.group(2) != null) {
        spans.add(TextSpan(text: m.group(2), style: base.copyWith(fontWeight: FontWeight.w700)));
      } else {
        spans.add(TextSpan(text: m.group(3) ?? m.group(4), style: base.copyWith(fontStyle: FontStyle.italic)));
      }
      at = m.end;
    }
    if (at < s.length) spans.add(TextSpan(text: s.substring(at), style: base));
    return spans;
  }
}

enum BlockKind { paragraph, heading, bullet, code }

@immutable
class Block {
  const Block(this.kind, this.text, {this.level = 0, this.marker = ''});

  final BlockKind kind;
  final String text;

  /// Heading level (1 to 6), or list nesting (0 at the left).
  final int level;

  /// "•" or "3." for list items.
  final String marker;

  @override
  bool operator ==(Object other) =>
      other is Block && other.kind == kind && other.text == text && other.level == level && other.marker == marker;

  @override
  int get hashCode => Object.hash(kind, text, level, marker);

  @override
  String toString() => 'Block($kind, "$text", $level, "$marker")';
}

/// Splits Markdown into blocks. Lines of one paragraph are joined with a space.
List<Block> parseBlocks(String text) {
  final out = <Block>[];
  final para = <String>[];
  void flush() {
    if (para.isNotEmpty) {
      out.add(Block(BlockKind.paragraph, para.join(' ')));
      para.clear();
    }
  }

  final lines = text.replaceAll('\r\n', '\n').split('\n');
  for (var i = 0; i < lines.length; i++) {
    final line = lines[i];
    final trimmed = line.trimLeft();
    if (trimmed.startsWith('```')) {
      flush();
      final code = <String>[];
      i++;
      while (i < lines.length && !lines[i].trimLeft().startsWith('```')) {
        code.add(lines[i]);
        i++;
      }
      out.add(Block(BlockKind.code, code.join('\n')));
      continue;
    }
    if (trimmed.isEmpty) {
      flush();
      continue;
    }
    final heading = RegExp(r'^(#{1,6})\s+(.*)$').firstMatch(trimmed);
    if (heading != null) {
      flush();
      out.add(Block(BlockKind.heading, heading.group(2)!.trim(), level: heading.group(1)!.length));
      continue;
    }
    final indent = (line.length - trimmed.length) ~/ 2;
    final bullet = RegExp(r'^[-*+]\s+(.*)$').firstMatch(trimmed);
    final numbered = RegExp(r'^(\d+)[.)]\s+(.*)$').firstMatch(trimmed);
    if (bullet != null) {
      flush();
      out.add(Block(BlockKind.bullet, bullet.group(1)!, level: indent, marker: '•'));
      continue;
    }
    if (numbered != null) {
      flush();
      out.add(Block(BlockKind.bullet, numbered.group(2)!, level: indent, marker: '${numbered.group(1)}.'));
      continue;
    }
    para.add(trimmed);
  }
  flush();
  return out;
}
