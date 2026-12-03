use crate::plugins::manifest::PluginManifest;
use crate::plugins::recognition::{
    ConfigureParams, DetectParams, OcrParams, PreviewParams, RecognitionError,
    RecognitionNotification, RecognitionProcess, RoiListResponse, RoiLoadParams, RoiLoadResponse,
    RoiSaveParams, RoiSaveResponse, TemplateDeleteParams, TemplateListResponse, TemplateMatchParams,
    TemplateMatchResponse, TemplateSaveParams, TemplateSaveResponse,
};
use crate::plugins::{manifest::PluginRuntime, python_env};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, State};

/// 识别服务状态
pub struct RecognitionState {
    process: Arc<Mutex<Option<RecognitionProcess>>>,
    service_dir: PathBuf,
}

impl RecognitionState {
    pub fn new(app: &AppHandle) -> Self {
        Self {
            process: Arc::new(Mutex::new(None)),
            service_dir: crate::core::get_plugin_dir(app).join("recognition"),
        }
    }
}

/// 识别服务的插件清单——与 `plugins/recognition/plugin.json` 保持一致。
/// 由于识别服务不走普通插件发现流程（服务目录独立），这里手工构造 manifest，
/// 使其能走同一套 Python 环境解析与 venv 建置。
fn recognition_manifest(service_dir: &std::path::Path) -> PluginManifest {
    // 优先从磁盘读 plugin.json（保持字段与实际清单一致），失败则回退默认声明。
    PluginManifest::load(service_dir).unwrap_or_else(|_| PluginManifest {
        protocol_version: crate::plugins::PROTOCOL_VERSION.to_string(),
        name: "timepin-recognition".to_string(),
        version: "0.1.0".to_string(),
        description: crate::plugins::manifest::LocalizedText::Text("内置识别服务".to_string()),
        author: "TimePin".to_string(),
        entry: "main.py".to_string(),
        runtime: PluginRuntime::Python,
        capabilities: Vec::new(),
        parameters_schema: Default::default(),
        output_schema: Default::default(),
        python: None,
        dependencies: Vec::new(),
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RecognitionProgressPayload {
    task_id: Option<String>,
    progress: Option<f64>,
    message: Option<String>,
    level: Option<String>,
}

/// sidecar 通知（progress / log）转发为前端可订阅的 `recognition://progress` 事件。
fn forward_notification(app: &AppHandle) -> impl Fn(RecognitionNotification) + Send + Sync + 'static {
    let app = app.clone();
    move |notification: RecognitionNotification| {
        let params = notification.params;
        let payload = RecognitionProgressPayload {
            task_id: params
                .get("taskId")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            progress: params.get("progress").and_then(|v| v.as_f64()),
            message: params
                .get("message")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            level: params
                .get("level")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        };
        let _ = app.emit("recognition://progress", payload);
    }
}

/// 确保识别服务进程已启动且存活；解释器先经共享解析器/venv 建置。
/// sidecar 崩溃退出后再次调用会重新拉起（自动重启）。
///
/// 注意：本函数会同步执行 Python 环境准备与进程握手，属于阻塞操作，
/// 只能在 `spawn_blocking` 的工作线程中调用。
fn ensure_recognition_process(
    app: &AppHandle,
    process: &Arc<Mutex<Option<RecognitionProcess>>>,
    service_dir: &std::path::Path,
) -> Result<(), String> {
    let mut process_guard = process.lock().map_err(|e| e.to_string())?;

    // 进程存在但已退出（崩溃/被杀）时丢弃旧句柄，走重新拉起。
    let needs_respawn = match process_guard.as_mut() {
        Some(p) => !p.is_alive(),
        None => true,
    };
    if !needs_respawn {
        return Ok(());
    }
    if process_guard.is_some() {
        log::warn!("识别服务进程已退出，正在自动重启…");
        // 先显式丢弃旧进程（Drop 内部会尝试优雅关闭，但进程已死时很快返回）。
        process_guard.take();
    }

    let manifest = recognition_manifest(service_dir);
    let settings =
        crate::core::settings::load_settings(app).map_err(|e| format!("读取设置失败：{e}"))?;
    let interpreter = python_env::ensure_python_environment(&manifest, service_dir, app, &settings)
        .map_err(|e| format!("识别服务 Python 环境准备失败：{e}"))?;
    let spawned = RecognitionProcess::spawn(
        service_dir,
        interpreter,
        Some(Arc::new(forward_notification(app))),
    )
    .map_err(|e| format!("启动识别服务失败: {e}"))?;
    *process_guard = Some(spawned);
    Ok(())
}

/// 在阻塞线程中执行一次识别调用。
///
/// sidecar 调用本质是持锁的同步进程间 IO：若在 async 命令里直接执行会
/// 长时间占用 Tokio worker 线程，导致 UI 其他请求卡死。因此全部经
/// `tokio::task::spawn_blocking` 卸载到阻塞线程池。
///
/// 进程级错误（崩溃/超时后进程已死）发生时清理旧进程并自动重启重试一次；
/// 业务错误（参数/识别内部错误）直接透传，不重试。
async fn run_blocking<T, F>(
    app: AppHandle,
    process: Arc<Mutex<Option<RecognitionProcess>>>,
    service_dir: PathBuf,
    call: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnMut(&mut RecognitionProcess) -> Result<T, RecognitionError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let mut call = call;
        ensure_recognition_process(&app, &process, &service_dir)?;

        let mut invoke = |process: &Arc<Mutex<Option<RecognitionProcess>>>| {
            let mut guard = process.lock().map_err(|e| e.to_string())?;
            let proc = guard.as_mut().ok_or("识别服务未启动")?;
            call(proc).map_err(|e| e.to_string())
        };

        match invoke(&process) {
            Ok(value) => Ok(value),
            Err(err) => {
                // 仅在进程确实已死时才重启重试一次——业务错误重试没有意义。
                let process_dead = {
                    let mut guard = process.lock().map_err(|e| e.to_string())?;
                    match guard.as_mut() {
                        Some(p) => !p.is_alive(),
                        None => true,
                    }
                };
                if !process_dead {
                    return Err(err);
                }
                log::warn!("识别调用失败且 sidecar 已退出（{err}），自动重启后重试一次");
                {
                    let mut guard = process.lock().map_err(|e| e.to_string())?;
                    if let Some(p) = guard.take() {
                        // 丢弃旧句柄；进程已死时 Drop 内 shutdown 会快速失败。
                        drop(p);
                    }
                }
                ensure_recognition_process(&app, &process, &service_dir)?;
                invoke(&process)
            }
        }
    })
    .await
    .map_err(|e| format!("识别任务线程异常：{e}"))?
}

fn state_parts(state: &State<'_, RecognitionState>) -> (Arc<Mutex<Option<RecognitionProcess>>>, PathBuf) {
    (state.process.clone(), state.service_dir.clone())
}

#[tauri::command]
pub async fn recognition_template_match(
    app: AppHandle,
    state: State<'_, RecognitionState>,
    params: TemplateMatchParams,
) -> Result<TemplateMatchResponse, String> {
    let (process, service_dir) = state_parts(&state);
    let mut params = Some(params);
    run_blocking(app, process, service_dir, move |p| {
        p.template_match(params.take().expect("params 只会被消费一次"), None)
    })
    .await
}

#[tauri::command]
pub async fn recognition_ocr(
    app: AppHandle,
    state: State<'_, RecognitionState>,
    params: OcrParams,
) -> Result<crate::plugins::recognition::OcrResponse, String> {
    let (process, service_dir) = state_parts(&state);
    let mut params = Some(params);
    run_blocking(app, process, service_dir, move |p| p.ocr(params.take().expect("params 只会被消费一次"), None)).await
}

#[tauri::command]
pub async fn recognition_detect(
    app: AppHandle,
    state: State<'_, RecognitionState>,
    params: DetectParams,
) -> Result<crate::plugins::recognition::DetectResponse, String> {
    let (process, service_dir) = state_parts(&state);
    let mut params = Some(params);
    run_blocking(app, process, service_dir, move |p| p.detect(params.take().expect("params 只会被消费一次"), None)).await
}

#[tauri::command]
pub async fn recognition_preview(
    app: AppHandle,
    state: State<'_, RecognitionState>,
    params: PreviewParams,
) -> Result<crate::plugins::protocol::PreviewFrame, String> {
    let (process, service_dir) = state_parts(&state);
    let mut params = Some(params);
    run_blocking(app, process, service_dir, move |p| p.preview(params.take().expect("params 只会被消费一次"), None)).await
}

#[tauri::command]
pub async fn recognition_roi_save(
    app: AppHandle,
    state: State<'_, RecognitionState>,
    params: RoiSaveParams,
) -> Result<RoiSaveResponse, String> {
    let (process, service_dir) = state_parts(&state);
    let mut params = Some(params);
    run_blocking(app, process, service_dir, move |p| p.roi_save(params.take().expect("params 只会被消费一次"))).await
}

#[tauri::command]
pub async fn recognition_roi_load(
    app: AppHandle,
    state: State<'_, RecognitionState>,
    params: RoiLoadParams,
) -> Result<RoiLoadResponse, String> {
    let (process, service_dir) = state_parts(&state);
    let mut params = Some(params);
    run_blocking(app, process, service_dir, move |p| p.roi_load(params.take().expect("params 只会被消费一次"))).await
}

#[tauri::command]
pub async fn recognition_roi_list(
    app: AppHandle,
    state: State<'_, RecognitionState>,
) -> Result<RoiListResponse, String> {
    let (process, service_dir) = state_parts(&state);
    run_blocking(app, process, service_dir, move |p| p.roi_list()).await
}

#[tauri::command]
pub async fn recognition_configure(
    app: AppHandle,
    state: State<'_, RecognitionState>,
    params: ConfigureParams,
) -> Result<(), String> {
    let (process, service_dir) = state_parts(&state);
    let mut params = Some(params);
    run_blocking(app, process, service_dir, move |p| p.configure(params.take().expect("params 只会被消费一次"))).await
}

#[tauri::command]
pub async fn recognition_template_save(
    app: AppHandle,
    state: State<'_, RecognitionState>,
    params: TemplateSaveParams,
) -> Result<TemplateSaveResponse, String> {
    let (process, service_dir) = state_parts(&state);
    let mut params = Some(params);
    run_blocking(app, process, service_dir, move |p| p.template_save(params.take().expect("params 只会被消费一次"))).await
}

#[tauri::command]
pub async fn recognition_template_list(
    app: AppHandle,
    state: State<'_, RecognitionState>,
) -> Result<TemplateListResponse, String> {
    let (process, service_dir) = state_parts(&state);
    run_blocking(app, process, service_dir, move |p| p.template_list()).await
}

#[tauri::command]
pub async fn recognition_template_delete(
    app: AppHandle,
    state: State<'_, RecognitionState>,
    params: TemplateDeleteParams,
) -> Result<(), String> {
    let (process, service_dir) = state_parts(&state);
    let mut params = Some(params);
    run_blocking(app, process, service_dir, move |p| p.template_delete(params.take().expect("params 只会被消费一次"))).await
}
