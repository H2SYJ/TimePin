import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, configure, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { api } from '@/lib/ipc';
import { useAppStore } from '@/stores/app';
import type { VideoInfo } from '@/types';
import { RecognitionPage } from './RecognitionPage';

// HeroUI Select 的 popover 在 jsdom 中可能保持打开并把应用树包进 aria-hidden，
// 导致 role 查询被屏蔽（选择实际已生效）；放开 hidden 节点可见性并补 Escape 关闭。
configure({ defaultHidden: true });

let sequence = 0;
let video: VideoInfo;

beforeEach(() => {
  // vi.restoreAllMocks() 会清掉 setup.ts 的 matchMedia 实现，HeroUI/framer-motion 依赖它。
  vi.spyOn(window, 'matchMedia').mockImplementation((query) => ({
    matches: false, media: query, onchange: null,
    addListener: () => {}, removeListener: () => {},
    addEventListener: () => {}, removeEventListener: () => {}, dispatchEvent: () => true,
  }) as MediaQueryList);
  sequence += 1;
  video = {
    id: `video-${sequence}`,
    name: `素材 ${sequence}.mp4`,
    path: `C:/videos/clip-${sequence}.mp4`,
    sourcePath: `C:/videos/clip-${sequence}.mp4`,
    duration: 90,
    width: 1920,
    height: 1080,
    fps: 30,
    codec: 'h264',
    fileSize: 1024,
    importedAt: '2026-01-01',
    thumbnailPath: null,
    sidecarTxtPath: null,
    sidecarCsvPath: null,
    sidecarXmlPath: null,
    tags: [],
    metadata: {},
  };
  useAppStore.setState({ videos: [video], selectedVideoId: null, page: 'recognition' });
  vi.spyOn(api, 'recognitionTemplateList').mockResolvedValue({ templates: [] });
  vi.spyOn(api, 'onRecognitionProgress').mockResolvedValue(() => {});
  vi.spyOn(api, 'recognitionPreview').mockResolvedValue({
    frameIndex: 0,
    timestamp: 5.5,
    imageBase64: 'AAAA',
    width: 1920,
    height: 1080,
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

/** 打开视频下拉并选中一项；返回后补 Escape 以免 popover 滞留遮挡可访问性查询。 */
async function pickVideo(name: string) {
  const trigger = () => screen.getByRole('button', { name: '选择视频' });
  // react-aria 的 usePress 需要完整的按下/抬起/click 序列才可靠打开
  fireEvent.mouseDown(trigger());
  fireEvent.mouseUp(trigger());
  fireEvent.click(trigger());
  // HeroUI 同时渲染隐藏的 <select>/<option> 和可见的 <li role="option">；
  // getAllByRole 会拿到两者，取 LI（真实列表项）。
  await screen.findAllByRole('option', { name });
  const li = screen
    .getAllByRole('option', { name })
    .find((el) => el.tagName === 'LI');
  if (!li) throw new Error(`找不到可见选项: ${name}`);
  fireEvent.click(li);
  fireEvent.keyDown(document.body, { key: 'Escape' });
}

describe('RecognitionPage', () => {
  it('guides to the library when no videos exist', () => {
    useAppStore.setState({ videos: [] });
    render(<RecognitionPage />);
    expect(screen.getByText('素材库为空')).toBeInTheDocument();
  });

  it('shows the recognition player after picking a library video', async () => {
    render(<RecognitionPage />);
    await pickVideo(video.name);
    await waitFor(() => {
      expect(screen.getByLabelText(`${video.name} 识别播放器`)).toBeInTheDocument();
    });
    expect(screen.getByRole('button', { name: /抓取当前帧进行框选/ })).toBeEnabled();
  });

  it('captures the current frame through recognitionPreview for ROI editing', async () => {
    render(<RecognitionPage />);
    await pickVideo(video.name);
    await screen.findByLabelText(`${video.name} 识别播放器`);

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /抓取当前帧进行框选/ }));
    });
    expect(api.recognitionPreview).toHaveBeenCalledWith(
      expect.objectContaining({
        videoPath: video.path,
        quality: 85,
      }),
    );
    await screen.findByText(/帧时间戳 5\.500s/);
  });

  it('renders the recognition panel for the selected video', async () => {
    render(<RecognitionPage />);
    await pickVideo(video.name);
    await waitFor(() => expect(api.recognitionTemplateList).toHaveBeenCalled());
    expect(screen.getByRole('tab', { name: /模板匹配/ })).toBeInTheDocument();
    expect(screen.getByRole('tab', { name: /OCR 识别/ })).toBeInTheDocument();
  });
});
