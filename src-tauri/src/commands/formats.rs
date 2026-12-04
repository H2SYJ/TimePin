use crate::ffmpeg::ExportCancel;
use crate::formats::Mark;
use crate::ipc::ExportBatchResult;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::AppHandle;

/// 进行中导出任务的注册表：task_id → 取消句柄。
/// `export_segments` 开始时注册、结束（无论成败）时注销；
/// `cancel_export` 只做置位，真正的 kill 与残缺清理由 worker 执行。
pub struct ExportTaskRegistry {
    tasks: Mutex<HashMap<String, Arc<ExportCancel>>>,
}

impl ExportTaskRegistry {
    pub fn new() -> Self {
        Self {
            tasks: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for ExportTaskRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[tauri::command]
pub async fn generate_txt_chapters(
    marks: Vec<Mark>,
    video_duration: f64,
) -> Result<String, String> {
    crate::formats::generate_txt_chapters(&marks, video_duration).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn generate_csv_markers(marks: Vec<Mark>, video_duration: f64) -> Result<String, String> {
    crate::formats::generate_csv_markers(&marks, video_duration).map_err(|e| e.to_string())
}

/// 一批片段导出请求（camelCase 序列化）。`selection` 为 `marks` 数组
/// 内下标子集：仅重试部分片段时保持文件名不变（同名覆盖语义）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSegmentsRequest {
    pub task_id: String,
    pub video_path: PathBuf,
    pub marks: Vec<Mark>,
    pub output_dir: PathBuf,
    pub export_mode: crate::core::settings::ExportMode,
    pub selection: Option<Vec<usize>>,
}

#[tauri::command]
pub async fn export_segments(
    app_handle: AppHandle,
    registry: tauri::State<'_, ExportTaskRegistry>,
    request: ExportSegmentsRequest,
) -> Result<ExportBatchResult, String> {
    let cancel = Arc::new(ExportCancel::new());
    {
        let mut tasks = registry
            .tasks
            .lock()
            .map_err(|_| "导出任务注册表已损坏".to_string())?;
        if tasks.contains_key(&request.task_id) {
            return Err(format!("导出任务 {} 已在进行中", request.task_id));
        }
        tasks.insert(request.task_id.clone(), Arc::clone(&cancel));
    }

    // 导出内部是同步 spawn + 管道读取，必须 spawn_blocking
    // 以免长时间占用 tokio worker、导致 UI 失去响应。
    let worker_cancel = Arc::clone(&cancel);
    let unregister_task_id = request.task_id.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        crate::ffmpeg::export_segments(
            &app_handle,
            crate::ffmpeg::ExportBatchRequest {
                video_path: &request.video_path,
                marks: &request.marks,
                output_dir: &request.output_dir,
                export_mode: request.export_mode,
                task_id: &request.task_id,
                selection: request.selection.as_deref(),
                cancel: worker_cancel,
            },
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?;

    // 无论成败都必须注销任务，否则 task_id 残留会导致后续取消幂等语义失效。
    if let Ok(mut tasks) = registry.tasks.lock() {
        tasks.remove(&unregister_task_id);
    }
    result
}

/// 中途取消一批导出：置位取消标记后 worker 会在 ≤100ms 内 kill 当前
/// FFmpeg 子进程、删除当前残缺文件并停止调度后续片段。幂等：任务不
/// 存在或已结束时按成功处理（前端可放心重试取消）。
#[tauri::command]
pub async fn cancel_export(
    registry: tauri::State<'_, ExportTaskRegistry>,
    task_id: String,
) -> Result<(), String> {
    let tasks = registry
        .tasks
        .lock()
        .map_err(|_| "导出任务注册表已损坏".to_string())?;
    if let Some(cancel) = tasks.get(&task_id) {
        cancel.request();
    }
    Ok(())
}

/// 预检导出将覆盖的同名文件（`-y` 静默覆盖前给前端一次提示机会）。
/// 文件名规则与导出入口完全一致：按片段在传入 marks 数组中的原始
/// 下标生成。
#[tauri::command]
pub async fn check_export_overwrites(
    video_path: PathBuf,
    marks: Vec<Mark>,
    output_dir: PathBuf,
    selection: Option<Vec<usize>>,
) -> Result<Vec<String>, String> {
    let video_stem = video_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("video");

    let mut conflicts: Vec<String> = Vec::new();
    for (index, mark) in marks.iter().enumerate() {
        if let Some(indices) = &selection {
            if !indices.contains(&index) {
                continue;
            }
        }
        let Some(end_time) = mark.end_time else {
            continue;
        };
        let duration = end_time - mark.start_time;
        if !mark.start_time.is_finite()
            || !end_time.is_finite()
            || mark.start_time < 0.0
            || duration <= 0.0
        {
            continue;
        }
        let filename = crate::ffmpeg::output_filename(video_stem, index, &mark.label);
        let candidate = output_dir.join(filename);
        if candidate.exists() {
            conflicts.push(candidate.to_string_lossy().to_string());
        }
    }
    Ok(conflicts)
}
