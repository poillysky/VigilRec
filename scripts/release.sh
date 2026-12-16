#!/usr/bin/env bash
# 打包发布：release 二进制 + config 样例 + 文档。
#
# 与 build.sh 的区别：build.sh 只管「编译出来能跑」，这里管「交出去能装」。
# 三项额外保证：
#   1. 产物目录名带平台与版本，避免用户把 macOS 包拷到 Linux 上；
#   2. 附 sha256 清单——分发包一旦损坏，装出来的服务会随机崩溃，
#      而用户无从判断是「包坏了」还是「软件有 bug」；
#   3. config 样例必须能被本二进制解析（解析失败直接退出），否则用户
#      照着样例改完起不来，第一印象就是「这软件不能用」。
set -euo pipefail

cd "$(dirname "$0")/.."

VERSION="${VERSION:-}"
if [[ -z "$VERSION" ]]; then
  VERSION="$(git describe --tags --abbrev=0 2>/dev/null | sed -E 's/^v//')"
fi
if [[ -z "$VERSION" ]]; then
  VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"(.*)".*/\1/')"
fi
VERSION="${VERSION:-0.0.0}"
OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH="$(uname -m)"
DIST="dist/vigilrecd-${VERSION}-${OS}-${ARCH}"

echo "==> 版本 $VERSION / 平台 ${OS}-${ARCH}"

# 前端必须真构建过：占位页打进去的发布包打开是空白页
if [[ ! -f web/out/index.html ]]; then
  echo "==> 未发现 web/out，先构建前端"
  (cd web && npm install --registry="${NPM_CONFIG_REGISTRY:-https://registry.npmmirror.com}" && npm run build)
fi
if grep -q "前端未构建" web/out/index.html 2>/dev/null; then
  echo "!! web/out/index.html 仍是 build.rs 写的占位页，拒绝打包" >&2
  exit 1
fi

echo "==> 构建 release"
SKIP_WEB=1 ./scripts/build.sh

BIN="target/release/vigilrecd"
if [[ -f "${BIN}.exe" ]]; then BIN="${BIN}.exe"; fi

rm -rf "$DIST"
mkdir -p "$DIST/docs" "$DIST/web-dist"
cp "$BIN" "$DIST/"
cp -R docs/. "$DIST/docs/"
cp config.example.yml "$DIST/" 2>/dev/null || cp config.yml "$DIST/config.example.yml"
cp README.md "$DIST/" 2>/dev/null || true
# 前端产物单独附一份：用户想改样式时不必重新装 node 工具链
cp -R web/out/. "$DIST/web-dist/"

echo "==> 校验 config 样例可被本二进制解析"
if ! "$DIST/$(basename "$BIN")" --check-config "$DIST/config.example.yml" >/dev/null 2>&1; then
  echo "!! config 样例无法被解析，拒绝打包（用户照样例改完会起不来）" >&2
  exit 1
fi

echo "==> 生成 sha256 清单"
( cd dist && find "$(basename "$DIST")" -type f -print0 | sort -z | xargs -0 sha256sum > "$(basename "$DIST").sha256" )

echo "==> 打包完成"
ls -lh "dist/$(basename "$DIST").sha256"
echo "目录：$DIST"
