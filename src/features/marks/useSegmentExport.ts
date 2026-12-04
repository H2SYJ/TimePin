import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { api, isTauri } from '@/lib/ipc';
import { useAppStore } from '@/stores/app';
import { useUpdateStore } from '@/stores/updater';
import type { ExportBatchResult, Mark, VideoInfo } from '@/types';
import { exportableMarks, validSelectedIds } from './exportMarks';

export type ExportPhase = 'idle' | 'picking' | 'exporting' | 'cancelling';

export type SegmentStatus = 'pending' | 'running' | 'completed' | 'failed' | 'cancelled';

export interface SegmentProgress {
  markId: string;
  label: string;
  status: SegmentStatus;
  /** 0–100；pending/failed/cancelled 语义下分别恒为 0/中断值 */
  percent: number;
  error: string | null;
}

export interface ExportState {
  phase: ExportPhase;
  /** Truthful result message; success lists actual returned paths. */
  message: string | null;
  /** Readable error; selection is retained so the user can retry. */
  error: string | null;
  /** Output files reported by the last successful export. */
  outputPaths: string[];
  /** 批次总体进度 0–100（导出中实时刷新）。 */
  overallProgress: number;
  /** 估计剩余秒数；未知或已结束为 null。 */
  etaSeconds: number | null;
  /** 逐段状态，按下标对齐最近一次批次的 marks 快照。 */
  segments: SegmentProgress[];
  /** 上一批是否以取消收尾。 */
  cancelled: boolean;
}

/** 覆盖确认弹窗的待决状态：proceed() 继续导出，放弃则关闭并重置为 idle。 */
export interface OverwritePrompt {
  conflicts: string[];
  /** true=覆盖继续；false=放弃本次导出 */
  resolve: (proceed: boolean) => void;
}

interface BatchSnapshot {
  taskId: string;
  videoPath: string;
  /** 与后端 invoke 完全一致的数组：segmentIndex 按下标对齐，重试必须复用同一数组。 */
  marks: Mark[];
  outputDir: string;
  exportMode: 'streamCopy' | 'frameAccurate';
}

const IDLE_STATE: ExportState = {
  phase: 'idle',
  message: null,
  error: null,
  outputPaths: [],
  overallProgress: 0,
  etaSeconds: null,
  segments: [],
  cancelled: false,
};

function newTaskId(): string {
  if (typeof crypto !== 'undefined' && 'randomUUID' in crypto) return crypto.randomUUID();
  return `export-${Date.now()}-${Math.random().toString(36).slice(2)}`;
}

function formatCount(seconds: number): string {
  const total = Math.max(0, Math.round(seconds));
  const mm = Math.floor(total / 60);
  const ss = total % 60;
  return mm > 0 ? `${mm} 分 ${ss} 秒` : `${ss} 秒`;
}

export function formatEta(seconds: number | null): string | null {
  if (seconds == null || !Number.isFinite(seconds)) return null;
  return `约剩余 ${formatCount(seconds)}`;
}

/**
 * Interval selection + segment export flow.
 *
 * 进度模型：后端按 `export://progress` 事件实时上报（`-progress pipe:1`
 * 解析），hook 以 taskId 过滤串台事件并维护逐段状态；取消走
 * `cancel_export`（kill 子进程 + 清理残缺文件）；失败片段可按
 * 「原数组下标子集」单独重试，文件名与首批一致。
 *
 * 重试一致性关键约束：invoke 传入的 marks 数组就是后端 segmentIndex 的
 * 坐标系——重试必须传同一数组 + selection 下标，而不能把剩余片段重新
 * 打包成新数组（下标漂移会导致文件名变化、覆盖语义失效）。
 *
 * 覆盖提示：invoke 前预检同名文件；存在冲突时挂起为 OverwritePrompt，
 * 由 ExportPanel 弹窗确认后继续或放弃。
 */
export function useSegmentExport(video: VideoInfo, marks: Mark[], duration: number) {
  const [rawSelectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [state, setState] = useState<ExportState>(IDLE_STATE);
  const [overwritePrompt, setOverwritePrompt] = useState<OverwritePrompt | null>(null);
  // Flip synchronously at click time: a fast double-click must not reach the
  // picker or IPC twice because a setState render has not committed yet.
  const busy = useRef(false);
  const generation = useRef(0);
  /** 当前在飞批次的 taskId；进度事件按它过滤串台。 */
  const activeTaskId = useRef<string | null>(null);
  /** 最近一次批次的完整快照（含未成功的段），重试从这里取数组。 */
  const lastBatch = useRef<(BatchSnapshot & { result: ExportBatchResult }) | null>(null);

  const exportable = useMemo(() => exportableMarks(marks, duration), [marks, duration]);
  const exportableIds = useMemo(() => new Set(exportable.map((mark) => mark.id)), [exportable]);

  // Revalidate the selection against the current marks and known duration:
  // deleted marks, point marks and out-of-range intervals drop out on their own.
  const selectedIds = useMemo(() => {
    const kept = validSelectedIds(rawSelectedIds, marks, duration);
    return kept.length === rawSelectedIds.size ? rawSelectedIds : new Set(kept);
  }, [rawSelectedIds, marks, duration]);
  const selectedMarks = useMemo(() => exportable.filter((mark) => selectedIds.has(mark.id)), [exportable, selectedIds]);

  const toggleSelected = useCallback((markId: string, selected: boolean) => {
    setSelectedIds((current) => {
      const next = new Set(current);
      if (selected) next.add(markId);
      else next.delete(markId);
      return next;
    });
  }, []);

  const toggleAll = useCallback((selected: boolean, allIds: string[]) => {
    setSelectedIds((current) => {
      const next = new Set(current);
      for (const id of allIds) {
        if (selected) next.add(id);
        else next.delete(id);
      }
      return next;
    });
  }, []);

  // 订阅后端进度事件：整个 hook 生命周期一次订阅，事件按 taskId 对齐当前批次。
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    void api.onExportProgress((event) => {
      if (disposed) return;
      if (!activeTaskId.current || event.taskId !== activeTaskId.current) return;
      setState((current) => {
        if (current.phase !== 'exporting' && current.phase !== 'cancelling') return current;
        const segments = current.segments.map((segment, position) => {
          if (event.segmentIndex === null || position !== event.segmentIndex) {
            // 非当前段：running 态只可能有一个，其余维持；整体收尾时统一处理。
            return segment;
          }
          if (event.status === 'cancelled') {
            return { ...segment, status: 'cancelled' as const, error: segment.error ?? '导出已取消' };
          }
          if (event.error) {
            return { ...segment, status: 'failed' as const, error: event.error };
          }
          if ((event.segmentProgress ?? 0) >= 100) {
            return { ...segment, status: 'completed' as const, percent: 100, error: null };
          }
          return { ...segment, status: 'running' as const, percent: event.segmentProgress ?? segment.percent };
        });
        return {
          ...current,
          segments,
          overallProgress: event.overallProgress,
          etaSeconds: event.etaSeconds,
        };
      });
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    }).catch(() => {
      // 订阅失败（如非 Tauri 环境降级）不阻断导出：批次结果仍会返回，
      // 只是丢失过程进度。最终态由 invoke 返回值回放。
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  /**
   * 执行一批导出（全量或重试子集共用）。调用前必须已完成目录选择与覆盖确认；
   * `snapshot` 决定后端坐标系，`selection` 为数组内下标子集（null=全部）。
   */
  const executeBatch = useCallback(
    async (
      snapshot: BatchSnapshot,
      selection: number[] | null,
      retryOf: Set<string> | null,
      gen: number,
    ) => {
      const finish = (next: Partial<ExportState>) => {
        busy.current = false;
        activeTaskId.current = null;
        if (generation.current === gen) {
          setState((current) => ({ ...current, phase: 'idle', ...next }));
        }
      };
      const token = useUpdateStore.getState().beginWork('export');
      try {
        activeTaskId.current = snapshot.taskId;
        setState((current) => {
          const baseSegments: SegmentProgress[] = snapshot.marks.map((mark, position) => {
            const inScope = selection === null || selection.includes(position);
            const previous = current.segments[position];
            if (!inScope && retryOf !== null && previous) {
              // 重试批次：不在本轮范围的段保留上一轮结果。
              return previous;
            }
            return {
              markId: mark.id,
              label: mark.label,
              status: inScope ? 'pending' : 'completed',
              percent: inScope ? 0 : 100,
              error: null,
            };
          });
          return {
            ...current,
            phase: 'exporting',
            message: null,
            error: null,
            overallProgress: 0,
            etaSeconds: null,
            segments: baseSegments,
            cancelled: false,
          };
        });

        const result = await api.exportSegments(
          snapshot.taskId,
          snapshot.videoPath,
          snapshot.marks,
          snapshot.outputDir,
          snapshot.exportMode,
          selection ?? undefined,
        );

        if (generation.current !== gen) {
          // 已被取代/卸载：静默丢弃 UI 更新，但批次快照仍更新供一致性。
          busy.current = false;
          activeTaskId.current = null;
          return;
        }

        const succeededPaths: string[] = [];
        const errors: string[] = [];
        const finalSegments: SegmentProgress[] = snapshot.marks.map((mark, position) => {
          const outcome = result.outcomes.find((item) => item.segmentIndex === position);
          const inScope = selection === null || selection.includes(position);
          if (!inScope) {
            // 非本轮范围：保留此前状态（重试场景下此前的成功结果）。
            const previous = lastBatch.current?.result.outcomes.find((item) => item.segmentIndex === position);
            if (previous?.path) {
              succeededPaths.push(previous.path);
              return { markId: mark.id, label: mark.label, status: 'completed' as const, percent: 100, error: null };
            }
            return { markId: mark.id, label: mark.label, status: 'failed' as const, percent: 0, error: previous?.error ?? '未完成' };
          }
          if (!outcome) {
            // 取消发生在该段调度之前：标记为未执行。
            return { markId: mark.id, label: mark.label, status: 'cancelled' as const, percent: 0, error: '导出已取消' };
          }
          if (outcome.error) {
            errors.push(`${outcome.label}：${outcome.error}`);
            return {
              markId: mark.id,
              label: mark.label,
              status: result.cancelled ? ('cancelled' as const) : ('failed' as const),
              percent: 0,
              error: outcome.error,
            };
          }
          if (outcome.path) succeededPaths.push(outcome.path);
          return { markId: mark.id, label: mark.label, status: 'completed' as const, percent: 100, error: null };
        });

        lastBatch.current = { ...snapshot, result };
        const failedCount = finalSegments.filter((segment) => segment.status !== 'completed').length;
        const summary = result.cancelled
          ? `导出已取消：完成 ${succeededPaths.length} 个，${failedCount} 个未导出`
          : failedCount === 0
            ? '导出完成'
            : `${failedCount} 个片段导出失败，其余 ${succeededPaths.length} 个已完成`;

        finish({
          message: failedCount === 0 && !result.cancelled ? summary : null,
          error: failedCount > 0 ? `${summary}。可对未完成片段单独重试。` : null,
          outputPaths: succeededPaths,
          overallProgress: result.cancelled ? 0 : 100,
          etaSeconds: null,
          segments: finalSegments,
          cancelled: result.cancelled,
        });
      } catch (error) {
        finish({
          message: null,
          error: `导出失败：${String(error)}`,
          outputPaths: [],
          segments: [],
          cancelled: false,
        });
      } finally {
        // Release the updater lock even if this component unmounted mid-export.
        useUpdateStore.getState().endWork(token);
      }
    },
    [],
  );

  /** 覆盖预检 → （冲突时）弹窗确认 → 执行批次。 */
  const runWithOverwriteCheck = useCallback(
    async (snapshot: BatchSnapshot, selection: number[] | null, retryOf: Set<string> | null, gen: number) => {
      let conflicts: string[] = [];
      try {
        conflicts = await api.checkExportOverwrites(snapshot.videoPath, snapshot.marks, snapshot.outputDir, selection ?? undefined);
      } catch {
        conflicts = []; // 预检失败不阻塞导出（后端 -y 行为与此前一致），但记录缺失不静默吞：见下。
      }
      if (generation.current !== gen) return;
      if (conflicts.length > 0) {
        const proceed = await new Promise<boolean>((resolvePromise) => {
          setOverwritePrompt({ conflicts, resolve: resolvePromise });
        });
        setOverwritePrompt(null);
        if (generation.current !== gen) return;
        if (!proceed) {
          busy.current = false;
          setState(IDLE_STATE);
          return;
        }
      }
      await executeBatch(snapshot, selection, retryOf, gen);
    },
    [executeBatch],
  );

  const runExport = useCallback(() => {
    if (busy.current) return;
    // Snapshot before the first await so later edits/selection changes cannot
    // mutate a request that is already being assembled.
    const snapshotMarks = marks.filter((mark) => selectedIds.has(mark.id));
    const exportMode = useAppStore.getState().settings.defaultExportMode ?? 'streamCopy';

    if (!isTauri()) {
      setState({ ...IDLE_STATE, error: '片段导出需要在 TimePin 桌面应用中运行' });
      return;
    }
    if (snapshotMarks.length === 0) {
      setState({ ...IDLE_STATE, error: '请先勾选至少一个可导出的区间' });
      return;
    }

    busy.current = true;
    const gen = ++generation.current;
    setState({ ...IDLE_STATE, phase: 'picking' });
    void (async () => {
      const failEarly = (error: string) => {
        busy.current = false;
        if (generation.current === gen) setState({ ...IDLE_STATE, error });
      };
      let dir: string | null;
      try {
        dir = await api.pickDirectory('选择导出目录');
      } catch (error) {
        failEarly(`无法打开目录选择：${String(error)}`);
        return;
      }
      if (generation.current !== gen) { busy.current = false; return; } // superseded / unmounted
      if (dir === null) {
        // Directory cancel is harmless: keep selection, no error.
        busy.current = false;
        setState((current) => (current.phase === 'picking' ? { ...current, phase: 'idle' } : current));
        return;
      }
      const snapshot: BatchSnapshot = {
        taskId: newTaskId(),
        videoPath: video.path,
        marks: snapshotMarks,
        outputDir: dir,
        exportMode,
      };
      await runWithOverwriteCheck(snapshot, null, null, gen);
    })();
  }, [marks, video.path, selectedIds, runWithOverwriteCheck]);

  /**
   * 重试未完成片段（失败 + 取消截断 + 未调度）。`markIds` 缺省重试全部
   * 未完成段；传入单个 id 即「仅重试该失败片段」。沿用上一批的输出目录、
   * 模式与 marks 数组（坐标系一致 → 同名覆盖）。
   */
  const retryFailed = useCallback(
    (markIds?: string[]) => {
      if (busy.current || !isTauri()) return;
      const batch = lastBatch.current;
      if (!batch) return;
      const incompletePositions: number[] = [];
      const retrySet = new Set<string>();
      batch.marks.forEach((mark, position) => {
        const outcome = batch.result.outcomes.find((item) => item.segmentIndex === position);
        const done = outcome?.path != null && outcome.error == null;
        if (done) return;
        if (markIds && !markIds.includes(mark.id)) return;
        incompletePositions.push(position);
        retrySet.add(mark.id);
      });
      if (incompletePositions.length === 0) return;

      busy.current = true;
      const gen = ++generation.current;
      const snapshot: BatchSnapshot = {
        taskId: newTaskId(),
        videoPath: batch.videoPath,
        marks: batch.marks,
        outputDir: batch.outputDir,
        exportMode: batch.exportMode,
      };
      setState((current) => ({ ...current, phase: 'exporting', message: null, error: null }));
      void runWithOverwriteCheck(snapshot, incompletePositions, retrySet, gen);
    },
    [runWithOverwriteCheck],
  );

  const cancelExport = useCallback(() => {
    const taskId = activeTaskId.current;
    if (!taskId || !isTauri()) return;
    setState((current) => (current.phase === 'exporting' ? { ...current, phase: 'cancelling' } : current));
    void api.cancelExport(taskId).catch(() => {
      // 取消失败（如注册表异常）时worker仍会自然结束；不阻断 UI。
    });
  }, []);

  // Invalidate any in-flight continuation on unmount / video switch，并取消
  // 后端批次——避免页面切换后 FFmpeg 在后台继续写用户已看不见的导出。
  useEffect(() => {
    return () => {
      generation.current += 1;
      const taskId = activeTaskId.current;
      if (taskId && isTauri()) {
        activeTaskId.current = null;
        void api.cancelExport(taskId).catch(() => {});
      }
    };
  }, [video.id, video.path]);

  /** 未完成（失败/取消/未调度）的片段 id —— ExportPanel 据此展示重试入口。 */
  const incompleteMarkIds = useMemo(
    () => state.segments.filter((segment) => segment.status !== 'completed').map((segment) => segment.markId),
    [state.segments],
  );

  return {
    selectedIds,
    selectedMarks,
    exportableIds,
    exportable,
    toggleSelected,
    toggleAll,
    state,
    runExport,
    cancelExport,
    retryFailed,
    incompleteMarkIds,
    overwritePrompt,
  };
}
