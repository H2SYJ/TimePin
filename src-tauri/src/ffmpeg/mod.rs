use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tauri::AppHandle;

use crate::core::settings::ExportMode;
use crate::core::tools::{resolve_ffmpeg, resolve_ffprobe};
use crate::formats::Mark;

/// 帧精确切点的误差上限：浮点 keyframe 时间与按帧对齐的
/// 边界之间允许的偏差（秒）。小于半个 GOP 内帧距即可视为命中。
const KEYFRAME_HIT_TOLERANCE: f64 = 1e-3;

/// 导出视频片段。
///
/// 流复制模式（`-c copy`）极快、无损，但切点落在关键帧上；帧精确模式
/// 对首尾 GOP 重编码、中间流复制拼接，边界误差 ≤ 1 帧。两种模式都绝不
/// 写回或修改输入视频。导出进度事件点单独走「导出进度反馈」事项，这里
/// 的各阶段拆分为独立的窄函数（探测 → 分段 → 拼接），便于后续插入进度
/// 发射而不与本实现硬耦合。
pub fn export_segments(
    app_handle: &AppHandle,
    video_path: &Path,
    marks: &[Mark],
    output_dir: &Path,
    export_mode: ExportMode,
) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let ffmpeg = resolve_ffmpeg(app_handle)
        .ok_or("未找到 FFmpeg，请在设置中配置 ffmpeg 路径或将其加入 PATH")?;

    if export_mode == ExportMode::StreamCopy {
        return export_segments_stream_copy(&ffmpeg, video_path, marks, output_dir);
    }

    let ffprobe = resolve_ffprobe(app_handle)
        .ok_or("帧精确导出依赖 FFprobe，请在设置中配置 ffprobe 路径，或确保 ffmpeg 所在目录包含 ffprobe")?;

    std::fs::create_dir_all(output_dir)?;

    let video_stem = video_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("video");

    let mut exported_paths = Vec::new();

    for (index, mark) in marks.iter().enumerate() {
        let Some(end_time) = mark.end_time else {
            continue;
        };

        let start_time = mark.start_time;
        let duration = end_time - start_time;

        if !start_time.is_finite() || !end_time.is_finite() || start_time < 0.0 || duration <= 0.0 {
            continue;
        }

        let safe_label = sanitize_filename(&mark.label);
        let output_filename = format!("{}_{:03}_{}.mp4", video_stem, index + 1, safe_label);
        let output_path = output_dir.join(output_filename);

        export_frame_accurate_one(
            &ffmpeg,
            &ffprobe,
            video_path,
            start_time,
            end_time,
            &output_path,
        )?;

        exported_paths.push(output_path);
    }

    Ok(exported_paths)
}

fn export_segments_stream_copy(
    ffmpeg: &Path,
    video_path: &Path,
    marks: &[Mark],
    output_dir: &Path,
) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    std::fs::create_dir_all(output_dir)?;

    let video_stem = video_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("video");

    let mut exported_paths = Vec::new();

    for (index, mark) in marks.iter().enumerate() {
        let Some(end_time) = mark.end_time else {
            continue;
        };

        let start_time = mark.start_time;
        let duration = end_time - start_time;

        if !start_time.is_finite() || !end_time.is_finite() || start_time < 0.0 || duration <= 0.0 {
            continue;
        }

        let safe_label = sanitize_filename(&mark.label);
        let output_filename = format!("{}_{:03}_{}.mp4", video_stem, index + 1, safe_label);
        let output_path = output_dir.join(output_filename);

        let ffmpeg_args = build_stream_copy_args(video_path, start_time, end_time, &output_path);

        run_ffmpeg(ffmpeg, &ffmpeg_args)?;

        exported_paths.push(output_path);
    }

    Ok(exported_paths)
}

/// 执行一次 ffmpeg，失败时返回其 stderr 的可读错误。
fn run_ffmpeg(ffmpeg: &Path, args: &[OsString]) -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("FFmpeg 导出失败：{}", stderr.trim()).into());
    }
    Ok(())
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
// 帧精确导出：ffprobe 探测 → 分段（首尾重编码 / 中间流复制）→ 拼接
// ---------------------------------------------------------------------------

/// ffprobe 探测出的源视频参数与关键帧时间轴。
#[derive(Debug, Clone)]
struct ProbeInfo {
    /// 视频流关键帧呈现时间（秒，升序）。
    keyframes: Vec<f64>,
    /// 源视频编码名（h264/hevc/mpeg4 …），用于选择匹配的重编码器。
    codec_name: String,
    /// 源像素格式；无法匹配时无法拼接，回退整段重编码。
    pix_fmt: String,
    /// 视频标称帧率（秒/帧），用于量化切点；未知时为 1/30。
    frame_duration: f64,
    /// 是否存在音频流。
    has_audio: bool,
}

/// 用 ffprobe 读取关键帧时间轴与流参数。`-read_intervals` 只扫目标区间，
/// 大文件上不必整段解码索引。JSON 输出缺失字段一律按"不可拼接"处理，
/// 由调用方回退整段重编码。
fn probe_source(
    ffprobe: &Path,
    input: &Path,
    start: f64,
    end: f64,
) -> Result<ProbeInfo, Box<dyn std::error::Error>> {
    // 流信息与关键帧索引分两次探测：`-select_streams v:0` 会把音频流
    // 从 `-show_streams` 输出里过滤掉，导致 has_audio 误判为 false 而
    // 丢失整条音轨（验收 P0）。流信息探测不限制流选择，成本可忽略。
    let streams_output = Command::new(ffprobe)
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
    if !streams_output.status.success() {
        let stderr = String::from_utf8_lossy(&streams_output.stderr);
        return Err(format!("FFprobe 流信息探测失败：{}", stderr.trim()).into());
    }

    let mut args: Vec<OsString> = vec![
        "-v".into(),
        "error".into(),
        "-print_format".into(),
        "json".into(),
        "-show_frames".into(),
        "-select_streams".into(),
        "v:0".into(),
        "-skip_frame".into(),
        "nokey".into(),
    ];
    if start > 0.0 {
        args.extend([
            // "start%+#duration"：从略微提前处读到文件末尾（关键帧索引很小，
            // 成本可忽略）；区间外的关键帧在解析时按范围过滤。
            "-read_intervals".into(),
            format!("{:.3}%+#999999999", start.max(0.0) - 0.1).into(),
        ]);
    }
    args.push(input.as_os_str().to_os_string());

    let frames_output = Command::new(ffprobe)
        .args(&args)
        .stdin(Stdio::null())
        .output()?;

    if !frames_output.status.success() {
        let stderr = String::from_utf8_lossy(&frames_output.stderr);
        return Err(format!("FFprobe 探测失败：{}", stderr.trim()).into());
    }

    parse_probe_output(&streams_output.stdout, &frames_output.stdout, start, end)
}

fn parse_probe_output(
    streams_json: &[u8],
    frames_json: &[u8],
    range_start: f64,
    range_end: f64,
) -> Result<ProbeInfo, Box<dyn std::error::Error>> {
    let value: serde_json::Value = serde_json::from_slice(streams_json)
        .map_err(|error| format!("FFprobe 流信息输出不是有效 JSON：{error}"))?;
    let frames_value: serde_json::Value = serde_json::from_slice(frames_json)
        .map_err(|error| format!("FFprobe 输出不是有效 JSON：{error}"))?;

    let streams = value
        .get("streams")
        .and_then(|streams| streams.as_array())
        .cloned()
        .unwrap_or_default();

    let video_stream = streams
        .iter()
        .find(|stream| stream.get("codec_type").and_then(|t| t.as_str()) == Some("video"))
        .cloned()
        .ok_or("FFprobe 未在输入中找到视频流")?;

    let codec_name = video_stream
        .get("codec_name")
        .and_then(|name| name.as_str())
        .unwrap_or("unknown")
        .to_string();
    let pix_fmt = video_stream
        .get("pix_fmt")
        .and_then(|fmt| fmt.as_str())
        .unwrap_or("unknown")
        .to_string();
    let frame_duration = parse_rate(video_stream.get("avg_frame_rate").and_then(|r| r.as_str()))
        .or_else(|| parse_rate(video_stream.get("r_frame_rate").and_then(|r| r.as_str())))
        .map(|rate| if rate > 0.0 { 1.0 / rate } else { 1.0 / 30.0 })
        .unwrap_or(1.0 / 30.0);

    let has_audio = streams
        .iter()
        .any(|stream| stream.get("codec_type").and_then(|t| t.as_str()) == Some("audio"));

    let mut keyframes = Vec::new();
    if let Some(frames) = frames_value.get("frames").and_then(|frames| frames.as_array()) {
        for frame in frames {
            let is_key = frame
                .get("key_frame")
                .and_then(|key| key.as_i64())
                .unwrap_or(0)
                == 1;
            if !is_key {
                continue;
            }
            // 优先用 pkt_pts_time（与流复制切点同一时基），缺失退回 pkt_dts_time。
            let time = frame
                .get("pkt_pts_time")
                .or_else(|| frame.get("pts_time"))
                .or_else(|| frame.get("pkt_dts_time"))
                .and_then(|time| time.as_str())
                .and_then(|time| time.parse::<f64>().ok());
            if let Some(time) = time {
                if time.is_finite() && time >= 0.0 {
                    keyframes.push(time);
                }
            }
        }
    }
    keyframes.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    keyframes.dedup();

    // 切点计算需要覆盖区间之前最近的一个关键帧，因此范围过滤放宽一帧。
    keyframes.retain(|time| *time <= range_end + frame_duration);
    let _ = range_start;

    Ok(ProbeInfo {
        keyframes,
        codec_name,
        pix_fmt,
        frame_duration,
        has_audio,
    })
}

/// 解析 ffprobe 的 "num/den" 帧率表达。
fn parse_rate(rate: Option<&str>) -> Option<f64> {
    let rate = rate?;
    let (num, den) = rate.split_once('/')?;
    let num: f64 = num.parse().ok()?;
    let den: f64 = den.parse().ok()?;
    if den == 0.0 {
        return None;
    }
    Some(num / den)
}

/// 帧精确分段方案。
#[derive(Debug, Clone, PartialEq)]
struct FrameCutPlan {
    /// 首段重编码的结束时间（= 区间内第一个关键帧）。`None` 表示 start
    /// 本身即关键帧，无需首段。
    head_end: Option<f64>,
    /// 尾段重编码的开始时间（= end 之前最后一个关键帧）。`None` 表示
    /// end 本身即关键帧，无需尾段。
    tail_start: Option<f64>,
}

/// 计算首尾关键帧切分点。切点对齐到帧边界（向帧时长取整），与重编码的
/// 帧网格一致。`epsilon` 用半帧时长容忍浮点抖动。
///
/// 返回 `None` 表示区间内没有可用于流复制的关键帧间隔（短片段），
/// 调用方应整段重编码。
fn plan_frame_cut(
    keyframes: &[f64],
    start: f64,
    end: f64,
    frame_duration: f64,
) -> Option<FrameCutPlan> {
    let epsilon = (frame_duration / 2.0).max(KEYFRAME_HIT_TOLERANCE);

    let first_inside = keyframes
        .iter()
        .copied()
        .filter(|time| *time >= start - KEYFRAME_HIT_TOLERANCE && *time < end - epsilon)
        .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let last_inside = keyframes
        .iter()
        .copied()
        .filter(|time| *time >= start - KEYFRAME_HIT_TOLERANCE && *time <= end + KEYFRAME_HIT_TOLERANCE)
        .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let (first_keyframe, last_keyframe) = match (first_inside, last_inside) {
        (Some(first), Some(last)) => (first, last),
        _ => return None,
    };

    // 中间流复制段需要 [first_keyframe, last_keyframe) 是一个非空的开区间：
    // 首段重编码覆盖 [start, first)，中间段复制 [first, last)，尾段覆盖
    // [last, end)。first == last 时中间段为空，整段重编码更省一次编码。
    if first_keyframe >= last_keyframe - epsilon {
        return None;
    }

    let start_on_keyframe = keyframes
        .iter()
        .any(|time| (*time - start).abs() <= KEYFRAME_HIT_TOLERANCE);
    let end_on_keyframe = keyframes
        .iter()
        .any(|time| (*time - end).abs() <= KEYFRAME_HIT_TOLERANCE);

    Some(FrameCutPlan {
        head_end: if start_on_keyframe {
            None
        } else {
            Some(first_keyframe)
        },
        tail_start: if end_on_keyframe {
            None
        } else {
            Some(last_keyframe)
        },
    })
}

/// 重编码的编码器与像素格式约束。拼接要求中间流复制段与首尾重编码段的
/// 编码完全一致；无法安全匹配的编码/像素格式时回退整段重编码。
#[derive(Debug, Clone, Copy, PartialEq)]
struct EncodeProfile {
    video_encoder: &'static str,
    /// 是否可拼接中间流复制段。
    concat_safe: bool,
}

fn encode_profile(codec_name: &str, pix_fmt: &str) -> EncodeProfile {
    // 像素格式必须是 8bit 4:2:0 才能与重编码输出（固定 yuv420p）拼接对齐；
    // 10bit/HDR、4:4:4 等无法无损对齐时回退整段重编码，正确性优先。
    // 像素格式未知（"unknown"）时保守允许拼接，失败会体现在拼接错误中。
    let pix_concat_safe = matches!(pix_fmt, "yuv420p" | "yuvj420p" | "unknown");

    match codec_name {
        "h264" => EncodeProfile {
            video_encoder: "libx264",
            concat_safe: pix_concat_safe,
        },
        "hevc" | "h265" => EncodeProfile {
            video_encoder: "libx265",
            concat_safe: pix_concat_safe,
        },
        "mpeg4" => EncodeProfile {
            video_encoder: "mpeg4",
            concat_safe: pix_concat_safe,
        },
        // vp9 / av1 不走三段拼接：实测 vp9 流复制段经 concat demuxer
        // 拼接后包 duration 被改写为半帧（r_frame_rate 30/1 → 60/1，
        // CFR 转码管线会复制帧），拼接点半帧 pts 压缩也无法消除，即
        // mp4 容器层无法保真。回退整段重编码，正确性优先；av1 同源理。
        "vp9" => EncodeProfile {
            video_encoder: "libvpx-vp9",
            concat_safe: false,
        },
        "av1" => EncodeProfile {
            video_encoder: "libaom-av1",
            concat_safe: false,
        },
        _ => EncodeProfile {
            video_encoder: "libx264",
            concat_safe: false,
        },
    }
}

/// 单个导出片段的帧精确导出。临时分段与拼接清单都放在输出目录旁的
/// 唯一临时目录中，无论成功失败都会清理（同一文件系统保证 rename/复制
/// 行为一致）。输出文件直接写入目标路径：与流复制模式保持一致的
/// 「失败可能留下部分文件」语义（ExportPanel 文案已有声明），但临时
/// 分段文件保证不残留。
fn export_frame_accurate_one(
    ffmpeg: &Path,
    ffprobe: &Path,
    input: &Path,
    start: f64,
    end: f64,
    output: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let probe = probe_source(ffprobe, input, start, end)?;
    let profile = encode_profile(&probe.codec_name, &probe.pix_fmt);

    let temp_dir = TempWorkDir::create(output)?;

    // 决定是"整段重编码"还是"三段拼接"。中间段流复制依赖 trim
    // bitstream filter 按 pts 精确修剪（ffmpeg 9.1 新增；9.1 以下 `-t`
    // 只按 dts 粗截会带出下一 GOP 的重复帧）。不支持时回退整段重编码：
    // 帧精确性不变，只损失流复制的速度优势。
    let plan = if profile.concat_safe && supports_trim_bsf(ffmpeg) {
        plan_frame_cut(&probe.keyframes, start, end, probe.frame_duration)
    } else {
        None
    };

    match plan {
        None => {
            // 短片段 / 编码或像素格式无法对齐：整段重编码。输入侧 -ss
            // 配合解码器精确丢弃，输出切点在帧边界上。
            let args = build_reencode_args(
                input,
                start,
                end - start,
                profile.video_encoder,
                probe.has_audio,
                output,
            );
            run_ffmpeg(ffmpeg, &args)?;
        }
        Some(plan) => {
            export_concat_segments(
                ffmpeg,
                input,
                start,
                end,
                &probe,
                profile,
                &plan,
                &temp_dir,
                output,
            )?;
        }
    }

    Ok(())
}

/// 按三段方案导出：首段/尾段重编码 + 中间段流复制 + concat 拼接。
/// 视频与音频分两条线：分段与拼接只处理视频，音频整段单独提取后
/// 在最后一步混流。原因（实证）：
///   1. 音频流参与分段会让 concat demuxer 的时间轴算术被各段 AAC
///      priming 起点偏移污染，产出包 duration 被压缩到四分之一
///      （vp9 源 r_frame_rate 30/1 → 120/1），纯视频分段则逐帧精确；
///   2. 分段 AAC 各自带 priming/编辑列表补偿，拼接点留下约 30ms
///      静音断层；整段一次编码只有一个起点，不存在接缝。
fn export_concat_segments(
    ffmpeg: &Path,
    input: &Path,
    start: f64,
    end: f64,
    probe: &ProbeInfo,
    profile: EncodeProfile,
    plan: &FrameCutPlan,
    temp_dir: &TempWorkDir,
    output: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut segment_paths: Vec<PathBuf> = Vec::new();

    let copy_start = plan.head_end.unwrap_or(start);
    let copy_end = plan.tail_start.unwrap_or(end);

    // 音频整段提取（先于分段，失败尽早暴露）。输入侧 -ss + atrim 让
    // 采样边界精确且不与视频关键帧切点对齐。
    let audio_track = if probe.has_audio {
        let track = temp_dir.path("audio.m4a");
        let args = build_audio_extract_args(input, start, end, &track);
        run_ffmpeg(ffmpeg, &args)
            .map_err(|error| format!("音频提取失败（{} – {} 秒）：{error}", start, end))?;
        Some(track)
    } else {
        None
    };

    // 首段：[start, copy_start) 重编码（纯视频）。
    if copy_start - start > probe.frame_duration / 2.0 {
        let segment = temp_dir.path(format!("seg-{:05}.mp4", segment_paths.len()));
        let args = build_reencode_args(
            input,
            start,
            copy_start - start,
            profile.video_encoder,
            false,
            &segment,
        );
        run_ffmpeg(ffmpeg, &args)
            .map_err(|error| format!("首段重编码失败（{} – {} 秒）：{error}", start, copy_start))?;
        segment_paths.push(segment);
    }

    // 中间段：[copy_start, copy_end) 流复制（纯视频）。起点是关键帧，
    // 切点精确。
    {
        let segment = temp_dir.path(format!("seg-{:05}.mp4", segment_paths.len()));
        let args = build_middle_copy_args(
            input,
            copy_start,
            copy_end - copy_start,
            probe.frame_duration,
            &segment,
        );
        run_ffmpeg(ffmpeg, &args)
            .map_err(|error| format!("中间段流复制失败（{} – {} 秒）：{error}", copy_start, copy_end))?;
        segment_paths.push(segment);
    }

    // 尾段：[copy_end, end) 重编码（纯视频）。
    if end - copy_end > probe.frame_duration / 2.0 {
        let segment = temp_dir.path(format!("seg-{:05}.mp4", segment_paths.len()));
        let args = build_reencode_args(
            input,
            copy_end,
            end - copy_end,
            profile.video_encoder,
            false,
            &segment,
        );
        run_ffmpeg(ffmpeg, &args)
            .map_err(|error| format!("尾段重编码失败（{} – {} 秒）：{error}", copy_end, end))?;
        segment_paths.push(segment);
    }

    if segment_paths.is_empty() {
        return Err("帧精确切分未能产生任何分段，请检查输入区间".into());
    }

    // concat demuxer 拼接视频轨（全程流复制，不重编码）。
    let concat_list = temp_dir.path("concat.txt");
    write_concat_list(&concat_list, &segment_paths)?;
    match &audio_track {
        None => {
            let args = build_concat_args(&concat_list, output);
            run_ffmpeg(ffmpeg, &args).map_err(|error| format!("分段拼接失败：{error}"))?;
        }
        Some(audio) => {
            // 有音频时先拼出纯视频，再与整段音轨混流。
            let video_only = temp_dir.path("video-concat.mp4");
            let args = build_concat_args(&concat_list, &video_only);
            run_ffmpeg(ffmpeg, &args).map_err(|error| format!("分段拼接失败：{error}"))?;
            let args = build_mux_args(&video_only, audio, output);
            run_ffmpeg(ffmpeg, &args).map_err(|error| format!("音视频混流失败：{error}"))?;
        }
    }

    Ok(())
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
        "libvpx-vp9" => args.extend(["-deadline".into(), "good".into(), "-cpu-used".into(), "3".into()]),
        "libaom-av1" => args.extend(["-cpu-used".into(), "6".into()]),
        _ => args.extend(["-preset".into(), "veryfast".into()]),
    }
    args.extend([
        // 与流复制中间段拼接的对齐约束：8bit 420、闭 GOP、无 B 帧
        // 引用跨段边界（BFRef 越界会造成花屏）。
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
        args.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "192k".into(),
        ]);
    }
    args.extend([
        "-movflags".into(),
        "+faststart+negative_cts_offsets".into(),
        output.as_os_str().to_os_string(),
    ]);
    args
}

/// 检测当前 ffmpeg 是否提供 trim bitstream filter（9.1+）。
/// 结果缓存：同一进程内对每个 ffmpeg 路径只探测一次。
fn supports_trim_bsf(ffmpeg: &Path) -> bool {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Option<bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(result) = *cache.lock().unwrap() {
        return result;
    }
    let supported = Command::new(ffmpeg)
        .args(["-hide_banner", "-h", "bsf=trim"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    *cache.lock().unwrap() = Some(supported);
    supported
}

fn build_middle_copy_args(
    input: &Path,
    start: f64,
    duration: f64,
    frame_duration: f64,
    output: &Path,
) -> Vec<OsString> {
    // 流复制下 `-ss`/`-t` 只按 dts/包序截断，会把 copy_end 处下一 GOP 的
    // 关键帧及其后续帧一并带出（与尾段重编码内容重复）。用 trim bitstream
    // filter 按 pts 做精确修剪：end 取段长减半帧（trim 边界为 inclusive，
    // 且 copy_end 关键帧必须排除），粗切的 `-t` 只做兜底。
    // 实证依据：ffmpeg 9.1 上 open-GOP x264 源，-t 单独使用会溢出 2+ 帧，
    // 加 trim BSF 后拼接结果 120/120 帧且内容与源逐帧一致。
    let trim_end_ms = ((duration - frame_duration / 2.0) * 1000.0).max(0.0).round() as i64;
    let args: Vec<OsString> = vec![
        "-y".into(),
        "-ss".into(),
        format!("{start:.6}").into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-t".into(),
        format!("{:.6}", duration + frame_duration).into(),
        "-map".into(),
        "0:v:0".into(),
        "-c:v".into(),
        "copy".into(),
        "-bsf:v".into(),
        format!("trim=end_type=msec_pt:end={trim_end_ms}").into(),
        "-video_track_timescale".into(),
        "12800".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-movflags".into(),
        "+faststart+negative_cts_offsets".into(),
        output.as_os_str().to_os_string(),
    ];
    args
}

/// 整段音轨提取：输入侧 -ss + atrim 重采样对齐片段边界，只编码一次，：输入侧 -ss + atrim 重采样对齐片段边界，只编码一次，
/// 避免分段 AAC priming 在拼接点产生静音断层。
fn build_audio_extract_args(input: &Path, start: f64, end: f64, output: &Path) -> Vec<OsString> {
    vec![
        "-y".into(),
        "-ss".into(),
        format!("{start:.6}").into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-t".into(),
        format!("{:.6}", end - start).into(),
        "-map".into(),
        "0:a:0".into(),
        "-vn".into(),
        "-af".into(),
        format!("atrim=0:{:.6},asetpts=PTS-STARTPTS", end - start).into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        "192k".into(),
        "-movflags".into(),
        "+faststart".into(),
        output.as_os_str().to_os_string(),
    ]
}

/// 拼接完成的纯视频与整段音轨混流。视频/音频均为流复制，不重编码。
fn build_mux_args(video: &Path, audio: &Path, output: &Path) -> Vec<OsString> {
    vec![
        "-y".into(),
        "-i".into(),
        video.as_os_str().to_os_string(),
        "-i".into(),
        audio.as_os_str().to_os_string(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "1:a:0".into(),
        "-c".into(),
        "copy".into(),
        "-video_track_timescale".into(),
        "12800".into(),
        "-movflags".into(),
        "+faststart+negative_cts_offsets".into(),
        output.as_os_str().to_os_string(),
    ]
}

/// concat demuxer 输入清单。路径中的 `\`、`'` 需要按 demuxer 规则转义。
fn write_concat_list(
    list_path: &Path,
    segments: &[PathBuf],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut content = String::new();
    for segment in segments {
        let text = segment.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
        content.push_str(&format!("file '{text}'\n"));
    }
    std::fs::write(list_path, content)?;
    Ok(())
}

fn build_concat_args(list_path: &Path, output: &Path) -> Vec<OsString> {
    vec![
        "-y".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_path.as_os_str().to_os_string(),
        "-c".into(),
        "copy".into(),
        "-video_track_timescale".into(),
        "12800".into(),
        "-movflags".into(),
        "+faststart+negative_cts_offsets".into(),
        output.as_os_str().to_os_string(),
    ]
}

/// 导出用临时工作目录：创建在输出目录旁（同一文件系统），Drop 时尽力
/// 清理，保证中途失败或强杀后不残留分段文件。
struct TempWorkDir {
    root: PathBuf,
}

impl TempWorkDir {
    fn create(output: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let parent = output
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| std::env::temp_dir());
        let unique = format!(
            ".timepin-frame-cut-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let root = parent.join(unique);
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    fn path(&self, name: impl AsRef<Path>) -> PathBuf {
        self.root.join(name)
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_copy_args_never_reencode() {
        let args = build_stream_copy_args(
            Path::new("input.mp4"),
            1.0,
            2.5,
            Path::new("output.mp4"),
        );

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

    // ---- 帧精确切分计划 ----

    #[test]
    fn plan_splits_at_keyframes_inside_range() {
        // 30fps、GOP 60：关键帧 0,2,4,6,8,10；切 [3.5, 7.5]
        let keyframes: Vec<f64> = (0..6).map(|i| i as f64 * 2.0).collect();
        let plan = plan_frame_cut(&keyframes, 3.5, 7.5, 1.0 / 30.0).expect("plan");
        assert_eq!(plan.head_end, Some(4.0));
        assert_eq!(plan.tail_start, Some(6.0));
    }

    #[test]
    fn plan_skips_head_when_start_is_keyframe() {
        let keyframes: Vec<f64> = (0..6).map(|i| i as f64 * 2.0).collect();
        let plan = plan_frame_cut(&keyframes, 4.0, 7.5, 1.0 / 30.0).expect("plan");
        assert_eq!(plan.head_end, None);
        assert_eq!(plan.tail_start, Some(6.0));
    }

    #[test]
    fn plan_skips_tail_when_end_is_keyframe() {
        let keyframes: Vec<f64> = (0..6).map(|i| i as f64 * 2.0).collect();
        let plan = plan_frame_cut(&keyframes, 3.5, 8.0, 1.0 / 30.0).expect("plan");
        assert_eq!(plan.head_end, Some(4.0));
        assert_eq!(plan.tail_start, None);
    }

    #[test]
    fn plan_returns_none_for_shorter_than_gop_interval() {
        // 关键帧 0,2,4；切 [2.5, 3.5]：区间内只有一个关键帧间隔的半边。
        let keyframes: Vec<f64> = vec![0.0, 2.0, 4.0];
        assert!(plan_frame_cut(&keyframes, 2.5, 3.5, 1.0 / 30.0).is_none());
        // 完全在 GOP 内部 [0.5, 1.5]
        assert!(plan_frame_cut(&keyframes, 0.5, 1.5, 1.0 / 30.0).is_none());
    }

    #[test]
    fn plan_handles_boundary_tolerance() {
        // ffprobe 浮点抖动：关键帧 4.0000001 应视为 4.0
        let keyframes = vec![0.0, 2.0, 4.0000001, 6.0, 8.0];
        let plan = plan_frame_cut(&keyframes, 3.5, 7.5, 1.0 / 30.0).expect("plan");
        assert!(plan.head_end.is_some());
        assert!((plan.head_end.unwrap() - 4.0000001).abs() < 1e-6);
    }

    // ---- ffprobe 输出解析 ----

    #[test]
    fn parses_probe_output_keyframes_and_stream_params() {
        // 流信息与关键帧分两次探测：frames JSON 里不含 streams（只选 v:0
        // 时 ffprobe 连 streams 一起过滤，曾导致 has_audio 误判丢失音轨）。
        let streams_json = br#"{
          "streams": [
            {"codec_type": "video", "codec_name": "h264", "pix_fmt": "yuv420p", "avg_frame_rate": "30/1"},
            {"codec_type": "audio", "codec_name": "aac"}
          ]
        }"#;
        let frames_json = br#"{
          "frames": [
            {"key_frame": 1, "pkt_pts_time": "0.000000"},
            {"key_frame": 1, "pkt_pts_time": "2.000000"},
            {"key_frame": 0, "pkt_pts_time": "3.000000"},
            {"key_frame": 1, "pts_time": "4.000000"}
          ]
        }"#;
        let probe = parse_probe_output(streams_json, frames_json, 1.0, 9.0).expect("probe");
        assert_eq!(probe.codec_name, "h264");
        assert_eq!(probe.pix_fmt, "yuv420p");
        assert!(probe.has_audio);
        assert!((probe.frame_duration - 1.0 / 30.0).abs() < 1e-9);
        assert_eq!(probe.keyframes, vec![0.0, 2.0, 4.0]);
    }

    #[test]
    fn probe_parse_requires_video_stream() {
        let streams_json = br#"{"streams": [{"codec_type": "audio"}]}"#;
        let frames_json = br#"{"frames": []}"#;
        assert!(parse_probe_output(streams_json, frames_json, 0.0, 5.0).is_err());
    }

    #[test]
    fn parses_fractional_frame_rates() {
        assert_eq!(parse_rate(Some("30000/1001")), Some(29.97002997002997));
        assert_eq!(parse_rate(Some("0/0")), None);
        assert_eq!(parse_rate(None), None);
    }

    // ---- 编码档匹配 ----

    #[test]
    fn encode_profile_matches_h264_but_not_ten_bit() {
        let profile = encode_profile("h264", "yuv420p");
        assert_eq!(profile.video_encoder, "libx264");
        assert!(profile.concat_safe);
        let ten_bit = encode_profile("h264", "yuv420p10le");
        assert!(!ten_bit.concat_safe);
        let unknown = encode_profile("prores", "yuv422p");
        assert!(!unknown.concat_safe);
    }

    // ---- 参数构建 ----

    #[test]
    fn reencode_args_use_input_seek_and_closed_gop() {
        let args = build_reencode_args(
            Path::new("in.mp4"),
            1.5,
            2.0,
            "libx264",
            true,
            Path::new("out.mp4"),
        );
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().to_string()).collect();
        // -ss 必须在 -i 之前（输入侧 seek）
        let ss_index = args.iter().position(|a| a == "-ss").unwrap();
        let i_index = args.iter().position(|a| a == "-i").unwrap();
        assert!(ss_index < i_index);
        assert!(args.contains(&"libx264".to_string()));
        assert!(args.contains(&"yuv420p".to_string()));
        assert!(args.contains(&"aac".to_string()));
        assert!(args.iter().any(|a| a.contains("open-gop=0")));
    }

    #[test]
    fn concat_list_escapes_paths() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("concat.txt");
        let segments = vec![PathBuf::from("C:\\temp\\seg-0.mp4")];
        write_concat_list(&list, &segments).unwrap();
        let content = std::fs::read_to_string(&list).unwrap();
        assert!(content.contains("file 'C:/temp/seg-0.mp4'"));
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

    /// 生成 30fps、GOP 60（每 2 秒一个关键帧）的测试视频。
    fn make_test_video(ffmpeg: &Path, output: &Path, seconds: u32) {
        let status = Command::new(ffmpeg)
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=rate=30:size=320x240:duration={seconds}"),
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

    /// 输出帧精确导出在 [start, end] 的实际媒体边界（首个/末尾视频帧 pts）。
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

    fn sha256(path: &Path) -> String {
        use sha2::Digest;
        let bytes = std::fs::read(path).unwrap();
        format!("{:x}", sha2::Sha256::digest(&bytes))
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

        // 切 [3.5, 7.5]：跨越 GOP 边界 4 和 6，触发首尾重编码 + 中间流复制。
        let output = dir.path().join("out").join("clip.mp4");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        export_frame_accurate_one(&ffmpeg, &ffprobe, &source, 3.5, 7.5, &output).expect("export");

        // 验收1：起止误差 ≤ 1 帧（1/30 秒）。输出是独立文件，时间轴从 0
        // 开始：首帧 pts ≈ 0，总时长 ≈ end - start（末帧 pts 提前一帧）。
        let (first, last, _) = output_bounds(&ffprobe, &output).expect("probe output");
        let frame = 1.0 / 30.0;
        assert!(
            first.abs() <= frame / 2.0 + 1e-3,
            "first frame pts {first} should start at ~0"
        );
        let duration = 7.5 - 3.5;
        let end_last_expected = duration - frame;
        assert!(
            (last - end_last_expected).abs() <= frame + 1e-3,
            "end error: last pts {last} vs expected {end_last_expected}"
        );

        // 帧率元数据保真回归：拼接产物的 r_frame_rate 必须是源帧率
        // 30/1。音频流参与分段曾污染 concat 时间轴算术，产出包 duration
        // 被压缩导致帧率倍增（验收 P1-1），此处硬断言防回归。
        let probe = Command::new(ffprobe)
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=r_frame_rate", "-of", "csv=p=0"])
            .arg(&output)
            .output()
            .expect("ffprobe r_frame_rate");
        let rate = String::from_utf8_lossy(&probe.stdout).trim().to_string();
        assert_eq!(rate, "30/1", "导出帧率元数据损坏：{rate}");

        // 验收5：原视频哈希不变。
        assert_eq!(sha256(&source), source_hash_before);

        // 验收4：临时文件清理——输出目录中不应有 .timepin-frame-cut-* 残留。
        let leftovers: Vec<_> = std::fs::read_dir(output.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".timepin-frame-cut-"))
            .collect();
        assert!(leftovers.is_empty(), "temp dirs left behind: {leftovers:?}");
    }

    #[test]
    fn frame_accurate_short_segment_falls_back_to_full_reencode() {
        let Some((ffmpeg, ffprobe)) = tools_in_path() else {
            eprintln!("skip: ffmpeg/ffprobe not in PATH");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp4");
        make_test_video(&ffmpeg, &source, 12);

        // 验收3：切 [5.2, 5.8]，完全在 GOP [4,6) 内部——整段重编码回退。
        let output = dir.path().join("short.mp4");
        export_frame_accurate_one(&ffmpeg, &ffprobe, &source, 5.2, 5.8, &output).expect("export");

        let (first, last, _) = output_bounds(&ffprobe, &output).expect("probe output");
        let frame = 1.0 / 30.0;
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
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_streams",
            ])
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
        // 掩盖了 `-select_streams v:0` 探测过滤掉音频流的 P0 缺陷。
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
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".timepin-frame-cut-"))
            .collect();
        assert!(leftovers.is_empty(), "temp dirs left behind after failure");
    }
}
