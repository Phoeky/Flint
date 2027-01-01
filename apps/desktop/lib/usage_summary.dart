import 'dart:convert';

import 'generated/protocol.dart';

String confidenceLabel(Confidence value) => switch (value) {
  Confidence.reported => '实测',
  Confidence.estimated => '预估',
  Confidence.unknown => '未知',
};

String prefixLabel(String? changes) {
  if (changes == null) return '未知';
  if (changes == 'initial') return '该角色首次记录';
  if (changes == 'unchanged') return '与该角色上次记录相同';
  const names = {
    'route': '路由',
    'system': '系统提示词',
    'rules': '规则',
    'tools': '工具定义',
  };
  final fields = changes.split(',');
  if (!fields.every(names.containsKey)) return '未知';
  return '较该角色上次记录有变更 · ${fields.map((key) => names[key]).join('、')}';
}

String percentage(int? numerator, int? denominator) {
  if (numerator == null || denominator == null) return '不可用';
  return _percentage(BigInt.from(numerator), BigInt.from(denominator));
}

/// Decimal units, rounded half up to tenths. Promote a rounded 1000K to 1M.
String compactTokens(int? count) {
  if (count == null || count < 0) return '—';
  if (count < 1000) return '$count';
  final (step, suffix) = switch (count) {
    < 999950 => (100, 'K'),
    < 999950000 => (100000, 'M'),
    _ => (100000000, 'B'),
  };
  final tenths = count ~/ step + (count % step >= step ~/ 2 ? 1 : 0);
  final decimal = tenths % 10;
  return '${tenths ~/ 10}${decimal == 0 ? '' : '.$decimal'}$suffix';
}

/// A single request's context reading, independent of the billing ledger.
final class ContextMeter {
  const ContextMeter({
    this.used,
    this.limit,
    this.confidence = Confidence.unknown,
    this.previous = false,
    this.configured = false,
  });

  final int? used;
  final int? limit;
  final Confidence confidence;
  final bool previous;
  final bool configured;

  String get compact => '${compactTokens(used)} / ${compactTokens(limit)}';
  String get exact => '${used ?? '—'} / ${limit ?? '—'}';
  String get waterline => percentage(used, limit);
  double? get ratio => used == null || limit == null || limit! <= 0
      ? null
      : (used! / limit!).clamp(0.0, 1.0);
}

String _percentage(BigInt numerator, BigInt denominator) {
  if (denominator == BigInt.zero) return '不可用';
  final tenths =
      (numerator * BigInt.from(1000) + (denominator >> 1)) ~/ denominator;
  if (tenths == BigInt.zero && numerator > BigInt.zero) return '<0.1%';
  final ten = BigInt.from(10);
  final fraction = tenths % ten;
  return fraction == BigInt.zero
      ? '${tenths ~/ ten}%'
      : '${tenths ~/ ten}.$fraction%';
}

// The session accumulator holds a u128 whole part independently of its
// fractional digits. A subtotal can exceed a single price's decimal range.
final _subtotal = RegExp(r'^(0|[1-9][0-9]{0,38})(?:\.[0-9]{1,28})?$');
final _maxWhole = (BigInt.one << 128) - BigInt.one;
final _control = RegExp(r'[\x00-\x1f\x7f-\x9f]');

extension SessionTotalsSummary on SessionUsageTotals {
  void validate() {
    const invalid = FormatException('Invalid session usage totals');
    final count = BigInt.parse(requestCount.value);
    if (count == BigInt.zero &&
        [
          inputTokens,
          outputTokens,
          reasoningTokens,
          cacheReadTokens,
          cacheWriteTokens,
          uncachedTokens,
        ].any((v) => v != null && v.value != '0')) {
      throw invalid;
    }
    if (inputTokens case final input?) {
      var known = BigInt.zero;
      for (final part in [cacheReadTokens, cacheWriteTokens, uncachedTokens]) {
        if (part != null) known += BigInt.parse(part.value);
      }
      if (known > BigInt.parse(input.value)) throw invalid;
    }
    for (final side in [original, display]) {
      if (side.subtotals.length > 512) throw invalid;
      final keys = <(Confidence, String)>{};
      var total = BigInt.parse(side.unknownRequests.value);
      for (final row in side.subtotals) {
        final currency = row.currency;
        final match = _subtotal.firstMatch(row.amount);
        if (row.confidence == Confidence.unknown ||
            row.requestCount.value == '0' ||
            currency.trim().isEmpty ||
            utf8.encode(currency).length > 64 ||
            currency.contains(_control) ||
            !keys.add((row.confidence, currency)) ||
            match == null ||
            BigInt.parse(match[1]!) > _maxWhole) {
          throw invalid;
        }
        total += BigInt.parse(row.requestCount.value);
      }
      if (total != count) throw invalid;
    }
  }

  String get hitRate {
    final read = cacheReadTokens;
    final input = inputTokens;
    if (read == null || input == null) return '不可用';
    return _percentage(BigInt.parse(read.value), BigInt.parse(input.value));
  }

  String get tokensLabel =>
      '输入 ${inputTokens?.value ?? '未知'} · 输出 ${outputTokens?.value ?? '未知'} · 推理 ${reasoningTokens?.value ?? '未知'}';
  String get cacheLabel =>
      '缓存读 ${cacheReadTokens?.value ?? '未知'} · 写 ${cacheWriteTokens?.value ?? '未知'} · 未命中 ${uncachedTokens?.value ?? '未知'} · 命中率 $hitRate';
}

extension SessionCharges on UsageAmounts {
  String heading(String title) => unknownRequests.value == '0'
      ? title
      : '$title · ${unknownRequests.value} 次未知';
}

extension SessionCharge on UsageAmount {
  String get label =>
      '${confidenceLabel(confidence)} $currency $amount · ${requestCount.value} 次请求';
}

// The daemon's decimal ledger permits up to 28 fractional places. Sum the
// pinned display amounts directly, without repricing or rounding each step.
const _scale = 28;
final _decimal = RegExp(r'^[0-9]{1,29}(?:\.[0-9]{1,28})?$');

BigInt? _units(String? amount) {
  if (amount == null || !_decimal.hasMatch(amount)) return null;
  final parts = amount.split('.');
  final fraction = parts.length == 1 ? '' : parts.last;
  return BigInt.parse(parts.first + fraction.padRight(_scale, '0'));
}

String _format(BigInt units) {
  final digits = units.toString().padLeft(_scale + 1, '0');
  final point = digits.length - _scale;
  final whole = digits.substring(0, point);
  final fraction = digits.substring(point).replaceFirst(RegExp(r'0+$'), '');
  return fraction.isEmpty ? whole : '$whole.$fraction';
}

enum InputBand {
  flat(null),
  unknown('档位未知'),
  first(null),
  near('临近高价档'),
  second('已进入第二档');

  const InputBand(this.notice);
  final String? notice;
}

extension CostLabels on CostSnapshot {
  // Only compare like-for-like rates in the pinned quote. The daemon
  // already includes cache reads and writes in this request's total input.
  InputBand bandFor(int? input) {
    final tier = inputTier;
    if (tier == null) return InputBand.flat;
    if (input == null || tier.startsAt == 0) return InputBand.unknown;
    if (input >= tier.startsAt) return InputBand.second;
    if (input * 10 < tier.startsAt * 9) return InputBand.first;
    for (final (base, next) in [
      (inputPrice, tier.inputPrice),
      (outputPrice, tier.outputPrice),
      (cacheReadPrice, tier.cacheReadPrice),
      (cacheWritePrice, tier.cacheWritePrice),
    ]) {
      final before = _units(base);
      final after = _units(next);
      if (before != null && after != null && after > before) {
        return InputBand.near;
      }
    }
    return InputBand.first;
  }

  String? bandLabel(InputBand band) {
    final threshold = inputTier?.startsAt;
    return switch (band) {
      InputBand.flat => null,
      InputBand.unknown => '档位未知 · 第二档从总输入 $threshold Token 起',
      InputBand.first => '第一档 · 第二档从总输入 $threshold Token 起',
      InputBand.near => '第一档 · 临近高价档 · 总输入达到 $threshold Token 时整笔换档',
      InputBand.second => '第二档 · 总输入达到 $threshold Token，整笔按第二档计费',
    };
  }

  String unitPrices(InputBand band) {
    if (band == InputBand.unknown) return '本次适用单价未知';
    final tier = band == InputBand.second ? inputTier : null;
    final (input, output, read, write) = tier == null
        ? (inputPrice, outputPrice, cacheReadPrice, cacheWritePrice)
        : (
            tier.inputPrice,
            tier.outputPrice,
            tier.cacheReadPrice,
            tier.cacheWritePrice,
          );
    return '每百万 Token（$currency） 输入 ${input ?? '未知'} · 输出 ${output ?? '未知'} · 缓存读 ${read ?? '未知'} · 写 ${write ?? '未知'}';
  }

  BigInt? get _displayUnits =>
      confidence == Confidence.unknown ? null : _units(displayCost);

  String get amountLabel {
    final units = _displayUnits;
    if (units == null) return '费用未知';
    return '${confidenceLabel(confidence)} $displayCurrency ${_format(units)}';
  }

  String get priceLabel {
    final name = switch (source) {
      'desktop' => '自定义价目',
      'flint-reference' => '内置参考价',
      _ => source,
    };
    final label = '$name · 版本 $priceVersion';
    final raw = priceEffectiveFromMs?.value;
    if (raw == null) return label;
    final millis = int.tryParse(raw);
    // Preserve WireU64 exactly outside Dart's representable date range.
    if (millis == null || millis > 8640000000000000) {
      return '$label · 生效时间 $raw ms';
    }
    final utc = DateTime.fromMillisecondsSinceEpoch(millis, isUtc: true);
    return '$label · 生效时间 $utc';
  }
}

/// Human-readable duration formatter for telemetry cards (ms / s / m s).
String formatDurationMs(int? ms) {
  if (ms == null || ms < 0) return '—';
  if (ms < 1000) return '$ms ms';
  if (ms < 60000) {
    final sec = ms / 1000.0;
    return sec < 10
        ? '${sec.toStringAsFixed(2)} s'
        : '${sec.toStringAsFixed(1)} s';
  }
  final totalSec = ms ~/ 1000;
  final m = totalSec ~/ 60;
  final s = totalSec % 60;
  return '${m}m ${s}s';
}

/// Formats output throughput in tokens/sec when both counts and timing exist.
String formatTokenSpeed(double? tokensPerSecond) {
  if (tokensPerSecond == null ||
      !tokensPerSecond.isFinite ||
      tokensPerSecond <= 0) {
    return '—';
  }
  return tokensPerSecond >= 100
      ? '${tokensPerSecond.toStringAsFixed(0)} tok/s'
      : '${tokensPerSecond.toStringAsFixed(1)} tok/s';
}

/// [requests] contains one cumulative snapshot per request in this turn.
/// Never infer a session total from the currently paged history.
class UsageSummary {
  UsageSummary(Map<String, Usage> requests) : requestCount = requests.length {
    for (final usage in requests.values) {
      _input = _add(_input, usage.inputTokens);
      _output = _add(_output, usage.outputTokens);
      if (usage.reasoningTokens case final r?) {
        _reasoning = (_reasoning ?? 0) + r;
      }
      _read = _add(_read, usage.cacheReadTokens);
      if (usage.cacheWriteTokens case final w?) {
        _cacheWrite = (_cacheWrite ?? 0) + w;
      }
      final cost = usage.cost;
      final units = cost?._displayUnits;
      if (cost == null || units == null) {
        unknown++;
        continue;
      }
      final key = (cost.confidence, cost.displayCurrency);
      _subtotals[key] = (_subtotals[key] ?? BigInt.zero) + units;
    }
  }

  final int requestCount;
  int? _input = 0;
  int? _output = 0;
  int? _reasoning;
  int? _read = 0;
  int? _cacheWrite;
  int unknown = 0;
  final _subtotals = <(Confidence, String), BigInt>{};

  static int? _add(int? total, int? count) =>
      total == null || count == null ? null : total + count;

  int? get inputTokens => _input;
  int? get outputTokens => _output;
  int? get reasoningTokens => _reasoning;
  int? get cacheReadTokens => _read;
  int? get cacheWriteTokens => _cacheWrite;

  String get hitRate => percentage(_read, _input);
  String get output => '输出 ${_output ?? '未知'} Token';
  String get cache => '缓存读取 ${_read ?? '未知'} / 输入 ${_input ?? '未知'}';

  Iterable<String> get subtotals sync* {
    for (final entry in _subtotals.entries) {
      final (confidence, currency) = entry.key;
      yield '${confidenceLabel(confidence)} $currency ${_format(entry.value)}';
    }
  }

  String get cost {
    if (_subtotals.isEmpty) return '费用未知';
    if (unknown > 0) return '部分费用未知';
    return _subtotals.length == 1 ? subtotals.single : '分项计费';
  }
}
