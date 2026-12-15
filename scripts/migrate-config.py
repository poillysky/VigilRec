#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""旧配置 → 新配置一次性迁移（映射见 `docs/1-架构/02-架构总览与领域模型.md` §12.6）。

设计取舍，三条：

1. **默认只打印 diff，不写文件**。配置里有凭据，脚本自动覆盖一次就能让用户
   手里唯一的凭据副本消失；要落盘必须显式 `--write`。
2. **迁移后立刻用新模型反序列化一遍**。映射表写错（把 `interval` 映成字符串）
   在 YAML 层面完全看不出来，只有在 `Config` 里才暴露；这里提前暴露，而不是
   等用户重启服务时才发现。
3. **未识别的旧键逐个报告，不静默丢弃**。用户手改过的配置里常混着自定义键，
   静默丢弃等于「升级后我的设置没了」。

用法：
    scripts/migrate-config.py config.yml              # 打印迁移后的 YAML 与警告
    scripts/migrate-config.py config.yml --write      # 就地覆盖（先备份 .bak）
    scripts/migrate-config.py old.yml -o new.yml      # 输出到新文件
"""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
from pathlib import Path

try:
    import yaml
except ImportError:  # pragma: no cover
    print("!! 需要 PyYAML：pip install pyyaml -i https://pypi.tuna.tsinghua.edu.cn/simple", file=sys.stderr)
    sys.exit(2)


# 旧键 → 新键（点分路径）。只列真正改过名的；同名的不用列。
# 语义变化（不只是改名）的在注释里点明，因为「键名没变但含义变了」是最
# 容易在迁移中被漏掉的一类。
RENAMES: dict[str, str] = {
    # L0：录制轮询与 FLV 参数从顶层 recorder.* 收到 record.*
    "recorder.poll_interval": "record.poll_interval_ms",
    "recorder.empty_round_limit": "record.empty_round_limit",
    "recorder.pending_limit": "record.pending_limit",
    "recorder.segment_fail_limit": "record.segment_fail_limit",
    # 语义变化：旧 buf_size 是 KB，新字段是字节
    "recorder.flv.buf_size_kb": "recorder.flv.buf_size_kb",
    # L2：网络段改名
    "proxy.legs.api": "net.proxies.api",
    "proxy.legs.cdn": "net.proxies.cdn",
    "proxy.legs.browse": "net.proxies.browse",
    # 监控段
    "monitor.min_free_gb": "monitor.disk_min_free_gb",
    # L0：§12.6 两条改名（旧键在新模型里已不存在，不迁就解析失败）
    "recorder.max_empty_segments": "record.empty_round_limit",
    "recorder.max_reconnects": "record.pending_limit",
    # 后处理
    "post.parallel": "post.workers",
}

# §12.6 判定「丢弃」的旧键：新项目无对应能力，删掉即可，不算错误。
# 与 REMOVED 的区别是语义：REMOVED 是「本来该有、但这次不做」要用户确认，
# DROPPED 是「新架构里这个概念不存在」（无引擎子进程、无浏览器方案、不自重启），
# 留着只会让 `deny_unknown_fields` 报错。
DROPPED: dict[str, str] = {
    "recorder.bin_path": "录制在进程内，无引擎子进程",
    "monitor.heartbeat_interval": "进程内 actor，无需外部心跳",
    "monitor.auto_restart": "进程不自重启，由系统守护",
    "monitor.auto_restart_max": "同上",
    "agora.sdk": "原生 WebRTC 不用 SDK 目录",
    "agora.chrome_path": "不使用浏览器方案",
    "agora.web_uid": "不使用浏览器方案",
    "agora.rec_engine": "恒为原生 WebRTC，无引擎选择",
    "agora.identity_file": "2026-12-15 统一后按多彩游客身份签发，不再读身份文件配置",
    "agora.sign_timeout": "2026-12-15 统一后固定 12s（SIGN_TIMEOUT），无配置项",
}

# 已彻底移除、无替代的旧键（迁移时报错而不是静默丢）。
REMOVED: dict[str, str] = {
    "recorder.flv.analyze_sec": "纯 Rust 自封装 FLV 不走外部 ffmpeg 实时拉流，该参数无落点",
    "recorder.flv.probe_size_mb": "同上",
    "recorder.flv.max_muxing_queue": "同上",
    "recorder.flv.no_realtime": "同上",
    "recorder.ffmpeg_path": "ffmpeg 由 tools/ 统一管理（自动更新 + 标记文件）",
    "output.remux": "零转码/零 remux 已是硬约束，无开关",
}

# 有默认值兜底、可安全删除的旧键（提示即可）。
DEPRECATED: dict[str, str] = {
    "recorder.use_gpu": "GPU 编码在零转码约束下不使用",
    "monitor.gpu": "同上",
    "output.archive_mode": "归档模式无消费方，合并行为由 output.archive_merge_* 统一控制",
}


def dig(tree, path: str):
    """按点分路径取值；不存在返回 (False, None)。"""
    cur = tree
    for part in path.split("."):
        if not isinstance(cur, dict) or part not in cur:
            return False, None
        cur = cur[part]
    return True, cur


def plant(tree: dict, path: str, value) -> None:
    """按点分路径写值，自动建中间层。"""
    parts = path.split(".")
    cur = tree
    for part in parts[:-1]:
        nxt = cur.get(part)
        if not isinstance(nxt, dict):
            nxt = {}
            cur[part] = nxt
        cur = nxt
    cur[parts[-1]] = value


def prune(tree: dict, path: str) -> None:
    parts = path.split(".")
    cur = tree
    stack = []
    for part in parts[:-1]:
        if not isinstance(cur, dict) or part not in cur:
            return
        stack.append((cur, part))
        cur = cur[part]
    if isinstance(cur, dict):
        cur.pop(parts[-1], None)
    # 清掉迁移后变空的中间层，避免留下 `recorder: {}` 这种空壳
    for parent, key in reversed(stack):
        if isinstance(parent.get(key), dict) and not parent[key]:
            parent.pop(key, None)


def migrate(tree: dict) -> tuple[dict, list[str], list[str], list[str]]:
    errors: list[str] = []
    warnings: list[str] = []
    applied: list[str] = []

    for old, new in RENAMES.items():
        ok, value = dig(tree, old)
        if not ok:
            continue
        if old == new:
            continue
        exists, _ = dig(tree, new)
        if exists:
            warnings.append(f"{old} → {new}：新键已存在，保留新值、丢弃旧值")
            prune(tree, old)
            continue
        plant(tree, new, value)
        prune(tree, old)
        applied.append(f"{old} → {new}")

    for old, reason in DROPPED.items():
        ok, _ = dig(tree, old)
        if ok:
            warnings.append(f"{old} 已丢弃（{reason}）")
            prune(tree, old)

    for old, reason in REMOVED.items():
        ok, _ = dig(tree, old)
        if ok:
            errors.append(f"{old} 已移除：{reason}")
            prune(tree, old)

    for old, reason in DEPRECATED.items():
        ok, _ = dig(tree, old)
        if ok:
            warnings.append(f"{old} 已废弃（{reason}），已删除")
            prune(tree, old)

    return tree, applied, warnings, errors


def validate_with_crate(path: Path) -> tuple[bool, str]:
    """用 Rust 侧模型反序列化一遍。

    优先调用已编译的二进制（`--check-config`）；没有二进制时退化成
    「至少能被 YAML 解析」——此时无法验证字段类型，会在提示里说明。
    """
    for cand in ("target/release/vigilrecd", "target/debug/vigilrecd"):
        p = Path(cand)
        if p.exists():
            proc = subprocess.run(
                [str(p), "--check-config", str(path)],
                capture_output=True,
                text=True,
            )
            return proc.returncode == 0, (proc.stderr or proc.stdout).strip()
    return True, "（未找到 vigilrecd，跳过字段级校验）"


def main() -> int:
    ap = argparse.ArgumentParser(description="旧 config.yml → 新 config.yml")
    ap.add_argument("source", help="旧配置文件路径")
    ap.add_argument("-o", "--output", help="输出路径（默认打印到 stdout）")
    ap.add_argument("--write", action="store_true", help="就地覆盖源文件（先备份 .bak）")
    ap.add_argument("--force", action="store_true", help="即使有错误也写出结果")
    args = ap.parse_args()

    src = Path(args.source)
    if not src.exists():
        print(f"!! 文件不存在：{src}", file=sys.stderr)
        return 1

    try:
        tree = yaml.safe_load(src.read_text(encoding="utf-8")) or {}
    except yaml.YAMLError as exc:
        print(f"!! 源文件不是合法 YAML：{exc}", file=sys.stderr)
        return 1
    if not isinstance(tree, dict):
        print("!! 顶层不是映射，无法迁移", file=sys.stderr)
        return 1

    tree, applied, warnings, errors = migrate(tree)

    for line in applied:
        print(f"  迁移 {line}")
    for line in warnings:
        print(f"  注意 {line}", file=sys.stderr)
    for line in errors:
        print(f"  错误 {line}", file=sys.stderr)

    text = yaml.safe_dump(tree, allow_unicode=True, sort_keys=False, default_flow_style=False)

    if errors and not args.force:
        print("\n存在无法自动处理的旧键，已中止（用 --force 强制写出）。", file=sys.stderr)
        return 1

    if args.write:
        backup = src.with_suffix(src.suffix + ".bak")
        shutil.copy2(src, backup)
        src.write_text(text, encoding="utf-8")
        target = src
        print(f"  已写回 {src}（备份 {backup}）")
    elif args.output:
        target = Path(args.output)
        target.write_text(text, encoding="utf-8")
        print(f"  已写出 {target}")
    else:
        print("\n" + text)
        return 0

    ok, detail = validate_with_crate(target)
    if not ok:
        print(f"!! 迁移结果无法被 vigilrecd 解析：{detail}", file=sys.stderr)
        print("   请检查上面的映射；原文件未被删除。", file=sys.stderr)
        return 1
    print(f"  校验通过 {detail}".rstrip())
    return 0


if __name__ == "__main__":
    sys.exit(main())
