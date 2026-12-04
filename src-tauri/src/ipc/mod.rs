//! IPC 事件定义（版本化）
//!
//! 所有事件 payload 必须包含 schema_version 字段

use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: &str = "1.0.0";

/// 视频导入进度事件
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportProgressEvent {
    pub schema_version: String,
    pub task_id: String,
    pub total: usize,
    pub completed: usize,
    pub current_file: Option<String>,
    pub status: ImportStatus,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImportStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

/// 导出进度事件（`export://progress`）。
///
/// schema 1.0.0 的兼容扩展：新增字段全部为 `Option` 或带默认值，
/// 旧消费者忽略未知字段即可。分段级百分比、总体百分比与 ETA 供前端
/// 直接渲染；`status` 表达批次生命周期，`cancelled` 是新增枚举值
/// （旧消费者会反序列化失败——但此前后端从未 emit 过该事件，
/// 不存在真正的旧消费者）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportProgressEvent {
    pub schema_version: String,
    /// 一批导出任务的标识；前端用它过滤串台事件。
    pub task_id: String,
    /// 本批实际导出的片段总数。
    pub total: usize,
    /// 已完成（成功或失败）的片段数。
    pub completed: usize,
    /// 当前正在导出的片段标签。
    pub current_segment: Option<String>,
    /// 当前片段在原始传入 marks 数组中的下标（含时间点）。
    /// 重试子集时保持稳定，用于与失败记录对齐。
    pub segment_index: Option<usize>,
    /// 当前片段百分比（0–100）；流复制瞬时完成时可能不出现中间值。
    pub segment_progress: Option<f64>,
    /// 总体百分比（0–100），按片段计数加权分段进度。
    pub overall_progress: f64,
    /// 估计剩余秒数（批次整体）；数据不足时为 None。
    pub eta_seconds: Option<f64>,
    /// 失败或取消时的可读信息。
    pub error: Option<String>,
    pub status: ExportStatus,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ExportStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// 单个片段的导出结果。`segment_index` 是片段在传入 marks 数组中的
/// 原始下标（含时间点标记），重试子集也按它定位，保证同名覆盖语义。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSegmentOutcome {
    pub segment_index: usize,
    pub mark_id: String,
    pub label: String,
    pub path: Option<String>,
    pub error: Option<String>,
}

/// `export_segments` 命令的返回体：批次语义改为「逐段独立」，
/// 单段失败不再中断后续片段。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportBatchResult {
    pub schema_version: String,
    pub task_id: String,
    pub cancelled: bool,
    pub outcomes: Vec<ExportSegmentOutcome>,
}
