import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';

import 'file_transfer.dart';
import 'l10n.dart';

const _blue = Color(0xFF5DADFF);
const _card = Color(0xFF2C2C2E);

String _bytes(int size) {
  if (size < 1024) return '$size B';
  var value = size.toDouble();
  for (final unit in ['KB', 'MB', 'GB']) {
    value /= 1024;
    if (value < 1024 || unit == 'GB') return '${value.toStringAsFixed(1)} $unit';
  }
  return '$size B';
}

/// 只在有传输时标记「操作」按钮，不占用新的工具栏位置。
class TransferIndicator extends StatelessWidget {
  final FileTransfer transfer;
  final double size;
  const TransferIndicator({super.key, required this.transfer, required this.size});

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: transfer,
    builder: (context, _) => Center(
      widthFactor: 1,
      heightFactor: 1,
      child: Stack(
        clipBehavior: Clip.none,
        children: [
          Icon(Icons.tune, size: size, color: Colors.white),
          if (transfer.hasBatch)
            Positioned(
              top: -5,
              right: -9,
              child: DecoratedBox(
                decoration: const BoxDecoration(shape: BoxShape.circle, color: Colors.black),
                child: transfer.running
                    ? SizedBox.square(
                        dimension: 15,
                        child: CircularProgressIndicator(
                          value: transfer.progress,
                          semanticsLabel: transfer.status,
                          strokeWidth: 2.5,
                          color: _blue,
                          backgroundColor: const Color(0xFF344860),
                        ),
                      )
                    : Icon(Icons.error_outline, size: 16, color: Colors.orange, semanticLabel: transfer.status),
              ),
            ),
        ],
      ),
    ),
  );
}

class FileTransferSheet extends StatefulWidget {
  final FileTransfer transfer;
  final String device;
  final bool viewOnly;
  const FileTransferSheet({super.key, required this.transfer, required this.device, required this.viewOnly});

  @override
  State<FileTransferSheet> createState() => _FileTransferSheetState();
}

class _FileTransferSheetState extends State<FileTransferSheet> {
  List<UploadFile> _selected = const [];
  bool _picking = false;
  late bool _showOutcome;
  String? _pickError;
  FileTransfer get transfer => widget.transfer;

  @override
  void initState() {
    super.initState();
    _showOutcome = transfer.hasBatch;
  }

  @override
  void dispose() {
    if (_selected.isNotEmpty) PickerCache.release();
    super.dispose();
  }

  Future<void> _pick(FileType type) async {
    if (_picking || !transfer.ready || widget.viewOnly) return;
    setState(() {
      _picking = true;
      _showOutcome = false;
      _pickError = null;
    });
    try {
      await PickerCache.retain();
      if (!mounted || !transfer.ready) return;
      final files = await FilePicker.pickFiles(
        type: type,
        darwinOptions: const DarwinOptions(assetRepresentationMode: DarwinAssetRepresentationMode.current),
      );
      final selection = <UploadFile>[];
      for (final file in files) {
        if (!mounted) return;
        final size = await file.length();
        if (size == null || size < 0 || file.name.isEmpty) {
          _pickError = tr('无法读取文件，请重新选择');
          return;
        }
        if (size > 100 * 1024 * 1024 * 1024) {
          _pickError = tr('单个文件不能超过 100 GB');
          return;
        }
        selection.add((file: file, size: size));
      }
      if (mounted) _selected = selection;
    } catch (_) {
      _pickError = tr('无法读取文件，请重新选择');
    } finally {
      if (_selected.isEmpty) PickerCache.release();
      if (mounted) setState(() => _picking = false);
    }
  }

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: transfer,
    builder: (context, _) {
      final blocked = widget.viewOnly
          ? tr('仅观看中，无法操作')
          : !transfer.ready
          ? tr('文件通道未就绪，请检查连接或升级电脑端')
          : null;
      return SafeArea(
        top: false,
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            const SizedBox(height: 10),
            Container(
              width: 38,
              height: 5,
              decoration: BoxDecoration(color: Colors.white24, borderRadius: BorderRadius.circular(3)),
            ),
            Padding(
              padding: const EdgeInsets.only(left: 20, right: 4),
              child: Row(
                children: [
                  Expanded(
                    child: Text(
                      tr('发送文件到电脑'),
                      style: const TextStyle(color: Colors.white, fontSize: 18, fontWeight: FontWeight.w600),
                    ),
                  ),
                  IconButton(
                    onPressed: () => Navigator.pop(context),
                    icon: const Icon(Icons.close, size: 20, color: Colors.white70),
                  ),
                ],
              ),
            ),
            Flexible(
              child: SingleChildScrollView(
                padding: const EdgeInsets.fromLTRB(16, 4, 16, 20),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    Row(
                      children: [
                        const SizedBox(width: 4),
                        const Icon(Icons.desktop_windows_outlined, size: 18, color: Colors.white60),
                        const SizedBox(width: 8),
                        Expanded(
                          child: Text(widget.device, style: const TextStyle(color: Colors.white70, fontSize: 14)),
                        ),
                      ],
                    ),
                    const SizedBox(height: 18),
                    if (transfer.hasBatch)
                      _details(blocked == null)
                    else if (_picking)
                      const Center(child: CircularProgressIndicator())
                    else if (_selected.isNotEmpty)
                      _confirmation(blocked == null)
                    else
                      _sources(blocked == null),
                    if (blocked != null || _pickError != null)
                      _hint(blocked ?? _pickError!, color: Colors.orangeAccent)
                    else if (_showOutcome && transfer.outcome != null)
                      _hint(transfer.outcome!, color: _blue)
                    else if (!transfer.hasBatch && !_picking)
                      _hint(tr('文件将保存到对方电脑的「下载」文件夹')),
                  ],
                ),
              ),
            ),
          ],
        ),
      );
    },
  );

  Widget _hint(String text, {Color color = Colors.white60}) => Padding(
    padding: const EdgeInsets.only(top: 16),
    child: Text(
      text,
      textAlign: TextAlign.center,
      style: TextStyle(fontSize: 13, color: color),
    ),
  );

  Widget _sources(bool enabled) {
    Widget source(FileType type, IconData icon, String title, Color color) => ListTile(
      minTileHeight: 70,
      onTap: enabled ? () => _pick(type) : null,
      leading: Container(
        height: 36,
        width: 36,
        decoration: BoxDecoration(borderRadius: BorderRadius.circular(10), color: color.withValues(alpha: 0.17)),
        child: Icon(icon, size: 22, color: color),
      ),
      title: Text(
        title,
        style: TextStyle(fontWeight: FontWeight.w500, color: enabled ? Colors.white : Colors.white38),
      ),
      trailing: const Icon(Icons.chevron_right, color: Colors.white38),
    );
    return Material(
      color: _card,
      borderRadius: BorderRadius.circular(15),
      clipBehavior: Clip.antiAlias,
      child: Column(
        children: [
          source(FileType.image, Icons.photo_library_outlined, tr('从相册选择'), const Color(0xFF58E7B1)),
          const Divider(height: 1, indent: 68, endIndent: 14, color: Colors.white12),
          source(FileType.any, Icons.folder_rounded, tr('浏览文件'), _blue),
        ],
      ),
    );
  }

  Widget _confirmation(bool enabled) {
    final total = _selected.fold<int>(0, (sum, item) => sum + item.size);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text(tf('已选 {0} 个文件，共 {1}', [_selected.length, _bytes(total)]), style: const TextStyle(color: Colors.white)),
        const SizedBox(height: 12),
        Container(
          constraints: const BoxConstraints(maxHeight: 180),
          decoration: BoxDecoration(color: _card, borderRadius: BorderRadius.circular(14)),
          child: ListView.builder(
            shrinkWrap: true,
            itemCount: _selected.length,
            itemBuilder: (context, i) => ListTile(
              title: Text(
                _selected[i].file.name,
                maxLines: 2,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(color: Colors.white, fontSize: 14),
              ),
              trailing: Text(_bytes(_selected[i].size), style: const TextStyle(color: Colors.white60)),
            ),
          ),
        ),
        const SizedBox(height: 16),
        FilledButton(
          style: FilledButton.styleFrom(backgroundColor: const Color(0xFF0A84FF), foregroundColor: Colors.white),
          onPressed: enabled
              ? () {
                  if (!transfer.ready || transfer.hasBatch || ModalRoute.of(context)?.isCurrent != true) return;
                  transfer.start(_selected);
                  Navigator.pop(context);
                }
              : null,
          child: Text(tr('确认发送')),
        ),
      ],
    );
  }

  Widget _details(bool enabled) => Column(
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      Text(
        '${transfer.number}/${transfer.count}  ${transfer.current.file.name}',
        maxLines: 2,
        overflow: TextOverflow.ellipsis,
        style: const TextStyle(color: Colors.white, fontSize: 15),
      ),
      const SizedBox(height: 16),
      LinearProgressIndicator(value: transfer.progress, color: _blue, backgroundColor: Colors.white12),
      const SizedBox(height: 10),
      Text(
        '${transfer.status}  ·  ${_bytes(transfer.sent)} / ${_bytes(transfer.total)}',
        style: const TextStyle(color: Colors.white70),
      ),
      if (transfer.error != null) ...[
        _hint(transfer.error!, color: Colors.orangeAccent),
        const SizedBox(height: 12),
        FilledButton(onPressed: enabled ? transfer.retry : null, child: Text(tr('重试'))),
        TextButton(
          onPressed: transfer.discard,
          child: Text(tr('重新选择'), style: const TextStyle(color: _blue)),
        ),
      ] else if (transfer.canCancel)
        TextButton(
          onPressed: transfer.cancel,
          child: Text(tr('取消发送'), style: const TextStyle(color: Colors.redAccent)),
        ),
    ],
  );
}
