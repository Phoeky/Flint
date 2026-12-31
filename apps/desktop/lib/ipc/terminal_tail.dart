import 'dart:async';
import 'dart:collection';
import 'dart:convert';

import '../generated/protocol.dart';

/// Local display window. The cursor covers every validated byte, including
/// lines that have already scrolled out of this window.
final class TerminalBatch {
  TerminalBatch._(this.lines, this.next, this.dropped, this.more, this.backlog);

  static const maxLines = 400;
  final List<String> lines;
  final WireU64 next;
  final WireU64 dropped;
  final bool more;
  final bool backlog;

  /// Drain only published pages. A rejected or malformed page invalidates
  /// the whole uncommitted batch.
  static Future<TerminalBatch?> read(
    DesktopCommandReadTerminal request,
    FutureOr<Object> Function(DesktopCommandReadTerminal) exchange,
  ) async {
    final clock = Stopwatch()..start();
    final lines = ListQueue<String>();
    var lost = BigInt.zero;
    var query = request;
    for (var pages = 1; ; pages++) {
      final page = await exchange(query);
      if (page is BackendError) throw page;
      if (page is DesktopReplyNoTerminal) return null;
      if (page is! DesktopReplyTerminalPage) {
        throw const FormatException('Expected terminal page');
      }
      final dropped = BigInt.parse(page.dropped.value);
      final bytes = utf8.encode(page.text);
      if (bytes.length > 16384 ||
          (bytes.isNotEmpty && bytes.last != 10) ||
          BigInt.parse(page.next.value) !=
              BigInt.parse(query.after.value) +
                  dropped +
                  BigInt.from(bytes.length)) {
        throw const FormatException('Invalid terminal page');
      }
      var count = 0;
      var start = 0;
      for (var i = 0; i < bytes.length; i++) {
        if (bytes[i] != 10) continue;
        if (++count > 512 || i - start > 4096) {
          throw const FormatException('Invalid terminal lines');
        }
        start = i + 1;
      }
      if (count > 0) {
        lines.addAll(page.text.split('\n').take(count));
        while (lines.length > maxLines) {
          lines.removeFirst();
        }
      }
      lost += dropped;
      // A page can end just before a 4097-byte line. On short or empty live
      // pages, more=true only promises a future publication.
      final backlog = page.more && (count == 512 || bytes.length >= 12288);
      if (!backlog || pages >= 512 || clock.elapsedMilliseconds >= 64) {
        return TerminalBatch._(
          lines.toList(growable: false),
          page.next,
          WireU64(lost.toString()),
          page.more,
          backlog,
        );
      }
      query = DesktopCommandReadTerminal(
        sessionId: request.sessionId,
        turnId: request.turnId,
        after: page.next,
      );
    }
  }
}
