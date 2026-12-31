import 'package:flint/markdown_blocks.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test(
    'background parser preserves fenced blocks and paragraph boundaries',
    () async {
      final source = [
        '说明段落',
        '',
        '```rust',
        for (var i = 0; i < 900; i++) 'let value_$i = $i;',
        '```',
        '',
        '结尾段落',
      ].join('\n');

      final parsed = await MarkdownBatch([source, '短文本']).result;

      expect(parsed, [parseContentBlocks(source), parseContentBlocks('短文本')]);
    },
  );

  test(
    'bounds batches and permits cancellation during isolate startup',
    () async {
      expect(() => MarkdownBatch(List.filled(17, '文')), throwsRangeError);
      expect(() => MarkdownBatch([]), throwsRangeError);
      final job = MarkdownBatch(['段落\n\n' * 10000]);
      job.cancel();
      job.cancel();
      expect(await job.result, isNull);
    },
  );
}
