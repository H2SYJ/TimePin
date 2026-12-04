use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tauri::{AppHandle, Emitter};

use crate::core::settings::ExportMode;
use crate::core::tools::{resolve_ffmpeg, resolve_ffprobe};
use crate::formats::Mark;
use crate::ipc::{
    ExportBatchResult, ExportProgressEvent, ExportSegmentOutcome, ExportStatus, SCHEMA_VERSION,
};

/// `export://progress` 事件名。
pub const EXPORT_PROGRESS_EVENT: &str = "export://progress";

/// 单批导出任务的取消句柄。`cancel_export` 置位后 worker 在 ≤100ms 内
/// kill 当前 FFmpeg 子进程并清理残缺文件。
pub struct ExportCancel {
    flag: AtomicBool,
}

impl ExportCancel {
    pub fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
        }
    }

    pub fn request(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    fn cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

impl Default for ExportCancel {
    fn default() -> Self {
        Self::new()
    }
}

/// 向导出循环报告的进度聚合：分段百分比 → 批次总体百分比与 ETA。
///
/// 估算口径：总体进度 = (已完成段数 + 当前段百分比/100) / 总段数；
/// ETA 用批次起始至今的墙钟时间外推。流复制模式几乎瞬时完成，
/// 中间事件可能一条都没有，最终 completed 事件仍保证整体收敛到 100。
struct OverallProgress {
    total: usize,
    completed: usize,
    started_at: Instant,
}

impl OverallProgress {
    fn new(total: usize) -> Self {
        Self {
            total,
            completed: 0,
            started_at: Instant::now(),
        }
    }

    fn overall(&self, segment_fraction: f64) -> f64 {
        if self.total == 0 {
            return 100.0;
        }
        let fraction = segment_fraction.clamp(0.0, 1.0);
        ((self.completed as f64 + fraction) / self.total as f64) * 100.0
    }

    fn eta_seconds(&self, overall_percent: f64) -> Option<f64> {
        if overall_percent < 2.0 {
            return None;
        }
        let elapsed = self.started_at.elapsed().as_secs_f64();
        let remaining = elapsed * (100.0 - overall_percent) / overall_percent;
        if remaining.is_finite() && remaining >= 0.0 {
            Some(remaining)
        } else {
            None
        }
    }
}

fn emit_progress(app_handle: &AppHandle, event: ExportProgressEvent) {
    if let Err(error) = app_handle.emit(EXPORT_PROGRESS_EVENT, &event) {
        log::warn!("无法推送导出进度事件：{error}");
    }
}

fn base_progress_event(
    task_id: &str,
    total: usize,
    overall: f64,
    status: ExportStatus,
) -> ExportProgressEvent {
    ExportProgressEvent {
        schema_version: SCHEMA_VERSION.to_string(),
        task_id: task_id.to_string(),
        total,
        completed: 0,
        current_segment: None,
        segment_index: None,
        segment_progress: None,
        overall_progress: overall,
        eta_seconds: None,
        error: None,
        status,
    }
}

/// 导出视频片段（批次入口，纯同步，调用方负责放到阻塞线程）。
///
/// 一批片段导出的完整请求。文件名按 `marks` 数组原始下标生成；
/// 重试时必须复用同一数组并以 `selection` 限定子集。
pub struct ExportBatchRequest<'a> {
    pub video_path: &'a Path,
    pub marks: &'a [Mark],
    pub output_dir: &'a Path,
    pub export_mode: ExportMode,
    pub task_id: &'a str,
    pub selection: Option<&'a [usize]>,
    pub cancel: Arc<ExportCancel>,
}

/// 执行一批片段导出（纯同步，调用方负责放到阻塞线程）。
///
/// 行为约定：
/// - 逐段独立：某段失败记录进 `outcomes` 并继续下一段，不再中断整批；
/// - 取消：`cancel` 置位后 kill 当前 FFmpeg、删除当前残缺文件并停止调度后续片段；
/// - 失败的导出同样删除残缺文件，避免把截断产物误当成品；
/// - 文件名按片段在传入 `marks` 中的原始下标生成，重试子集不变名。
pub fn export_segments(
    app_handle: &AppHandle,
    batch: ExportBatchRequest<'_>,
) -> Result<ExportBatchResult, Box<dyn std::error::Error>> {
    let ExportBatchRequest {
        video_path,
        marks,
        output_dir,
        export_mode,
        task_id,
        selection,
        cancel,
    } = batch;
    let ffmpeg = resolve_ffmpeg(app_handle)
        .ok_or("未找到 FFmpeg，请在设置中配置 ffmpeg 路径或将其加入 PATH")?;

    let ffprobe = if export_mode == ExportMode::StreamCopy {
        None
    } else {
        Some(resolve_ffprobe(app_handle).ok_or(
            "帧精确导出依赖 FFprobe，请在设置中配置 ffprobe 路径，或确保 ffmpeg 所在目录包含 ffprobe",
        )?)
    };

    std::fs::create_dir_all(output_dir)?;

    let video_stem = video_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("video");

    // 决定本批导出哪些片段：默认全部，selection 时按下标子集（重试）。
    let mut jobs: Vec<(usize, &Mark)> = Vec::new();
    for (index, mark) in marks.iter().enumerate() {
        if let Some(indices) = selection {
            if !indices.contains(&index) {
                continue;
            }
        }
        let Some(end_time) = mark.end_time else {
            continue;
        };
        let start_time = mark.start_time;
        let duration = end_time - start_time;
        if !start_time.is_finite() || !end_time.is_finite() || start_time < 0.0 || duration <= 0.0 {
            continue;
        }
        jobs.push((index, mark));
    }

    let total = jobs.len();
    let mut overall = OverallProgress::new(total);
    let mut outcomes: Vec<ExportSegmentOutcome> = Vec::new();
    let ctx = ExportCtx {
        ffmpeg: &ffmpeg,
        ffprobe: ffprobe.as_deref(),
        input: video_path,
        app_handle,
        task_id,
        total,
        export_mode,
        cancel: &cancel,
    };

    emit_progress(
        app_handle,
        ExportProgressEvent {
            overall_progress: 0.0,
            ..base_progress_event(task_id, total, 0.0, ExportStatus::Running)
        },
    );

    for (index, mark) in jobs {
        if cancel.cancelled() {
            break;
        }

        // jobs 入队时已过滤，end_time 必存在；防御性跳过避免 panic 中断整批。
        let Some(end_time) = mark.end_time else {
            continue;
        };
        let output_path = output_dir.join(output_filename(video_stem, index, &mark.label));

        // 分段开始事件：current_segment 切到本段。
        emit_progress(
            app_handle,
            ExportProgressEvent {
                completed: overall.completed,
                current_segment: Some(mark.label.clone()),
                segment_index: Some(index),
                segment_progress: Some(0.0),
                overall_progress: overall.overall(0.0),
                ..base_progress_event(task_id, total, 0.0, ExportStatus::Running)
            },
        );

        let result = export_one(
            &ctx,
            mark.start_time,
            end_time,
            &output_path,
            &overall,
            index,
            &mark.label,
        );

        let cancelled = cancel.cancelled();
        match result {
            Ok(()) => {
                outcomes.push(ExportSegmentOutcome {
                    segment_index: index,
                    mark_id: mark.id.clone(),
                    label: mark.label.clone(),
                    path: Some(output_path.to_string_lossy().to_string()),
                    error: None,
                });
            }
            Err(error) => {
                // 失败与取消都删除残缺文件：截断产物不能留给用户当成品。
                remove_partial(&output_path);
                outcomes.push(ExportSegmentOutcome {
                    segment_index: index,
                    mark_id: mark.id.clone(),
                    label: mark.label.clone(),
                    path: None,
                    error: Some(error.to_string()),
                });
            }
        }

        overall.completed += 1;
        let segment_done_status = if cancelled && outcomes.last().is_some_and(|o| o.error.is_some())
        {
            ExportStatus::Cancelled
        } else {
            ExportStatus::Running
        };
        emit_progress(
            app_handle,
            ExportProgressEvent {
                completed: overall.completed,
                current_segment: Some(mark.label.clone()),
                segment_index: Some(index),
                segment_progress: if outcomes.last().is_some_and(|o| o.error.is_some()) {
                    None
                } else {
                    Some(100.0)
                },
                overall_progress: overall.overall(
                    if outcomes.last().is_some_and(|o| o.error.is_some()) {
                        0.0
                    } else {
                        1.0
                    },
                ),
                eta_seconds: overall.eta_seconds(overall.overall(1.0)),
                error: outcomes.last().and_then(|o| o.error.clone()),
                ..base_progress_event(task_id, total, 0.0, segment_done_status)
            },
        );

        if cancelled {
            break;
        }
    }

    let any_failed = outcomes.iter().any(|outcome| outcome.error.is_some());
    let was_cancelled = cancel.cancelled();
    let final_status = if was_cancelled {
        ExportStatus::Cancelled
    } else if any_failed {
        ExportStatus::Failed
    } else {
        ExportStatus::Completed
    };
    let final_overall = if was_cancelled {
        overall.overall(0.0)
    } else {
        100.0
    };
    emit_progress(
        app_handle,
        ExportProgressEvent {
            completed: overall.completed,
            overall_progress: final_overall,
            eta_seconds: if was_cancelled { None } else { Some(0.0) },
            error: if was_cancelled {
                Some("导出已取消".to_string())
            } else if any_failed {
                Some(format!(
                    "{} 个片段导出失败",
                    outcomes.iter().filter(|o| o.error.is_some()).count()
                ))
            } else {
                None
            },
            ..base_progress_event(task_id, total, final_overall, final_status)
        },
    );

    Ok(ExportBatchResult {
        schema_version: SCHEMA_VERSION.to_string(),
        task_id: task_id.to_string(),
        cancelled: was_cancelled,
        outcomes,
    })
}

fn remove_partial(path: &Path) {
    if path.exists() {
        if let Err(error) = std::fs::remove_file(path) {
            log::warn!("删除残缺导出文件失败 {}：{error}", path.display());
        }
    }
}

/// 批次级上下文：单个片段导出所共享的不可变依赖。
struct ExportCtx<'a> {
    ffmpeg: &'a Path,
    ffprobe: Option<&'a Path>,
    input: &'a Path,
    app_handle: &'a AppHandle,
    task_id: &'a str,
    total: usize,
    export_mode: ExportMode,
    cancel: &'a Arc<ExportCancel>,
}

/// 单个片段导出：流复制或帧精确，统一走 spawn + `-progress pipe:1`。
fn export_one(
    ctx: &ExportCtx<'_>,
    start: f64,
    end: f64,
    output: &Path,
    overall: &OverallProgress,
    segment_index: usize,
    label: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let input = ctx.input;
    let args = match ctx.export_mode {
        ExportMode::StreamCopy => build_stream_copy_args(input, start, end, output),
        ExportMode::FrameAccurate => {
            let probe_binary = ctx.ffprobe.ok_or("帧精确导出缺少 ffprobe")?;
            let probe = probe_source(probe_binary, input)?;
            build_reencode_args(
                input,
                start,
                end - start,
                reencode_encoder(&probe.codec_name),
                probe.has_audio,
                output,
            )
        }
    };

    let duration_us = ((end - start) * 1_000_000.0).max(1.0);
    let app = ctx.app_handle.clone();
    let task = ctx.task_id.to_string();
    let total = ctx.total;
    let segment_label = label.to_string();
    // 分段百分比 → 事件。闭包在 stdout 读取线程里调用，emit 本身是线程安全的；
    // 按值拷贝 OverallProgress 的字段（不能捕获引用：闭包需 'static）。
    let completed_before = overall.completed;
    let total_segments = overall.total;
    let started_at = overall.started_at;
    let on_fraction = move |fraction: f64| {
        let percent = (fraction * 100.0).clamp(0.0, 100.0);
        let segment_overall = OverallProgress {
            total: total_segments,
            completed: completed_before,
            started_at,
        };
        let overall_percent = segment_overall.overall(fraction);
        emit_progress(
            &app,
            ExportProgressEvent {
                completed: completed_before,
                current_segment: Some(segment_label.clone()),
                segment_index: Some(segment_index),
                segment_progress: Some(percent),
                overall_progress: overall_percent,
                eta_seconds: segment_overall.eta_seconds(overall_percent),
                ..base_progress_event(&task, total, overall_percent, ExportStatus::Running)
            },
        );
    };

    run_ffmpeg(ctx.ffmpeg, &args, duration_us, ctx.cancel, on_fraction)
}

/// spawn ffmpeg 并等待完成；`-progress pipe:1` 行流由独立线程解析，
/// worker 侧以 ≤100ms 周期响应取消。取消时 kill 子进程（跨平台
/// `Child::kill` 语义一致：立即终止、ffmpeg 不产出尾部清理）。
fn run_ffmpeg(
    ffmpeg: &Path,
    args: &[OsString],
    duration_us: f64,
    cancel: &Arc<ExportCancel>,
    on_fraction: impl Fn(f64) + Send + 'static,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut command = Command::new(ffmpeg);
    command
        .args(args)
        .arg("-nostats")
        .arg("-progress")
        .arg("pipe:1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Windows 下阻止弹出控制台窗口（tauri GUI 子进程默认隐藏，但显式更稳）。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child: Child = command
        .spawn()
        .map_err(|e| format!("无法启动 FFmpeg：{e}"))?;

    let stdout = child.stdout.take().ok_or("无法接管 FFmpeg stdout")?;
    let stderr = child.stderr.take().ok_or("无法接管 FFmpeg stderr")?;

    // stderr 会被 ffmpeg 的常规日志持续写入：若不排空，缓冲区满后 ffmpeg
    // 阻塞，表现为假死。单独线程收集（限长，错误信息通常在尾部）。
    let stderr_tail = Arc::new(Mutex::new(String::new()));
    let stderr_sink = Arc::clone(&stderr_tail);
    let stderr_thread = std::thread::spawn(move || drain_stderr(stderr, stderr_sink));

    // stdout 行解析线程：`-progress` 输出以 `progress=continue|end` 分块，
    // 块内 out_time_ms / out_time_us 给出已处理媒体时间（微秒）。
    let progress_thread = std::thread::spawn(move || {
        parse_progress_stream(stdout, duration_us, on_fraction);
    });

    let outcome = loop {
        if cancel.cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            break Err("导出已取消".into());
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break Ok(()),
            Ok(Some(_status)) => break Err(ffmpeg_error_message(&stderr_tail)),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(error) => break Err(format!("等待 FFmpeg 退出失败：{error}").into()),
        }
    };

    let _ = stderr_thread.join();
    let _ = progress_thread.join();

    outcome
}

/// 收集 stderr 尾部（限 32 KiB，防内存膨胀），供失败时拼错误信息。
fn drain_stderr(stderr: impl Read, sink: Arc<Mutex<String>>) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Ok(mut buf) = sink.lock() {
                    buf.push_str(&line);
                    const CAP: usize = 32 * 1024;
                    if buf.len() > CAP {
                        let excess = buf.len() - CAP;
                        buf.drain(..excess);
                    }
                }
            }
        }
    }
}

fn ffmpeg_error_message(stderr_tail: &Arc<Mutex<String>>) -> Box<dyn std::error::Error> {
    let tail = stderr_tail
        .lock()
        .map(|buf| {
            buf.trim()
                .lines()
                .rev()
                .take(6)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if tail.is_empty() {
        "FFmpeg 导出失败（无错误输出）".to_string().into()
    } else {
        format!("FFmpeg 导出失败：{tail}").into()
    }
}

/// 解析 `-progress pipe:1` 的 key=value 行流。`progress=continue` 块结尾
/// 触发一次进度回调，`progress=end` 收尾到 100%。ffmpeg 文档中
/// `out_time_ms` 实际是微秒（历史命名遗留），新版另有 `out_time_us`，
/// 两者取其一即可。
fn parse_progress_stream(stdout: impl Read, duration_us: f64, on_fraction: impl Fn(f64)) {
    let reader = BufReader::new(stdout);
    let mut out_time_us: Option<f64> = None;
    let mut last_reported = -1.0_f64;

    for line in reader.lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if let Some((key, value)) = line.split_once('=') {
            match key {
                "out_time_us" => {
                    out_time_us = value.parse::<f64>().ok();
                }
                "out_time_ms" => {
                    // 旧版 ffmpeg 只有 out_time_ms，单位同样是微秒。
                    if out_time_us.is_none() {
                        out_time_us = value.parse::<f64>().ok();
                    }
                }
                "progress" => {
                    match value {
                        "continue" => {
                            if let Some(us) = out_time_us {
                                let fraction = us / duration_us;
                                // 节流：百分比变化 ≥0.5 才上报，避免 UI 抖动。
                                if (fraction * 100.0 - last_reported).abs() >= 0.5 {
                                    last_reported = fraction * 100.0;
                                    on_fraction(fraction.clamp(0.0, 1.0));
                                }
                            }
                            out_time_us = None;
                        }
                        "end" if last_reported < 100.0 => on_fraction(1.0),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
}

/// 导出文件名：`{视频名}_{序号003}_{标签}.mp4`，序号为片段在传入
/// marks 数组中的原始下标 + 1——重试子集时保持一致，覆盖语义稳定。
pub(crate) fn output_filename(video_stem: &str, original_index: usize, label: &str) -> String {
    format!(
        "{}_{:03}_{}.mp4",
        video_stem,
        original_index + 1,
        sanitize_filename(label)
    )
}

/// 构建流复制 FFmpeg 参数。
///
/// 参数使用 `OsString`，避免 Windows 中文路径因 `to_str()` 失败而 panic。
fn build_stream_copy_args(input: &Path, start: f64, end: f64, output: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-y".into(),
        "-ss".into(),
        format!("{start:.3}").into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-t".into(),
        format!("{:.3}", end - start).into(),
    ];

    // 流复制：极快、无损，并且不会修改输入文件。
    args.extend([
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
    ]);

    args.push(output.as_os_str().to_os_string());
    args
}

/// 清理文件名中的非法字符
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|character| match character {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            character if character.is_control() => '_',
            character => character,
        })
        .take(50)
        .collect();

    let cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() {
        "clip".to_string()
    } else {
        cleaned
    }
}

// ---------------------------------------------------------------------------
// 帧精确导出：ffprobe 探测流参数 → 整段重编码
//
// 历史背景：此前实现过「首尾关键帧重编码 + 中间流复制 + concat demuxer
// 拼接」的三段方案，实证两轮验收均未收敛——concat demuxer 的时间轴算术
// 依赖分段 container duration，拼接点存在半帧 pts 压缩、r_frame_rate 被
// 拉偏、hevc CFR 解码帧膨胀等容器层缺陷，且行为随源内容形态变化。经评审
// 拍板（正确性优先，4 秒片段整段重编码约 1.7 秒代价可接受）整条拼接
// 路径已移除，帧精确导出统一走整段重编码，不再保留半启用的拼接分支。
// ---------------------------------------------------------------------------

/// ffprobe 探测出的源视频流参数。
#[derive(Debug, Clone)]
struct ProbeInfo {
    /// 源视频编码名（h264/hevc/vp9 …），用于选择匹配的重编码器。
    codec_name: String,
    /// 是否存在音频流。
    has_audio: bool,
}

/// 用 ffprobe 读取流参数。注意不能加 `-select_streams`：它会把音频流
/// 从 `-show_streams` 输出里一并过滤，导致 has_audio 误判丢失整条音轨
/// （验收 P0 缺陷）。
fn probe_source(ffprobe: &Path, input: &Path) -> Result<ProbeInfo, Box<dyn std::error::Error>> {
    let output = Command::new(ffprobe)
        .args([
            OsString::from("-v"),
            OsString::from("error"),
            OsString::from("-print_format"),
            OsString::from("json"),
            OsString::from("-show_streams"),
            input.as_os_str().to_os_string(),
        ])
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("FFprobe 流信息探测失败：{}", stderr.trim()).into());
    }
    parse_probe_output(&output.stdout)
}

fn parse_probe_output(streams_json: &[u8]) -> Result<ProbeInfo, Box<dyn std::error::Error>> {
    let value: serde_json::Value = serde_json::from_slice(streams_json)
        .map_err(|error| format!("FFprobe 流信息输出不是有效 JSON：{error}"))?;

    let streams = value
        .get("streams")
        .and_then(|streams| streams.as_array())
        .cloned()
        .unwrap_or_default();

    let video_stream = streams
        .iter()
        .find(|stream| stream.get("codec_type").and_then(|t| t.as_str()) == Some("video"))
        .ok_or("FFprobe 未在输入中找到视频流")?;

    let codec_name = video_stream
        .get("codec_name")
        .and_then(|name| name.as_str())
        .unwrap_or("unknown")
        .to_string();

    let has_audio = streams
        .iter()
        .any(|stream| stream.get("codec_type").and_then(|t| t.as_str()) == Some("audio"));

    Ok(ProbeInfo {
        codec_name,
        has_audio,
    })
}

/// 按源编码选择重编码器：保持与源一致的编码族，避免播放器兼容回退；
/// 未知编码按最通用的 libx264 处理。
fn reencode_encoder(codec_name: &str) -> &'static str {
    match codec_name {
        "h264" => "libx264",
        "hevc" | "h265" => "libx265",
        "mpeg4" => "mpeg4",
        "vp9" => "libvpx-vp9",
        "av1" => "libaom-av1",
        _ => "libx264",
    }
}

fn build_reencode_args(
    input: &Path,
    start: f64,
    duration: f64,
    video_encoder: &str,
    has_audio: bool,
    output: &Path,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-y".into(),
        // 输入侧 seek：快且配合重编码时解码器精确丢弃到帧边界。
        "-ss".into(),
        format!("{start:.6}").into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-t".into(),
        format!("{duration:.6}").into(),
        "-map".into(),
        "0:v:0".into(),
    ];
    if has_audio {
        args.extend(["-map".into(), "0:a:0?".into()]);
    }
    args.extend([
        "-c:v".into(),
        video_encoder.into(),
        // 质量优先但控制耗时；拼接段通常只有几秒钟。
        "-crf".into(),
        "18".into(),
    ]);
    // 速度档各编码器不互通：x264/x265/mpeg4 用 -preset，libvpx/libaom
    // 用 -cpu-used/-usage 系参数（传 -preset 会被静默忽略并回退到最慢档）。
    match video_encoder {
        "libvpx-vp9" => args.extend([
            "-deadline".into(),
            "good".into(),
            "-cpu-used".into(),
            "3".into(),
        ]),
        "libaom-av1" => args.extend(["-cpu-used".into(), "6".into()]),
        _ => args.extend(["-preset".into(), "veryfast".into()]),
    }
    args.extend([
        // 统一 8bit 420 输出与容器 timescale：产物规格稳定、播放器
        // 兼容面最广；闭 GOP 参数保留以限制 B 帧引用复杂度。
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-video_track_timescale".into(),
        "12800".into(),
    ]);
    if video_encoder == "libx264" {
        args.extend(["-x264-params".into(), "open-gop=0".into()]);
    } else if video_encoder == "libx265" {
        args.extend(["-x265-params".into(), "open-gop=0".into()]);
    }
    if has_audio {
        args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
    }
    args.extend([
        "-movflags".into(),
        "+faststart+negative_cts_offsets".into(),
        output.as_os_str().to_os_string(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn stream_copy_args_never_reencode() {
        let args =
            build_stream_copy_args(Path::new("input.mp4"), 1.0, 2.5, Path::new("output.mp4"));

        let args: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();

        assert!(args.contains(&"-c".to_string()));
        assert!(args.contains(&"copy".to_string()));
        assert!(!args.contains(&"libx264".to_string()));
    }

    #[test]
    fn sanitizes_invalid_filename_characters() {
        assert_eq!(sanitize_filename("a/b:c*?"), "a_b_c__");
        assert_eq!(sanitize_filename("   "), "clip");
    }

    #[test]
    fn output_filename_uses_original_array_index() {
        // 重试子集传入同一 marks 数组时文件名不变——覆盖语义成立的前提。
        assert_eq!(output_filename("video", 0, "开场"), "video_001_开场.mp4");
        assert_eq!(
            output_filename("video", 4, "击杀/集锦"),
            "video_005_击杀_集锦.mp4"
        );
    }

    #[test]
    fn overall_progress_weights_segment_fraction() {
        let mut overall = OverallProgress::new(4);
        assert!((overall.overall(0.0) - 0.0).abs() < 1e-9);
        assert!((overall.overall(0.5) - 12.5).abs() < 1e-9);
        overall.completed = 2;
        assert!((overall.overall(0.5) - 62.5).abs() < 1e-9);
        overall.completed = 4;
        assert!((overall.overall(0.0) - 100.0).abs() < 1e-9);
    }

    #[test]
    fn eta_is_none_when_no_progress() {
        let overall = OverallProgress::new(3);
        assert!(overall.eta_seconds(0.0).is_none());
        assert!(overall.eta_seconds(1.0).is_none());
    }

    #[test]
    fn parses_progress_blocks_and_throttles() {
        let progress_text = "\
frame=1
out_time_us=500000
progress=continue
out_time_ms=1500000
progress=continue
out_time_us=4000000
progress=end
";
        let fractions: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&fractions);
        parse_progress_stream(progress_text.as_bytes(), 4_000_000.0, move |fraction| {
            sink.lock().unwrap().push(fraction);
        });
        let values = fractions.lock().unwrap();
        // 第一块 12.5% 上报；第二块 out_time_us 已重置回退到 ms（37.5% 变化 >0.5 上报）；
        // end 块补到 100%。
        assert!(values.len() >= 2, "progress blocks should emit: {values:?}");
        assert!((values[0] - 0.125).abs() < 1e-6);
        assert_eq!(*values.last().unwrap(), 1.0);
    }

    #[test]
    fn progress_end_without_intermediate_still_completes() {
        // 流复制极快场景：可能只有 end 块，也必须收敛到 100%。
        let fractions: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&fractions);
        parse_progress_stream("progress=end\n".as_bytes(), 1_000_000.0, move |fraction| {
            sink.lock().unwrap().push(fraction);
        });
        assert_eq!(fractions.lock().unwrap().as_slice(), &[1.0]);
    }

    // ---- ffprobe 输出解析 ----

    #[test]
    fn parses_probe_output_stream_params() {
        let streams_json = br#"{
          "streams": [
            {"codec_type": "video", "codec_name": "h264"},
            {"codec_type": "audio", "codec_name": "aac"}
          ]
        }"#;
        let probe = parse_probe_output(streams_json).expect("probe");
        assert_eq!(probe.codec_name, "h264");
        assert!(probe.has_audio);
    }

    #[test]
    fn probe_parse_requires_video_stream() {
        let streams_json = br#"{"streams": [{"codec_type": "audio"}]}"#;
        assert!(parse_probe_output(streams_json).is_err());
    }

    // ---- 编码器映射 ----

    #[test]
    fn reencode_encoder_keeps_source_codec_family() {
        assert_eq!(reencode_encoder("h264"), "libx264");
        assert_eq!(reencode_encoder("hevc"), "libx265");
        assert_eq!(reencode_encoder("vp9"), "libvpx-vp9");
        assert_eq!(reencode_encoder("av1"), "libaom-av1");
        assert_eq!(reencode_encoder("prores"), "libx264");
    }

    // ---- 参数构建 ----

    #[test]
    fn reencode_args_use_input_seek_and_encode_audio_inline() {
        let args = build_reencode_args(
            Path::new("in.mp4"),
            1.5,
            2.0,
            "libx264",
            true,
            Path::new("out.mp4"),
        );
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        // -ss 必须在 -i 之前（输入侧 seek）
        let ss_index = args.iter().position(|a| a == "-ss").unwrap();
        let i_index = args.iter().position(|a| a == "-i").unwrap();
        assert!(ss_index < i_index);
        assert!(args.contains(&"libx264".to_string()));
        assert!(args.contains(&"yuv420p".to_string()));
        assert!(args.contains(&"aac".to_string()));
    }

    // ---- 集成测试：真实 ffmpeg/ffprobe 可用时执行，否则跳过 ----

    fn tools_in_path() -> Option<(PathBuf, PathBuf)> {
        let ffmpeg = which_tool("ffmpeg")?;
        let ffprobe = which_tool("ffprobe")?;
        Some((ffmpeg, ffprobe))
    }

    fn which_tool(binary: &str) -> Option<PathBuf> {
        let exe = if cfg!(windows) {
            format!("{binary}.exe")
        } else {
            binary.to_string()
        };
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(&exe))
                .find(|candidate| candidate.is_file())
        })
    }

    /// 生成贴近真实转码产物的测试视频：NTSC 分数帧率（30000/1001），
    /// 时域噪声内容 + x264 默认 B 帧/码控。
    ///
    /// 为什么不用整帧率 testsrc2 合成源：验收中发现「绿测试+坏实现」
    /// 窗口——均匀 duration 的合成源不触发帧率元数据缺陷，而真实素材
    /// 会触发。用分数帧率素材后，`r_frame_rate` 与 pts/duration 断言
    /// 才对真实缺陷有效。
    fn make_test_video(ffmpeg: &Path, output: &Path, seconds: u32) {
        let status = Command::new(ffmpeg)
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!(
                    "testsrc2=rate=30000/1001:size=320x240:duration={seconds},noise=alls=6:allf=t"
                ),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:duration={seconds}"),
                "-c:v",
                "libx264",
                "-g",
                "60",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(output)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("ffmpeg spawn");
        assert!(status.success());
    }

    /// 视频流的首个/末尾帧 pts（秒）。
    fn output_bounds(ffprobe: &Path, video: &Path) -> Option<(f64, f64, f64)> {
        let output = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_frames",
                "-select_streams",
                "v:0",
            ])
            .arg(video)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        let times: Vec<f64> = value
            .get("frames")?
            .as_array()?
            .iter()
            .filter_map(|frame| {
                frame
                    .get("pkt_pts_time")
                    .or_else(|| frame.get("pts_time"))
                    .and_then(|time| time.as_str())
                    .and_then(|time| time.parse::<f64>().ok())
            })
            .collect();
        let first = times.iter().copied().reduce(f64::min)?;
        let last = times.iter().copied().reduce(f64::max)?;
        Some((first, last, last - first))
    }

    /// 视频流 r_frame_rate 元数据字符串（如 "30000/1001"）。
    fn video_r_frame_rate(ffprobe: &Path, video: &Path) -> String {
        let probe = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=r_frame_rate",
                "-of",
                "csv=p=0",
            ])
            .arg(video)
            .output()
            .expect("ffprobe r_frame_rate");
        String::from_utf8_lossy(&probe.stdout).trim().to_string()
    }

    /// 视频包 pts 序列（按呈现排序）与 duration 序列（timescale 单位）。
    fn video_packet_timeline(ffprobe: &Path, video: &Path) -> (Vec<f64>, Vec<i64>) {
        let probe = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts,duration",
                "-of",
                "json",
            ])
            .arg(video)
            .output()
            .expect("ffprobe packets");
        let value: serde_json::Value = serde_json::from_slice(&probe.stdout).expect("json");
        let mut pts = Vec::new();
        let mut durations = Vec::new();
        for packet in value["packets"].as_array().expect("packets") {
            if let Some(p) = packet["pts"].as_i64() {
                pts.push(p as f64);
            }
            if let Some(d) = packet["duration"].as_i64() {
                durations.push(d);
            }
        }
        pts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        (pts, durations)
    }

    fn sha256(path: &Path) -> String {
        use sha2::Digest;
        let bytes = std::fs::read(path).unwrap();
        format!("{:x}", sha2::Sha256::digest(&bytes))
    }

    /// 帧精确单段导出（测试便捷封装）：走与生产一致的 export_one 路径。
    fn export_frame_accurate_one(
        ffmpeg: &Path,
        ffprobe: &Path,
        input: &Path,
        start: f64,
        end: f64,
        output: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = probe_source(ffprobe, input)?;
        let args = build_reencode_args(
            input,
            start,
            end - start,
            reencode_encoder(&probe.codec_name),
            probe.has_audio,
            output,
        );
        run_ffmpeg(
            ffmpeg,
            &args,
            (end - start) * 1_000_000.0,
            &Arc::new(ExportCancel::new()),
            |_| {},
        )
    }

    #[test]
    fn frame_accurate_export_matches_boundaries_within_one_frame() {
        let Some((ffmpeg, ffprobe)) = tools_in_path() else {
            eprintln!("skip: ffmpeg/ffprobe not in PATH");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp4");
        make_test_video(&ffmpeg, &source, 12);
        let source_hash_before = sha256(&source);
        let source_rate = video_r_frame_rate(&ffprobe, &source);
        assert_eq!(source_rate, "30000/1001", "fixture 帧率应为 NTSC");

        // 切 [3.5, 7.5]。
        let output = dir.path().join("out").join("clip.mp4");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        export_frame_accurate_one(&ffmpeg, &ffprobe, &source, 3.5, 7.5, &output).expect("export");

        // 验收1：起止误差 ≤ 1 帧。输出是独立文件，时间轴从 0 开始。
        let (first, last, _) = output_bounds(&ffprobe, &output).expect("probe output");
        let frame = 1001.0 / 30000.0;
        assert!(
            first.abs() <= frame / 2.0 + 1e-3,
            "first frame pts {first} should start at ~0"
        );
        let end_last_expected = (7.5 - 3.5) - frame;
        assert!(
            (last - end_last_expected).abs() <= frame + 1e-3,
            "end error: last pts {last} vs expected {end_last_expected}"
        );

        // 帧率元数据保真：导出必须保持源的真实帧率表达。验收 P1 中
        // concat 拼接产物被拉偏为 60/1、120/1（帧率倍增）——本断言对
        // NTSC 分数帧率素材有效（整帧率合成源不触发该缺陷）。
        assert_eq!(
            video_r_frame_rate(&ffprobe, &output),
            source_rate,
            "导出帧率元数据与源不一致"
        );

        // 包级时间轴规整：无半帧压缩、无异常间隙（P1-2 回归）。
        let (pts, durations) = video_packet_timeline(&ffprobe, &output);
        assert!(!pts.is_empty(), "导出无视频包");
        let frame_units = durations.iter().copied().min().unwrap_or(0);
        assert!(frame_units > 0, "包 duration 为零/缺失");
        let distinct: std::collections::BTreeSet<_> = durations.iter().copied().collect();
        assert!(
            distinct.len() <= 2,
            "包 duration 种类过多（{distinct:?}），时间轴不规整"
        );
        let gaps: Vec<f64> = pts.windows(2).map(|w| w[1] - w[0]).collect();
        let min_gap = gaps.iter().copied().reduce(f64::min).unwrap_or(0.0);
        let max_gap = gaps.iter().copied().reduce(f64::max).unwrap_or(0.0);
        assert!(
            min_gap >= (frame_units as f64) - 1.5 && max_gap <= (frame_units as f64) * 2.0 + 1.5,
            "pts 间隔异常（min {min_gap} max {max_gap} vs 帧长 {frame_units}）"
        );

        // 验收5：原视频哈希不变。
        assert_eq!(sha256(&source), source_hash_before);

        // 输出目录无临时文件残留。
        let leftovers: Vec<_> = std::fs::read_dir(output.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".timepin-frame-cut-")
            })
            .collect();
        assert!(leftovers.is_empty(), "temp dirs left behind: {leftovers:?}");
    }

    #[test]
    fn frame_accurate_short_segment_exports() {
        let Some((ffmpeg, ffprobe)) = tools_in_path() else {
            eprintln!("skip: ffmpeg/ffprobe not in PATH");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp4");
        make_test_video(&ffmpeg, &source, 12);

        // 验收3：切 [5.2, 5.8]（亚秒级短片段）。
        let output = dir.path().join("short.mp4");
        export_frame_accurate_one(&ffmpeg, &ffprobe, &source, 5.2, 5.8, &output).expect("export");

        let (first, last, _) = output_bounds(&ffprobe, &output).expect("probe output");
        let frame = 1001.0 / 30000.0;
        assert!(
            first.abs() <= frame / 2.0 + 1e-3,
            "first frame pts {first} should start at ~0"
        );
        let end_last_expected = (5.8 - 5.2) - frame;
        assert!(
            (last - end_last_expected).abs() <= frame + 1e-3,
            "end error: last pts {last} vs expected {end_last_expected}"
        );
    }

    #[test]
    fn frame_accurate_export_keeps_audio_in_sync() {
        let Some((ffmpeg, ffprobe)) = tools_in_path() else {
            eprintln!("skip: ffmpeg/ffprobe not in PATH");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp4");
        make_test_video(&ffmpeg, &source, 12);

        let output = dir.path().join("av.mp4");
        export_frame_accurate_one(&ffmpeg, &ffprobe, &source, 3.5, 7.5, &output).expect("export");

        // 验收2：音画不同步不可感知——校验音视频首帧 pts 偏差 < 0.5s。
        let probe = Command::new(ffprobe)
            .args(["-v", "error", "-print_format", "json", "-show_streams"])
            .arg(&output)
            .output()
            .expect("ffprobe");
        let value: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = value["streams"].as_array().unwrap();
        let audio_first = streams
            .iter()
            .find(|s| s["codec_type"].as_str() == Some("audio"))
            .and_then(|s| s["start_time"].as_str())
            .and_then(|t| t.parse::<f64>().ok());
        let video_first = streams
            .iter()
            .find(|s| s["codec_type"].as_str() == Some("video"))
            .and_then(|s| s["start_time"].as_str())
            .and_then(|t| t.parse::<f64>().ok());
        // 硬断言：音频流必须存在。此前 `if let` 允许无音轨时空洞通过，
        // 掩盖了 `-select_streams` 探测过滤掉音频流的 P0 缺陷。
        assert!(audio_first.is_some(), "导出产物缺少音频流");
        assert!(video_first.is_some(), "导出产物缺少视频流");
        if let (Some(audio), Some(video)) = (audio_first, video_first) {
            assert!(
                (audio - video).abs() < 0.5,
                "a/v start drift {} exceeds 0.5s",
                (audio - video).abs()
            );
        }
    }

    #[test]
    fn frame_accurate_export_error_cleanup_on_failure() {
        let Some((ffmpeg, ffprobe)) = tools_in_path() else {
            eprintln!("skip: ffmpeg/ffprobe not in PATH");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        // 输入不是有效视频：导出必失败。
        let garbage = dir.path().join("garbage.mp4");
        std::fs::write(&garbage, b"not a video").unwrap();

        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let output = out_dir.join("clip.mp4");
        let result = export_frame_accurate_one(&ffmpeg, &ffprobe, &garbage, 1.0, 3.0, &output);
        assert!(result.is_err());
        let leftovers: Vec<_> = std::fs::read_dir(&out_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".timepin-frame-cut-")
            })
            .collect();
        assert!(leftovers.is_empty(), "temp dirs left behind after failure");
    }

    #[test]
    fn ffmpeg_progress_events_flow_during_reencode() {
        let Some((ffmpeg, ffprobe)) = tools_in_path() else {
            eprintln!("skip: ffmpeg/ffprobe not in PATH");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp4");
        make_test_video(&ffmpeg, &source, 8);

        let probe = probe_source(&ffprobe, &source).expect("probe");
        let output = dir.path().join("clip.mp4");
        let args = build_reencode_args(
            &source,
            1.0,
            4.0,
            reencode_encoder(&probe.codec_name),
            probe.has_audio,
            &output,
        );
        let fractions: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&fractions);
        run_ffmpeg(
            &ffmpeg,
            &args,
            4.0 * 1_000_000.0,
            &Arc::new(ExportCancel::new()),
            move |f| {
                sink.lock().unwrap().push(f);
            },
        )
        .expect("reencode");
        let values = fractions.lock().unwrap();
        assert!(!values.is_empty(), "-progress pipe:1 应产生中间进度");
        assert_eq!(*values.last().unwrap(), 1.0, "结束时应达到 100%");
        // 单调不减：进度不可回退。
        assert!(
            values.windows(2).all(|w| w[1] >= w[0] - 1e-9),
            "进度必须单调不减：{values:?}"
        );
    }

    #[test]
    fn cancel_kills_ffmpeg_and_produces_error() {
        let Some((ffmpeg, ffprobe)) = tools_in_path() else {
            eprintln!("skip: ffmpeg/ffprobe not in PATH");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp4");
        make_test_video(&ffmpeg, &source, 30);

        let probe = probe_source(&ffprobe, &source).expect("probe");
        let output = dir.path().join("clip.mp4");
        let args = build_reencode_args(
            &source,
            0.0,
            25.0,
            reencode_encoder(&probe.codec_name),
            probe.has_audio,
            &output,
        );
        let cancel = Arc::new(ExportCancel::new());
        let cancel_in_worker = Arc::clone(&cancel);
        // 100ms 后置位取消——编码 25 秒素材在低端机上也远超该时长。
        let timer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            cancel_in_worker.request();
        });
        let started = Instant::now();
        let result = run_ffmpeg(&ffmpeg, &args, 25.0 * 1_000_000.0, &cancel, |_| {});
        timer.join().unwrap();
        assert!(result.is_err(), "取消后必须返回错误");
        assert!(
            result.unwrap_err().to_string().contains("取消"),
            "错误信息应说明是取消"
        );
        assert!(
            started.elapsed().as_secs() < 20,
            "取消必须快速生效而非等整段编完"
        );
    }
}
