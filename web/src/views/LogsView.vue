<!-- 日志与通知（统一页面）：**主列表是事件流水**（`store.events`，SSE 实时追加），
     通知只提供「已读/静默」这两个附加态（后端 `publish_notifiable`）。这样普通
     `publish` 出来的日志（房间错误、阶段变化、平台熔断等）也能在这里看到。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useAppStore } from '../stores/app'
import SelDropdown from '../components/SelDropdown.vue'
import SwToggle from '../components/SwToggle.vue'
import { describeError, ui } from '../stores/ui'
import { notifyMessageKey } from '../i18n/notify'
import type { BusEvent, Notification } from '../api/types'

const store = useAppStore()

/** 通知按 `event.seq` 索引：事件本身只读，已读态只存在通知里。 */
const notifyBySeq = computed(() => {
  const map = new Map<number, Notification>()
  for (const n of store.notifications) map.set(n.event.seq, n)
  return map
})

/** 事件分类 → 中文 + 颜色。 */
const CATEGORY_META: Record<string, { label: string; cls: string }> = {
  recording: { label: '录制', cls: 'bg-blue-100 text-blue-600' },
  post: { label: '后处理', cls: 'bg-purple-100 text-purple-600' },
  storage: { label: '存储', cls: 'bg-orange-100 text-orange-600' },
  network: { label: '网络', cls: 'bg-indigo-100 text-indigo-600' },
  platform: { label: '平台', cls: 'bg-teal-100 text-teal-600' },
  system: { label: '系统', cls: 'bg-slate-100 text-slate-600' },
}
function catMeta(c?: string): { label: string; cls: string } {
  return (c && CATEGORY_META[c]) || { label: c || '事件', cls: 'bg-slate-100 text-slate-500' }
}

/** message_key → 中文短语（未收录的走 i18n 表，再不行显示原键）。 */
const KEY_LABEL: Record<string, string> = {
  'notify.record_start': '开始录制',
  'notify.record_stop': '录制结束',
  'notify.disk_low': '磁盘水位过低',
  'notify.disk_ok': '磁盘水位恢复',
  'notify.disk_error': '磁盘异常',
  'notify.cookie_invalid': '平台鉴权失效',
  'notify.decrypt_failed': '解密失败',
  'notify.permanent_error': '不可恢复错误',
  'notify.room_backoff': '失败退避',
  'notify.room_phase': '阶段变化',
  'notify.stream_changed': '换轨',
  'notify.proxy_degraded': '代理质量下降',
  'notify.proxy_exit_mismatch': '代理出口不一致',
  'notify.recording_gaps_growing': '录制缺口增长',
  'notify.ffmpeg_fallback_spike': 'ffmpeg 兜底激增',
  'room.offline': '离线',
  'room.stopped': '已停止',
  'room.stopping': '收尾中',
  'room.error': '房间错误',
  'room.dropped': '已丢弃',
  'room.bad_url': '地址无效',
  'room.bad_field': '字段无效',
  'room.bad_value': '取值无效',
  'room.unknown_platform': '未知平台',
  'room.recording.start': '开始录制',
  'room.recording.interrupted': '录制中断',
  // `engine.push_event` 用 `format!("room.{}", state)` 动态发阶段变化。
  'room.idle': '空闲',
  'room.probing': '探测中',
  'room.resolving': '解析中',
  'room.starting': '启动中',
  'room.recording': '录制中',
  'room.finalizing': '收尾中',
  'room.backoff': '退避中',
  'room.paused': '已暂停',
  'room.failed': '已失败',
  'artifact.created': '产物已入库',
  'artifact.merged': '分片已合并',
  'artifact.remuxed': '已转封装',
  'artifact.suspect_small': '残留片段过小（放宽保留）',
  'platform.breaker_open': '平台熔断已触发',
  'mouflon.keys_updated': '密钥表已更新',
  'mouflon.unknown_pkey': '缺少分片密钥',
  'title_changed': '直播间标题变更',
  'host_changed': '主播信息变更',
  'auth.password_set': '访问密码已设置',
  'system.started': '服务已启动',
  'config.save_failed': '配置保存失败',
  'config.version_conflict': '配置版本冲突',
}
function keyLabel(k: string): string {
  if (!k) return '—'
  if (KEY_LABEL[k]) return KEY_LABEL[k]
  const label = notifyMessageKey(k)
  // 裸键查不到中文时不要直接把英文键糊在界面上，标注「未知事件」更可读，
  // 原键仍保留在括号里供排查（搜索也仍匹配 `message_key`）。
  return label === k ? `未知事件（${k}）` : label
}

/** 房间阶段英文名 → 中文。 */
const PHASE_LABEL: Record<string, string> = {
  Idle: '空闲',
  Probing: '探测中',
  Resolving: '解析中',
  Starting: '启动中',
  Recording: '录制中',
  Finalizing: '收尾中',
  Backoff: '退避中',
  Paused: '已暂停',
  Failed: '已失败',
}

/** 把超长绝对路径压成「…/最后两段」。 */
function shortenPaths(s: string): string {
  return s.replace(/(?:[A-Za-z]:)?(?:\/[^\s/]+){3,}\/([^\s/]+\/[^\s/]+)/g, '…/$1')
}

/** detail 字段名 → 中文（事件详情是 `k=v` 拼出来的，键名不翻译就是英文糊屏）。 */
const DETAIL_KEY_LABEL: Record<string, string> = {
  code: '错误码',
  message: '说明',
  detail: '详情',
  version: '版本',
  repeat: '重复',
  kind: '类型',
  reason: '原因',
  phase: '阶段',
  platform: '平台',
  room: '房间',
  url: '地址',
  stall_ms: '卡顿时长',
}

/** 详情文本：字段名/阶段名中文化 + 路径压缩。 */
function detailText(e: BusEvent): string {
  const d = e.detail || {}
  const parts: string[] = []
  for (const [k, v] of Object.entries(d)) {
    if (k === 'kind' || !v) continue
    if (k === 'detail' || k === 'message') {
      parts.push(v)
      continue
    }
    // 错误码本身就是通知键（`cookie_invalid` 之类），能查表就翻成中文。
    const val = k === 'code' ? keyLabel(v) : v
    parts.push(`${DETAIL_KEY_LABEL[k] || k}=${val}`)
  }
  let out = parts.join(' · ')
  for (const [en, zh] of Object.entries(PHASE_LABEL)) {
    out = out.replace(new RegExp(`\\b${en}\\b`, 'g'), zh)
  }
  return shortenPaths(out)
}

/**
 * 事件 → 房间展示名。
 *
 * 事件的 `room` 有两种形态：内部房间 id（哈希）和平台房间号（抖音数字 id，
 * 来自调度器/平台告警）。后者直接按 id 查不到，要再按 `live_url` 回查。
 * 展示优先级：配置名 → 运行态主播名 → 平台链接 → 「未知房间」，不露裸 id。
 */
function roomName(e: BusEvent): string {
  if (!e.room) return ''
  const byId = store.rooms.find((x) => x.id === e.room)
  const r = byId || store.rooms.find((x) => x.live_url === e.room)
  if (r) return r.name || r.runtime?.host_name || r.live_url || '未知房间'
  return '未知房间'
}

const category = ref('')
const level = ref('')
const room = ref('')
const unreadOnly = ref(false)
const q = ref('')

const categoryOptions = [
  { value: '', label: '全部类型' },
  { value: 'recording', label: '录制' },
  { value: 'post', label: '后处理' },
  { value: 'storage', label: '存储' },
  { value: 'network', label: '网络' },
  { value: 'platform', label: '平台' },
  { value: 'system', label: '系统' },
]
const levelOptions = [
  { value: '', label: '全部级别' },
  { value: 'info', label: '普通' },
  { value: 'warn', label: '警告' },
  { value: 'error', label: '错误' },
]
const roomOptions = computed(() => {
  const seen = new Map<string, string>()
  for (const e of store.events) {
    if (e.room && !seen.has(e.room)) seen.set(e.room, roomName(e))
  }
  for (const r of store.rooms) {
    if (!seen.has(r.id)) seen.set(r.id, r.name || r.runtime?.host_name || r.live_url)
  }
  return [{ value: '', label: '全部直播间' }].concat(
    [...seen.entries()].map(([v, label]) => ({ value: v, label })),
  )
})

/** 列表行：事件 + 匹配到的通知（没有通知 = 只读事件，视为已读）。 */
const rows = computed(() =>
  [...store.events].reverse().map((e) => ({ e, n: notifyBySeq.value.get(e.seq) })),
)

const filtered = computed(() => {
  const kw = q.value.trim().toLowerCase()
  return rows.value.filter(({ e, n }) => {
    if (unreadOnly.value && (!n || n.read)) return false
    if (category.value && e.category !== category.value) return false
    if (level.value && e.level !== level.value) return false
    if (room.value && e.room !== room.value) return false
    if (kw) {
      const hay = `${keyLabel(e.message_key)} ${e.message_key} ${detailText(e)} ${roomName(e)}`.toLowerCase()
      if (!hay.includes(kw)) return false
    }
    return true
  })
})

function levelDot(lv?: string): string {
  if (lv === 'warn') return 'bg-amber-400'
  if (lv === 'error') return 'bg-red-500'
  return 'bg-blue-500'
}
function levelCls(lv?: string): string {
  if (lv === 'warn') return 'text-amber-600'
  if (lv === 'error') return 'text-red-600'
  return 'text-slate-700'
}

/** 简易刻度：行内只留时分秒，日期由「今天/昨天/几月几日」分隔行给出。 */
function fmtTime(ms: number): string {
  const d = new Date(ms)
  const p = (n: number): string => String(n).padStart(2, '0')
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`
}

/** 本地日期键（用来判断是否需要插入新的日期分隔行）。 */
function dayKey(ms: number): string {
  const d = new Date(ms)
  return `${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`
}

/** 日期刻度文案：今天 / 昨天 / 12月6日 / 2025年12月6日。 */
function dayLabel(ms: number): string {
  const d = new Date(ms)
  const today = new Date()
  const start = (x: Date): number => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime()
  const days = Math.round((start(today) - start(d)) / 86_400_000)
  if (days === 0) return '今天'
  if (days === 1) return '昨天'
  const md = `${d.getMonth() + 1}月${d.getDate()}日`
  return d.getFullYear() === today.getFullYear() ? md : `${d.getFullYear()}年${md}`
}

type TimelineItem =
  | { kind: 'day'; key: string; label: string }
  | { kind: 'row'; key: string; e: BusEvent; n?: Notification }

/** 扁平化成「日期分隔行 + 事件行」，模板只需一层循环。 */
const timeline = computed<TimelineItem[]>(() => {
  const out: TimelineItem[] = []
  let lastDay = ''
  for (const { e, n } of filtered.value) {
    const day = dayKey(e.at_ms)
    if (day !== lastDay) {
      lastDay = day
      out.push({ kind: 'day', key: `day-${day}`, label: dayLabel(e.at_ms) })
    }
    out.push({ kind: 'row', key: `event-${e.seq}`, e, n })
  }
  return out
})

async function markAll(): Promise<void> {
  try {
    await store.markAllRead()
    ui.ok('已全部标记为已读')
  } catch (e) {
    ui.err(describeError(e))
  }
}

async function clearAll(): Promise<void> {
  const ok = await ui.confirmModal({
    title: '清空日志与通知',
    message: '将清空事件流水与通知（服务端 `data/events.jsonl`、`data/notifications.json` 一并清空，不可恢复）。',
    confirmText: '清空',
    danger: true,
  })
  if (!ok) return
  try {
    await store.clearNotifications()
    await store.clearEvents()
    ui.ok('日志与通知已清空')
  } catch (e) {
    ui.err(describeError(e))
  }
}

let timer: ReturnType<typeof setInterval> | null = null
onMounted(async () => {
  // 事件流水优先用 store（SSE 实时）；页面直开、首帧还没到时用历史接口补一次。
  await store.refreshEvents().catch((e) => ui.err(describeError(e)))
  // 通知只为拿「已读/未读」态，跟铃铛同节奏刷新即可。
  await store.refreshNotifications().catch((e) => ui.err(describeError(e)))
  timer = setInterval(() => void store.refreshNotifications().catch(() => {}), 5000)
})
onBeforeUnmount(() => {
  if (timer) clearInterval(timer)
})
</script>

<template>
  <div class="max-w-6xl mx-auto w-full">
    <!-- 工具条 -->
    <div class="card border overflow-hidden mb-4">
      <div class="card-head flex items-center gap-2 px-4 py-2.5">
        <span class="w-1 h-3.5 rounded-full bg-indigo-500"></span>
        <span class="text-xs font-semibold text-slate-700">日志与通知</span>
        <span class="ml-auto text-[11px] text-slate-400">共 {{ store.events.length }} 条 · 显示 {{ filtered.length }}</span>
      </div>
      <div class="flex items-center gap-3 flex-wrap p-3">
        <SelDropdown v-model="category" :options="categoryOptions" class="w-32" />
        <SelDropdown v-model="level" :options="levelOptions" class="w-32" />
        <SelDropdown v-model="room" :options="roomOptions" class="w-52" />
        <input
          v-model="q"
          placeholder="搜索事件 / 房间"
          class="w-48 px-3 py-1.5 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200"
        />
        <div class="ml-auto flex items-center gap-3">
          <SwToggle v-model="unreadOnly" size="sm" label="只看未读" />
          <button type="button" class="px-3 py-1.5 rounded-lg border border-blue-200 text-blue-600 text-sm hover:bg-blue-50" @click="markAll">
            全部已读
          </button>
          <button type="button" class="px-3 py-1.5 rounded-lg border border-red-200 text-red-600 text-sm hover:bg-red-50" @click="clearAll">
            清空
          </button>
        </div>
      </div>
    </div>

    <!-- 统一列表：通知即事件，最新在上 -->
    <div class="card border overflow-hidden">
      <div v-if="!filtered.length" class="py-16 text-center text-slate-500 text-sm">暂无记录</div>
      <template v-for="item in timeline" :key="item.key">
        <!-- 日期刻度：一行一天，行内只显示时分秒，避免每行重复日期 -->
        <div v-if="item.kind === 'day'" class="flex items-center gap-2 px-4 py-1.5 bg-slate-50/70 border-b border-slate-100">
          <span class="w-1.5 h-1.5 rounded-full bg-slate-300"></span>
          <span class="text-[11px] font-medium text-slate-500">{{ item.label }}</span>
          <span class="flex-1 h-px bg-slate-100"></span>
        </div>
        <div
          v-else
          class="flex items-start gap-3 px-4 py-2 border-b border-slate-50 last:border-0 hover:bg-slate-50/50 transition-colors"
        >
          <div class="flex items-center gap-2 shrink-0 w-[76px] pt-0.5">
            <span class="w-2 h-2 rounded-full shrink-0" :class="levelDot(item.e.level)"></span>
            <span class="font-mono text-[11px] text-slate-500 whitespace-nowrap">{{ fmtTime(item.e.at_ms) }}</span>
          </div>
          <span
            class="shrink-0 px-2 py-0.5 rounded text-[11px] font-medium whitespace-nowrap mt-0.5"
            :class="catMeta(item.e.category).cls"
          >
            {{ catMeta(item.e.category).label }}
          </span>
          <span class="shrink-0 w-[92px] font-medium text-[13px] leading-6 truncate" :class="levelCls(item.e.level)" :title="keyLabel(item.e.message_key)">
            {{ keyLabel(item.e.message_key) }}
          </span>
          <div class="min-w-0 flex-1 text-[12.5px] leading-6 text-slate-600 break-words">
            <span v-if="item.e.room" class="mr-2 text-slate-500">[{{ roomName(item.e) }}]</span>
            {{ detailText(item.e) }}
          </div>
          <span v-if="item.n && !item.n.read" class="shrink-0 mt-1.5 text-[10px] px-1.5 py-0.5 rounded bg-blue-50 text-blue-600">未读</span>
        </div>
      </template>
    </div>
  </div>
</template>
