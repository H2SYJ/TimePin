#!/usr/bin/env python3
"""Fail fast when bundled resource paths exceed the Windows bundler limit (3.11+).

NSIS does not use long-path-aware APIs: it fails with `File: failed opening file`
once an absolute bundled path reaches ~260 characters. The longest source is a
`.pyc` deep inside `runtime/python/Lib/.../__pycache__/`, so the failure depends
on the repository checkout root — a checkout that builds on a hosted runner can
fail on a deeper local or self-hosted path. This check is deterministic: it
measures the real resource trees, maps them to the paths makensis will open, and
reports the exact offending entries before the long compile+bundle run.
"""
from __future__ import annotations

import argparse
import sys
from pathlib import Path

# Paths makensis must open must stay strictly below 260 characters.
MAX_PATH = 259
# Resources land next to the target executable before bundling.
TARGET_PREFIX = Path("src-tauri") / "target"
RESOURCE_DIRS = ("runtime", "plugins")


def bundled_files(root: Path, target: str, limit: int) -> tuple[list[str], list[str]]:
    """Return (present resource dirs, bundled paths over the limit)."""
    scanned = []
    worst = []
    for name in RESOURCE_DIRS:
        source = root / name
        if not source.is_dir():
            continue
        scanned.append(name)
        staged = TARGET_PREFIX / target / "release" / name
        for path in source.rglob("*"):
            if not path.is_file():
                continue
            bundled = staged / path.relative_to(source)
            text = (root / bundled).as_posix()
            if len(text) > limit:
                worst.append(text)
    return scanned, sorted(worst, key=len, reverse=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1],
                        help="repository checkout root (default: script's repo)")
    parser.add_argument("--target", default="x86_64-pc-windows-msvc",
                        help="Rust target triple used for the release build")
    parser.add_argument("--limit", type=int, default=MAX_PATH,
                        help="absolute path length budget for bundled files")
    args = parser.parse_args()
    root = args.root.resolve()
    scanned, worst = bundled_files(root, args.target, args.limit)
    if not scanned:
        print("No runtime/ or plugins/ resources present; nothing to check yet.")
        return 0
    if worst:
        show = "\n  ".join(f"{len(p)} chars  {p}" for p in worst[:10])
        allowed = args.limit - max(len(p) - len(root.as_posix()) for p in worst)
        print(f"{len(worst)} bundled path(s) exceed {args.limit} chars under {root}:\n  {show}\n"
              f"Checkout/build root must be at most {allowed} chars "
              f"(currently {len(root.as_posix())}). Use a short root such as C:\\tp.",
              file=sys.stderr)
        return 1
    longest = None
    for name in scanned:
        for path in (root / name).rglob("*"):
            if path.is_file():
                bundled = (root / TARGET_PREFIX / args.target / "release" / name
                           / path.relative_to(root / name)).as_posix()
                if longest is None or len(bundled) > len(longest):
                    longest = bundled
    margin = args.limit - len(longest) if longest else args.limit
    print(f"Bundled paths fit: longest is {len(longest)} chars "
          f"({margin} chars of headroom) under {root}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
