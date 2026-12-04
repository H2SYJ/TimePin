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

    /// 注册任务：同名 task_id 已存在时拒绝（并发同批幂等）。
    fn register(&self, task_id: &str, cancel: Arc<ExportCancel>) -> Result<(), String> {
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| "导出任务注册表已损坏".to_string())?;
        if tasks.contains_key(task_id) {
            return Err(format!("导出任务 {task_id} 已在进行中"));
        }
        tasks.insert(task_id.to_string(), cancel);
        Ok(())
    }

    /// 注销任务：无论导出成功、失败、被取消还是 worker panic，
    /// 都必须执行——task_id 残留会让后续同名注册被误拒，
    /// 也会让 cancel_export 对已死任务假阳性置位（评审建议项 5）。
    fn unregister(&self, task_id: &str) {
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.remove(task_id);
        }
    }

    /// 置位取消标记；任务不存在时按幂等成功处理。
    fn cancel(&self, task_id: &str) -> Result<(), String> {
        let tasks = self
            .tasks
            .lock()
            .map_err(|_| "导出任务注册表已损坏".to_string())?;
        if let Some(cancel) = tasks.get(task_id) {
            cancel.request();
        }
        Ok(())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.tasks.lock().map(|t| t.len()).unwrap_or(0)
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
    registry.register(&request.task_id, Arc::clone(&cancel))?;

    // 导出内部是同步 spawn + 管道读取，必须 spawn_blocking
    // 以免长时间占用 tokio worker、导致 UI 失去响应。
    let worker_cancel = Arc::clone(&cancel);
    let unregister_task_id = request.task_id.clone();
    let join_result = tauri::async_runtime::spawn_blocking(move || {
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
    .await;

    // 注销必须先于 JoinError 展开：worker panic 导致 join 失败时若
    // 提前 return，task_id 会永久残留（同名重试被拒 + 取消假成功）。
    registry.unregister(&unregister_task_id);
    join_result.map_err(|e| e.to_string())?
}

/// 中途取消一批导出：置位取消标记后 worker 会在 ≤100ms 内 kill 当前
/// FFmpeg 子进程、删除当前残缺文件并停止调度后续片段。幂等：任务不
/// 存在或已结束时按成功处理（前端可放心重试取消）。
#[tauri::command]
pub async fn cancel_export(
    registry: tauri::State<'_, ExportTaskRegistry>,
    task_id: String,
) -> Result<(), String> {
    registry.cancel(&task_id)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_rejects_duplicate_task_id() {
        let registry = ExportTaskRegistry::new();
        registry
            .register("task-1", Arc::new(ExportCancel::new()))
            .unwrap();
        assert!(registry
            .register("task-1", Arc::new(ExportCancel::new()))
            .is_err());
        assert!(registry
            .register("task-2", Arc::new(ExportCancel::new()))
            .is_ok());
    }

    #[test]
    fn registry_unregister_releases_task_id() {
        let registry = ExportTaskRegistry::new();
        registry
            .register("task-1", Arc::new(ExportCancel::new()))
            .unwrap();
        registry.unregister("task-1");
        assert!(registry
            .register("task-1", Arc::new(ExportCancel::new()))
            .is_ok());
    }

    #[test]
    fn registry_cancel_is_idempotent_and_sets_flag() {
        let registry = ExportTaskRegistry::new();
        // 不存在的任务：幂等成功。
        assert!(registry.cancel("ghost").is_ok());
        let cancel = Arc::new(ExportCancel::new());
        registry.register("task-1", Arc::clone(&cancel)).unwrap();
        registry.cancel("task-1").unwrap();
        registry.cancel("task-1").unwrap();
        assert!(cancel.cancelled());
    }

    /// 模拟命令生命周期：worker panic（join Err）后注册表必须清空——
    /// 复现评审指出的 JoinError 提前 return 路径下的残留缺陷。
    #[test]
    fn worker_panic_still_unregisters() {
        let registry = ExportTaskRegistry::new();
        registry
            .register("task-1", Arc::new(ExportCancel::new()))
            .unwrap();
        let handle = std::thread::spawn(|| -> Result<(), String> {
            panic!("simulated worker panic");
        });
        let join_result = handle.join();
        // 与 export_segments 命令同序：先 unregister，再展开 join 结果。
        registry.unregister("task-1");
        assert!(join_result.is_err());
        assert_eq!(registry.len(), 0, "panic 后 task_id 不得残留");
        assert!(registry
            .register("task-1", Arc::new(ExportCancel::new()))
            .is_ok());
    }
}
