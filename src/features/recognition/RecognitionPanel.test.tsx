import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { api } from '@/lib/ipc';
import { useMarksStore } from '@/stores/marks';
import type { MarksDocument, NormalizedRect } from '@/types';
import { RecognitionPanel } from './RecognitionPanel';

const document2 = (videoId: string): MarksDocument => ({ schemaVersion: '1.0.0', videoId, marks: [] });

const roi: NormalizedRect = { x: 0.1, y: 0.2, width: 0.3, height: 0.25 };

function renderPanel(overrides: Partial<Parameters<typeof RecognitionPanel>[0]> = {}) {
  return render(
    <RecognitionPanel
      videoId="video-1"
      videoPath="C:/videos/sample.mp4"
      videoDuration={120}
      roi={null}
      roiFrameTimestamp={null}
      {...overrides}
    />,
  );
}

beforeEach(() => {
  useMarksStore.setState({ entries: {} });
  vi.spyOn(api, 'recognitionTemplateList').mockResolvedValue({ templates: ['logo', '片头'] });
  vi.spyOn(api, 'recognitionTemplateSave').mockResolvedValue({ path: 'C:/x/logo.png', name: 'logo' });
  vi.spyOn(api, 'recognitionTemplateDelete').mockResolvedValue(undefined);
  vi.spyOn(api, 'recognitionTemplateMatch').mockResolvedValue({
    matches: [
      {
        rect: { x: 0.1, y: 0.1, width: 0.1, height: 0.1 },
        confidence: 0.93,
        scale: 1,
        templateName: 'logo',
        timestamp: 42.5,
      },
    ],
  });
  vi.spyOn(api, 'recognitionOcr').mockResolvedValue({ results: [] });
  vi.spyOn(api, 'recognitionPreview').mockRejectedValue(new Error('预览失败'));
  vi.spyOn(api, 'recognitionConfigure').mockResolvedValue({ ok: true } as never);
  vi.spyOn(api, 'recognitionRoiList').mockResolvedValue({ rois: [] });
  vi.spyOn(api, 'onRecognitionProgress').mockResolvedValue(() => {});
  vi.spyOn(api, 'getMarks').mockImplementation(async (id) => document2(id));
  vi.spyOn(api, 'saveMarks').mockImplementation(async (id, marks) => ({
    schemaVersion: '1.0.0',
    videoId: id,
    marks,
  }));
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe('RecognitionPanel', () => {
  it('loads templates from recognitionTemplateList instead of the ROI list', async () => {
    renderPanel();
    await waitFor(() => expect(api.recognitionTemplateList).toHaveBeenCalled());
    expect(api.recognitionRoiList).not.toHaveBeenCalled();
  });

  it('disables saving a template without a captured ROI', () => {
    renderPanel();
    expect(screen.getByRole('button', { name: /保存为模板/ })).toBeDisabled();
  });

  it('saves the ROI as a template with the captured frame timestamp', async () => {
    renderPanel({ roi, roiFrameTimestamp: 12.5 });
    fireEvent.change(screen.getByPlaceholderText('模板名'), { target: { value: 'logo' } });
    const button = screen.getByRole('button', { name: /保存为模板/ });
    expect(button).toBeEnabled();
    await act(async () => {
      fireEvent.click(button);
    });
    expect(api.recognitionTemplateSave).toHaveBeenCalledWith({
      name: 'logo',
      videoPath: 'C:/videos/sample.mp4',
      timestamp: 12.5,
      roi,
    });
  });

  it('offers an OCR configure button that forwards recognitionConfigure params', async () => {
    renderPanel();
    fireEvent.click(screen.getByRole('tab', { name: /OCR 识别/ }));
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: '应用 OCR 配置' }));
    });
    expect(api.recognitionConfigure).toHaveBeenCalledWith({ ocr: { lang: 'ch' } });
  });

  it('runs template matching with the controlled ROI and writes results to timeline marks', async () => {
    renderPanel({ roi });
    await waitFor(() => expect(api.recognitionTemplateList).toHaveBeenCalled());

    // 选择模板（HeroUI Select：点击触发器后点选项）
    fireEvent.mouseDown(screen.getByRole('button', { name: '选择模板' }));
    fireEvent.click(await screen.findByRole('option', { name: 'logo' }));

    const matchButton = await screen.findByRole('button', { name: /开始匹配/ });
    await act(async () => {
      fireEvent.click(matchButton);
    });
    expect(api.recognitionTemplateMatch).toHaveBeenCalledWith(
      expect.objectContaining({
        videoPath: 'C:/videos/sample.mp4',
        templateName: 'logo',
        roi,
      }),
    );

    // 匹配完成后写入标注按钮可用
    const writeButton = await screen.findByRole('button', { name: /写入标注/ });
    expect(writeButton).toBeEnabled();
    await act(async () => {
      fireEvent.click(writeButton);
    });

    await waitFor(() => {
      const entry = useMarksStore.getState().entries['video-1'];
      expect(entry?.marks.length).toBe(1);
    });
    const mark = useMarksStore.getState().entries['video-1']!.marks[0]!;
    expect(mark.startTime).toBe(42.5);
    expect(mark.endTime).toBeNull();
    expect(mark.label).toBe('识别: logo');
    expect(mark.confidence).toBe(0.93);
    expect(mark.sourcePlugin).toBe('timepin-recognition');
    expect(mark.metadata).toMatchObject({ engine: 'template-match', template: 'logo' });
  });

  it('surfaces a readable error log when the OCR engine is unavailable', async () => {
    vi.spyOn(api, 'recognitionOcr').mockRejectedValue(
      new Error('OCR 引擎不可用：识别服务缺少 paddleocr / pytesseract 依赖'),
    );
    renderPanel();
    fireEvent.click(screen.getByRole('tab', { name: /OCR 识别/ }));
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: /开始识别/ }));
    });
    fireEvent.click(screen.getByRole('tab', { name: /预览调试/ }));
    await screen.findByText(/OCR 引擎不可用：识别服务缺少 paddleocr/);
  });

  it('passes the ROI selected after mount (no stale closure)', async () => {
    // 初始渲染无 ROI，框选后通过 rerender 传入——回归 react-hooks/exhaustive-deps
    // stale closure：若 run* useCallback 缺 roi 依赖，此处会以全帧（roi undefined）发出请求。
    const { rerender } = render(
      <RecognitionPanel
        videoId="video-1"
        videoPath="C:/videos/sample.mp4"
        videoDuration={120}
        roi={null}
        roiFrameTimestamp={null}
      />,
    );
    await waitFor(() => expect(api.recognitionTemplateList).toHaveBeenCalled());

    rerender(
      <RecognitionPanel
        videoId="video-1"
        videoPath="C:/videos/sample.mp4"
        videoDuration={120}
        roi={roi}
        roiFrameTimestamp={12.5}
      />,
    );

    fireEvent.mouseDown(screen.getByRole('button', { name: '选择模板' }));
    fireEvent.click(await screen.findByRole('option', { name: 'logo' }));

    const matchButton = await screen.findByRole('button', { name: /开始匹配/ });
    await act(async () => {
      fireEvent.click(matchButton);
    });
    expect(api.recognitionTemplateMatch).toHaveBeenCalledWith(
      expect.objectContaining({ roi }),
    );
  });
});
