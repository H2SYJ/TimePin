"""TimePin 识别 Sidecar 入口：JSON-RPC over stdio。

协议同插件系统：
- 请求  {"jsonrpc":"2.0","id":N,"method":"...","params":{...}}
- 响应  {"jsonrpc":"2.0","id":N,"result":{...}} 或 {"jsonrpc":"2.0","id":N,"error":{"code":..,"message":".."}}
- 通知  {"jsonrpc":"2.0","method":"progress"|"log","params":{...}}  （无 id）

方法：
- initialize  → 返回版本与能力
- recognize.template_match  → 模板匹配
- recognize.ocr  → OCR 识别
- recognize.detect  → 目标检测
- recognize.preview  → 调试预览帧
- recognize.roi.save / roi.load / roi.list  → ROI 管理
- recognize.template.save / template.list / template.delete  → 模板图片管理
- shutdown    → 返回 {} 后进程退出
"""

from __future__ import annotations

import io
import json
import os
import sys
import uuid
from typing import Any

import cv2
import numpy as np

# Windows 控制台默认 GBK 编码：必须强制 UTF-8
sys.stdout = io.TextIOWrapper(sys.stdout.buffer, encoding="utf-8", errors="replace")
sys.stderr = io.TextIOWrapper(sys.stderr.buffer, encoding="utf-8", errors="replace")

# noqa: E402 —— 上面的 stdout/stderr 重包装必须先于 recognition 导入执行
from recognition import (  # noqa: E402
    PROTOCOL_VERSION,
    SERVICE_NAME,
    DetectionResult,
    ObjectDetector,
    OcrEngine,
    OcrResult,
    Rect,
    RoiManager,
    TemplateManager,
    TemplateMatcher,
    TemplateMatchResult,
    draw_overlays,
    encode_image_base64,
    extract_frame,
)

SERVICE_VERSION = "0.1.0"

# 全局识别器实例
_template_matcher = TemplateMatcher()
_ocr_engine = OcrEngine()
_object_detector = ObjectDetector()
_roi_manager = None  # 延迟初始化
_template_manager = None  # 延迟初始化
_loaded_templates = set()  # 已加载进 matcher 的模板名（避免重复 IO）
_cancelled = False


def _get_roi_manager() -> RoiManager:
    global _roi_manager
    if _roi_manager is None:
        _roi_manager = RoiManager(os.path.join(os.path.dirname(__file__), "rois"))
    return _roi_manager


def _get_template_manager() -> TemplateManager:
    global _template_manager
    if _template_manager is None:
        _template_manager = TemplateManager(os.path.join(os.path.dirname(__file__), "templates"))
    return _template_manager


def _ensure_template_loaded(name: str) -> bool:
    """按需把模板目录中的 PNG 加载进 matcher；已加载过的直接命中。"""
    if name in _loaded_templates:
        return True
    manager = _get_template_manager()
    path = manager.path_for(name)
    if not os.path.exists(path):
        return False
    if not _template_matcher.load_template(name, path):
        return False
    _loaded_templates.add(name)
    return True


def _write(message: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(message, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def respond(request_id: Any, result: Any = None, error: dict[str, Any] | None = None) -> None:
    msg: dict[str, Any] = {"jsonrpc": "2.0", "id": request_id}
    if error is not None:
        msg["error"] = error
    else:
        msg["result"] = result
    _write(msg)


def notify(method: str, params: dict[str, Any]) -> None:
    _write({"jsonrpc": "2.0", "method": method, "params": params})


def progress(task_id: str, value: float, message: str | None = None) -> None:
    notify("progress", {"taskId": task_id, "progress": max(0.0, min(1.0, value)), "message": message})


def log(task_id: str, message: str, level: str = "info") -> None:
    notify("log", {"taskId": task_id, "level": level, "message": message})


# ==================== 方法处理器 ====================

def handle_initialize() -> dict[str, Any]:
    return {
        "protocolVersion": PROTOCOL_VERSION,
        "serviceName": SERVICE_NAME,
        "serviceVersion": SERVICE_VERSION,
        "capabilities": {
            "templateMatch": True,
            "ocr": True,
            "objectDetection": True,
            "preview": True,
            "roiManagement": True,
            "progressEvents": True,
            "cancellation": True,
        },
    }


def handle_template_match(params: dict[str, Any]) -> dict[str, Any]:
    global _cancelled
    _cancelled = False

    task_id = params.get("taskId", str(uuid.uuid4()))
    video_path = params.get("videoPath")
    template_name = params.get("templateName")
    threshold = float(params.get("threshold", 0.8))
    scales = params.get("scales")
    roi_data = params.get("roi")
    frame_timestamps = params.get("frameTimestamps")  # 可选：指定帧时间戳列表
    max_frames = int(params.get("maxFrames", 50))

    if not video_path or not os.path.exists(video_path):
        return {"error": f"视频文件不存在: {video_path}"}
    if not template_name:
        return {"error": "templateName 不能为空"}

    if not _ensure_template_loaded(template_name):
        return {"error": f"模板不存在或图片加载失败: {template_name}"
                "（可通过「保存模板」从视频帧裁剪创建）"}

    roi = Rect(**roi_data) if roi_data else None

    log(task_id, f"开始模板匹配: {template_name} @ {video_path}")

    # 如果未指定帧，均匀采样
    if frame_timestamps:
        timestamps = frame_timestamps
    else:
        cap = cv2.VideoCapture(video_path)
        fps = cap.get(cv2.CAP_PROP_FPS)
        total_frames = int(cap.get(cv2.CAP_PROP_FRAME_COUNT))
        cap.release()
        duration = total_frames / fps if fps > 0 else 0
        timestamps = np.linspace(0, duration, min(max_frames, max(1, int(duration * 2)))).tolist()

    all_matches: list[TemplateMatchResult] = []

    for i, ts in enumerate(timestamps):
        if _cancelled:
            log(task_id, "收到取消请求", "warn")
            break

        frame = extract_frame(video_path, ts)
        if frame is None:
            continue

        matches = _template_matcher.match(frame, template_name, threshold, scales, roi)
        for m in matches:
            # 添加帧时间戳信息
            m_dict = {
                "rect": {"x": m.rect.x, "y": m.rect.y, "width": m.rect.width, "height": m.rect.height},
                "confidence": m.confidence,
                "scale": m.scale,
                "templateName": m.template_name,
                "timestamp": round(ts, 3),
            }
            all_matches.append(m_dict)

        progress(task_id, (i + 1) / len(timestamps), f"已处理 {i + 1}/{len(timestamps)} 帧")

    log(task_id, f"模板匹配完成，共找到 {len(all_matches)} 个匹配")
    return {"matches": all_matches}


def handle_ocr(params: dict[str, Any]) -> dict[str, Any]:
    global _cancelled
    _cancelled = False

    task_id = params.get("taskId", str(uuid.uuid4()))
    video_path = params.get("videoPath")
    roi_data = params.get("roi")
    frame_timestamps = params.get("frameTimestamps")
    max_frames = int(params.get("maxFrames", 30))
    lang = params.get("lang")

    if not video_path or not os.path.exists(video_path):
        return {"error": f"视频文件不存在: {video_path}"}

    roi = Rect(**roi_data) if roi_data else None

    log(task_id, f"开始 OCR 识别: {video_path}")

    # 懒初始化：首次使用时按 lang 初始化引擎，失败则给出可读缺包提示。
    if _ocr_engine.engine_type == "none":
        _ocr_engine.initialize({"lang": lang or "ch"})
    if _ocr_engine.engine_type == "none":
        return {"error": "OCR 引擎不可用：识别服务缺少 paddleocr / pytesseract 依赖。"
                "请在识别服务 Python 环境中安装 paddleocr（推荐，中文效果好），"
                "或 pytesseract（另需安装 Tesseract OCR 程序并加入 PATH）后重试。"}

    if frame_timestamps:
        timestamps = frame_timestamps
    else:
        cap = cv2.VideoCapture(video_path)
        fps = cap.get(cv2.CAP_PROP_FPS)
        total_frames = int(cap.get(cv2.CAP_PROP_FRAME_COUNT))
        cap.release()
        duration = total_frames / fps if fps > 0 else 0
        timestamps = np.linspace(0, duration, min(max_frames, max(1, int(duration)))).tolist()

    all_results: list[dict[str, Any]] = []

    for i, ts in enumerate(timestamps):
        if _cancelled:
            log(task_id, "收到取消请求", "warn")
            break

        frame = extract_frame(video_path, ts)
        if frame is None:
            continue

        results = _ocr_engine.recognize(frame, roi, lang)
        for r in results:
            all_results.append({
                "rect": {"x": r.rect.x, "y": r.rect.y, "width": r.rect.width, "height": r.rect.height},
                "text": r.text,
                "confidence": r.confidence,
                "timestamp": round(ts, 3),
            })

        progress(task_id, (i + 1) / len(timestamps), f"已处理 {i + 1}/{len(timestamps)} 帧")

    log(task_id, f"OCR 完成，共识别 {len(all_results)} 个文本区域")
    return {"results": all_results}


def handle_detect(params: dict[str, Any]) -> dict[str, Any]:
    global _cancelled
    _cancelled = False

    task_id = params.get("taskId", str(uuid.uuid4()))
    video_path = params.get("videoPath")
    roi_data = params.get("roi")
    frame_timestamps = params.get("frameTimestamps")
    max_frames = int(params.get("maxFrames", 30))

    if not video_path or not os.path.exists(video_path):
        return {"error": f"视频文件不存在: {video_path}"}

    roi = Rect(**roi_data) if roi_data else None

    log(task_id, f"开始目标检测: {video_path}")

    if frame_timestamps:
        timestamps = frame_timestamps
    else:
        cap = cv2.VideoCapture(video_path)
        fps = cap.get(cv2.CAP_PROP_FPS)
        total_frames = int(cap.get(cv2.CAP_PROP_FRAME_COUNT))
        cap.release()
        duration = total_frames / fps if fps > 0 else 0
        timestamps = np.linspace(0, duration, min(max_frames, max(1, int(duration)))).tolist()

    all_results: list[dict[str, Any]] = []

    for i, ts in enumerate(timestamps):
        if _cancelled:
            log(task_id, "收到取消请求", "warn")
            break

        frame = extract_frame(video_path, ts)
        if frame is None:
            continue

        results = _object_detector.detect(frame, roi)
        for r in results:
            all_results.append({
                "rect": {"x": r.rect.x, "y": r.rect.y, "width": r.rect.width, "height": r.rect.height},
                "label": r.label,
                "confidence": r.confidence,
                "classId": r.class_id,
                "timestamp": round(ts, 3),
            })

        progress(task_id, (i + 1) / len(timestamps), f"已处理 {i + 1}/{len(timestamps)} 帧")

    log(task_id, f"目标检测完成，共检测 {len(all_results)} 个目标")
    return {"results": all_results}


def handle_preview(params: dict[str, Any]) -> dict[str, Any]:
    """生成带叠加层的预览帧"""
    params.get("taskId", str(uuid.uuid4()))
    video_path = params.get("videoPath")
    timestamp = float(params.get("timestamp", 0))
    template_matches = params.get("templateMatches", [])
    ocr_results = params.get("ocrResults", [])
    detections = params.get("detections", [])
    rois = params.get("rois", [])
    quality = int(params.get("quality", 80))

    if not video_path or not os.path.exists(video_path):
        return {"error": f"视频文件不存在: {video_path}"}

    frame = extract_frame(video_path, timestamp)
    if frame is None:
        return {"error": f"无法提取帧: {timestamp}s"}

    # 转换为识别器对象
    tm_objs = [TemplateMatchResult(
        rect=Rect(**m["rect"]),
        confidence=m["confidence"],
        scale=m.get("scale", 1.0),
        template_name=m.get("templateName", ""),
    ) for m in template_matches]

    ocr_objs = [OcrResult(
        rect=Rect(**r["rect"]),
        text=r["text"],
        confidence=r["confidence"],
    ) for r in ocr_results]

    det_objs = [DetectionResult(
        rect=Rect(**d["rect"]),
        label=d["label"],
        confidence=d["confidence"],
        class_id=d.get("classId", 0),
    ) for d in detections]

    roi_objs = [Rect(**r) for r in rois]

    vis = draw_overlays(frame, tm_objs, ocr_objs, det_objs, roi_objs)
    image_b64 = encode_image_base64(vis, quality)

    return {
        "frameIndex": -1,
        "timestamp": round(timestamp, 3),
        "imageBase64": image_b64,
        "width": frame.shape[1],
        "height": frame.shape[0],
    }


def handle_roi_save(params: dict[str, Any]) -> dict[str, Any]:
    name = params.get("name")
    rect_data = params.get("rect")
    metadata = params.get("metadata")

    if not name or not rect_data:
        return {"error": "name 和 rect 不能为空"}

    roi = Rect(**rect_data)
    path = _get_roi_manager().save_roi(name, roi, metadata)
    return {"path": path}


def handle_roi_load(params: dict[str, Any]) -> dict[str, Any]:
    name = params.get("name")
    if not name:
        return {"error": "name 不能为空"}

    roi = _get_roi_manager().load_roi(name)
    if roi is None:
        return {"error": f"ROI 不存在: {name}"}

    return {"rect": {"x": roi.x, "y": roi.y, "width": roi.width, "height": roi.height}}


def handle_roi_list(params: dict[str, Any]) -> dict[str, Any]:
    return {"rois": _get_roi_manager().list_rois()}


def handle_template_save(params: dict[str, Any]) -> dict[str, Any]:
    """从视频帧裁剪 ROI 区域保存为模板图片，并立即加载进 matcher。"""
    name = params.get("name")
    video_path = params.get("videoPath")
    timestamp = params.get("timestamp")
    roi_data = params.get("roi")

    if not name:
        return {"error": "name 不能为空"}
    if not video_path:
        return {"error": "videoPath 不能为空"}
    if timestamp is None:
        return {"error": "timestamp 不能为空"}
    if not roi_data:
        return {"error": "roi 不能为空"}

    manager = _get_template_manager()
    path = manager.save_from_frame(name, video_path, float(timestamp), Rect(**roi_data))

    # 立即使新模板生效；同名模板覆写后需重载。
    if _template_matcher.load_template(name, path):
        _loaded_templates.add(name)

    log(params.get("taskId", ""), f"模板已保存: {name} → {path}")
    return {"path": path, "name": name}


def handle_template_list(params: dict[str, Any]) -> dict[str, Any]:
    return {"templates": _get_template_manager().list_templates()}


def handle_template_delete(params: dict[str, Any]) -> dict[str, Any]:
    name = params.get("name")
    if not name:
        return {"error": "name 不能为空"}
    removed = _get_template_manager().delete_template(name)
    # 同步从 matcher 中卸载，避免删除后仍可匹配
    _template_matcher.templates.pop(name, None)
    _template_matcher.template_masks.pop(name, None)
    _loaded_templates.discard(name)
    return {"deleted": removed}


def handle_configure(params: dict[str, Any]) -> dict[str, Any]:
    """配置识别器"""
    global _ocr_engine, _object_detector

    ocr_config = params.get("ocr")
    if ocr_config:
        _ocr_engine.initialize(ocr_config)

    detector_config = params.get("detector")
    if detector_config:
        _object_detector.initialize(detector_config)

    template_config = params.get("templates")
    if template_config:
        for name, cfg in template_config.items():
            img_path = cfg.get("imagePath")
            mask_path = cfg.get("maskPath")
            if img_path and _template_matcher.load_template(name, img_path, mask_path):
                _loaded_templates.add(name)

    return {"ok": True}


# ==================== 主循环 ====================

def main() -> None:
    global _cancelled
    stdin = io.TextIOWrapper(sys.stdin.buffer, encoding="utf-8", errors="replace")

    for line in stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError:
            continue

        method = request.get("method")
        request_id = request.get("id")
        params = request.get("params") or {}

        if method == "initialize":
            respond(request_id, handle_initialize())
        elif method == "recognize.template_match":
            try:
                respond(request_id, handle_template_match(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.ocr":
            try:
                respond(request_id, handle_ocr(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.detect":
            try:
                respond(request_id, handle_detect(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.preview":
            try:
                respond(request_id, handle_preview(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.roi.save":
            try:
                respond(request_id, handle_roi_save(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.roi.load":
            try:
                respond(request_id, handle_roi_load(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.roi.list":
            try:
                respond(request_id, handle_roi_list(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.template.save":
            try:
                respond(request_id, handle_template_save(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.template.list":
            try:
                respond(request_id, handle_template_list(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.template.delete":
            try:
                respond(request_id, handle_template_delete(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "recognize.configure":
            try:
                respond(request_id, handle_configure(params))
            except Exception as exc:
                respond(request_id, error={"code": -32000, "message": f"{type(exc).__name__}: {exc}"})
        elif method == "cancel":
            _cancelled = True
            respond(request_id, {"cancelled": True})
        elif method == "shutdown":
            respond(request_id, {})
            return
        else:
            respond(request_id, error={"code": -32601, "message": f"未知方法: {method}"})


if __name__ == "__main__":
    main()
