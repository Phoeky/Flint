import 'dart:developer';

import 'package:flutter/foundation.dart';
import 'package:flutter/scheduler.dart';
import 'package:flutter/widgets.dart' show ScrollController;

import 'markdown_blocks.dart';

enum OffsetCause { snapshot, page, parse, stream }

/// One numeric trace per source. No identifiers, content, or retained rows.
/// Offset updates can run between frames, so they keep their own timestamps.
final class RowTrace {
  RowTrace(this.source, this.write);

  final int source;
  final void Function(String) write;
  final _mounted = Expando<ContentBlock>();
  final _seen = Expando<bool>();
  int _lists = 0;
  int _requests = 0;
  int _layouts = 0;
  int _layoutUs = 0;
  int _frozen = 0;
  int _rebuilt = 0;
  int _remounted = 0;
  int _compact = 0;
  int _compactRebuilt = 0;
  bool _scheduled = false;
  String Function()? _viewport;

  // The viewport may correct its extent several times during one layout.
  // Sample only the final geometry, after ScrollPosition accepted its bounds.
  void viewport(
    ScrollController scroll, {
    required int oldest,
    required int newest,
    required ({int number, int rowFromTop, double offset}) anchor,
    required double sliverOffset,
  }) {
    _viewport = () {
      final position = scroll.position;
      return '$oldest $newest ${anchor.number} ${anchor.rowFromTop} '
          '${anchor.offset} $sliverOffset ${position.pixels} '
          '${position.minScrollExtent} ${position.maxScrollExtent}';
    };
    _schedule();
  }

  int begin(String name) {
    if (kProfileMode) Timeline.startSync(name);
    return Timeline.now;
  }

  int _end(int start) {
    final elapsed = Timeline.now - start;
    if (kProfileMode) Timeline.finishSync();
    return elapsed;
  }

  void offsets(int start, OffsetCause cause, int turns, int rows, int visited) {
    final elapsed = _end(start);
    write(
      'flint-trace offsets $source $start $elapsed ${cause.index} '
      '$turns $rows $visited',
    );
  }

  void list() {
    _lists++;
    _schedule();
  }

  void request() {
    _requests++;
    _schedule();
  }

  void layout(int start) {
    _layoutUs += _end(start);
    _layouts++;
    _schedule();
  }

  // An Element can survive an update with equal preview and parsed text.
  // A block returning after recycling is a different kind of work.
  void build(Object element, ContentBlock block, {bool compact = false}) {
    final same = _mounted[element] == block;
    _mounted[element] = block;
    if (compact) {
      _compact++;
      if (same) _compactRebuilt++;
    } else {
      _frozen++;
      if (same) {
        _rebuilt++;
      } else if (_seen[block] == true) {
        _remounted++;
      }
      _seen[block] = true;
    }
    _schedule();
  }

  void _schedule() {
    if (_scheduled) return;
    _scheduled = true;
    SchedulerBinding.instance.addPostFrameCallback((_) {
      final binding = SchedulerBinding.instance;
      final frame = binding.platformDispatcher.frameData.frameNumber;
      final vsync = binding.currentSystemFrameTimeStamp.inMicroseconds;
      final viewport = _viewport;
      _viewport = null;
      if (viewport != null) {
        write('flint-trace viewport $source $frame ${viewport()}');
      }
      write(
        'flint-trace rows $source $frame $vsync $_lists $_requests '
        '$_layouts $_layoutUs $_frozen $_rebuilt $_remounted '
        '$_compact $_compactRebuilt',
      );
      _lists = _requests = _layouts = _layoutUs = 0;
      _frozen = _rebuilt = _remounted = _compact = _compactRebuilt = 0;
      _scheduled = false;
    });
  }
}
