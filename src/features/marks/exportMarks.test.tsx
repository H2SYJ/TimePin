import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { api, isTauri } from '@/lib/ipc';
import { useAppStore } from '@/stores/app';
import { useMarksStore } from '@/stores/marks';
import { useUpdateStore } from '@/stores/updater';
import type { ExportBatchResult, ExportProgressEvent, Mark, MarksDocument, VideoInfo } from '@/types';
import { exportableMarks, isExportableInterval, validSelectedIds } from './exportMarks';
import { MarksPage } from './MarksPage';

// Wrap isTauri so tests can simulate the browser guard without touching the
// non-configurable __TAURI_INTERNALS__ property defined in test setup.
vi.mock('@/lib/ipc', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/lib/ipc')>();
  return { ...actual, isTauri: vi.fn(() => actual.isTauri()) };
});
const mockedIsTauri = vi.mocked(isTauri);

let sequence = 0;
let video: VideoInfo;
const defaults = useAppStore.getState().settings;

const document = (videoId: string, marks: Mark[] = []): MarksDocument => ({ schemaVersion: '1.0.0', videoId, marks });

const baseMark: Mark = {
  id: 'mark', startTime: 10, endTime: 20, label: '有效区间', color: null, confidence: 0.5,
  sourcePlugin: 'test', thumbnailPath: 'ev.png', metadata: { key: 'value' },
};

function point(id: string, startTime: number): Mark {
  return { ...baseMark, id, startTime, endTime: null, label: `点${id}` };
}
function interval(id: string, startTime: number, endTime: number, label = `区间${id}`): Mark {
  return { ...baseMark, id, startTime, endTime, label };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function readyPlayer(time = 0, duration = 100): HTMLVideoElement {
  const player = screen.getByLabelText(`${video.name} 标注播放器`) as HTMLVideoElement;
  Object.defineProperty(player, 'duration', { configurable: true, value: duration });
  player.currentTime = time;
  fireEvent.loadedMetadata(player);
  return player;
}

async function loaded() {
  await waitFor(() => expect(useMarksStore.getState().entries[video.id]?.loadStatus).toBe('ready'));
}

function seedMarks(marks: Mark[]) {
  vi.mocked(api.getMarks).mockResolvedValueOnce(document(video.id, marks));
}


function batchResult(taskId: string, batchMarks: Mark[], overrides: Partial<Record<number, Partial<{ path: string | null; error: string | null }>>> = {}, cancelled = false): ExportBatchResult {
  return {
    schemaVersion: '1.0.0', taskId, cancelled,
    outcomes: batchMarks.map((mark, index) => ({
      segmentIndex: index, markId: mark.id, label: mark.label,
      path: `C:/out/${mark.id}.mp4`, error: null,
      ...(overrides[index] ?? {}),
    })),
  };
}

function exportButton() {
  // The button keeps a stable aria-label while its visible text shows busy state.
  return screen.getByRole('button', { name: '导出所选区间' });
}

beforeEach(() => {
  vi.spyOn(window, 'matchMedia').mockImplementation((query) => ({
    matches: false, media: query, onchange: null,
    addListener: () => {}, removeListener: () => {},
    addEventListener: () => {}, removeEventListener: () => {}, dispatchEvent: () => true,
  }));
  sequence += 1;
  video = {
    id: `exp-video-${sequence}`, name: `导出 ${sequence}.mp4`, path: `C:/exp-${sequence}.mp4`, sourcePath: 'C:/source.mp4',
    duration: 100, width: 1920, height: 1080, fps: 30, codec: 'h264', fileSize: 100,
    importedAt: '2026-01-01', thumbnailPath: null, sidecarTxtPath: null, sidecarCsvPath: null, sidecarXmlPath: null, tags: [], metadata: {},
  };
  useAppStore.setState({ videos: [video], selectedVideoId: video.id, page: 'marks', settings: { ...defaults } });
  useMarksStore.setState({ entries: {} });
  useUpdateStore.setState({ busyWorkKinds: [], workTokens: [] });
  vi.spyOn(api, 'getMarks').mockImplementation(async (id) => document(id));
  vi.spyOn(api, 'saveMarks').mockImplementation(async (id, marks) => document(id, marks));
  vi.spyOn(api, 'pickDirectory').mockResolvedValue('C:/out');
  vi.spyOn(api, 'exportSegments').mockImplementation(async (_taskId, _videoPath, batchMarks) => ({
    schemaVersion: '1.0.0', taskId: _taskId, cancelled: false,
    outcomes: batchMarks.map((mark, index) => ({
      segmentIndex: index, markId: mark.id, label: mark.label,
      path: `C:/out/${mark.id}.mp4`, error: null,
    })),
  }));
  vi.spyOn(api, 'cancelExport').mockResolvedValue(undefined);
  vi.spyOn(api, 'checkExportOverwrites').mockResolvedValue([]);
  vi.spyOn(api, 'onExportProgress').mockResolvedValue(() => {});
});

afterEach(() => { cleanup(); vi.restoreAllMocks(); });

describe('exportMarks helpers', () => {
  it('accepts only finite nonnegative intervals strictly inside duration', () => {
    expect(isExportableInterval(interval('a', 0, 100), 100)).toBe(true);
    expect(isExportableInterval(point('p', 10), 100)).toBe(false);
    expect(isExportableInterval(interval('s', -1, 10), 100)).toBe(false);
    expect(isExportableInterval(interval('e', 10, 10), 100)).toBe(false);
    expect(isExportableInterval(interval('r', 20, 10), 100)).toBe(false);
    expect(isExportableInterval(interval('o', 10, 101), 100)).toBe(false);
    expect(isExportableInterval(interval('n', Number.NaN, 10), 100)).toBe(false);
    expect(isExportableInterval(interval('i', 0, Number.POSITIVE_INFINITY), 100)).toBe(false);
    expect(isExportableInterval(interval('z', 0, 10), 0)).toBe(false);
    expect(exportableMarks([point('p', 1), interval('a', 1, 2), interval('o', 90, 200)], 100).map((m) => m.id)).toEqual(['a']);
    expect(validSelectedIds(['a', 'p', 'x'], [interval('a', 1, 2), point('p', 1)], 100)).toEqual(['a']);
  });
});

describe('segment export panel', () => {
  it('marks points non-exportable, requires explicit selection and sends the exact payload', async () => {
    seedMarks([
      point('p1', 5),
      interval('good', 10, 20, '片段A'),
      interval('bad', 90, 120, '超长'),
      interval('zero', 30, 30, '零长'),
    ]);
    render(<MarksPage />);
    await loaded();
    const player = readyPlayer(7);

    // Time point and invalid intervals are visible but not selectable.
    const pointCheckbox = screen.getByRole('checkbox', { name: '导出 点p1' });
    const badCheckbox = screen.getByRole('checkbox', { name: '导出 超长' });
    const zeroCheckbox = screen.getByRole('checkbox', { name: '导出 零长' });
    expect(pointCheckbox).toBeDisabled();
    expect(badCheckbox).toBeDisabled();
    expect(zeroCheckbox).toBeDisabled();
    expect(screen.getByText('· 不可导出（时间点）')).toBeInTheDocument();
    expect(screen.getAllByText('· 不可导出（无效或超出时长）')).toHaveLength(2);
    expect(screen.getByText((_, el) => el?.textContent === '已选 0/1 个区间 · 流复制（-c copy） · 不重编码、不修改原视频')).toBeInTheDocument();

    // No selection → export disabled.
    expect(exportButton()).toBeDisabled();

    const checkbox = screen.getByRole('checkbox', { name: '导出 片段A' });
    // Toggling the checkbox must not seek the player.
    fireEvent.click(checkbox);
    expect(player.currentTime).toBe(7);
    expect(exportButton()).not.toBeDisabled();
    expect(screen.getByText((_, el) => el?.textContent === '已选 1/1 个区间 · 流复制（-c copy） · 不重编码、不修改原视频')).toBeInTheDocument();
    // Selection is React state only — nothing persisted.
    expect(api.saveMarks).not.toHaveBeenCalled();

    fireEvent.click(exportButton());
    await waitFor(() => expect(api.pickDirectory).toHaveBeenCalled());
    expect(api.pickDirectory).toHaveBeenCalledWith('选择导出目录');
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));
    const call = vi.mocked(api.exportSegments).mock.calls[0]!;
    expect(call[0]).toBeTruthy(); // taskId
    expect(call[1]).toBe(video.path);
    expect(call[3]).toBe('C:/out');
    expect(call[4]).toBe('streamCopy');
    expect(call[2]).toHaveLength(1);
    expect(call[2][0]).toMatchObject({ id: 'good', startTime: 10, endTime: 20, confidence: 0.5, sourcePlugin: 'test', thumbnailPath: 'ev.png', metadata: { key: 'value' } });

    // Actual returned paths shown; selection retained after success.
    expect(await screen.findByText('导出完成')).toBeInTheDocument();
    expect(screen.getByText('· C:/out/good.mp4')).toBeInTheDocument();
    expect(checkbox).toBeChecked();
  });

  it('honors a live defaultExportMode change and passes frameAccurate through to the backend', async () => {
    useAppStore.setState({ settings: { ...defaults, defaultExportMode: 'frameAccurate' } });
    seedMarks([interval('good', 10, 20)]);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 区间good' }));
    fireEvent.click(exportButton());
    // 帧精确模式后端已支持：请求应携带 frameAccurate 直达后端。
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));
    expect(vi.mocked(api.exportSegments).mock.calls[0]![4]).toBe('frameAccurate');

    act(() => { useAppStore.setState({ settings: { ...defaults, defaultExportMode: 'streamCopy' } }); });
    fireEvent.click(exportButton());
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(2));
    expect(vi.mocked(api.exportSegments).mock.calls[1]![4]).toBe('streamCopy');
  });

  it('drops deleted marks and resets stale state across video switches', async () => {
    seedMarks([interval('a', 1, 2, '第一'), interval('b', 3, 4, '第二')]);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 第一' }));
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 第二' }));
    expect(screen.getByText((_, el) => el?.textContent === '已选 2/2 个区间 · 流复制（-c copy） · 不重编码、不修改原视频')).toBeInTheDocument();
    // Deleting a selected mark removes it from the selection automatically.
    fireEvent.click(screen.getByRole('button', { name: '删除 第一' }));
    await waitFor(() => expect(screen.getByText((_, el) => el?.textContent === '已选 1/1 个区间 · 流复制（-c copy） · 不重编码、不修改原视频')).toBeInTheDocument());
    expect(api.exportSegments).not.toHaveBeenCalled();
  });

  it('treats directory cancel as harmless and keeps the selection', async () => {
    vi.mocked(api.pickDirectory).mockResolvedValueOnce(null);
    seedMarks([interval('a', 1, 2, '保留')]);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 保留' }));
    fireEvent.click(exportButton());
    await waitFor(() => expect(exportButton()).not.toBeDisabled());
    expect(api.exportSegments).not.toHaveBeenCalled();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(screen.getByRole('checkbox', { name: '导出 保留' })).toBeChecked();
    // Immediate retry works after cancel.
    fireEvent.click(exportButton());
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));
  });

  it('shows a readable export error and retries with the retained selection', async () => {
    vi.mocked(api.exportSegments).mockRejectedValueOnce(new Error('ffmpeg 退出码 1'));
    seedMarks([interval('a', 1, 2, '重试')]);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 重试' }));
    fireEvent.click(exportButton());
    expect(await screen.findByRole('alert')).toHaveTextContent(/导出失败.*ffmpeg 退出码 1/);
    expect(screen.getByRole('checkbox', { name: '导出 重试' })).toBeChecked();
    fireEvent.click(exportButton());
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(2));
    expect(await screen.findByText('导出完成')).toBeInTheDocument();
  });

  it('prevents duplicate submissions while the picker is pending and during export', async () => {
    const picker = deferred<string | null>();
    vi.mocked(api.pickDirectory).mockImplementationOnce(() => picker.promise);
    const exporting = deferred<ExportBatchResult>();
    vi.mocked(api.exportSegments).mockImplementationOnce(() => exporting.promise);
    seedMarks([interval('a', 1, 2, '锁')]);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 锁' }));
    fireEvent.click(exportButton());
    // Deferred picker: still busy, second click must not open another dialog.
    expect(screen.getAllByText('等待选择导出目录…').length).toBeGreaterThan(0);
    fireEvent.click(exportButton());
    expect(api.pickDirectory).toHaveBeenCalledTimes(1);
    await act(async () => { picker.resolve('C:/out'); });
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));
    // In-flight export: still busy, second click must not invoke again.
    expect(screen.getAllByText(/^正在导出片段…/).length).toBeGreaterThan(0);
    fireEvent.click(exportButton());
    expect(api.exportSegments).toHaveBeenCalledTimes(1);
    await act(async () => { exporting.resolve(batchResult('t1', [interval('a', 1, 2, '锁')])); });
    await waitFor(() => expect(exportButton()).not.toBeDisabled());
    expect(api.exportSegments).toHaveBeenCalledTimes(1);
  });

  it('holds the updater export token during IPC and releases it after unmount', async () => {
    const exporting = deferred<ExportBatchResult>();
    vi.mocked(api.exportSegments).mockImplementationOnce(() => exporting.promise);
    seedMarks([interval('a', 1, 2, '令牌')]);
    const view = render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 令牌' }));
    fireEvent.click(exportButton());
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));
    // Token taken before the real IPC and held while export runs.
    expect(useUpdateStore.getState().busyWorkKinds).toContain('export');
    view.unmount();
    await act(async () => { exporting.resolve(batchResult('t1', [interval('a', 1, 2, '令牌')])); });
    // Released even though the component is gone.
    expect(useUpdateStore.getState().busyWorkKinds).not.toContain('export');
    expect(useUpdateStore.getState().workTokens).toHaveLength(0);
  });

  it('suppresses stale export completion after switching to another video', async () => {
    const exporting = deferred<ExportBatchResult>();
    vi.mocked(api.exportSegments).mockImplementationOnce(() => exporting.promise);
    seedMarks([interval('a', 1, 2, '旧视频区间')]);
    const second: VideoInfo = { ...video, id: `${video.id}-b`, name: '新视频.mp4', path: 'C:/new.mp4' };
    useAppStore.setState({ videos: [video, second] });
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 旧视频区间' }));
    fireEvent.click(exportButton());
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));

    // Switch video mid-export: workspace remounts, old success must not surface.
    act(() => { useAppStore.getState().selectVideo(second.id); });
    video = second;
    await loaded();
    readyPlayer();
    await act(async () => { exporting.resolve(batchResult('t1', [interval('a', 1, 2, '旧视频区间')])); });
    expect(screen.queryByText('导出完成')).not.toBeInTheDocument();
    expect(screen.queryByText('· C:/out/old.mp4')).not.toBeInTheDocument();
    expect(useUpdateStore.getState().busyWorkKinds).not.toContain('export');
    // New video's export button reflects its own (empty) selection.
    expect(screen.getByText((_, el) => el?.textContent?.startsWith('已选 0/0 个区间') ?? false)).toBeInTheDocument();
  });

  it('blocks browser-only export with an explicit message and no IPC', async () => {
    mockedIsTauri.mockReturnValue(false);
    seedMarks([interval('a', 1, 2, '浏览器')]);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 浏览器' }));
    fireEvent.click(exportButton());
    expect(await screen.findByRole('alert')).toHaveTextContent(/需要在 TimePin 桌面应用中运行/);
    expect(api.exportSegments).not.toHaveBeenCalled();
    expect(api.pickDirectory).not.toHaveBeenCalled();
  });

  it('renders live per-segment progress from export events and ignores foreign task ids', async () => {
    let handler: ((event: ExportProgressEvent) => void) | null = null;
    vi.mocked(api.onExportProgress).mockImplementation(async (fn) => { handler = fn; return () => {}; });
    const exporting = deferred<ExportBatchResult>();
    vi.mocked(api.exportSegments).mockImplementationOnce(() => exporting.promise);
    seedMarks([interval('a', 1, 2, '第一段'), interval('b', 3, 4, '第二段')]);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 第一段' }));
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 第二段' }));
    fireEvent.click(exportButton());
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));
    const taskId = vi.mocked(api.exportSegments).mock.calls[0]![0];
    expect(handler).toBeTruthy();

    // Foreign task id must not move the UI (acceptance: no cross-talk).
    act(() => {
      handler!({ schemaVersion: '1.0.0', taskId: 'other-task', total: 2, completed: 0, currentSegment: 'x', segmentIndex: 0, segmentProgress: 90, overallProgress: 45, etaSeconds: 5, status: 'running', error: null });
    });
    expect(screen.getByRole('progressbar', { name: '总体导出进度' })).toHaveAttribute('aria-valuenow', '0');

    act(() => {
      handler!({ schemaVersion: '1.0.0', taskId, total: 2, completed: 0, currentSegment: '第一段', segmentIndex: 0, segmentProgress: 50, overallProgress: 25, etaSeconds: 12, status: 'running', error: null });
    });
    expect(screen.getByRole('progressbar', { name: '总体导出进度' })).toHaveAttribute('aria-valuenow', '25');
    expect(screen.getByRole('progressbar', { name: '片段 第一段 进度' })).toHaveAttribute('aria-valuenow', '50');
    expect(screen.getByText(/约剩余 12 秒/)).toBeInTheDocument();

    await act(async () => {
      exporting.resolve(batchResult(taskId, [interval('a', 1, 2, '第一段'), interval('b', 3, 4, '第二段')]));
    });
    expect(await screen.findByText('导出完成')).toBeInTheDocument();
  });

  it('cancel kills the backend task and reports the cancelled batch honestly', async () => {
    const exporting = deferred<ExportBatchResult>();
    vi.mocked(api.exportSegments).mockImplementationOnce(() => exporting.promise);
    seedMarks([interval('a', 1, 2, '前段'), interval('b', 3, 4, '后段')]);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 前段' }));
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 后段' }));
    fireEvent.click(exportButton());
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));
    const taskId = vi.mocked(api.exportSegments).mock.calls[0]![0];

    fireEvent.click(screen.getByRole('button', { name: '取消导出' }));
    expect(api.cancelExport).toHaveBeenCalledWith(taskId);
    // 取消后按钮进入 cancelling 态，不可重复触发。
    expect(screen.getByRole('button', { name: '取消导出' })).toBeDisabled();

    const batchMarks = [interval('a', 1, 2, '前段'), interval('b', 3, 4, '后段')];
    await act(async () => {
      exporting.resolve(batchResult(taskId, batchMarks, { 1: { path: null, error: '导出已取消' } }, true));
    });
expect(await screen.findByText(/导出已取消：完成 1 个，1 个未导出/)).toBeInTheDocument();
expect(screen.getByRole('button', { name: '重试未完成（1）' })).toBeInTheDocument();
  });

  it('retries only incomplete segments with the original array indices and filenames', async () => {
    const batchMarks = [interval('a', 1, 2, '好段'), interval('b', 3, 4, '坏段')];
    vi.mocked(api.exportSegments).mockImplementationOnce(async (taskId) =>
      batchResult(taskId, batchMarks, { 1: { path: null, error: '编码失败' } }));
    seedMarks(batchMarks);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 好段' }));
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 坏段' }));
    fireEvent.click(exportButton());
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));
    expect(await screen.findByRole('alert')).toHaveTextContent(/1 个片段导出失败/);

    fireEvent.click(screen.getByRole('button', { name: '重试未完成（1）' }));
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(2));
    const retryCall = vi.mocked(api.exportSegments).mock.calls[1]!;
    // 同一 marks 数组（坐标系不变）+ 原数组下标 selection → 文件名与首批一致。
    expect(retryCall[2]).toHaveLength(2);
    expect(retryCall[5]).toEqual([1]);
    expect(await screen.findByText('导出完成')).toBeInTheDocument();
  });

  it('overwrite conflicts pause export behind a confirm dialog; declining aborts cleanly', async () => {
    vi.mocked(api.checkExportOverwrites).mockResolvedValue(['video_001_好段.mp4']);
    seedMarks([interval('a', 1, 2, '好段')]);
    render(<MarksPage />);
    await loaded();
    readyPlayer();
    fireEvent.click(screen.getByRole('checkbox', { name: '导出 好段' }));
    fireEvent.click(exportButton());
await waitFor(() => expect(screen.getByText(/video_001_好段\.mp4/)).toBeInTheDocument());
    expect(api.exportSegments).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole('button', { name: '放弃导出' }));
    await waitFor(() => expect(screen.queryByText(/video_001_好段\.mp4/)).not.toBeInTheDocument());
    expect(api.exportSegments).not.toHaveBeenCalled();
    expect(exportButton()).not.toBeDisabled();

    // 重新导出并确认覆盖 → 真正发起请求。
    fireEvent.click(exportButton());
    await waitFor(() => expect(screen.getByRole('button', { name: '覆盖并继续' })).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: '覆盖并继续' }));
    await waitFor(() => expect(api.exportSegments).toHaveBeenCalledTimes(1));
  });
});

