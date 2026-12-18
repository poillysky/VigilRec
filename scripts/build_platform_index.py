#!/usr/bin/env python3
"""生成 platforms/index.json（平台插件索引）。

用法（仓库根执行）：
    python3 scripts/build_platform_index.py

扫描 platforms/*/manifest.yml 与同目录可选 adapter.wasm，写回 platforms/index.json。
只依赖 Python 标准库，不上传、不联网、不改 manifest。
"""

from __future__ import annotations

import hashlib
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_manifest(text: str) -> dict[str, str]:
    """只取索引需要的顶层标量字段（manifest 本体由 Rust 严格校验）。"""
    out: dict[str, str] = {}
    for line in text.splitlines():
        if not line or line[0].isspace() or line.startswith("#"):
            continue
        m = re.match(r"^([A-Za-z0-9_]+):\s*(.*)$", line)
        if not m:
            continue
        key, val = m.group(1), m.group(2).strip()
        if val and not val.startswith("[") and not val.startswith("{"):
            if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
                val = val[1:-1]
            out[key] = val
    return out


def main() -> int:
    pdir = ROOT / "platforms"
    entries = []
    for mf in sorted(pdir.glob("*/manifest.yml")):
        d = mf.parent
        meta = parse_manifest(mf.read_text(encoding="utf-8"))
        pid = meta.get("id") or d.name
        if pid != d.name:
            print(f"WARN: {mf} id={pid} 与目录名不一致", file=sys.stderr)
        version = meta.get("version", "")
        if not re.match(r"^\d+\.\d+\.\d+$", version):
            print(f"WARN: {pid} version={version!r} 不是 x.y.z", file=sys.stderr)
        entry = {
            "id": pid,
            "name": meta.get("name", pid),
            "version": version,
            "kind": meta.get("kind", "platform"),
            "adapter": meta.get("adapter", "builtin"),
            "manifest_url": f"{d.name}/manifest.yml",
            "manifest_sha256": sha256(mf),
        }
        wasm = d / "adapter.wasm"
        if wasm.is_file():
            entry["wasm_url"] = f"{d.name}/adapter.wasm"
            entry["wasm_sha256"] = sha256(wasm)
            entry["wasm_size"] = wasm.stat().st_size
        entries.append(entry)
    index = {"schema": 1, "plugins": entries}
    out = pdir / "index.json"
    out.write_text(
        json.dumps(index, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    print(f"wrote {out} ({len(entries)} plugins)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
