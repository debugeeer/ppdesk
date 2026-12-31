import 'dart:async';
import 'dart:convert';
import 'dart:math' as math;

import 'package:file_picker/file_picker.dart';
import 'package:flutter/foundation.dart';

import 'bus.dart';
import 'l10n.dart';
import 'rust/api/app.dart' as api;

typedef UploadFile = ({PlatformFile file, int size});

/// 选择器的缓存清理是全局操作。选取、确认和可重试的队列全部结束后再清理，
/// 避免误删另一个会话还在使用的副本；永不直接删除用户选中的路径。
class PickerCache {
  static int _users = 0;
  static Future<void>? _cleanup;

  static Future<void> retain() async {
    _users++;
    await _cleanup;
  }

  static void release() {
    if (--_users == 0) {
      _cleanup = FilePicker.clearTemporaryFiles().catchError((_) {}).whenComplete(() {
        _cleanup = null;
      });
    }
  }
}

/// 每个远控会话独占一个发送队列。file 通道的二进制分片不带 id，不能并发交错发送。
class FileTransfer extends ChangeNotifier {
  FileTransfer(this.label, this.onMessage);

  final String label;
  final ValueChanged<String> onMessage;
  bool _open = false;
  bool _offline = true;
  bool _paused = false;
  bool _disposed = false;
  bool _cancel = false;
  bool _finishing = false;
  int _channel = 0;
  int _serial = 0;
  String? _id;
  Completer<Map?>? _ack;
  List<UploadFile> _files = const [];
  int _index = 0;
  int _total = 0;
  int _saved = 0;
  int _sent = 0;
  bool _running = false;
  String? _error;
  String? _outcome;

  bool get ready => _open && !_offline && !_disposed;
  bool get running => _running;
  bool get hasBatch => _files.isNotEmpty;
  bool get canCancel => _running && !_cancel && (!_finishing || _index + 1 < _files.length);
  String? get error => _error;
  String? get outcome => _outcome;
  UploadFile get current => _files[_index];
  int get number => _index + 1;
  int get count => _files.length;
  int get total => _total;
  int get sent => _saved + _sent;
  double get progress => _total == 0 ? _index / math.max(1, count) : math.min(0.99, sent / _total);
  String get status {
    if (_error != null) return tr('发送失败');
    if (_cancel) return tr('正在取消…');
    if (_offline) return tr('等待连接恢复…');
    if (_finishing) return tr('等待电脑保存…');
    if (_paused) return tr('等待电脑接收…');
    return tf('发送中 {0}%', [(progress * 100).floor()]);
  }

  void setOffline(bool offline) {
    if (_offline == offline || _disposed) return;
    _offline = offline;
    notifyListeners();
  }

  void setOpen(bool open) {
    if (_open == open || _disposed) return;
    _open = open;
    _channel++;
    _paused = false;
    _stopWaiting();
    notifyListeners();
  }

  void _stopWaiting() {
    final ack = _ack;
    if (ack != null && !ack.isCompleted) ack.complete(null);
  }

  void receive(String text) {
    if (!_open || _disposed) return;
    final m = tryJson(text);
    if (m is! Map) return;
    switch (m['t']) {
      case 'file-pause':
      case 'file-resume':
        _paused = m['t'] == 'file-pause';
        if (_running) notifyListeners();
      case 'file-done':
        final ack = _ack;
        if (ack != null && !ack.isCompleted && m['id'] == _id) ack.complete(m);
    }
  }

  void start(List<UploadFile> files) {
    if (!ready || hasBatch || files.isEmpty) return;
    unawaited(PickerCache.retain());
    _files = files;
    _total = files.fold(0, (sum, f) => sum + f.size);
    _index = _saved = 0;
    unawaited(_run());
  }

  void retry() {
    if (ready && _error != null && !_running) unawaited(_run());
  }

  void cancel() {
    if (!canCancel) return;
    _cancel = true;
    notifyListeners();
  }

  void discard() {
    if (_running || _disposed) return;
    _clearBatch();
    notifyListeners();
  }

  void _clearBatch() {
    if (hasBatch) PickerCache.release();
    _files = const [];
    _error = null;
  }

  Future<void> _run() async {
    final channel = _channel;
    _running = true;
    _outcome = null;
    _error = null;
    _cancel = false;
    try {
      while (_index < count && !_cancel) {
        _sent = 0;
        _finishing = false;
        notifyListeners();
        await _sendOne(channel, current);
        if (_disposed) return;
        _saved += current.size;
        _index++;
      }
    } on _TransferFailure catch (e) {
      _error = e.message;
    } on TimeoutException {
      _error = tr('电脑未确认保存，请检查下载目录后再重试');
    } catch (_) {
      _error = tr('无法读取文件或发送中断，请重试');
    }
    if (_disposed) return;
    _running = false;
    if (_cancel || _error == null) {
      _clearBatch();
      _outcome = _cancel ? tr('已取消未完成的发送') : tr('已保存到电脑的「下载」文件夹');
      onMessage(_outcome!);
    } else {
      onMessage(tr('发送失败，请在「操作」中查看'));
    }
    notifyListeners();
  }

  void _check(int channel) {
    if (_disposed || !_open || channel != _channel) throw _TransferFailure(tr('文件通道已关闭'));
    if (_cancel && !_finishing) throw _TransferFailure(tr('已取消未完成的发送'));
  }

  Future<BigInt> _text(Map<String, Object> message) =>
      api.nativeDcSend(label: label, ch: 'file', text: jsonEncode(message));

  Future<void> _sendOne(int channel, UploadFile item) async {
    _check(channel);
    final id = 'm${DateTime.now().microsecondsSinceEpoch}-${++_serial}';
    final end = {'t': 'file-end', 'id': id};
    final timer = Stopwatch()..start();
    var buffered = 0;
    var started = false;
    try {
      await _waitWritable(channel, buffered);
      _check(channel);
      _finishing = item.size == 0;
      buffered = (await _text({'t': 'file-start', 'id': id, 'name': item.file.name, 'size': item.size})).toInt();
      started = true;
      _check(channel);
      // 本地流分批读，Rust send_binary 再按 16 KB 切片，不把整个文件放进内存。
      await for (final bytes in item.file.readAsByteStream()) {
        if (_sent + bytes.length > item.size) throw _TransferFailure(tr('文件已改变，请重新选择'));
        for (var i = 0; i < bytes.length; i += 64 * 1024) {
          await _waitWritable(channel, buffered);
          _check(channel);
          final chunk = Uint8List.sublistView(bytes, i, math.min(i + 64 * 1024, bytes.length));
          _finishing = _sent + chunk.length == item.size;
          buffered = (await api.nativeDcSendBin(label: label, ch: 'file', data: chunk)).toInt();
          _check(channel);
          _sent += chunk.length;
          if (timer.elapsedMilliseconds >= 100) {
            timer.reset();
            notifyListeners();
          }
        }
      }
      _check(channel);
      if (_sent != item.size) throw _TransferFailure(tr('文件已改变，请重新选择'));
      _finishing = true;
      notifyListeners();
      _id = id;
      final ack = _ack = Completer<Map?>();
      await _text(end);
      started = false;
      final result = await ack.future.timeout(const Duration(seconds: 60));
      _check(channel);
      if (result == null ||
          result['error'] != null ||
          result['path'] is! String ||
          (result['path'] as String).isEmpty) {
        throw _TransferFailure(switch (result?['code']) {
          'file-overflow' => tr('电脑写入较慢，请稍后重试'),
          'file-incomplete' || 'file-too-long' => tr('文件不完整，请重试'),
          _ => tr('电脑保存失败，请检查磁盘空间和写入权限'),
        });
      }
    } finally {
      _ack = null;
      _id = null;
      // PC 没有单独的取消指令。提前结束未传完的文件，接收端按长度校验丢弃残片。
      if (started && !_disposed && channel == _channel && _sent < item.size) {
        try {
          await _text(end);
        } catch (_) {
          // 通道关闭时 PC 也会清理未完成的文件。
        }
      }
    }
  }

  Future<void> _waitWritable(int channel, int buffered) async {
    _check(channel);
    if (!_paused && !_offline && buffered < 512 * 1024) return;
    final timer = Stopwatch()..start();
    while (_paused || _offline || buffered > 128 * 1024) {
      if (timer.elapsed > const Duration(minutes: 1)) throw _TransferFailure(tr('传输超时，请重试'));
      await Future<void>.delayed(const Duration(milliseconds: 40));
      _check(channel);
      if (!_paused && !_offline) buffered = (await api.nativeBuffered(label: label, ch: 'file')).toInt();
    }
  }

  @override
  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _stopWaiting();
    _clearBatch();
    super.dispose();
  }
}

class _TransferFailure implements Exception {
  final String message;
  const _TransferFailure(this.message);
}
