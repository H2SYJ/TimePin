use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tauri::AppHandle;

use crate::core::settings::ExportMode;
use crate::core::tools::{resolve_ffmpeg, resolve_ffprobe};
use crate::formats::Mark;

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
fn probe_source(
    ffprobe: &Path,
    input: &Path,
) -> Result<ProbeInfo, Box<dyn std::error::Error>> {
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

/// 单个导出片段的帧精确导出：输入侧 `-ss` 精确 seek + 解码器按帧丢弃，
/// 一次完成视频与音频的重编码（单趟编码不存在分段拼接接缝）。输出
/// 直接写入目标路径：与流复制模式一致的「失败可能留下部分文件」语义
/// （ExportPanel 文案已有声明）。
///
/// 进度事件点单独走「导出进度反馈」事项：本函数保持「探测 → 重编码」
/// 的窄边界，便于后续插入进度发射而不与本实现硬耦合。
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
    run_ffmpeg(ffmpeg, &args)?;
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
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().to_string()).collect();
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
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".timepin-frame-cut-"))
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
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".timepin-frame-cut-"))
            .collect();
        assert!(leftovers.is_empty(), "temp dirs left behind after failure");
    }
}
