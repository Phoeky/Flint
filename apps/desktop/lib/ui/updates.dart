import 'dart:async';
import 'dart:io' show pid;

import 'package:material_ui/material_ui.dart';

import '../generated/protocol.dart';

/// Shared by the sidebar and settings. Keep polling outside the transcript's
/// build scope, including while the settings overlay is closed.
class FlintUpdates extends ChangeNotifier {
  FlintUpdates(this._command, this._busy, this._quit);

  final Future<DesktopReply> Function(DesktopCommand) _command;
  final bool Function() _busy;
  final Future<void> Function() _quit;
  Timer? _poll;
  bool _disposed = false;
  bool _pending = false;
  bool applying = false;
  DesktopReplyUpdateState? state;
  DateTime? lastChecked;
  String? message;

  bool get canCheck => canAct && state?.phase != UpdatePhase.ready;
  bool get canAct => !_pending && !applying && _poll == null;
  double get progress {
    final update = state;
    if (update == null || update.total == 0) return 0;
    return (update.downloaded / update.total).clamp(0.0, 1.0);
  }

  String? get hint => switch (state?.phase) {
    UpdatePhase.available => '发现新版本',
    UpdatePhase.downloading => '正在下载 ${(progress * 100).floor()}%',
    UpdatePhase.verifying => '正在校验更新',
    UpdatePhase.ready => applying ? '正在重启…' : '更新已就绪',
    UpdatePhase.failed when state?.version != null => '下载未完成',
    _ => null,
  };

  void check() {
    if (canCheck) unawaited(_request(const DesktopCommandCheckUpdate()));
  }

  void download() {
    final version = state?.version;
    if (canAct &&
        version != null &&
        (state?.phase == UpdatePhase.available ||
            state?.phase == UpdatePhase.failed)) {
      unawaited(_request(DesktopCommandDownloadUpdate(version: version)));
    }
  }

  void apply() {
    final version = state?.version;
    if (!canAct || state?.phase != UpdatePhase.ready || version == null) return;
    if (_busy()) {
      message = _wait;
      notifyListeners();
      return;
    }
    applying = true;
    unawaited(
      _request(DesktopCommandApplyUpdate(version: version, desktopPid: pid)),
    );
  }

  static const _wait = '仍有任务在运行或等待审批，请在完成后重试。';

  Future<void> _request(DesktopCommand command) async {
    _pending = true;
    message = null;
    if (command is! DesktopCommandUpdateStatus) notifyListeners();
    try {
      final reply = await _command(command);
      if (_disposed) return;
      if (command is DesktopCommandApplyUpdate &&
          reply is DesktopReplyAccepted) {
        await _quit();
        return;
      }
      applying = false;
      if (reply is DesktopReplyShutdownBusy) {
        message = _wait;
      } else if (reply is DesktopReplyUpdateState) {
        state = reply;
        message = reply.error;
        if (reply.phase == UpdatePhase.current ||
            reply.phase == UpdatePhase.available) {
          lastChecked = DateTime.now();
        }
        if (const {
          UpdatePhase.checking,
          UpdatePhase.downloading,
          UpdatePhase.verifying,
        }.contains(reply.phase)) {
          _poll = Timer(const Duration(milliseconds: 350), () {
            _poll = null;
            unawaited(_request(const DesktopCommandUpdateStatus()));
          });
        }
      } else {
        throw const FormatException();
      }
    } on Object catch (error) {
      applying = false;
      if (command is! DesktopCommandApplyUpdate) state = null;
      message = error is BackendErrorRejected
          ? error.reason
          : command is DesktopCommandApplyUpdate
          ? '无法确认重启状态，请稍后重试。'
          : '无法获取更新状态，请重新检查更新。';
    } finally {
      _pending = false;
      if (!_disposed) notifyListeners();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    _poll?.cancel();
    super.dispose();
  }
}
