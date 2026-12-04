# 手动标注持久化（Manual Marks）

手动打点/区间标注按视频分别持久化在应用数据目录，**不修改原 MP4，也不写源文件路径**。

## 存储位置

```
<app_data_dir>/marks/<videoId>.json
```

- `app_data_dir` 由 Tauri 解析（Windows 通常为 `%APPDATA%/com.timepin.app`）。
- `videoId` 只允许 1–128 个 ASCII 字母、数字、`-`、`_`，且禁止 Windows 保留设备名（`CON`/`NUL`/`COM1`–`COM9`/`LPT1`–`LPT9`）——防止路径穿越。
- 视频必须存在于媒体库索引（`videos/index.json`）中，否则命令报错。
- 删除媒体库条目不会自动删除其标注文档（目录在应用数据内，可由用户清理）。

## 文档 Schema（`schemaVersion: "1.0.0"`）

```jsonc
{
  "schemaVersion": "1.0.0",
  "videoId": "3f4c…",
  "marks": [
    {
      "id": "…",                    // 非空且文档内唯一
      "startTime": 12.5,            // 秒；有限、>= 0、<= 视频已知时长
      "endTime": null,              // null=时间点；区间时必须为有限数且 > startTime、<= 时长
      "label": "Boss 击杀",          // 去空白后非空
      "color": null,
      "confidence": 0.92,           // 可选；有限且 0–1
      "sourcePlugin": "manual",
      "thumbnailPath": null,
      "metadata": {}
    }
  ]
}
```

序列化为 `camelCase`，与 `src-tauri/src/formats/mod.rs` 的 `Mark`、
`src/types/index.ts` 的 `MarksDocument` 一一对应；未知字段会被拒绝
（`deny_unknown_fields`）。视频时长未知（探测失败记为 0）时不做时长上限校验。

## IPC 命令

| 命令 | 参数（invoke camelCase） | 返回 |
|---|---|---|
| `get_marks` | `{ videoId: string }` | `MarksDocument`（文件缺失时返回空文档） |
| `save_marks` | `{ videoId: string, marks: Mark[] }` | 校验后持久化并返回 `MarksDocument` |

前端封装：`api.getMarks(videoId)` / `api.saveMarks(videoId, marks)`（`src/lib/ipc.ts`）。

## 校验与持久性保证

- **校验**：schemaVersion 精确匹配 `1.0.0`；videoId 与媒体库一致；mark id 非空去重；
  label 非空；时间为有限数、`start >= 0`、区间 `end > start`；已知时长时不得越界；
  `confidence ∈ [0,1]`。
- **读**：文件不存在 → 空文档；JSON 损坏/schema 不符 → 报错，且 `save_marks` 同样拒绝，
  **绝不覆盖损坏文件**（需人工备份修复）。
- **写**：进程内 `Mutex` 串行化全部读写；先写同目录 `.marks-<uuid>.tmp` 临时文件，
  `sync_all` 刷盘后 `fs::rename` 原子替换（Windows 兼容：先关句柄再 rename，
  失败不删旧文件；残留 `.tmp` 不影响读取，可安全清理）。

## 从标注工作台导出片段

在桌面应用的标注列表中勾选一个或多个有效区间，再点击导出所选区间并选择输出目录。未选择时不能导出；时间点（`endTime === null`）不参与片段导出。起止时间非法或超出已知视频时长的区间也不能选中。选择状态仅用于本次工作台，不写入标注文档，切换视频会清空。

- 复用 `api.exportSegments(taskId, videoPath, marks, outputDir, exportMode, selection?)`：全量导出时不传 `selection`；重试失败子集时传入原 marks 数组中需重试的下标——同一数组 + 下标子集保证文件名不变、同名覆盖语义稳定。导出当前内存中的标注不等于标注文档保存成功。
- 模式读取设置中的「默认导出模式」。流复制（`-c copy`）：速度快且不重编码，但切点可能受关键帧限制。帧精确模式整段重编码：逐帧精确到切点、音画同步有保证，代价是导出耗时（大致与片段时长同量级，视分辨率与编码而定）；导出期间请勿重复提交。
- 当前没有默认导出目录设置，每次通过 Tauri 目录选择器指定目录；取消选择不会启动导出。浏览器预览不支持导出。
- 导出期间实时显示总体进度条与逐段状态（订阅 `export://progress`）：总体百分比 + 估算剩余时间（ETA），当前片段独立百分比。进度单调不减、不会中途触达 100% 再回退。中途可点「取消」终止批次：后端 kill 当前 FFmpeg 子进程、删除正在写的残缺文件，已完成片段保留，未开始片段标记为取消。
- 单段失败不中断整批：批次结束后失败片段单独列出并可「重试未完成」——只重跑失败/取消的片段，同名文件在覆盖提示确认后覆盖。导出前若检测到目标目录已有同名成品文件，会弹窗确认「覆盖并继续」或「放弃导出」。
- 片段命名为 `{原文件名}_{三位序号}_{清理后的标签}.mp4`，序号为片段在所选区间数组中的下标。ffmpeg 全程只写 `{目标名}.part` 临时文件，完整写完后原子重命名——已有同名片段在失败或取消时字节不变，不会被截断产物覆盖。原视频不修改。
- 实际导出任务计入应用更新保护，完成前不允许安装更新；离开标注工作台会自动取消未完成的导出任务。

## 实现位置

- `src-tauri/src/core/marks.rs` — 文档模型、校验、原子写入（纯目录参数，可脱离 Tauri 测试）。
- `src-tauri/src/commands/marks.rs` — `get_marks` / `save_marks` 薄壳（`spawn_blocking`）。
- `src-tauri/src/core/library.rs` — 暴露 `load_videos_index` 供按目录校验视频存在性。
