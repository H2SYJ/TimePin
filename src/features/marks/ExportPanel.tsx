import { useMemo } from 'react';
import { Download, Loader2, RotateCcw, XCircle } from 'lucide-react';
import { Button, Card, Checkbox, Modal, ModalBody, ModalContent, ModalFooter, ModalHeader, Progress } from '@/components/ui';
import { useAppStore } from '@/stores/app';
import type { ExportMode, Mark } from '@/types';
import { exportableMarks } from './exportMarks';
import type { ExportState, OverwritePrompt, SegmentProgress } from './useSegmentExport';
import { formatEta } from './useSegmentExport';
import { formatTime } from './format';

interface ExportPanelProps {
  marks: Mark[];
  duration: number;
  selectedIds: Set<string>;
  onToggle: (markId: string, selected: boolean) => void;
  onToggleAll: (selected: boolean, allIds: string[]) => void;
  state: ExportState;
  onExport: () => void;
  onCancel: () => void;
  /** 不传 markIds 重试全部未完成；传单个 id 仅重试该失败片段。 */
  onRetryFailed: (markIds?: string[]) => void;
  overwritePrompt: OverwritePrompt | null;
  canInteract: boolean;
}

/**
 * Segment export controls for the marks workspace. Only valid intervals are
 * selectable; time points are shown as non-exportable. During export a live
 * overall + per-segment progress view is driven by `export://progress`
 * events; cancel kills the ffmpeg child and removes partial files; failed or
 * unexported segments can be retried individually afterwards.
 */
const EXPORT_MODE_LABEL: Record<ExportMode, string> = {
  streamCopy: '流复制（-c copy）',
  frameAccurate: '帧精确（重新编码）',
};

const SEGMENT_STATUS_LABEL: Record<SegmentProgress['status'], string> = {
  pending: '等待',
  running: '导出中',
  completed: '完成',
  failed: '失败',
  cancelled: '已取消',
};

function SegmentRow({ segment, showRetry, onRetry }: { segment: SegmentProgress; showRetry: boolean; onRetry: (markIds: string[]) => void }) {
  const statusColor =
    segment.status === 'completed' ? 'text-success'
    : segment.status === 'failed' || segment.status === 'cancelled' ? 'text-danger'
    : segment.status === 'running' ? 'text-primary'
    : 'text-default-400';
  return (
    <li className="rounded-lg border border-divider bg-default-50/60 px-3 py-2" aria-label={`片段 ${segment.label}`}>
      <div className="flex items-center justify-between gap-2">
        <span className="min-w-0 truncate text-xs text-foreground">{segment.label}</span>
        <span className={`flex shrink-0 items-center gap-2 text-xs ${statusColor}`}>
          {segment.status === 'running' ? `${Math.round(segment.percent)}%` : SEGMENT_STATUS_LABEL[segment.status]}
          {showRetry ? (
            <Button
              size="sm"
              variant="ghost"
              className="h-6 min-w-0 px-2 text-xs"
              onPress={() => onRetry([segment.markId])}
              aria-label={`重试片段 ${segment.label}`}
            >
              <RotateCcw className="h-3 w-3" aria-hidden="true" />重试
            </Button>
          ) : null}
        </span>
      </div>
      <Progress value={segment.percent} label={`片段 ${segment.label} 进度`} className="mt-1.5" />
      {segment.error ? <p className="mt-1 break-words text-xs text-danger">{segment.error}</p> : null}
    </li>
  );
}

export function ExportPanel({
  marks, duration, selectedIds, onToggle, onToggleAll, state,
  onExport, onCancel, onRetryFailed, overwritePrompt, canInteract,
}: ExportPanelProps) {
  const exportable = useMemo(() => exportableMarks(marks, duration), [marks, duration]);
  const exportableIds = useMemo(() => exportable.map((mark) => mark.id), [exportable]);
  const allSelected = exportableIds.length > 0 && exportableIds.every((id) => selectedIds.has(id));
  const noneSelected = selectedIds.size === 0;
  const busy = state.phase !== 'idle';
  const exporting = state.phase === 'exporting' || state.phase === 'cancelling';
  const exportMode = useAppStore((state) => state.settings.defaultExportMode);
  const exportModeNote = exportMode === 'streamCopy' ? '不重编码、不修改原视频' : '重新编码、耗时较长，不修改原视频';
  const incompleteCount = state.segments.filter((segment) => segment.status !== 'completed').length;
  const etaText = exporting ? formatEta(state.etaSeconds) : null;

  const statusLabel =
    state.phase === 'picking' ? '等待选择导出目录…'
    : state.phase === 'exporting' ? `正在导出片段… ${Math.round(state.overallProgress)}%`
    : state.phase === 'cancelling' ? '正在取消…'
    : null;

  return (
    <Card className="rounded-2xl border-divider bg-default-50/50 p-4" aria-label="片段导出">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="min-w-0">
          <h3 className="text-sm font-semibold">片段导出</h3>
          <p className="mt-0.5 text-xs text-default-500">
            已选 {selectedIds.size}/{exportable.length} 个区间 · {EXPORT_MODE_LABEL[exportMode]} · {exportModeNote}
          </p>
        </div>
        <div className="flex items-center gap-2">
          {exporting ? (
            <Button
              variant="danger"
              size="sm"
              onPress={onCancel}
              isDisabled={state.phase === 'cancelling'}
              aria-label="取消导出"
            >
              <XCircle className="h-4 w-4" aria-hidden="true" />
              取消导出
            </Button>
          ) : null}
          {!exporting && incompleteCount > 0 ? (
            <Button
              variant="secondary"
              size="sm"
              onPress={() => onRetryFailed()}
              aria-label={`重试未完成（${incompleteCount}）`}
            >
              <RotateCcw className="h-4 w-4" aria-hidden="true" />
              重试未完成（{incompleteCount}）
            </Button>
          ) : null}
          <Button
            isDisabled={busy || noneSelected || exportable.length === 0 || !canInteract}
            onPress={onExport}
            variant="primary"
            aria-label="导出所选区间"
          >
            {busy ? <Loader2 className="h-4 w-4 animate-spin" aria-hidden="true" /> : <Download className="h-4 w-4" aria-hidden="true" />}
            {statusLabel ?? '导出所选区间'}
          </Button>
        </div>
      </div>

      {state.segments.length > 0 ? (
        <div className="mt-4 space-y-2" aria-label="导出进度">
          <div className="flex items-center justify-between gap-2">
            <p className="text-xs font-medium text-foreground">总体进度</p>
            <p className="text-xs text-default-500">
              {Math.round(state.overallProgress)}%{etaText ? ` · ${etaText}` : ''}
            </p>
          </div>
          <Progress value={state.overallProgress} label="总体导出进度" />
          <ul className="space-y-1.5" aria-label="逐片段进度">
            {state.segments.map((segment) => (
              <SegmentRow
                key={segment.markId}
                segment={segment}
                showRetry={!exporting && segment.status !== 'completed'}
                onRetry={(markIds) => onRetryFailed(markIds)}
              />
            ))}
          </ul>
        </div>
      ) : null}

      <p className="mt-3 text-xs leading-relaxed text-default-500">
        导出前请确认：输出目录中同名文件会先提示，确认后才会覆盖；取消或失败的片段仅删除未写完的残缺文件，已完成的文件保留。
      </p>

      {exportable.length > 0 ? (
        <div className="mt-3 space-y-2">
          <Checkbox
            checked={allSelected}
            onCheckedChange={(checked) => onToggleAll(checked, exportableIds)}
            isDisabled={!canInteract || busy}
            label="全选所有可导出区间"
          />
          <ul aria-label="可导出区间" className="space-y-1">
            {exportable.map((mark) => (
              <li key={mark.id}>
                <Checkbox
                  checked={selectedIds.has(mark.id)}
                  onCheckedChange={(checked) => onToggle(mark.id, checked)}
                  isDisabled={!canInteract || busy}
                  aria-label={`选择区间 ${mark.label}`}
                  label={`${mark.label} · ${formatTime(mark.startTime)} – ${formatTime(mark.endTime ?? mark.startTime)}`}
                />
              </li>
            ))}
          </ul>
        </div>
      ) : duration <= 0 && marks.length > 0 ? (
        <p className="mt-3 text-xs text-default-500">
          正在读取视频时长，播放器就绪后可选择导出区间…
        </p>
      ) : (
        <p className="mt-3 text-xs text-default-500">
          没有可导出的区间。只有完整区间（结束时间晚于开始时间且在视频时长内）可导出；时间点不可作为片段导出。
        </p>
      )}

      {state.message ? (
        <div role="status" aria-live="polite" className="mt-3 rounded-xl border border-success/30 bg-success/10 p-3">
          <p className="text-sm text-success">{state.message}</p>
          {state.outputPaths.length > 0 ? (
            <ul className="mt-2 space-y-1 font-mono text-xs text-default-600">
              {state.outputPaths.map((path) => <li key={path} className="break-all">· {path}</li>)}
            </ul>
          ) : null}
        </div>
      ) : null}
      {state.error ? (
        <div role="alert" className="mt-3 rounded-xl border border-danger/30 bg-danger/10 p-3">
          <p className="text-sm text-danger">{state.error}</p>
        </div>
      ) : null}
      {statusLabel ? (
        <p role="status" aria-live="polite" className="mt-2 text-xs text-default-500">{statusLabel}</p>
      ) : null}

      <Modal
        isOpen={overwritePrompt !== null}
        onClose={() => overwritePrompt?.resolve(false)}
        scrollBehavior="inside"
        aria-label="同名文件覆盖确认"
      >
        <ModalContent>
          <ModalHeader>发现同名文件</ModalHeader>
          <ModalBody>
            <p className="text-sm">
              输出目录中已存在 {overwritePrompt?.conflicts.length ?? 0} 个同名文件，继续导出将被覆盖：
            </p>
            <ul className="mt-2 max-h-48 space-y-1 overflow-y-auto font-mono text-xs text-default-600">
              {overwritePrompt?.conflicts.map((name) => (
                <li key={name} className="break-all">· {name}</li>
              ))}
            </ul>
          </ModalBody>
          <ModalFooter>
            <Button variant="ghost" onPress={() => overwritePrompt?.resolve(false)}>放弃导出</Button>
            <Button variant="danger" onPress={() => overwritePrompt?.resolve(true)}>覆盖并继续</Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </Card>
  );
}
