// Compile beside flint_pipe.dll. Only the trusted launcher chooses endpoints.
import 'dart:async';
import 'dart:io';

import 'package:flint/generated/protocol.dart';
import 'package:flint/ipc/history_pipe.dart';
import 'package:flint/ipc/session_feed.dart';

void check(bool valid, String reason) {
  if (!valid) throw StateError(reason);
}

Future<void> inspect(String endpoint, int seed) async {
  final pipe = await HistoryPipe.connect(endpoint);
  int? before;
  var number = 2000;
  var diffs = 0;
  var blocks = 0;
  var tools = 0;
  var pages = 0;
  try {
    do {
      final page = await pipe.history(
        HistoryQuery(sessionId: 'heavy-v1', before: before, limit: 50),
      );
      check(page.turns.length == 50, 'short page');
      pages++;
      for (final turn in page.turns) {
        check(turn.number == number, 'turn order');
        final id = number.toString().padLeft(4, '0');
        check(
          turn.userText == '第 $number 轮：复核工作区 模块-$id 的变更，种子 $seed。',
          'user text',
        );
        var answer = '检查第 $number 个模块的输入、边界条件和回归结果。\n';
        if (number % 4 == 0) {
          blocks++;
          answer +=
              '\n```rust\nfn step_$number(value: u64) -> u64 {\n    value.wrapping_add($seed)\n}\n```\n';
        }
        check(turn.assistantText == answer, 'assistant text');
        for (final artifact in turn.artifacts) {
          final blob = (artifact.body as HistoryBodyExternal).blob;
          check(
            blob.hash.length == 64 && blob.preview.value.isNotEmpty,
            'missing reference',
          );
          if (artifact.kind == ArtifactKind.diff) {
            check(
              number % 40 == 0 &&
                  artifact.callId == 'diff-$number' &&
                  blob.bytes.compareTo(WireU64('256000')) >= 0,
              'diff',
            );
            diffs++;
          } else {
            check(number == 1999 && blob.bytes.value == '50000000', 'tool');
            tools++;
          }
        }
        number--;
      }
      before = page.nextBefore;
    } while (before != null);
    check(
      number == 0 && diffs == 50 && blocks == 500 && tools == 1,
      'incomplete dataset',
    );
    final empty = await pipe.subscribe(
      const SessionCursor(sessionId: 'heavy-v1'),
    );
    check(empty.head.value == '0' && empty.events.isEmpty, 'non-empty journal');
    try {
      await pipe.subscribe(const SessionCursor(sessionId: 'other'));
      throw StateError('foreign session accepted');
    } on BackendErrorRejected {
      stdout.writeln(
        'seed=$seed pages=$pages turns=2000 diffs=$diffs blocks=$blocks tools=$tools heartbeat=0 foreign=rejected',
      );
    }
  } finally {
    await pipe.close();
  }
}

Future<void> reconnect(String endpoint) async {
  final feed = SessionFeed(
    endpoint,
    const SessionCursor(sessionId: 'heavy-v1'),
  );
  var snapshots = 0;
  var lost = false;
  final watchdog = Timer(const Duration(seconds: 20), feed.close);
  try {
    await feed.follow(
      synchronize: (page) async {
        check(page.turns.first.number == 2000, 'wrong snapshot');
        snapshots++;
        stdout.writeln('snapshot=$snapshots');
        if (snapshots == 2) await feed.close();
      },
      accept: (_) => throw StateError('unexpected event'),
      disconnected: () {
        if (!lost) stdout.writeln('disconnected');
        lost = true;
      },
    );
    check(lost && snapshots == 2, 'missing reconnection');
  } finally {
    watchdog.cancel();
    await feed.close();
  }
}

Future<void> checkJournal(String endpoint) async {
  final feed = SessionFeed(
    endpoint,
    const SessionCursor(sessionId: 'heavy-v1'),
  );
  var snapshots = 0;
  var count = 0;
  final watchdog = Timer(const Duration(seconds: 20), feed.close);
  try {
    await feed.follow(
      synchronize: (page) {
        snapshots++;
        check(page.turns.single.number == 1, 'wrong journal snapshot');
        stdout.writeln('sync=$snapshots after=${feed.cursor.after?.value}');
      },
      accept: (delta) async {
        count++;
        check(delta.sequence.value == count.toString(), 'out of order');
        if (count == 32) {
          stdout.writeln('paused=32');
          await stdin.first.timeout(const Duration(seconds: 5));
          check(feed.cursor.after?.value == '31', 'advanced during pause');
        }
        if (count == 68) {
          final payload = delta.payload as PayloadUsageUpdated;
          check(payload.usage.outputTokens == 66, 'incorrect usage');
        }
        if (count == 69) {
          final payload = delta.payload as PayloadTaskStateChanged;
          check(payload.state == TaskState.completed, 'incorrect terminal');
          await feed.close();
        }
      },
      disconnected: () => stdout.writeln('disconnected'),
    );
    check(
      snapshots == 2 && feed.cursor.after?.value == '69',
      'incomplete replay',
    );
    stdout.writeln('consumed=69 usage=66 completed');
  } finally {
    watchdog.cancel();
    await feed.close();
  }
}

Future<void> main(List<String> args) async {
  if (args.length != 2) {
    throw ArgumentError('Expected endpoint and seed, journal or reconnect');
  }
  if (args.last == 'journal') return checkJournal(args.first);
  if (args.last == 'reconnect') {
    await reconnect(args.first);
  } else {
    await inspect(args.first, int.parse(args.last));
  }
}
