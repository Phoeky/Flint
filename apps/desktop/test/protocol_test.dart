import 'dart:convert';

import 'package:flint/generated/protocol.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('compares unsigned sequences numerically across the full range', () {
    const values = [
      '0',
      '9',
      '10',
      '9007199254740992',
      '9007199254740993',
      '9223372036854775808',
      '18446744073709551615',
    ];
    final cursors = values.reversed.map(WireU64.new).toList()..sort();
    expect(jsonEncode(cursors), jsonEncode(values));
    expect({cursors.first, WireU64.fromJson('0')}, hasLength(1));
    expect(() => WireU64('18446744073709551616'), throwsFormatException);
  });

  test('rejects invalid application values before sending JSON', () {
    const query = HistoryQuery(sessionId: 's', before: -1, limit: 50);
    expect(query.toJson, throwsFormatException);
    const report = TrialReport(
      taskId: 't',
      target: '文件',
      result: TrialResult.preserved,
      state: TaskState.failedCheck,
      checkExit: 2147483648,
    );
    expect(report.toJson, throwsFormatException);
    expect(() => InlineText('🪨' * 1024), returnsNormally);
    expect(() => InlineText('🪨' * 1024 + 'a'), throwsFormatException);
    expect(() => InlineText('\uD800'), throwsFormatException);
  });

  test('distinguishes unknown usage from zero and preserves price scale', () {
    final usage = Usage.fromJson({
      'request_id': 'one',
      'provider': 'fixture',
      'model': 'local',
      'role': 'Planner',
      'confidence': 'Unknown',
      'output_tokens': 0,
      'cost': {
        'confidence': 'Estimated',
        'source': 'local',
        'price_version': '1',
        'currency': 'USD',
        'display_currency': 'CNY',
        'exchange_rate': '7.20000000000000001',
        'multiplier': '1.00',
      },
    });
    expect(usage.inputTokens, isNull);
    expect(usage.outputTokens, 0);
    expect(usage.cost!.priceEffectiveFromMs, isNull);
    expect(usage.cost!.toJson()['exchange_rate'], '7.20000000000000001');
    expect(usage.cost!.toJson()['multiplier'], '1.00');
  });
}
