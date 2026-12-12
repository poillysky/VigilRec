#!/usr/bin/env bash
# 质量门禁：任何一步失败即退出（AGENTS.md 三、质量底线）。
#
# 顺序是刻意的：
#   1. fmt --check    —— 最便宜，格式不齐的代码没必要往下跑
#   2. clippy -D warnings —— 静态分析，能在测试前抓住大部分低级错误
#   3. cargo test --workspace —— 全量测试
#   4. 前端 vue-tsc   —— 前端类型错误在 cargo 里看不见
#   5. 台账一致性     —— 看板合计必须等于逐条统计
#
# 第 5 步为什么进 CI：台账是「哪些设计点已对齐」的唯一真相。合计行与逐条
# 状态不一致时，看板会显示「还剩 66 条」而实际只剩 60 条——评审时按看板
# 判断进度，偏差会一路累积到交付。
set -euo pipefail

cd "$(dirname "$0")/.."

SKIP_WEB="${SKIP_WEB:-0}"
SKIP_TESTS="${SKIP_TESTS:-0}"
QUICK="${QUICK:-0}"

step() { echo; echo "==> $*"; }

step "1/5 格式检查"
cargo fmt --all -- --check

step "2/5 静态分析（clippy -D warnings）"
cargo clippy --workspace --all-targets -- -D warnings

if [[ "$SKIP_TESTS" != "1" ]]; then
  step "3/5 全量测试"
  if [[ "$QUICK" == "1" ]]; then
    # 快速模式只跑库测试，跳过集成与文档测试
    cargo test --workspace --lib
  else
    cargo test --workspace
  fi
else
  echo "==> 3/5 已跳过（SKIP_TESTS=1）"
fi

if [[ "$SKIP_WEB" != "1" && -d web/node_modules ]]; then
  step "4/5 前端门禁（eslint + vue-tsc）"
  (cd web && npm run --silent check)
else
  echo "==> 4/5 已跳过（无 web/node_modules 或 SKIP_WEB=1）"
fi

step "5/5 台账一致性"
python3 scripts/check_ledger.py

echo
echo "全部通过。"
