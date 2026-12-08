#!/usr/bin/env bash
# 拉取 ffmpeg（部署用，不 vendored）。对齐 17§13.3 的资产命名与校验流程。
#
# 为什么要单独一个脚本：`vigilrecd` 自带自动更新（`crates/media-ffmpeg/src/release.rs`），
# 但那需要进程在跑。首次部署时进程还没起来，用户手上也没有 ffmpeg——
# 这个脚本就是「装机器时跑一次」的入口。
#
# 三项与自动更新一致的铁律（否则装出来的 ffmpeg 会莫名其妙跑不起来）：
#   1. 先下 .sha256 校验再解压，校验不过绝不落盘到 tools/；
#   2. 解压到临时目录、冒烟 `-version` 通过后再搬进 tools/；
#   3. 记录 build marker，让后续自动更新知道当前用的是哪条轨（默认 / -legacy）。
set -euo pipefail

cd "$(dirname "$0")/.."

TOOLS_DIR="${TOOLS_DIR:-tools}"
MIRROR="${FFMPEG_MIRROR:-}"
PLATFORM="${FFMPEG_PLATFORM:-}"
VARIANT="${FFMPEG_VARIANT:-}"
BASE="${MIRROR:-https://github.com/BtbN/FFmpeg-Builds/releases/download/latest}"
BASE="${BASE%/}"

os="$(uname -s | tr '[:upper:]' '[:lower:]')"
arch="$(uname -m)"

if [[ -z "$PLATFORM" ]]; then
  case "${os}-${arch}" in
    linux-x86_64)   PLATFORM="linux64" ;;
    linux-aarch64)  PLATFORM="linuxarm64" ;;
    linux-arm64)    PLATFORM="linuxarm64" ;;
    darwin-arm64)   PLATFORM="macosarm64" ;;
    mingw*-x86_64|msys*-x86_64) PLATFORM="win64" ;;
    *) echo "!! 不支持的平台 ${os}-${arch}，请用 FFMPEG_PLATFORM 显式指定" >&2; exit 1 ;;
  esac
fi

case "$PLATFORM" in
  win64|winarm64) EXT="7z" ;;
  *) EXT="tar.xz" ;;
esac

ASSET="ffmpeg-latest-${PLATFORM}${VARIANT}.${EXT}"
URL="${BASE}/${ASSET}"
SHA_URL="${URL}.sha256"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "==> 下载校验文件 $SHA_URL"
if ! curl -fsSL --retry 3 --connect-timeout 30 -o "$TMP/asset.sha256" "$SHA_URL"; then
  echo "!! 无法获取 sha256；拒绝安装未校验的二进制" >&2
  exit 1
fi
EXPECTED="$(awk '{print $1}' "$TMP/asset.sha256" | head -1 | tr 'A-Z' 'a-z')"
if [[ ! "$EXPECTED" =~ ^[0-9a-f]{64}$ ]]; then
  echo "!! sha256 文件格式不对：$EXPECTED" >&2
  exit 1
fi

echo "==> 下载 $URL"
curl -fL --retry 3 --connect-timeout 30 -o "$TMP/asset.$EXT" "$URL"

echo "==> 校验 sha256"
ACTUAL="$(sha256sum "$TMP/asset.$EXT" | awk '{print $1}' | tr 'A-Z' 'a-z')"
if [[ "$ACTUAL" != "$EXPECTED" ]]; then
  echo "!! sha256 不匹配：期望 $EXPECTED，实际 $ACTUAL" >&2
  exit 1
fi

echo "==> 解压"
mkdir -p "$TMP/x"
case "$EXT" in
  7z)  7z x -y -o"$TMP/x" "$TMP/asset.$EXT" >/dev/null ;;
  tar.xz) tar -xf "$TMP/asset.$EXT" -C "$TMP/x" ;;
esac

BIN_DIR="$(dirname "$(find "$TMP/x" -type f -name 'ffmpeg' -o -type f -name 'ffmpeg.exe' | head -1)")"
if [[ -z "$BIN_DIR" || ! -d "$BIN_DIR" ]]; then
  echo "!! 解压后找不到 ffmpeg" >&2
  exit 1
fi

echo "==> 冒烟检查"
FFMPEG_BIN="$BIN_DIR/ffmpeg"
[[ -f "${FFMPEG_BIN}.exe" ]] && FFMPEG_BIN="${FFMPEG_BIN}.exe"
if ! "$FFMPEG_BIN" -version >/dev/null 2>&1; then
  echo "!! ffmpeg -version 失败（静态构建缺 glibc 符号？试试 FFMPEG_PLATFORM=linux64 FFMPEG_VARIANT=-legacy）" >&2
  exit 1
fi
"$FFMPEG_BIN" -version | head -1

echo "==> 安装到 $TOOLS_DIR"
mkdir -p "$TOOLS_DIR"
# 先备份再替换：反过来 rename 失败时旧文件已没，用户一份 ffmpeg 都不剩
for name in ffmpeg ffprobe ffplay; do
  src="$BIN_DIR/$name"
  [[ -f "$src.exe" ]] && src="$src.exe"
  [[ -f "$src" ]] || continue
  dst="$TOOLS_DIR/$name"
  [[ -f "$dst.exe" ]] && dst="$dst.exe"
  if [[ -f "$dst" ]]; then mv -f "$dst" "$dst.old"; fi
  cp -f "$src" "$dst"
  chmod 755 "$dst"
  rm -f "$dst.old"
done

cat > "$TOOLS_DIR/ffmpeg-build.json" <<JSON
{
  "archive_sha256": "$EXPECTED",
  "platform": "$PLATFORM",
  "variant": "$VARIANT",
  "files": ["ffmpeg", "ffprobe", "ffplay"],
  "version": "latest",
  "installed_at": $(date +%s)
}
JSON

echo "==> 完成：$TOOLS_DIR/ffmpeg"
"$TOOLS_DIR/ffmpeg" -version | head -1
