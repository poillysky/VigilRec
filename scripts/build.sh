#!/usr/bin/env bash
# 构建脚本：release 二进制 + 内嵌前端。
#
# 为什么不能只跑 `cargo build --release`：`crates/httpd/src/assets.rs` 用
# rust-embed 在**编译期**把 `web/dist` 打进二进制。dist 不存在时 build.rs 会
# 写一个占位页让编译通过——发布包里就会是「打开是空白页」的版本，而且
# 编译全程无错无警告，最容易被忽略。
#
# 所以这里先构建前端，再构建后端；前端构建失败直接退出，绝不产出「能编译
# 但前端是占位页」的 release。
set -euo pipefail

cd "$(dirname "$0")/.."

# 国内镜像（AGENTS.md：依赖一律走国内镜像）
export CARGO_NET_RETRY=5
export CARGO_HTTP_TIMEOUT=60
export NPM_CONFIG_REGISTRY="${NPM_CONFIG_REGISTRY:-https://registry.npmmirror.com}"

FEATURES="${FEATURES:-}"
SKIP_WEB="${SKIP_WEB:-0}"

echo "==> 检查工具链"
cargo --version
rustc --version

if [[ "$SKIP_WEB" != "1" ]]; then
  if [[ ! -d web ]]; then
    echo "!! 缺少 web/ 目录，无法构建前端；如只构建后端请设 SKIP_WEB=1" >&2
    exit 1
  fi
  echo "==> 安装前端依赖（npmmirror）"
  if [[ ! -d web/node_modules ]]; then
    (cd web && npm install --registry="$NPM_CONFIG_REGISTRY")
  fi
  echo "==> 类型检查（vue-tsc）"
  (cd web && npx vue-tsc --noEmit)
  echo "==> 构建前端（vite → web/dist）"
  (cd web && npm run build)
  if [[ ! -f web/dist/index.html ]]; then
    echo "!! 前端构建未产出 web/dist/index.html" >&2
    exit 1
  fi
else
  echo "==> SKIP_WEB=1，跳过前端（产物可能是占位页，勿用于发布）"
fi

echo "==> 构建 release 二进制"
if [[ -n "$FEATURES" ]]; then
  cargo build --release -p vigilrecd --features "$FEATURES"
else
  cargo build --release -p vigilrecd
fi

BIN="target/release/vigilrecd"
if [[ -f "${BIN}.exe" ]]; then BIN="${BIN}.exe"; fi
if [[ ! -x "$BIN" ]]; then
  echo "!! 未产出可执行文件 $BIN" >&2
  exit 1
fi

echo "==> 完成：$BIN"
ls -lh "$BIN"
"$BIN" --version 2>/dev/null || true
