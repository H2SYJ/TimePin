import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Film, Focus, Loader2 } from 'lucide-react';
import { Button, Card, Label, Select, SelectItem } from '@/components/ui';
import { api, fileSrc } from '@/lib/ipc';
import { useAppStore } from '@/stores/app';
import type { NormalizedRect, PreviewFrame } from '@/types';
import { RoiSelector } from './RoiSelector';
import { RecognitionPanel } from './RecognitionPanel';

/**
 * 识别页：独立导航页，从素材库选择视频后接入识别面板。
 *
 * 布局：左侧为视频播放器 + 抓帧 ROI 编辑区，右侧为识别配置/运行面板。
 * 抓帧经 `recognitionPreview` 生成 JPEG（保证与识别侧看到同一帧），
 * ROI 与抓帧时间戳交给面板用于运行识别与「保存为模板」。
 */
export function RecognitionPage() {
  const videos = useAppStore((state) => state.videos);
  const [videoId, setVideoId] = useState<string>('');
  const player = useRef<HTMLVideoElement>(null);
  const [currentTime, setCurrentTime] = useState(0);

  const [roiFrame, setRoiFrame] = useState<PreviewFrame | null>(null);
  const [roi, setRoi] = useState<NormalizedRect | null>(null);
  const [capturing, setCapturing] = useState(false);
  const [captureError, setCaptureError] = useState<string | null>(null);

  const video = useMemo(
    () => videos.find((v) => v.id === videoId) ?? null,
    [videos, videoId],
  );

  // 切换视频后重置 ROI 状态（跨视频的 ROI 没有可比性，坐标虽归一化但语义已变）。
  useEffect(() => {
    setRoi(null);
    setRoiFrame(null);
    setCaptureError(null);
    setCurrentTime(0);
  }, [videoId]);

  const captureFrame = useCallback(async () => {
    if (!video) return;
    const time = player.current?.currentTime;
    const timestamp = time !== undefined && Number.isFinite(time) && time >= 0 ? time : 0;
    setCapturing(true);
    setCaptureError(null);
    try {
      const frame = await api.recognitionPreview({
        taskId: `capture-${Date.now()}`,
        videoPath: video.path,
        timestamp,
        quality: 85,
      });
      setRoiFrame(frame);
    } catch (error) {
      setCaptureError(error instanceof Error ? error.message : String(error));
    } finally {
      setCapturing(false);
    }
  }, [video]);

  if (videos.length === 0) {
    return (
      <main className="scrollbar-thin min-h-0 flex-1 overflow-y-auto p-4 lg:p-8">
        <Card className="p-8 text-center text-default-400">
          <Film className="mx-auto mb-3 h-12 w-12 opacity-30" />
          <p className="text-sm">素材库为空</p>
          <p className="mt-1 text-xs">请先在「素材库」页导入视频，再回到本页进行识别</p>
        </Card>
      </main>
    );
  }

  return (
    <main className="scrollbar-thin min-h-0 flex-1 overflow-y-auto p-4 lg:p-8">
      <div className="grid min-w-0 gap-6 xl:grid-cols-[minmax(0,1fr)_minmax(380px,440px)]">
        <section aria-label="视频与 ROI" className="min-w-0 space-y-4">
          <div className="space-y-1">
            <Label>选择视频</Label>
            <Select
              aria-label="选择视频"
              selectedKeys={videoId ? [videoId] : []}
              onSelectionChange={(keys) => {
                const val = Array.from(keys)[0];
                setVideoId(typeof val === 'string' ? val : String(val ?? ''));
              }}
            >
              {videos.map((v) => (
                <SelectItem key={v.id} textValue={v.name}>
                  {v.name}
                </SelectItem>
              ))}
            </Select>
          </div>

          {video ? (
            <>
              <Card className="overflow-hidden rounded-2xl border-divider bg-default-50/50 p-3">
                <video
                  ref={player}
                  src={fileSrc(video.path)}
                  aria-label={`${video.name} 识别播放器`}
                  controls
                  preload="metadata"
                  className="aspect-video max-h-[45vh] w-full rounded-xl bg-default-100"
                  onTimeUpdate={() => {
                    const t = player.current?.currentTime;
                    if (t !== undefined && Number.isFinite(t)) setCurrentTime(t);
                  }}
                />
              </Card>

              <Card className="p-3">
                <div className="flex flex-wrap items-center gap-3">
                  <Button
                    variant="secondary"
                    onPress={() => {
                      player.current?.pause();
                      void captureFrame();
                    }}
                    isDisabled={capturing}
                  >
                    {capturing ? (
                      <>
                        <Loader2 className="mr-1 h-4 w-4 animate-spin" />
                        正在抓取…
                      </>
                    ) : (
                      <>
                        <Focus className="mr-1 h-4 w-4" />
                        抓取当前帧进行框选
                      </>
                    )}
                  </Button>
                  <p className="text-xs text-default-400">
                    暂停到目标画面后抓取，随后在下方拖拽框选 ROI；框选结果用于识别与模板保存
                  </p>
                </div>
                {captureError ? (
                  <p role="alert" className="mt-2 text-sm text-danger">
                    抓帧失败：{captureError}
                  </p>
                ) : null}
                {roiFrame ? (
                  <div className="mt-3">
                    <RoiSelector
                      imageSrc={`data:image/jpeg;base64,${roiFrame.imageBase64}`}
                      naturalWidth={roiFrame.width}
                      naturalHeight={roiFrame.height}
                      roi={roi ?? undefined}
                      onRoiChange={setRoi}
                      editable
                      maxWidth={760}
                    />
                    <p className="mt-2 text-xs text-default-400">
                      帧时间戳 {roiFrame.timestamp.toFixed(3)}s
                      {roi
                        ? ` · ROI (${roi.x.toFixed(3)}, ${roi.y.toFixed(3)}) ${(roi.width * 100).toFixed(1)}%×${(roi.height * 100).toFixed(1)}%`
                        : ' · 尚未框选 ROI（不框选则对全画面识别）'}
                    </p>
                  </div>
                ) : null}
              </Card>
            </>
          ) : (
            <Card className="p-8 text-center text-default-400">
              <Film className="mx-auto mb-3 h-12 w-12 opacity-30" />
              <p className="text-sm">请选择要识别的视频</p>
              <p className="mt-1 text-xs">列表来自素材库（共 {videos.length} 个）</p>
            </Card>
          )}
        </section>

        <section aria-label="识别配置" className="min-w-0">
          {video ? (
            <RecognitionPanel
              videoId={video.id}
              videoPath={video.path}
              videoDuration={video.duration || currentTime || 0}
              roi={roi}
              roiFrameTimestamp={roiFrame?.timestamp ?? null}
            />
          ) : (
            <Card className="p-8 text-center text-default-400">
              <p className="text-sm">选择视频后在此配置并运行识别</p>
            </Card>
          )}
        </section>
      </div>
    </main>
  );
}
