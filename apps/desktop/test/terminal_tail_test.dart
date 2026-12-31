import 'dart:async';
import 'dart:convert';

import 'package:flint/generated/protocol.dart';
import 'package:flint/ipc/history_pipe.dart';
import 'package:flint/ipc/session_feed.dart';
import 'package:flint/ipc/terminal_tail.dart';
import 'package:flint/session_controller.dart';
import 'package:flint/ui/inspector.dart';
import 'package:flint/ui/tokens.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';

DesktopCommandReadTerminal _query([String offset = '0']) =>
    DesktopCommandReadTerminal(
      sessionId: 's',
      turnId: 't',
      after: WireU64(offset),
    );

DesktopReplyTerminalPage _page(
  DesktopCommandReadTerminal query,
  String text, {
  int dropped = 0,
  bool more = false,
}) {
  final next =
      BigInt.parse(query.after.value) +
      BigInt.from(dropped + utf8.encode(text).length);
  return DesktopReplyTerminalPage(
    text: text,
    next: WireU64('$next'),
    dropped: WireU64('$dropped'),
    more: more,
  );
}

HistoryPage _snapshot(String id, [String turn = 't']) => HistoryPage(
  sessionId: id,
  turns: [
    HistoryTurn(
      number: 1,
      userText: '问',
      assistantText: '',
      askState: AskState.streaming,
      taskId: turn,
      turnId: turn,
      artifacts: const [],
    ),
  ],
);

SessionController _session(
  String id,
  Future<DesktopReply> Function(DesktopCommandReadTerminal) read,
) {
  final session = SessionController(
    id,
    SessionFeed(HistoryPipe.desktop, SessionCursor(sessionId: id)),
    command: (cmd) => read(cmd as DesktopCommandReadTerminal),
  );
  addTearDown(session.dispose);
  session.synchronize(_snapshot(id));
  session.setCaughtUp(true);
  return session;
}

Widget _panel(SessionController session, {bool visible = true}) => MaterialApp(
  theme: buildFlintTheme(Brightness.light),
  home: Scaffold(
    body: FlintInspector(
      session: session,
      tab: 3,
      visible: visible,
      onTabChanged: (_) {},
      onClose: () {},
    ),
  ),
);

void main() {
  test(
    'full byte and line pages keep original offsets and last 400 rows',
    () async {
      final rows = List.generate(512, (i) => '行$i');
      final texts = [
        ('x' * 4095 + '\n') * 4,
        [...rows, ''].join('\n'),
        '末行\n\n中文\n',
      ];
      var index = 0;
      final first = _query('9007199254741001');
      var after = first.after;
      final result = await TerminalBatch.read(first, (q) {
        expect(q.after, after);
        expect((q.sessionId, q.turnId), ('s', 't'));
        final page = _page(
          q,
          texts[index],
          dropped: index + 1,
          more: index < 2,
        );
        after = page.next;
        index++;
        return page;
      });
      expect(result!.lines, [...rows.skip(115), '末行', '', '中文']);
      expect(result.dropped.value, '6');
      expect(result.next, after);
      expect(result.more, isFalse);
    },
  );

  test('short live pages stop the burst even when more is true', () async {
    for (final last in ['', '中文\n']) {
      var reads = 0;
      final result = await TerminalBatch.read(_query(), (q) {
        reads++;
        return _page(q, reads == 1 ? '\n' * 512 : last, more: true);
      });
      expect(reads, 2);
      expect(result!.more, isTrue);
      expect(result.backlog, isFalse);
      expect(result.lines.length, 400);
      expect(result.dropped.value, '0');
    }
  });

  test('continuous full pages yield a bounded resumable batch', () async {
    var pages = 0;
    final result = await TerminalBatch.read(_query(), (q) {
      pages++;
      return _page(q, '\n' * 512, more: true);
    });
    expect(pages, inInclusiveRange(1, 512));
    expect(result!.backlog, isTrue);
    expect(result.next.value, (512 * pages).toString());
    expect(result.lines, hasLength(400));
  });

  test(
    'corrupt, oversized, rejected and lost pages never commit a partial batch',
    () async {
      for (final bad in [
        '半行',
        '\n' * 513,
        'x' * 4097 + '\n',
        ('x' * 4096 + '\n') * 4,
      ]) {
        await expectLater(
          TerminalBatch.read(_query(), (q) => _page(q, bad)),
          throwsFormatException,
        );
      }
      Future<TerminalBatch?> read(Object reply) => TerminalBatch.read(
        _query(),
        (q) => q.after.value == '0' ? _page(q, '\n' * 512, more: true) : reply,
      );
      await expectLater(read(_page(_query(), '错位\n')), throwsFormatException);
      await expectLater(
        read(const DesktopReplyAccepted()),
        throwsFormatException,
      );
      await expectLater(
        read(const BackendErrorRejected(reason: '拒绝')),
        throwsA(isA<BackendErrorRejected>()),
      );
      expect(await read(const DesktopReplyNoTerminal()), isNull);
    },
  );

  testWidgets('visible caught-up session commits EOF before stopping', (
    tester,
  ) async {
    var count = 0;
    final session = _session('s', (q) async {
      count++;
      if (count == 1) return _page(q, '开始\n', more: true, dropped: 9);
      expectSync(q.after.value, '16');
      return _page(q, '最后一行\n');
    });
    session.setCaughtUp(false);
    await tester.pumpWidget(_panel(session, visible: false));
    await tester.pumpWidget(_panel(session));
    expect(count, 0);
    session.setCaughtUp(true);
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 32));
    expect(count, 1);
    await tester.pump(const Duration(milliseconds: 1));
    await tester.pumpAndSettle();
    expect(find.text('最后一行'), findsOneWidget);
    expect(find.textContaining('截断'), findsOneWidget);
    expect(count, 2);
    expect(session.generating.value, 't');
  });

  testWidgets(
    'late success, empty and failure cannot cross session, connection, turn or visibility',
    (tester) async {
      final pending = <Completer<DesktopReply>>[];
      Future<DesktopReply> read(DesktopCommandReadTerminal q) {
        final result = Completer<DesktopReply>();
        pending.add(result);
        return result.future;
      }

      final a = _session('a', read);
      final b = _session('b', read);
      await tester.pumpWidget(_panel(a));
      await tester.pumpWidget(_panel(b));
      await tester.pumpWidget(_panel(b, visible: false));
      await tester.pumpWidget(_panel(b));
      b.disconnected();
      b.synchronize(_snapshot('b'));
      b.setCaughtUp(true);
      b.synchronize(_snapshot('b', 'next'));
      expect(pending, hasLength(5));
      pending.last.complete(_page(_query(), '当前\n'));
      await tester.pumpAndSettle();
      pending[0].complete(_page(_query(), '旧会话\n'));
      pending[1].completeError(const PipeDisconnected());
      pending[2].complete(const DesktopReplyNoTerminal());
      pending[3].completeError(const BackendErrorRejected(reason: '旧错误'));
      await tester.pumpAndSettle();
      expect(find.text('当前'), findsOneWidget);
      expect(find.textContaining('旧'), findsNothing);
      expect(find.text('终端连接中断'), findsNothing);
    },
  );
}
