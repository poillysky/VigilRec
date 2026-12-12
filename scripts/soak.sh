#!/usr/bin/env bash
# 故障注入 soak（审计台账 D-04，docs/01 §8 P2-2）。
#
# 为什么用它：单元测试和门禁只能证明「代码路径能跑通」，证明不了「连续跑下去
# 不崩、不漏任务、不涨内存」。本脚本把真实的 `vigilrecd` 拉起来，喂一路本机
# 生成的 HLS 直播，按时间表注入真实故障（断流、源站宕机、分片损坏、进程挂起、
# 磁盘水位、进程被 KILL 后重启），全程采样健康度与资源，最后出一份可核对的报告。
#
# 用法：
#   scripts/soak.sh                      # 默认 15 分钟
#   SOAK_SECONDS=480 scripts/soak.sh     # 8 分钟短跑（提交前回归）
#   SOAK_SECONDS=86400 scripts/soak.sh   # 真实 24h（部署机/边缘机执行）
#
# 依赖：ffmpeg/ffprobe、python3、curl。产物全部落在 logs/soak/<时间戳>/（不入库）。
# 退出码：0 = 全部硬性检查通过；1 = 有硬性检查失败（报告里逐条列明）。
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${SOAK_BIN:-$REPO_ROOT/target/debug/vigilrecd}"
DURATION="${SOAK_SECONDS:-900}"
RPC_PORT="${SOAK_RPC_PORT:-18880}"
HTTP_PORT="${SOAK_HTTP_PORT:-18881}"
STAMP="$(date +%Y%m%d-%H%M%S)"
WORK="${SOAK_WORK:-$REPO_ROOT/logs/soak/$STAMP}"

ORIGIN="$WORK/origin"
STAGING="$WORK/media/staging"
ARCHIVE="$WORK/media/archive"
LOGDIR="$WORK/logs"
CFG="$WORK/config.yml"
OUT="$WORK/daemon.out"
SAMPLES="$WORK/samples.csv"
REPORT="$WORK/report.md"

ORIGIN_PID=""
HTTP_PID=""
DAEMON_PID=""
CRASHES=0
RESTARTS=0
HEALTH_FAIL=0

log() { printf '[%s] %s\n' "$(date +%H:%M:%S)" "$*"; }
fail() { printf '[%s] !! %s\n' "$(date +%H:%M:%S)" "$*" >&2; }

cleanup() {
  [[ -n "$DAEMON_PID" ]] && kill "$DAEMON_PID" 2>/dev/null
  [[ -n "$ORIGIN_PID" ]] && kill "$ORIGIN_PID" 2>/dev/null
  [[ -n "$HTTP_PID" ]] && kill "$HTTP_PID" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT INT TERM

prepare() {
  mkdir -p "$ORIGIN" "$STAGING" "$ARCHIVE" "$LOGDIR" "$WORK/media/damaged"
  if [[ ! -x "$BIN" ]]; then
    fail "找不到可执行文件：$BIN（先 cargo build -p vigilrecd）"
    exit 1
  fi
  if [[ "$DURATION" -lt 120 ]]; then
    fail "SOAK_SECONDS=$DURATION 太短，故障时间表没有恢复窗口；已按 120 秒执行"
    DURATION=120
  fi
}

# 生成一段 20 秒测试素材；循环推成 HLS 直播，as-live 节奏（-re）。
gen_clip() {
  log "生成测试素材"
  ffmpeg -hide_banner -loglevel error -y \
    -f lavfi -i "testsrc2=size=640x360:rate=25" \
    -f lavfi -i "sine=frequency=440:sample_rate=44100" \
    -t 20 -c:v libx264 -preset ultrafast -g 25 -pix_fmt yuv420p \
    -c:a aac -b:a 64k "$WORK/clip.mp4" || {
    fail "测试素材生成失败"
    exit 1
  }
}

start_origin() {
  ffmpeg -hide_banner -loglevel warning -re -stream_loop -1 -i "$WORK/clip.mp4" \
    -c copy -f hls -hls_time 2 -hls_list_size 6 \
    -hls_flags delete_segments+independent_segments \
    -hls_segment_filename "$ORIGIN/seg_%05d.ts" "$ORIGIN/live.m3u8" \
    >"$WORK/origin.log" 2>&1 &
  ORIGIN_PID=$!
  log "源站 ffmpeg 启动 pid=$ORIGIN_PID"
}

start_http() {
  (cd "$ORIGIN" && python3 -m http.server "$HTTP_PORT" --bind 127.0.0.1 \
    >"$WORK/http.log" 2>&1) &
  HTTP_PID=$!
  local i=0
  while (( i < 50 )); do
    if curl -fsS --max-time 2 "http://127.0.0.1:$HTTP_PORT/live.m3u8" >/dev/null 2>&1; then
      log "源站 HTTP 就绪 http://127.0.0.1:$HTTP_PORT/live.m3u8"
      return 0
    fi
    sleep 0.2
    i=$((i + 1))
  done
  fail "源站 HTTP 未就绪"
  return 1
}

write_config() {
  cat >"$CFG" <<YAML
rpc:
  bind: "127.0.0.1:$RPC_PORT"
log:
  dir: "$LOGDIR"
  keep_files: 5
output:
  staging: "$STAGING"
  archive: "$ARCHIVE"
  container: mp4
  keep_source: false
  min_archive_mb: 0
  archive_merge_enabled: true
  archive_merge_mode: parts
  archive_merge_parts_per_group: 2
  archive_merge_gap_sec: 5
  archive_merge_delete_parts: true
  archive_merge_copy: true
  archive_merge_missing_guard: warn
recorder:
  interval: 3
  max_concurrent: 4
  start_gate_seconds: 1
  max_duration: 8
  stall_timeout: 20
  min_file_size_mb: 0
  min_valid_duration: 0
  quality_wait_secs: 0
  max_size_mb: 0
record:
  poll_interval_ms: 800
  empty_round_limit: 4
  pending_limit: 10
  segment_fail_limit: 3
  segment_timeout_sec: 10
monitor:
  disk_min_free_gb: 2
  disk_check_interval: 5
  heartbeat_timeout: 10
  event_history: 500
relay:
  enabled: false
post:
  workers: 1
  gen_srt: false
  script: ""
observe:
  prometheus: true
  metrics_path: /metrics
platforms_cfg:
  generic:
    enabled: true
rooms:
  - platform: generic
    url: "http://127.0.0.1:$HTTP_PORT/live.m3u8"
    name: "soak"
    enabled: true
YAML
}

start_daemon() {
  # macOS 没有 setsid；nohup 已足够脱离终端（SIGHUP 被忽略），脚本退出不带走它。
  # 必须在独立 cwd 里跑：redb 路径固定为 `./data/state/`，与生产实例共用 cwd
  # 会撞单实例锁（Database already open）。
  (cd "$WORK" && exec nohup "$BIN" -c "$CFG" >>"$OUT" 2>&1) &
  DAEMON_PID=$!
  log "vigilrecd 启动 pid=$DAEMON_PID"
  local i=0
  while (( i < 90 )); do
    if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
      CRASHES=$((CRASHES + 1))
      fail "vigilrecd 启动即退出，见 $OUT"
      return 1
    fi
    if curl -fsS --max-time 2 "http://127.0.0.1:$RPC_PORT/readyz" >/dev/null 2>&1; then
      log "readyz 就绪（${i}s）"
      return 0
    fi
    sleep 1
    i=$((i + 1))
  done
  fail "readyz 90s 未就绪"
  return 1
}

http_code() { curl -s -o /dev/null -w '%{http_code}' --max-time 2 "$1" 2>/dev/null; }

# 新加房间默认「只监控不录」（未武装）。soak 要的是真录制，所以每次进程起来后
# 都调一次 `POST /api/rooms/{id}/start`：既武装也立刻起录，崩溃重启后同样补一次。
arm_room() {
  local id
  id="$(curl -s --max-time 5 "http://127.0.0.1:$RPC_PORT/api/rooms" 2>/dev/null | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
except Exception:
    sys.exit(0)
rooms = d.get("rooms") or []
print(rooms[0].get("id", "") if rooms else "")
' 2>/dev/null)"
  if [[ -z "$id" ]]; then
    fail "取不到房间 id，无法武装开录"
    return 1
  fi
  curl -s -X POST --max-time 5 "http://127.0.0.1:$RPC_PORT/api/rooms/$id/start" >/dev/null 2>&1
  log "已武装并触发开录 room=$id"
}

sample() {
  local elapsed="$1" hz rz rss cpu archives files bytes errors panics
  hz="$(http_code "http://127.0.0.1:$RPC_PORT/healthz")"
  rz="$(http_code "http://127.0.0.1:$RPC_PORT/readyz")"
  [[ "$hz" == "200" ]] || HEALTH_FAIL=$((HEALTH_FAIL + 1))
  rss="$(ps -o rss= -p "$DAEMON_PID" 2>/dev/null | tr -d ' ')"
  cpu="$(ps -o %cpu= -p "$DAEMON_PID" 2>/dev/null | tr -d ' ')"
  archives="$(find "$ARCHIVE" -type f \( -name '*.mp4' -o -name '*.flv' \) 2>/dev/null | wc -l | tr -d ' ')"
  files="$(find "$STAGING" -type f 2>/dev/null | wc -l | tr -d ' ')"
  bytes="$(du -sk "$STAGING" 2>/dev/null | awk '{print $1}')"
  errors="$(grep -hoE '"(level|level_name)":"ERROR"|\bERROR\b' "$OUT" 2>/dev/null | wc -l | tr -d ' ')"
  panics="$(grep -ho 'panicked at' "$OUT" 2>/dev/null | wc -l | tr -d ' ')"
  printf '%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s\n' \
    "$elapsed" "$hz" "$rz" "${rss:-0}" "${cpu:-0}" "$archives" "$files" "${bytes:-0}" "$errors" "$panics" \
    >>"$SAMPLES"
  log "t=${elapsed}s healthz=$hz rss=${rss:-0}KB cpu=${cpu:-0}% 成品=$archives 片=$files 片MB=$(( ${bytes:-0} / 1024 )) err=$errors panic=$panics"
}

fault_stream_stop() {
  log "注入 #1：杀掉源站 ffmpeg（直播中断）"
  kill "$ORIGIN_PID" 2>/dev/null
  wait "$ORIGIN_PID" 2>/dev/null
  ORIGIN_PID=""
}

fault_stream_resume() {
  log "恢复 #1：重启源站 ffmpeg"
  start_origin
}

fault_http_down() {
  log "注入 #2：杀掉源站 HTTP（连接拒绝）"
  kill "$HTTP_PID" 2>/dev/null
  wait "$HTTP_PID" 2>/dev/null
  HTTP_PID=""
}

fault_http_up() {
  log "恢复 #2：重启源站 HTTP"
  start_http
}

fault_corrupt() {
  log "注入 #3：损坏最新分片（半截 + 篡改）"
  local newest second
  newest="$(ls -t "$ORIGIN"/seg_*.ts 2>/dev/null | head -1)"
  second="$(ls -t "$ORIGIN"/seg_*.ts 2>/dev/null | sed -n '2p')"
  [[ -n "$newest" ]] && dd if=/dev/urandom of="$newest" bs=1024 count=8 conv=notrunc status=none 2>/dev/null
  [[ -n "$second" ]] && : >"$second"
  log "已损坏：${newest##*/}（改写前 8KB）${second:+、${second##*/}（截断为 0）}"
}

fault_suspend() {
  log "注入 #4：SIGSTOP 20 秒（模拟整机卡顿/挂起）"
  kill -STOP "$DAEMON_PID" 2>/dev/null
  sleep 20
  kill -CONT "$DAEMON_PID" 2>/dev/null
  log "恢复 #4：SIGCONT"
}

fault_disk_watermark() {
  log "注入 #5：磁盘水位阈值拉到 500TB（模拟归档盘低水位）"
  sed -i '' 's/^  disk_min_free_gb: 2$/  disk_min_free_gb: 500000/' "$CFG"
}

fault_disk_restore() {
  log "恢复 #5：磁盘水位阈值还原"
  sed -i '' 's/^  disk_min_free_gb: 500000$/  disk_min_free_gb: 2/' "$CFG"
}

fault_kill_daemon() {
  log "注入 #6：SIGKILL 进程（崩溃残留 + 冷启动恢复）"
  kill -9 "$DAEMON_PID" 2>/dev/null
  wait "$DAEMON_PID" 2>/dev/null
  CRASHES=$((CRASHES + 1))
  DAEMON_PID=""
}

fault_restart_daemon() {
  log "恢复 #6：重新拉起进程"
  RESTARTS=$((RESTARTS + 1))
  start_daemon && arm_room
}

graceful_stop() {
  log "收尾：SIGTERM 优雅退出"
  kill -TERM "$DAEMON_PID" 2>/dev/null
  local i=0
  while (( i < 60 )); do
    kill -0 "$DAEMON_PID" 2>/dev/null || break
    sleep 1
    i=$((i + 1))
  done
  if kill -0 "$DAEMON_PID" 2>/dev/null; then
    fail "SIGTERM 60s 未退出，强制 KILL"
    kill -9 "$DAEMON_PID" 2>/dev/null
    GRACEFUL=0
  else
    GRACEFUL=1
  fi
  DAEMON_PID=""
}

report() {
  local archives max_rss last_err panics leftover_bad summary_total
  archives="$(find "$ARCHIVE" -type f \( -name '*.mp4' -o -name '*.flv' \) 2>/dev/null | wc -l | tr -d ' ')"
  max_rss="$(awk -F, 'NR > 1 && $4 + 0 > m { m = $4 + 0 } END { print m + 0 }' "$SAMPLES")"
  panics="$(awk -F, 'NR > 1 { s += $10 } END { print s + 0 }' "$SAMPLES")"
  last_err="$(awk -F, 'NR > 1 { v = $9 } END { print v + 0 }' "$SAMPLES")"
  leftover_bad="$(grep -ho '退出时仍有登记任务' "$OUT" 2>/dev/null | wc -l | tr -d ' ')"
  summary_total="$(wc -l <"$SAMPLES" | tr -d ' ')"

  local fails=()
  (( panics == 0 )) || fails+=("日志出现 panic（$panics 次）")
  (( archives > 0 )) || fails+=("没有产出任何成品，录制链路未跑通")
  (( max_rss < 1048576 )) || fails+=("峰值 RSS ${max_rss}KB 超过 1GB")
  (( GRACEFUL == 1 )) || fails+=("SIGTERM 未能在 60s 内优雅退出")
  (( leftover_bad == 0 )) || fails+=("退出时登记表仍有残留任务")

  {
    echo "# 故障注入 soak 报告"
    echo
    echo "- 时间：$(date '+%Y-%m-%d %H:%M:%S %z')"
    echo "- 二进制：\`$BIN\`"
    echo "- 计划时长：${DURATION}s；采样：${summary_total} 次（5s 间隔）"
    echo "- 故障：断流、源站 HTTP 宕机、分片损坏、SIGSTOP 20s、磁盘低水位、SIGKILL 冷启动"
    echo
    echo "## 实测"
    echo
    echo "| 指标 | 值 |"
    echo "|---|---|"
    echo "| 成品数 | $archives |"
    echo "| 峰值 RSS | $(( max_rss / 1024 )) MB |"
    echo "| 崩溃/重启 | $CRASHES 次崩溃 / $RESTARTS 次重启 |"
    echo "| healthz 失败采样 | $HEALTH_FAIL |"
    echo "| 日志 panic | $panics |"
    echo "| 采样末次 ERROR 计数 | $last_err |"
    echo "| 退出时残留任务 | $leftover_bad |"
    echo
    echo "## 判定"
    echo
    if (( ${#fails[@]} == 0 )); then
      echo "PASS：崩溃恢复、故障注入与优雅退出全部符合预期。"
    else
      echo "FAIL："
      local f
      for f in "${fails[@]}"; do echo "- $f"; done
    fi
    echo
    echo "## 说明"
    echo
    echo "本报告只覆盖本次运行时长。台账要求的 24 小时结论需在部署机执行"
    echo "\`SOAK_SECONDS=86400 scripts/soak.sh\` 后补录；短跑结论不能替代 24h。"
    echo
    echo "原始采样：\`samples.csv\`；进程输出：\`daemon.out\`；业务日志：\`logs/\`。"
  } >"$REPORT"

  cat "$REPORT"
  (( ${#fails[@]} == 0 )) && return 0
  return 1
}

main() {
  prepare
  gen_clip
  write_config
  start_origin || exit 1
  start_http || exit 1
  : >"$SAMPLES"
  echo "elapsed,healthz,readyz,rss_kb,cpu,archives,staging_files,staging_kb,errors,panics" >>"$SAMPLES"
  start_daemon || exit 1
  arm_room || true

  local t
  t=0
  local f1=$((DURATION * 5 / 100)) f2=$((DURATION * 12 / 100)) f3=$((DURATION * 20 / 100))
  local f4=$((DURATION * 27 / 100)) f5=$((DURATION * 34 / 100)) f6=$((DURATION * 42 / 100))
  local f7=$((DURATION * 52 / 100)) f8=$((DURATION * 66 / 100)) end=$((DURATION * 85 / 100))
  local did1=0 did2=0 did3=0 did4=0 did5=0 did6=0 did7=0 did8=0 did9=0
  log "soak 开始：计划 ${DURATION}s，故障时间点 ${f1}/${f2}/${f3}/${f4}/${f5}/${f6}/${f7}/${f8}"

  while (( t < end )); do
    if (( did1 == 0 && t >= f1 )); then did1=1; fault_stream_stop; fi
    if (( did2 == 0 && t >= f2 )); then did2=1; fault_stream_resume; fi
    if (( did3 == 0 && t >= f3 )); then did3=1; fault_http_down; fi
    if (( did4 == 0 && t >= f4 )); then did4=1; fault_http_up; fi
    if (( did5 == 0 && t >= f5 )); then did5=1; fault_corrupt; fi
    if (( did6 == 0 && t >= f6 )); then did6=1; fault_suspend; fi
    if (( did7 == 0 && t >= f7 )); then did7=1; fault_disk_watermark; fi
    if (( did8 == 0 && t >= f8 )); then did8=1; fault_kill_daemon; sleep 10; fault_restart_daemon; fi
    if (( did7 == 1 && did9 == 0 && t >= f7 + 35 )); then did9=1; fault_disk_restore; fi
    sample "$t"
    sleep 5
    t=$((t + 5))
  done

  # 收尾前再做一次存活/就绪判定，避免「最后一次采样恰好是被 KILL 的瞬间」。
  if [[ -n "$DAEMON_PID" ]] && kill -0 "$DAEMON_PID" 2>/dev/null; then
    local hz rz
    hz="$(http_code "http://127.0.0.1:$RPC_PORT/healthz")"
    rz="$(http_code "http://127.0.0.1:$RPC_PORT/readyz")"
    log "收尾前健康：healthz=$hz readyz=$rz"
    [[ "$hz" == "200" && "$rz" == "200" ]] || HEALTH_FAIL=$((HEALTH_FAIL + 1))
  fi
  GRACEFUL=0
  graceful_stop
  sleep 2
  report
}

main "$@"
