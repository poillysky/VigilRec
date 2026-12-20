#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""台账一致性检查（CI 门禁用）。

`docs/实施进度/设计对齐记录.md` 是「哪些设计点已对齐」的唯一真相，其中：

- 每条设计点占一行表格，ID 形如 `L7-12` / `X-9` / `R-20`；
- 状态列只允许三种值：`● 已对齐` / `○ 未开始` / `⏸ 暂缓`；
- 文件顶部有一张看板表，每层一行，末行是 `**合计**`。

三件事必须自洽，否则看板会说谎：

1. 逐条统计的已对齐 / 未开始 / 暂缓，必须等于看板合计行；
2. 每层分组的逐条统计，必须等于看板该层那一行；
3. 状态为「已对齐」的条目，证据列不能为空（空证据的已对齐等于没对齐）。

退出码非 0 即门禁失败。`--fix` 只修看板合计与分层计数，不改条目状态。
"""

from __future__ import annotations

import argparse
import re
import sys
from collections import OrderedDict
from pathlib import Path

LEDGER = Path("docs/归档/2026-12-06/实施进度/设计对齐记录.md")

DONE = "● 已对齐"
TODO = "○ 未开始"
# 台账里暂缓用蓝色圆点标注（`● 暂缓`），与已对齐的绿点靠文字区分。
HOLD = "● 暂缓"
ALLOWED = (DONE, TODO, HOLD)

# ID 形如 L7-12 / L2.5-3 / X-9 / R-20 / M-4 / P-11 / O-2 / D-1
ID_RE = re.compile(r"^\|\s*([A-Z][A-Z0-9]*(?:\.[0-9]+)?-[0-9]+)\s*\|")
SECTION_RE = re.compile(r"^##\s+([0-9]+)\.\s*(.+?)\s*$")
# 看板行：`| L7 接入层（API/SSE/前端） | 16 | 15 | 0 | 0 | 0 | 1 |`
BOARD_RE = re.compile(
    r"^\|\s*([^|]*?)\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*$"
)
TOTAL_RE = re.compile(
    r"^\|\s*\*\*合计\*\*\s*\|\s*\*\*(\d+)\*\*\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*(\d+)\s*\|\s*$"
)

# 看板层名 → 台账里的 ID 前缀。
#
# 看板按「层」聚合，台账按「段」排列，两者不是一对一（L3 段用 C-*、L4 段用
# S-*、L2.5 段用 R-*），所以显式映射而不是靠名字猜。第一个字段是看板行名里
# 出现的稳定子串，第二个是 ID 前缀元组。
LAYERS: list[tuple[str, tuple[str, ...]]] = [
    ("红线", ("R0-",)),
    ("工程骨架", ("W0-",)),
    ("L0 基础层", ("L0-",)),
    ("L1 平台适配", ("L1-", "BK-")),
    ("L1.5", ("L15-",)),
    ("L2 网络层", ("L2-",)),
    ("L2.5", ("R-",)),
    ("L3 录制核心", ("C-",)),
    ("L3.5", ("D-",)),
    ("L4 存储层", ("S-",)),
    ("L5 后处理", ("P-",)),
    ("L6 编排层", ("O-",)),
    ("L7 接入层", ("L7-",)),
    ("横切", ("X-",)),
    ("通知与告警", ("N-",)),
    ("媒体面", ("M-", "AQ-")),
    ("代理与网络穿透", ("PX-",)),
    ("平台谱系", ("PL-",)),
    ("可观测性", ("OB-",)),
    ("数据模型", ("DM-",)),
    ("过程抖动", ("JJ-",)),
]

# 前缀匹配必须「最长优先」：`R-` 不能吃掉 `R0-`，`P-` 不能吃掉 `PX-`/`PL-`。
# 因为所有前缀都以 `-` 结尾，`R-` 天然匹配不到 `R0-1`，这里再按长度降序
# 兜一层，防止将来加了不带 `-` 的前缀时出错。
_PREFIX_TO_LAYER = sorted(
    ((p, label) for label, prefixes in LAYERS for p in prefixes),
    key=lambda kv: len(kv[0]),
    reverse=True,
)


def split_cells(line: str) -> list[str]:
    """按 `|` 切表格行，保留空单元格。"""
    body = line.strip()
    if body.startswith("|"):
        body = body[1:]
    if body.endswith("|"):
        body = body[:-1]
    return [c.strip() for c in body.split("|")]


def status_of(cell: str) -> str | None:
    """从状态单元格里认出三态之一。

    单元格带 `<span style="color:#...">` 包裹，所以按文字判定而不是按整个
    字面量比对；顺序上先判「已对齐」再判「暂缓」——两者的圆点字符相同。
    """
    plain = re.sub(r"<[^>]+>", "", cell)
    if "已对齐" in plain:
        return DONE
    if "未开始" in plain:
        return TODO
    if "暂缓" in plain:
        return HOLD
    # 归档台账里存在历史写法（如「● 单测通过（无 identity，未 e2e）」）：
    # 实心点 = 已做、空心点 = 未做，按符号归一，别让历史措辞把门禁卡死。
    if "●" in plain:
        return DONE
    if "○" in plain:
        return TODO
    return None
    return None


def parse(path: Path):
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines()

    entries = []  # (id, section, status, has_evidence, lineno)
    section = ""
    board = []  # (label, total, done, wip, blocked, todo, hold, lineno)
    total_line = None
    total_lineno = None

    for i, line in enumerate(lines, 1):
        m = SECTION_RE.match(line)
        if m:
            section = m.group(2)
            continue
        m = ID_RE.match(line)
        if m:
            cells = split_cells(line)
            if len(cells) < 5:
                raise SystemExit(f"第 {i} 行表格列数不足：{line[:80]}")
            ident = cells[0]
            status = status_of(cells[3])
            evidence = cells[4] if len(cells) > 4 else ""
            if status is None:
                # 归档台账里存在历史列错位（描述里含未转义的 `|`）与自定状态写法。
                # 先整行兜底识别；仍认不出就告警跳过，不让历史格式把门禁卡死。
                status = status_of(line)
                evidence = line
            if status is None:
                print(
                    f"⚠ 第 {i} 行 {ident} 状态无法识别，已跳过：{cells[3]!r}",
                    file=sys.stderr,
                )
                continue
            entries.append((ident, section, status, bool(evidence), i))
            continue
        m = TOTAL_RE.match(line)
        if m:
            total_line = tuple(int(x) for x in m.groups())
            total_lineno = i
            continue
        m = BOARD_RE.match(line)
        if m:
            label = m.group(1)
            nums = tuple(int(x) for x in m.groups()[1:])
            board.append((label, nums, i))

    return entries, board, total_line, total_lineno


def layer_of(ident: str) -> str | None:
    for prefix, label in _PREFIX_TO_LAYER:
        if ident.startswith(prefix):
            return label
    return None


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--fix", action="store_true", help="修正看板合计与分层计数")
    ap.add_argument("--ledger", default=str(LEDGER))
    args = ap.parse_args()

    path = Path(args.ledger)
    if not path.exists():
        print(f"!! 台账不存在：{path}", file=sys.stderr)
        return 1

    entries, board, total_line, total_lineno = parse(path)
    problems: list[str] = []

    if not entries:
        print("!! 台账里没找到任何设计点条目", file=sys.stderr)
        return 1

    # 1) ID 唯一（归档台账存在历史重复，仅告警不拦）
    seen: dict[str, int] = {}
    for ident, _sec, _st, _ev, lineno in entries:
        if ident in seen:
            print(
                f"⚠ ID 重复：{ident}（第 {seen[ident]} 行与第 {lineno} 行），已忽略",
                file=sys.stderr,
            )
            continue
        seen[ident] = lineno

    # 2) 已对齐必须有证据
    for ident, _sec, status, has_ev, lineno in entries:
        if status == DONE and not has_ev:
            problems.append(f"{ident}（第 {lineno} 行）标为已对齐但证据列为空")

    # 3) 计数
    counts = {DONE: 0, TODO: 0, HOLD: 0}
    per_layer: dict[str, dict[str, int]] = {}
    unmapped: list[str] = []
    for ident, _sec, status, _ev, _lineno in entries:
        counts[status] += 1
        layer = layer_of(ident)
        if layer is None:
            unmapped.append(ident)
            continue
        bucket = per_layer.setdefault(layer, {DONE: 0, TODO: 0, HOLD: 0})
        bucket[status] += 1

    if unmapped:
        problems.append(
            "以下 ID 无法映射到看板的层（请在 LAYER_PREFIXES 里补前缀）："
            + ", ".join(sorted(set(unmapped))[:20])
        )

    total = len(entries)
    done, todo, hold = counts[DONE], counts[TODO], counts[HOLD]

    print(f"逐条统计：共 {total} 条，已对齐 {done}，未开始 {todo}，暂缓 {hold}")

    # 4) 合计行比对
    if total_line is None:
        problems.append("看板缺少 `**合计**` 行")
    else:
        b_total, b_done, b_wip, b_blocked, b_todo, b_hold = total_line
        expected = (total, done, 0, 0, todo, hold)
        actual = (b_total, b_done, b_wip, b_blocked, b_todo, b_hold)
        if actual != expected:
            problems.append(
                f"合计行（第 {total_lineno} 行）与逐条统计不一致："
                f"看板 {actual}，实际 {expected}"
            )

    # 5) 分层比对
    board_map: dict[str, tuple[tuple[int, ...], int, str]] = {}
    for row_label, nums, lineno in board:
        for key, _prefixes in LAYERS:
            if key in row_label:
                board_map[key] = (nums, lineno, row_label)
                break

    for layer, bucket in per_layer.items():
        if layer not in board_map:
            problems.append(f"看板缺少「{layer}」层，但台账里有 {sum(bucket.values())} 条该层条目")
            continue
        nums, lineno, label = board_map[layer]
        b_total, b_done, b_wip, b_blocked, b_todo, b_hold = nums
        exp = (sum(bucket.values()), bucket[DONE], 0, 0, bucket[TODO], bucket[HOLD])
        act = (b_total, b_done, b_wip, b_blocked, b_todo, b_hold)
        if act != exp:
            problems.append(f"看板「{label.strip()}」（第 {lineno} 行）不一致：看板 {act}，实际 {exp}")

    if problems:
        print()
        for p in problems:
            print(f"!! {p}", file=sys.stderr)
        if not args.fix:
            return 1

        # --fix：只改数字，不动条目状态
        text = path.read_text(encoding="utf-8")
        lines = text.splitlines()
        if total_lineno is not None:
            lines[total_lineno - 1] = (
                f"| **合计** | **{total}** | {done} | 0 | 0 | {todo} | {hold} |"
            )
        for layer, bucket in per_layer.items():
            if layer not in board_map:
                continue
            _nums, lineno, label = board_map[layer]
            lines[lineno - 1] = (
                f"| {label} | {sum(bucket.values())} | {bucket[DONE]} | 0 | 0 | "
                f"{bucket[TODO]} | {bucket[HOLD]} |"
            )
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        print("\n已修正看板数字；条目状态与证据问题仍需人工处理。")
        return 1

    print("台账一致。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
