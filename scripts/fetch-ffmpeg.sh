#!/usr/bin/env bash
# 拉取 ffmpeg（部署用，不 vendored）。对齐上游 BtbN/FFmpeg-Builds 实际资产名。
#
# 上游资产（latest release）：
#   ffmpeg-master-latest-{linux64|linuxarm64|win64|winarm64}-{gpl|lgpl}[-shared].{tar.xz|zip}
#   校验文件是单一 checksums.sha256（含所有资产条目）。
# 上游没有 macOS 产物；macOS 请用系统包管理器自装。
#
# 为什么需要这个脚本：`vigilrecd` 的自动更新模块（media-ffmpeg::release）可以下载，
# 但首次部署时进程还没起来。`tools/` 里的 ffmpeg 会被运行时自动识别
# （config.resolve_tools：默认裸名 ffmpeg/ffprobe 且 tools 目录存在时改写为绝对路径）。
#
# 铁律：
#   1. 先取 checksums.sha256 并按**本资产名**提取摘要再解压，校验不过不落盘；
#   2. 解压到临时目录、ffmpeg/ffprobe `-version` 冒烟通过后再搬进 tools/；
#   3. 写 ffmpeg-build.json 标记（字段与 Rust BuildMarker 一致），供后续自动更新沿用平台轨。
set -euo pipefail

cd "$(dirname "$0")/.."

TOOLS_DIR="${TOOLS_DIR:-tools}"
MIRROR="${FFMPEG_MIRROR:-}"
PLATFORM="${FFMPEG_PLATFORM:-}"
VARIANT="${FFMPEG_VARIANT:--gpl}"
BASE="${MIRROR:-https://github.com/BtbN/FFmpeg-Builds/releases/download/latest}"
BASE="${BASE%/}"

os="$(uname -s | tr '[:upper:]' '[:lower:]')"
arch="$(uname -m)"

if [[ -z "$PLATFORM" ]]; then
  case "${os}-${arch}" in
    linux-x86_64)   PLATFORM="linux64" ;;
    linux-aarch64|linux-arm64) PLATFORM="linuxarm64" ;;
    mingw*-x86_64|msys*-x86_64) PLATFORM="win64" ;;
    mingw*-aarch64|msys*-aarch64) PLATFORM="winarm64" ;;
    darwin-*) echo "!! 上游 FFmpeg-Builds 没有 macOS 产物，请用 brew install ffmpeg 或显式指定其他平台" >&2; exit 1 ;;
    *) echo "!! 不支持的平台 ${os}-${arch}，请用 FFMPEG_PLATFORM 显式指定（linux64/linuxarm64/win64/winarm64）" >&2; exit 1 ;;
  esac
fi

case "$PLATFORM" in
  linux64|linuxarm64) EXT="tar.xz" ;;
  win64|winarm64)     EXT="zip" ;;
  *) echo "!! 未知平台 $PLATFORM（支持 linux64 / linuxarm64 / win64 / winarm64）" >&2; exit 1 ;;
esac

case "$VARIANT" in
  -gpl|-gpl-shared|-lgpl|-lgpl-shared) ;;
  *) echo "!! 未知变体 $VARIANT（支持 -gpl / -gpl-shared / -lgpl / -lgpl-shared）" >&2; exit 1 ;;
esac

ASSET="ffmpeg-master-latest-${PLATFORM}${VARIANT}.${EXT}"
URL="${BASE}/${ASSET}"
SHA_URL="${BASE}/checksums.sha256"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

if command -v sha256sum >/dev/null 2>&1; then
  sha256_of() { sha256sum "$1" | awk '{print $1}' | tr 'A-Z' 'a-z'; }
elif command -v shasum >/dev/null 2>&1; then
  sha256_of() { shasum -a 256 "$1" | awk '{print $1}' | tr 'A-Z' 'a-z'; }
else
  echo "!! 需要 sha256sum 或 shasum 来校验下载文件" >&2
  exit 1
fi

echo "==> 下载校验文件 $SHA_URL"
if ! curl -fsSL --retry 3 --connect-timeout 30 -o "$TMP/checksums.sha256" "$SHA_URL"; then
  echo "!! 无法获取 checksums.sha256；拒绝安装未校验的二进制" >&2
  exit 1
fi
EXPECTED="$(awk -v asset="$ASSET" '
  /^[[:space:]]*#/ { next }
  NR == 1 && $1 == "SHA256" && index($0, "(" asset ")") > 0 { print tolower($NF); exit }
  $1 == "SHA256" && index($0, "(" asset ")") > 0 { print tolower($NF); exit }
  NF >= 2 {
    name = $2
    sub(/^\*/, "", name)
    sub(/.*\//, "", name)
    if (name == asset) { print tolower($1); exit }
  }
' "$TMP/checksums.sha256")"
if [[ ! "$EXPECTED" =~ ^[0-9a-f]{64}$ ]]; then
  echo "!! checksums.sha256 中找不到 $ASSET 的有效摘要（得到：${EXPECTED:-空}）" >&2
  exit 1
fi

echo "==> 下载 $URL"
curl -fL --retry 3 --connect-timeout 30 -o "$TMP/asset.$EXT" "$URL"

echo "==> 校验 sha256"
ACTUAL="$(sha256_of "$TMP/asset.$EXT")"
if [[ "$ACTUAL" != "$EXPECTED" ]]; then
  echo "!! sha256 不匹配：期望 $EXPECTED，实际 $ACTUAL" >&2
  exit 1
fi

echo "==> 解压"
mkdir -p "$TMP/x"
case "$EXT" in
  zip)
    if command -v unzip >/dev/null 2>&1; then
      unzip -q "$TMP/asset.$EXT" -d "$TMP/x"
    elif command -v 7z >/dev/null 2>&1; then
      7z x -y -o"$TMP/x" "$TMP/asset.$EXT" >/dev/null
    else
      echo "!! 解压 zip 需要 unzip 或 7z" >&2
      exit 1
    fi
    ;;
  tar.xz) tar -xf "$TMP/asset.$EXT" -C "$TMP/x" ;;
esac

FFMPEG_FOUND="$(find "$TMP/x" -type f \( -name 'ffmpeg' -o -name 'ffmpeg.exe' \) | head -1)"
if [[ -z "$FFMPEG_FOUND" ]]; then
  echo "!! 解压后找不到 ffmpeg" >&2
  exit 1
fi
BIN_DIR="$(dirname "$FFMPEG_FOUND")"
if [[ -z "$BIN_DIR" || ! -d "$BIN_DIR" ]]; then
  echo "!! 解压后 ffmpeg 路径异常" >&2
  exit 1
fi

echo "==> 冒烟检查"
FFMPEG_BIN="$BIN_DIR/ffmpeg"
[[ -f "${FFMPEG_BIN}.exe" ]] && FFMPEG_BIN="${FFMPEG_BIN}.exe"
if ! "$FFMPEG_BIN" -version >/dev/null 2>&1; then
  echo "!! ffmpeg -version 失败（架构/glibc 不匹配？）" >&2
  exit 1
fi
FFPROBE_BIN="$BIN_DIR/ffprobe"
[[ -f "${FFPROBE_BIN}.exe" ]] && FFPROBE_BIN="${FFPROBE_BIN}.exe"
if [[ ! -f "$FFPROBE_BIN" ]] || ! "$FFPROBE_BIN" -version >/dev/null 2>&1; then
  echo "!! ffprobe 缺失或 -version 失败" >&2
  exit 1
fi
VERSION_LINE="$("$FFMPEG_BIN" -version | head -1)"
echo "$VERSION_LINE"

echo "==> 安装到 $TOOLS_DIR"
mkdir -p "$TOOLS_DIR"
# 先备份再替换：反过来 rename 失败时旧文件已没，用户一份 ffmpeg 都不剩
INSTALLED_FILES=()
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
  INSTALLED_FILES+=("$name")
done

# JSON 字符串转义（version 行里可能有引号/反斜杠）
esc_yaml() { printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'; }
VERSION_JSON="$(esc_yaml "$VERSION_LINE")"
FILES_JSON="$(printf '"%s",' "${INSTALLED_FILES[@]}")"
FILES_JSON="[${FILES_JSON%,}]"
INSTALLED_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

cat > "$TOOLS_DIR/ffmpeg-build.json" <<JSON
{
  "archive_sha256": "$EXPECTED",
  "platform": "$PLATFORM",
  "variant": "$VARIANT",
  "files": $FILES_JSON,
  "version": "$VERSION_JSON",
  "installed_at": "$INSTALLED_AT"
}
JSON

echo "==> 完成：$TOOLS_DIR/ffmpeg"
echo "提示：若 config.yml 的 recorder.ffmpeg_path 仍为默认 ffmpeg，程序启动时会自动识别 $TOOLS_DIR/ 下的副本。"
