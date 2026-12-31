import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';

import '../markdown_blocks.dart';
import 'primitives.dart';
import 'syntax.dart';
import 'tokens.dart';

/// Borderless, crisp Markdown renderer with fenced code blocks, tables, lists,
/// quotes, inline code pills, and animated copy buttons.
class FlintMarkdown extends StatelessWidget {
  const FlintMarkdown({super.key, required this.text});

  final String text;

  @override
  Widget build(BuildContext context) {
    final buffer = IncrementalBlockBuffer()..push('$text\n');
    final blocks = [...buffer.frozen];
    final tail = buffer.currentActive();
    if (tail != null && tail.text.trim().isNotEmpty) {
      blocks.add(tail);
    }
    if (blocks.isEmpty) {
      return Text(text, style: FlintText.body);
    }
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      spacing: 10,
      children: [
        for (final block in blocks)
          if (block.kind == BlockKind.code)
            _CodeBlock(language: block.language, code: block.text)
          else
            _RichParagraphs(text: block.text),
      ],
    );
  }
}

class _CodeBlock extends StatelessWidget {
  const _CodeBlock({required this.language, required this.code});

  final String language;
  final String code;

  @override
  Widget build(BuildContext context) {
    final p = FlintPalette.of(context);
    return DecoratedBox(
      decoration: BoxDecoration(
        color: p.surface,
        borderRadius: BorderRadius.circular(10),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Padding(
            padding: const EdgeInsets.fromLTRB(12, 6, 6, 2),
            child: Row(
              children: [
                Expanded(
                  child: Text(
                    language.isEmpty ? 'code' : language,
                    style: FlintText.style(
                      size: 11,
                      color: p.muted,
                      monospace: true,
                    ),
                  ),
                ),
                _CopyChip(text: code),
              ],
            ),
          ),
          SingleChildScrollView(
            scrollDirection: Axis.horizontal,
            padding: const EdgeInsets.fromLTRB(12, 2, 12, 12),
            child: Text.rich(
              buildHighlightedCodeSpan(
                code,
                language: language,
                dark: Theme.of(context).brightness == Brightness.dark,
                palette: p,
              ),
            ),
          ),
        ],
      ),
    );
  }
}

class _CopyChip extends StatefulWidget {
  const _CopyChip({required this.text});
  final String text;

  @override
  State<_CopyChip> createState() => _CopyChipState();
}

class _CopyChipState extends State<_CopyChip> {
  bool _copied = false;
  bool _hovered = false;

  Future<void> _copy() async {
    await Clipboard.setData(ClipboardData(text: widget.text));
    if (!mounted) return;
    setState(() => _copied = true);
    await Future<void>.delayed(const Duration(milliseconds: 1200));
    if (mounted) setState(() => _copied = false);
  }

  @override
  Widget build(BuildContext context) {
    final p = FlintPalette.of(context);
    return SelectionContainer.disabled(
      child: MouseRegion(
        cursor: SystemMouseCursors.click,
        onEnter: (_) => setState(() => _hovered = true),
        onExit: (_) => setState(() => _hovered = false),
        child: GestureDetector(
          behavior: HitTestBehavior.opaque,
          onTap: _copy,
          child: AnimatedContainer(
            duration: FlintMotion.fast,
            height: 28,
            padding: const EdgeInsets.symmetric(horizontal: 9),
            decoration: BoxDecoration(
              color: _hovered ? p.hover : p.hover.withValues(alpha: 0.0),
              borderRadius: BorderRadius.circular(7),
            ),
            child: AnimatedSwitcher(
              duration: FlintMotion.fast,
              transitionBuilder: (child, anim) =>
                  FadeTransition(opacity: anim, child: child),
              child: Row(
                key: ValueKey(_copied),
                mainAxisSize: MainAxisSize.min,
                spacing: 5,
                children: [
                  FlintIcon(
                    _copied ? FlintGlyph.check : FlintGlyph.copy,
                    size: 13,
                    color: _copied || _hovered ? p.fg : p.muted,
                  ),
                  Text(
                    _copied ? '已复制' : '复制',
                    style: FlintText.style(
                      size: 12,
                      color: _copied || _hovered ? p.fg : p.muted,
                    ),
                  ),
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _RichParagraphs extends StatelessWidget {
  const _RichParagraphs({required this.text});
  final String text;

  @override
  Widget build(BuildContext context) {
    final p = FlintPalette.of(context);
    final base = FlintText.body.copyWith(color: p.fg);
    final lines = text.split('\n');
    final widgets = <Widget>[];
    var i = 0;

    while (i < lines.length) {
      final raw = lines[i];
      final trimmed = raw.trim();
      if (trimmed.isEmpty) {
        i++;
        continue;
      }
      if (trimmed == '---' || trimmed == '***' || trimmed == '___') {
        widgets.add(
          Padding(
            padding: const EdgeInsets.symmetric(vertical: 8),
            child: ColoredBox(
              color: p.divider,
              child: const SizedBox(height: 1),
            ),
          ),
        );
        i++;
        continue;
      }
      final heading = _parseHeading(trimmed);
      if (heading != null) {
        final (level, title) = heading;
        final size = switch (level) {
          1 => 18.0,
          2 => 16.0,
          3 => 15.0,
          _ => 14.0,
        };
        widgets.add(
          Padding(
            padding: EdgeInsets.only(top: widgets.isEmpty ? 0 : 10, bottom: 4),
            child: _inlineText(
              context,
              title,
              base.copyWith(
                fontSize: size,
                fontWeight: FontWeight.w600,
                height: 1.35,
              ),
              p,
            ),
          ),
        );
        i++;
        continue;
      }
      if (i + 1 < lines.length &&
          _isTableRow(trimmed) &&
          _isTableSep(lines[i + 1].trim())) {
        final header = _splitRow(trimmed);
        i += 2;
        final rows = <List<String>>[];
        while (i < lines.length && _isTableRow(lines[i].trim())) {
          rows.add(_splitRow(lines[i].trim()));
          i++;
        }
        widgets.add(
          Padding(
            padding: const EdgeInsets.symmetric(vertical: 6),
            child: _MarkdownTable(header: header, rows: rows, base: base),
          ),
        );
        continue;
      }
      if (trimmed.startsWith('>')) {
        final quotes = <String>[];
        while (i < lines.length && lines[i].trimLeft().startsWith('>')) {
          var q = lines[i].trimLeft().substring(1);
          if (q.startsWith(' ')) q = q.substring(1);
          quotes.add(q);
          i++;
        }
        widgets.add(
          Container(
            margin: const EdgeInsets.symmetric(vertical: 4),
            padding: const EdgeInsets.only(left: 12, top: 2, bottom: 2),
            decoration: BoxDecoration(
              border: Border(left: BorderSide(color: p.active, width: 2)),
            ),
            child: _inlineText(
              context,
              quotes.join('\n'),
              base.copyWith(color: p.muted),
              p,
            ),
          ),
        );
        continue;
      }
      final list = _parseList(raw);
      if (list != null) {
        final (indent, marker, content) = list;
        widgets.add(
          Padding(
            padding: EdgeInsets.only(left: indent * 14.0, top: 1, bottom: 3),
            child: Row(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                SizedBox(
                  width: marker == '•' ? 16 : 22,
                  child: Text(marker, style: base.copyWith(color: p.muted)),
                ),
                Expanded(child: _inlineText(context, content, base, p)),
              ],
            ),
          ),
        );
        i++;
        continue;
      }
      final para = <String>[];
      while (i < lines.length) {
        final cur = lines[i];
        final t = cur.trim();
        if (t.isEmpty ||
            t == '---' ||
            t == '***' ||
            t == '___' ||
            _parseHeading(t) != null ||
            t.startsWith('>') ||
            _parseList(cur) != null ||
            (i + 1 < lines.length &&
                _isTableRow(t) &&
                _isTableSep(lines[i + 1].trim()))) {
          break;
        }
        para.add(cur);
        i++;
      }
      if (para.isNotEmpty) {
        widgets.add(
          Padding(
            padding: const EdgeInsets.symmetric(vertical: 2),
            child: _inlineText(context, para.join('\n'), base, p),
          ),
        );
      }
    }

    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: widgets,
    );
  }
}

class _MarkdownTable extends StatelessWidget {
  const _MarkdownTable({
    required this.header,
    required this.rows,
    required this.base,
  });

  final List<String> header;
  final List<List<String>> rows;
  final TextStyle base;

  @override
  Widget build(BuildContext context) {
    final p = FlintPalette.of(context);
    return ClipRRect(
      borderRadius: BorderRadius.circular(8),
      child: Table(
        defaultVerticalAlignment: TableCellVerticalAlignment.middle,
        border: TableBorder(horizontalInside: BorderSide(color: p.divider)),
        children: [
          TableRow(
            decoration: BoxDecoration(color: p.surface),
            children: [
              for (final h in header)
                Padding(
                  padding: const EdgeInsets.symmetric(
                    horizontal: 10,
                    vertical: 7,
                  ),
                  child: _inlineText(
                    context,
                    h,
                    base.copyWith(fontSize: 13, fontWeight: FontWeight.w500),
                    p,
                  ),
                ),
            ],
          ),
          for (final row in rows)
            TableRow(
              children: [
                for (var c = 0; c < header.length; c++)
                  Padding(
                    padding: const EdgeInsets.symmetric(
                      horizontal: 10,
                      vertical: 7,
                    ),
                    child: _inlineText(
                      context,
                      c < row.length ? row[c] : '',
                      base.copyWith(fontSize: 13),
                      p,
                    ),
                  ),
              ],
            ),
        ],
      ),
    );
  }
}

Widget _inlineText(
  BuildContext context,
  String text,
  TextStyle base,
  FlintPalette p,
) {
  final spans = <InlineSpan>[];
  var i = 0;
  final plain = StringBuffer();
  void flush() {
    if (plain.isNotEmpty) {
      spans.add(TextSpan(text: plain.toString()));
      plain.clear();
    }
  }

  while (i < text.length) {
    final ch = text.codeUnitAt(i);
    if (ch == 96) {
      final end = text.indexOf('`', i + 1);
      if (end > i + 1) {
        flush();
        spans.add(
          TextSpan(
            text: ' ${text.substring(i + 1, end)} ',
            style: base.copyWith(
              fontFamily: FlintText.mono,
              fontFamilyFallback: FlintText.monoFallback,
              fontSize: (base.fontSize ?? 14) - 1,
              backgroundColor: p.surface,
            ),
          ),
        );
        i = end + 1;
        continue;
      }
    }
    if (ch == 42 && i + 1 < text.length && text.codeUnitAt(i + 1) == 42) {
      final end = text.indexOf('**', i + 2);
      if (end > i + 2) {
        flush();
        spans.add(
          TextSpan(
            text: text.substring(i + 2, end),
            style: base.copyWith(fontWeight: FontWeight.w600),
          ),
        );
        i = end + 2;
        continue;
      }
    }
    if (ch == 126 && i + 1 < text.length && text.codeUnitAt(i + 1) == 126) {
      final end = text.indexOf('~~', i + 2);
      if (end > i + 2) {
        flush();
        spans.add(
          TextSpan(
            text: text.substring(i + 2, end),
            style: base.copyWith(
              decoration: TextDecoration.lineThrough,
              color: p.muted,
            ),
          ),
        );
        i = end + 2;
        continue;
      }
    }
    if (ch == 91) {
      final closeB = text.indexOf(']', i + 1);
      if (closeB > i + 1 &&
          closeB + 1 < text.length &&
          text.codeUnitAt(closeB + 1) == 40) {
        final closeP = text.indexOf(')', closeB + 2);
        if (closeP > closeB + 2) {
          flush();
          spans.add(
            TextSpan(
              text: text.substring(i + 1, closeB),
              style: base.copyWith(decoration: TextDecoration.underline),
            ),
          );
          i = closeP + 1;
          continue;
        }
      }
    }
    if (ch == 42) {
      final end = text.indexOf('*', i + 1);
      if (end > i + 1 && !text.substring(i + 1, end).contains('\n')) {
        flush();
        spans.add(
          TextSpan(
            text: text.substring(i + 1, end),
            style: base.copyWith(fontStyle: FontStyle.italic),
          ),
        );
        i = end + 1;
        continue;
      }
    }
    plain.writeCharCode(ch);
    i++;
  }
  flush();
  return Text.rich(TextSpan(style: base, children: spans));
}

(int, String)? _parseHeading(String line) {
  var h = 0;
  while (h < line.length && h < 4 && line.codeUnitAt(h) == 35) {
    h++;
  }
  if (h > 0 && h < line.length && line.codeUnitAt(h) == 32) {
    return (h, line.substring(h + 1).trim());
  }
  return null;
}

(int, String, String)? _parseList(String raw) {
  var spaces = 0;
  while (spaces < raw.length && raw.codeUnitAt(spaces) == 32) {
    spaces++;
  }
  final line = raw.substring(spaces);
  final indent = (spaces ~/ 2).clamp(0, 4);
  if (line.startsWith('- ') || line.startsWith('* ')) {
    return (indent, '•', line.substring(2));
  }
  final dot = line.indexOf('. ');
  if (dot > 0 && dot <= 3) {
    final prefix = line.substring(0, dot);
    if (int.tryParse(prefix) != null) {
      return (indent, '$prefix.', line.substring(dot + 2));
    }
  }
  return null;
}

bool _isTableRow(String line) =>
    line.startsWith('|') && line.endsWith('|') && line.length > 2;

bool _isTableSep(String line) {
  if (!_isTableRow(line)) return false;
  final cells = _splitRow(line);
  return cells.isNotEmpty &&
      cells.every(
        (c) =>
            c.contains('-') &&
            c.replaceAll(':', '').replaceAll('-', '').trim().isEmpty,
      );
}

List<String> _splitRow(String line) => [
  for (final s in line.substring(1, line.length - 1).split('|')) s.trim(),
];

/// Semantic borderless unified diff viewer with horizontal non-wrapping code
/// lines so narrow inspector panes never break identifiers mid-word.
class FlintDiffView extends StatelessWidget {
  const FlintDiffView({super.key, required this.text, this.maxHeight = 260});

  final String text;
  final double maxHeight;

  @override
  Widget build(BuildContext context) {
    final p = FlintPalette.of(context);
    final base = FlintText.code.copyWith(
      fontSize: 12,
      height: 1.5,
      color: p.fg,
    );
    final rawLines = text.split('\n');
    final filtered = [
      for (final line in rawLines)
        if (!line.startsWith('--- ') &&
            !line.startsWith('+++ ') &&
            !line.startsWith('diff --git '))
          line,
    ];
    final lines = filtered.any((l) => l.trim().isNotEmpty)
        ? filtered
        : rawLines;
    final spans = <TextSpan>[
      for (var i = 0; i < lines.length; i++)
        TextSpan(
          text: i + 1 < lines.length ? '${lines[i]}\n' : lines[i],
          style: _diffLineStyle(lines[i], base, p),
        ),
    ];
    final dark = Theme.of(context).brightness == Brightness.dark;
    return DecoratedBox(
      decoration: BoxDecoration(
        color: dark ? p.bg : p.popover,
        borderRadius: BorderRadius.circular(8),
      ),
      child: ConstrainedBox(
        constraints: BoxConstraints(maxHeight: maxHeight),
        child: SingleChildScrollView(
          padding: const EdgeInsets.all(10),
          child: SingleChildScrollView(
            scrollDirection: Axis.horizontal,
            child: SelectionArea(
              child: Text.rich(
                TextSpan(style: base, children: spans),
                softWrap: false,
              ),
            ),
          ),
        ),
      ),
    );
  }

  TextStyle? _diffLineStyle(String raw, TextStyle base, FlintPalette p) {
    if (raw.startsWith('+') && !raw.startsWith('+++')) {
      return base.copyWith(color: p.diffAddFg, backgroundColor: p.diffAddBg);
    }
    if (raw.startsWith('-') && !raw.startsWith('---')) {
      return base.copyWith(color: p.diffDelFg, backgroundColor: p.diffDelBg);
    }
    if (raw.startsWith('@@')) {
      return base.copyWith(
        color: p.muted,
        backgroundColor: p.diffHunkBg,
        fontWeight: FontWeight.w500,
      );
    }
    if (raw.startsWith('diff --git') ||
        raw.startsWith('--- ') ||
        raw.startsWith('+++ ')) {
      return base.copyWith(color: p.muted, fontWeight: FontWeight.w500);
    }
    return null;
  }
}
