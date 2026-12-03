#!/usr/bin/env python3
"""recognition sidecar 端到端冒烟测试。

以生产等价方式启动 sidecar（`python main.py`，cwd=插件目录，stdio 管道，
对齐 src-tauri/src/plugins/runtime.rs 的 spawn 方式），驱动 JSON-RPC 验证：
  1. initialize 握手有响应（防止 stdout 重包装/编码类进程级崩溃回归）
  2. ROI save / load / list 回路
  3. 视频帧裁剪保存模板 → 模板列表 → 模板匹配闭环
  4. OCR 在缺包/坏输入下返回 JSON-RPC error 而非静默空结果或进程崩溃
  5. 干净 shutdown 退出码为 0

用法：python scripts/smoke_recognition_sidecar.py
退出码非 0 表示失败。
"""

from __future__ import annotations

import io
import json
import os
import subprocess
import sys
import tempfile

if sys.platform == "win32" and isinstance(sys.stdout, io.TextIOWrapper):
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")

PLUGIN_DIR = os.path.join(os.path.dirname(__file__), "..", "plugins", "recognition")

failures: list[str] = []


def check(name: str, ok: bool, detail: str = "") -> None:
    status = "PASS" if ok else "FAIL"
    print(f"[{status}] {name}" + (f" - {detail}" if detail else ""))
    if not ok:
        failures.append(name)


def make_test_video(path: str) -> None:
    """生成带可识别特征的测试视频。

    方块内部带棋盘纹理（非纯色，避免零方差模板被拒），
    白色边框便于阈值检出；坐标规则：t 秒时左上角在 (20+t*50, 100)，边长 40。
    """
    import cv2
    import numpy as np

    fourcc = cv2.VideoWriter.fourcc(*"mp4v")
    writer = cv2.VideoWriter(path, fourcc, 10.0, (320, 240))
    if not writer.isOpened():
        raise RuntimeError(f"无法创建测试视频: {path}")
    for i in range(30):
        frame = np.full((240, 320, 3), 30, dtype=np.uint8)
        x = 20 + i * 5
        cv2.rectangle(frame, (x, 100), (x + 40, 140), (255, 255, 255), -1)
        # 内部棋盘纹理（10px 格）：保证模板非零方差
        for yy in range(102, 140, 20):
            for xx in range(x + 2, x + 40, 20):
                cv2.rectangle(frame, (xx, yy), (xx + 9, yy + 9), (90, 90, 90), -1)
        writer.write(frame)
    writer.release()


def main() -> int:
    try:
        import cv2  # noqa: F401
    except ImportError:
        print("[SKIP] 本机无 opencv-python，无法生成测试视频；请先 pip install opencv-python numpy")
        return 2

    tmp = tempfile.mkdtemp(prefix="timepin-sidecar-smoke-")
    video_path = os.path.join(tmp, "sample.mp4")
    make_test_video(video_path)

    env = dict(os.environ)
    env["TIMEPIN_RECOGNITION_ROI_DIR"] = os.path.join(tmp, "rois")
    env["TIMEPIN_RECOGNITION_TEMPLATE_DIR"] = os.path.join(tmp, "templates")
    proc = subprocess.Popen(
        [sys.executable, "main.py"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        cwd=PLUGIN_DIR,
        env=env,
    )
    assert proc.stdin and proc.stdout and proc.stderr

    seq = 0

    def call(method: str, params: dict | None = None) -> dict:
        nonlocal seq
        seq += 1
        line = json.dumps(
            {"jsonrpc": "2.0", "id": seq, "method": method, "params": params or {}}
        ) + "\n"
        proc.stdin.write(line.encode("utf-8"))
        proc.stdin.flush()
        # stdout 上 JSON-RPC 响应与 progress/log 通知穿插出现：
        # 通知无 id 字段，按请求 id 匹配响应，跳过通知（与 Rust client 行为一致）
        while True:
            raw = proc.stdout.readline()
            if not raw:
                raise RuntimeError(f"sidecar 对 {method} 无响应（进程可能已崩溃）")
            msg = json.loads(raw.decode("utf-8"))
            if msg.get("id") == seq:
                return msg

    try:
        # 1. initialize 握手
        resp = call("initialize")
        check(
            "initialize 握手",
            "result" in resp and resp["result"].get("serviceName") == "timepin-recognition",
            json.dumps(resp)[:160],
        )

        # 2. ROI 回路
        roi = {"x": 0.05, "y": 0.4, "width": 0.15, "height": 0.2}
        resp = call("recognize.roi.save", {"taskId": "smoke", "name": "smoke-roi", "rect": roi})
        check("roi.save 成功", "result" in resp, json.dumps(resp)[:160])
        resp = call("recognize.roi.load", {"taskId": "smoke", "videoPath": video_path, "name": "smoke-roi"})
        check("roi.load 回读一致", "result" in resp and abs(resp["result"].get("rect", {}).get("x", -1) - roi["x"]) < 1e-6, json.dumps(resp)[:160])
        resp = call("recognize.roi.list", {"taskId": "smoke", "videoPath": video_path})
        check("roi.list 包含 smoke-roi", "result" in resp and "smoke-roi" in resp["result"].get("rois", []), json.dumps(resp)[:160])

        # 3. 模板闭环：裁剪白块区域 → 模板列表 → 全帧匹配应找到目标
        resp = call(
            "recognize.template.save",
            {"taskId": "smoke", "name": "smoke-white-block", "videoPath": video_path, "timestamp": 0.0, "roi": roi},
        )
        check("template.save 成功", "result" in resp and resp["result"].get("path"), json.dumps(resp)[:160])
        resp = call("recognize.template.list")
        check("template.list 包含新模板", "result" in resp and "smoke-white-block" in resp["result"].get("templates", []), json.dumps(resp)[:160])
        resp = call(
            "recognize.template_match",
            {
                "taskId": "smoke",
                "videoPath": video_path,
                "templateName": "smoke-white-block",
                "frameTimestamps": [0.0, 1.0],
                "threshold": 0.6,
            },
        )
        matches = resp.get("result", {}).get("matches", [])
        check("template_match 找到匹配", len(matches) > 0, f"{len(matches)} matches " + json.dumps(resp)[:160])

        # 3c. 坐标值断言（评审复验标准 1）：模板为 ROI 裁剪图（x0.05,y0.4,15%x20%），
        # 期望 rect 即该 ROI 归一化坐标
        t0 = [m for m in matches if abs(m.get("timestamp", -1)) < 0.05]
        if t0:
            r = t0[0]["rect"]
            expected = roi  # 模板与 ROI 同区域
            diff = max(abs(r["x"] - expected["x"]), abs(r["y"] - expected["y"]),
                       abs(r["width"] - expected["width"]), abs(r["height"] - expected["height"]))
            check("全帧匹配坐标正确（误差<0.01）", diff < 0.01,
                  f"rect={json.dumps(r)} diff={diff:.4f}")
        else:
            check("全帧匹配坐标正确（误差<0.01）", False, "t=0 无匹配结果")

        # 3d. ROI 裁剪 vs 全帧坐标一致性：方块在 t=0 时位于像素 (20,100)，
        # 覆盖它的 ROI（左上 1/2 象限）内检出，且 rect 与全帧完全一致
        roi_cover = {"x": 0.0, "y": 0.0, "width": 0.5, "height": 0.75}
        resp = call(
            "recognize.template_match",
            {
                "taskId": "smoke",
                "videoPath": video_path,
                "templateName": "smoke-white-block",
                "frameTimestamps": [0.0],
                "threshold": 0.6,
                "roi": roi_cover,
            },
        )
        roi_matches = resp.get("result", {}).get("matches", [])
        if roi_matches and t0:
            rr = roi_matches[0]["rect"]
            rf = t0[0]["rect"]
            diff = max(abs(rr["x"] - rf["x"]), abs(rr["y"] - rf["y"]),
                       abs(rr["width"] - rf["width"]), abs(rr["height"] - rf["height"]))
            check("ROI 裁剪与全帧坐标一致（误差<0.01）", diff < 0.01,
                  f"roi_rect={json.dumps(rr)} full_rect={json.dumps(rf)} diff={diff:.4f}")
        else:
            check("ROI 裁剪与全帧坐标一致（误差<0.01）", False,
                  f"roi_matches={len(roi_matches)} full={len(t0)}")

        # 3e. ROI 外目标不出现：右下角 ROI 不覆盖 t=0 方块位置
        roi_outside = {"x": 0.5, "y": 0.6, "width": 0.5, "height": 0.4}
        resp = call(
            "recognize.template_match",
            {
                "taskId": "smoke",
                "videoPath": video_path,
                "templateName": "smoke-white-block",
                "frameTimestamps": [0.0],
                "threshold": 0.6,
                "roi": roi_outside,
            },
        )
        outside_matches = resp.get("result", {}).get("matches", [])
        check("ROI 外目标不出现", len(outside_matches) == 0,
              f"{len(outside_matches)} unexpected matches")

        # 3f. 纯色/低方差模板被拒绝：取画面左上无方块的纯色区域
        resp = call(
            "recognize.template.save",
            {"taskId": "smoke", "name": "smoke-solid", "videoPath": video_path, "timestamp": 0.0,
             "roi": {"x": 0.0, "y": 0.0, "width": 0.06, "height": 0.08}},
        )
        check("纯色模板保存仍成功（文件可写）", "result" in resp, json.dumps(resp)[:160])
        resp = call(
            "recognize.template_match",
            {"taskId": "smoke", "videoPath": video_path, "templateName": "smoke-solid", "frameTimestamps": [0.0]},
        )
        check("纯色模板被方差校验拒绝", "error" in resp and ("方差" in resp["error"]["message"] or "纯色" in resp["error"]["message"]),
              json.dumps(resp, ensure_ascii=False)[:200])

        # 3b. 不存在的模板应返回 JSON-RPC error（不是静默空结果）
        resp = call(
            "recognize.template_match",
            {"taskId": "smoke", "videoPath": video_path, "templateName": "no-such-template", "frameTimestamps": [0.0]},
        )
        check(
            "模板不存在返回 JSON-RPC error",
            "error" in resp and "模板" in resp["error"]["message"],
            json.dumps(resp, ensure_ascii=False)[:200],
        )

        # 4. OCR：坏视频路径 → JSON-RPC error；缺包时可读提示
        resp = call(
            "recognize.ocr",
            {"taskId": "smoke", "videoPath": "definitely-not-exists.mp4", "frameTimestamps": [0.0]},
        )
        check("OCR 坏路径返回 JSON-RPC error", "error" in resp, json.dumps(resp, ensure_ascii=False)[:200])
        resp = call(
            "recognize.ocr",
            {"taskId": "smoke", "videoPath": video_path, "frameTimestamps": [0.0], "lang": "ch"},
        )
        if "error" in resp:
            hint_ok = "paddleocr" in resp["error"]["message"] or "pytesseract" in resp["error"]["message"]
            check("OCR 缺包提示可读", hint_ok, json.dumps(resp, ensure_ascii=False)[:200])
        else:
            check("OCR 引擎可用并返回结果结构", "result" in resp and "results" in resp["result"], json.dumps(resp, ensure_ascii=False)[:160])

        # 5. shutdown 干净退出
        call("shutdown")
        proc.wait(timeout=10)
        check("shutdown 退出码为 0", proc.returncode == 0, f"exit={proc.returncode}")
        stderr_tail = proc.stderr.read().decode("utf-8", errors="replace").strip()
        check("stderr 无异常输出", not stderr_tail, stderr_tail[:200])
    except Exception as exc:
        check(f"冒烟测试执行异常: {exc}", False)
        proc.kill()
        proc.wait()
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()

    print()
    if failures:
        print(f"[FAIL] {len(failures)} 项失败: {', '.join(failures)}")
        return 1
    print("[OK] 全部冒烟项通过")
    return 0


if __name__ == "__main__":
    sys.exit(main())
