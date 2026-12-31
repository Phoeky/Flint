import 'dart:async';
import 'dart:convert';
import 'dart:ffi';
import 'dart:io';
import 'dart:isolate';
import 'dart:typed_data';

import '../generated/protocol.dart';
import 'terminal_tail.dart';

base class PipeDisconnected implements Exception {
  const PipeDisconnected();
}

final class DesktopDaemonMismatch extends PipeDisconnected {
  const DesktopDaemonMismatch();
}

final class DesktopDaemonMissing extends PipeDisconnected {
  const DesktopDaemonMissing();
}

// Exactly one request may be outstanding. Keep both blocking Windows I/O and
// the bounded JSON decode on a long-lived worker, including on reconnect.
final class HistoryPipe {
  HistoryPipe._(this._requests, this._responses);

  final SendPort _requests;
  final StreamIterator<dynamic> _responses;
  bool _busy = false;
  bool _closed = false;

  static const _prefix = r'\\.\pipe\flint-history-';

  static void validateEndpoint(String endpoint) {
    if (!endpoint.startsWith(_prefix) ||
        endpoint.length != _prefix.length + 32 ||
        endpoint.substring(_prefix.length).contains(RegExp('[^0-9a-f]'))) {
      throw const FormatException('Invalid local history endpoint');
    }
  }

  static const desktop = 'flint:desktop';

  static Future<HistoryPipe> connect(String endpoint) async {
    if (endpoint != desktop) validateEndpoint(endpoint);
    final port = ReceivePort();
    final replies = StreamIterator(port);
    try {
      await Isolate.spawn(
        _serve,
        (
          endpoint == desktop ? desktop : endpoint.substring(_prefix.length),
          port.sendPort,
        ),
        onExit: port.sendPort,
        onError: port.sendPort,
        debugName: 'flint-history',
      );
      if (await replies.moveNext()) {
        final first = replies.current;
        if (first is SendPort) {
          return HistoryPipe._(first, replies);
        }
        if (first is PipeDisconnected) {
          throw first;
        }
        if (first is List) {
          throw StateError('History worker failed to start');
        }
      }
      throw const PipeDisconnected();
    } catch (_) {
      port.close();
      rethrow;
    }
  }

  Future<T> _request<T>(Object request) async {
    if (_closed) throw const PipeDisconnected();
    if (_busy) throw StateError('A pipe request is already outstanding');
    _busy = true;
    try {
      _requests.send(request);
      if (!await _responses.moveNext() || _closed) {
        throw const PipeDisconnected();
      }
      final result = _responses.current;
      if (result is T) return result;
      if (result is BackendError) throw result;
      if (result is FormatException) throw result;
      if (result is List) throw StateError('History worker failed');
      throw const PipeDisconnected();
    } on BackendError {
      // A decoded rejection is a complete frame. The connection is reusable.
      rethrow;
    } catch (_) {
      await close();
      rethrow;
    } finally {
      _busy = false;
    }
  }

  // The daemon bounds both stored bytes and escaped JSON. A rejected page
  // can be retried on this connection with a smaller, still exclusive page.
  Future<HistoryPage> page(String sessionId, {int? before}) async {
    var limit = 50;
    while (true) {
      try {
        return await history(
          HistoryQuery(sessionId: sessionId, before: before, limit: limit),
        );
      } on BackendErrorRejected catch (error) {
        if (limit == 1 || !error.reason.startsWith('history page too large')) {
          rethrow;
        }
        limit ~/= 2;
      }
    }
  }

  Future<HistoryPage> history(HistoryQuery request) async {
    final page = await _request<HistoryPage>(request);
    var before = request.before;
    if (page.sessionId != request.sessionId ||
        page.turns.length > request.limit) {
      throw const FormatException('Unexpected history page');
    }
    for (final turn in page.turns) {
      if (turn.number < 1 || (before != null && turn.number >= before)) {
        throw const FormatException('Invalid turn order');
      }
      before = turn.number;
    }
    final more =
        page.turns.length == request.limit && before != null && before > 1;
    if (page.nextBefore != (more ? before : null)) {
      throw const FormatException('Invalid turn cursor');
    }
    return page;
  }

  static Future<DesktopReply> command(DesktopCommand command) async {
    return commandAt(desktop, command);
  }

  static Future<DesktopReply> commandAt(
    String endpoint,
    DesktopCommand command,
  ) async {
    // A control frame never queues behind the subscription long poll. Never
    // retry a mutation automatically after losing its acknowledgement.
    final pipe = await connect(endpoint);
    try {
      return await pipe._request<DesktopReply>(command);
    } finally {
      await pipe.close();
    }
  }

  Future<DesktopReply> send(DesktopCommand command) =>
      _request<DesktopReply>(command);

  Future<EventPage> subscribe(SessionCursor cursor) =>
      _request(Subscribe(cursor: cursor));
  Future<EventPage> replay(EventQuery query) => _request(query);

  Future<TerminalBatch?> terminal(DesktopCommandReadTerminal query) async {
    final result = await _request<(TerminalBatch?,)>((query,));
    return result.$1;
  }

  Future<void> close() async {
    if (_closed) return;
    _closed = true;
    _requests.send(null);
    await _responses.cancel();
  }
}

/// Holds a single desktop pipe connection open across two-step propose/resolve
/// reviews (`GitApproval` / `McpApproval`) so the daemon's connection-bound
/// ticket validates on the exact same peer handle.
final class DesktopReviewSession {
  DesktopReviewSession._(this._send, this._close);

  final Future<DesktopReply> Function(DesktopCommand) _send;
  final Future<void> Function() _close;
  bool _closed = false;

  static Future<DesktopReviewSession> open({
    Future<DesktopReply> Function(DesktopCommand)? command,
  }) async {
    if (command != null) {
      return DesktopReviewSession._(command, () async {});
    }
    final pipe = await HistoryPipe.connect(HistoryPipe.desktop);
    return DesktopReviewSession._(pipe.send, pipe.close);
  }

  Future<DesktopReply> send(DesktopCommand command) {
    if (_closed) throw const PipeDisconnected();
    return _send(command);
  }

  Future<void> close() async {
    if (_closed) return;
    _closed = true;
    await _close();
  }
}

void _serve((String, SendPort) init) async {
  final (suffix, output) = init;
  final transport = _WindowsPipe();
  final requests = ReceivePort();
  try {
    transport.connect(suffix);
    output.send(requests.sendPort);
    await for (final request in requests) {
      if (request == null) break;
      if (request case (DesktopCommandReadTerminal query,)) {
        try {
          final batch = await TerminalBatch.read(query, transport.exchange);
          output.send((batch,));
        } on BackendError catch (error) {
          output.send(error);
        }
      } else {
        output.send(transport.exchange(request));
      }
    }
  } on PipeDisconnected catch (error) {
    if (error is DesktopDaemonMismatch || error is DesktopDaemonMissing) {
      output.send(error);
    }
    // Isolate exit wakes a pending reader. A failed frame is never reused.
    return;
  } on FormatException {
    output.send(const FormatException('Invalid history frame'));
  } finally {
    transport.dispose();
    requests.close();
  }
}

final class _WindowsPipe {
  // Only load the library installed beside the application executable.
  static final _dll = DynamicLibrary.open(
    File(Platform.resolvedExecutable).parent.uri
        .resolve('flint_pipe.dll')
        .toFilePath(),
  );
  static final _allocate = _dll
      .lookupFunction<Pointer<Uint8> Function(), Pointer<Uint8> Function()>(
        'FlintBuffer',
      );
  static final _free = _dll
      .lookupFunction<
        Void Function(Pointer<Uint8>),
        void Function(Pointer<Uint8>)
      >('FlintFree');
  static final _connect = _dll
      .lookupFunction<
        Pointer<Void> Function(Pointer<Uint8>),
        Pointer<Void> Function(Pointer<Uint8>)
      >('FlintConnect');
  static final _desktop = _dll
      .lookupFunction<Pointer<Void> Function(), Pointer<Void> Function()>(
        'FlintDesktop',
      );
  static final _lastDesktopError = _dll
      .lookupFunction<Uint32 Function(), int Function()>(
        'FlintLastDesktopError',
      );
  static final _close = _dll
      .lookupFunction<
        Void Function(Pointer<Void>),
        void Function(Pointer<Void>)
      >('FlintClose');
  static final _query = _dll
      .lookupFunction<
        Pointer<Uint8> Function(Pointer<Void>, Pointer<Uint8>, Uint32),
        Pointer<Uint8> Function(Pointer<Void>, Pointer<Uint8>, int)
      >('FlintQuery');

  final _buffer = _allocate();
  Pointer<Void> _handle = nullptr;

  void connect(String suffix) {
    if (_buffer == nullptr) throw const PipeDisconnected();
    if (suffix == HistoryPipe.desktop) {
      _handle = _desktop();
      if (_handle == nullptr) {
        switch (_lastDesktopError()) {
          case 1:
            throw const DesktopDaemonMismatch();
          case 2:
            throw const DesktopDaemonMissing();
          default:
            throw const PipeDisconnected();
        }
      }
      return;
    }
    _buffer.asTypedList(32).setAll(0, suffix.codeUnits);
    _handle = _connect(_buffer);
    if (_handle == nullptr) throw const PipeDisconnected();
  }

  Object exchange(Object request) {
    final bytes = utf8.encode(jsonEncode(request));
    if (bytes.isEmpty ||
        bytes.length > (request is DesktopCommand ? 400 * 1024 : 1024)) {
      throw const FormatException('Invalid request length');
    }
    _buffer.asTypedList(bytes.length).setAll(0, bytes);
    final frame = _query(_handle, _buffer, bytes.length);
    if (request is DesktopCommandSaveProvider) {
      _buffer.asTypedList(bytes.length).fillRange(0, bytes.length, 0);
      bytes.fillRange(0, bytes.length, 0);
    }
    if (frame == nullptr) throw const PipeDisconnected();
    try {
      // FlintQuery guarantees a complete frame before transferring ownership.
      final size = ByteData.sublistView(frame.asTypedList(4)).getUint32(0);
      if (size < 2 || size > 16 * 1024 * 1024) {
        throw const FormatException('Invalid response length');
      }
      final value = jsonDecode(utf8.decode((frame + 5).asTypedList(size - 1)));
      return switch (frame[4]) {
        0 when request is DesktopCommand => DesktopReply.fromJson(value),
        0 =>
          request is HistoryQuery
              ? HistoryPage.fromJson(value)
              : EventPage.fromJson(value),
        1 => BackendError.fromJson(value),
        _ => throw const FormatException('Unknown frame status'),
      };
    } finally {
      _free(frame);
    }
  }

  void dispose() {
    if (_handle != nullptr) _close(_handle);
    _free(_buffer);
  }
}
