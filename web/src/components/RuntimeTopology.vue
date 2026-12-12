<!-- 运行拓扑（设置页「运行拓扑」分区）：把 L1–L5 主链路与 Infra 横切面
     按真实运行态画成一张图，数据全部来自 SSE 快照（store.sys / disk / load /
     rooms / proxy），不引入任何前端自有模型。 -->
<script setup lang="ts">
import { computed } from 'vue'
import { useAppStore } from '../stores/app'
import type { Room } from '../api/types'

const store = useAppStore()

const sys = computed(() => store.sys)
const rooms = computed<Room[]>(() => store.rooms)
const live = computed(() => rooms.value.filter((r) => r.runtime.online || r.runtime.live_status === 'live'))
const recording = computed(() => rooms.value.filter((r) => r.runtime.state === 'recording'))
const armed = computed(() => rooms.value.filter((r) => r.runtime.armed))

/** 协议分布：取运行态的 stream_plan.protocol，没有规划的房间不计。 */
const protocolMix = computed(() => {
  const m = new Map<string, number>()
  for (const r of rooms.value) {
    const p = r.runtime.stream_plan?.protocol
    if (!p) continue
    m.set(p, (m.get(p) ?? 0) + 1)
  }
  return [...m.entries()].sort((a, b) => b[1] - a[1])
})

/** 平台分布：用房间的 platform 字段，展示前 4 个。 */
const platformMix = computed(() => {
  const m = new Map<string, number>()
  for (const r of rooms.value) m.set(r.platform, (m.get(r.platform) ?? 0) + 1)
  return [...m.entries()].sort((a, b) => b[1] - a[1]).slice(0, 4)
})

function diskOf(role: string) {
  return store.disk.find((d) => d.role === role) ?? null
}
const staging = computed(() => diskOf('staging'))
const archive = computed(() => diskOf('archive'))

function pct(d: { used_pct?: number } | null): string {
  return d?.used_pct != null ? `${d.used_pct.toFixed(0)}%` : '—'
}
function freeText(d: { free?: number } | null): string {
  if (!d?.free) return '—'
  const gb = d.free / 1024 ** 3
  return gb >= 1 ? `余 ${gb.toFixed(1)} GB` : `余 ${(d.free / 1024 ** 2).toFixed(0)} MB`
}
function shortPath(p?: string): string {
  if (!p) return '—'
  return p.length > 34 ? `…${p.slice(-33)}` : p
}

const uptime = computed(() => {
  const s = sys.value?.uptime ?? 0
  if (!s) return '—'
  const d = Math.floor(s / 86400)
  const h = Math.floor((s % 86400) / 3600)
  const m = Math.floor((s % 3600) / 60)
  return d ? `${d}d ${h}h` : h ? `${h}h ${m}m` : `${m}m`
})
const cpu = computed(() => (store.load ? `${store.load.cpu.toFixed(0)}%` : '—'))
const mem = computed(() => {
  const l = store.load
  if (!l || !l.mem_total) return '—'
  return `${(l.mem_used / 1024 ** 3).toFixed(1)} / ${(l.mem_total / 1024 ** 3).toFixed(1)} GB`
})
/** 主链路：一层一卡，右侧箭头由 CSS 画，不用图片。 */
const stages = computed(() => [
  {
    l: 'L1',
    name: '平台适配',
    tint: 'indigo',
    metric: `${store.platforms.length} 个平台`,
    lines: [
      `${rooms.value.length} 个房间 · ${armed.value.length} 个已武装`,
      platformMix.value.map(([p, n]) => `${p} ${n}`).join(' · ') || '暂无房间',
    ],
  },
  {
    l: 'L2',
    name: '协议取流',
    tint: 'sky',
    metric: `${recording.value.length} 路录制中`,
    lines: [
      `${live.value.length} 个在线 · 并发上限 ${sys.value?.max_concurrent ?? '—'}`,
      protocolMix.value.map(([p, n]) => `${p}×${n}`).join(' · ') || '暂无取流',
    ],
  },
  {
    l: 'L3a',
    name: '热落盘 staging',
    tint: 'emerald',
    metric: pct(staging.value),
    lines: [shortPath(staging.value?.path), freeText(staging.value)],
  },
  {
    l: 'L3b',
    name: '冷归档 archive',
    tint: 'teal',
    metric: pct(archive.value),
    lines: [shortPath(archive.value?.path), freeText(archive.value)],
  },
  {
    l: 'L4/L5',
    name: '后处理 · 控制面',
    tint: 'amber',
    metric: `${sys.value?.rooms_total ?? rooms.value.length} 房间`,
    lines: [
      `运行 ${uptime.value} · CPU ${cpu.value}`,
      `失败 ${sys.value?.rooms_failed ?? 0} · 暂停 ${sys.value?.rooms_paused ?? 0}`,
    ],
  },
])

const infra = computed(() => [
  { name: 'net', note: '代理三腿 + 直连回退', state: store.connected ? '在线' : '离线', ok: store.connected },
  {
    name: 'state',
    note: 'redb 单写者 · 快照落盘',
    state: `版本 v${store.configVersion}`,
    ok: true,
  },
  { name: 'media', note: '切片/合并 · 零转码', state: '就绪', ok: true },
  {
    name: 'notify',
    note: '告警渠道',
    state: sys.value?.alert_enabled ? '已启用' : '未配置',
    ok: !!sys.value?.alert_enabled,
  },
  { name: 'observe', note: '事件流 · 指标导出', state: store.sseState || '—', ok: !!store.connected },
  { name: 'task', note: 'TaskSet 受控任务', state: '受管', ok: true },
])

const tips = [
  'L1 适配器只产出「播放地址 + 协议」，不碰落盘。',
  'L2 按协议分流：HLS/DASH 走分片引擎，FLV/RTMP 直连，Agora 走 WebRTC 收流。',
  'L3a 先写 staging，切片与合并都在同盘，避免跨盘抖动。',
  'L3b 归档按域落盘，零转码零 remux，只做封装/命名。',
  'L4/L5 负责后处理队列、调度与对外 HTTP/SSE，不参与取流。',
]
</script>

<template>
  <div class="space-y-4">
    <!-- 头部 -->
    <div class="card border overflow-hidden">
      <div class="card-head px-5 py-3 flex items-center gap-2">
        <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-slate-600 text-white">TOPO</span>
        <span class="text-sm font-semibold text-slate-700">运行拓扑</span>
        <span class="text-[11px] text-slate-400">L1 → L5 主链路 + Infra 横切面</span>
        <span
          class="ml-auto inline-flex items-center gap-1.5 text-[11px] font-medium px-2 py-0.5 rounded-full"
          :class="store.connected ? 'text-emerald-600 bg-emerald-50' : 'text-red-600 bg-red-50'"
        >
          <span class="w-1.5 h-1.5 rounded-full" :class="store.connected ? 'bg-emerald-500' : 'bg-red-500'"></span>
          {{ store.connected ? '实时' : '断连' }}
        </span>
      </div>
      <div class="px-5 py-2.5 text-[11px] text-slate-500 flex flex-wrap gap-x-5 gap-y-1">
        <span>房间总数 <b class="text-slate-700 tabular-nums">{{ sys?.rooms_total ?? rooms.length }}</b></span>
        <span>在线 <b class="text-emerald-600 tabular-nums">{{ live.length }}</b></span>
        <span>录制中 <b class="text-blue-600 tabular-nums">{{ recording.length }}</b></span>
        <span>失败 <b class="text-red-600 tabular-nums">{{ sys?.rooms_failed ?? 0 }}</b></span>
        <span>内存 <b class="text-slate-700 tabular-nums">{{ mem }}</b></span>
      </div>
    </div>

    <!-- 主链路 -->
    <div class="card border overflow-hidden">
      <div class="px-4 py-3 overflow-x-auto">
        <div class="flex items-stretch gap-2 min-w-[880px]">
          <template v-for="(s, i) in stages" :key="s.l">
            <div class="flex-1 min-w-[150px] rounded-xl border border-slate-200 bg-white p-3">
              <div class="flex items-center gap-1.5">
                <span
                  class="text-[10px] font-bold px-1.5 py-0.5 rounded"
                  :class="{
                    'bg-indigo-500 text-white': s.tint === 'indigo',
                    'bg-sky-500 text-white': s.tint === 'sky',
                    'bg-emerald-500 text-white': s.tint === 'emerald',
                    'bg-teal-500 text-white': s.tint === 'teal',
                    'bg-amber-500 text-white': s.tint === 'amber',
                  }"
                >{{ s.l }}</span>
                <span class="text-xs font-semibold text-slate-700 truncate">{{ s.name }}</span>
              </div>
              <div class="mt-2 text-lg font-semibold text-slate-800 tabular-nums truncate">{{ s.metric }}</div>
              <div v-for="(ln, j) in s.lines" :key="j" class="mt-1 text-[11px] text-slate-500 truncate" :title="ln">
                {{ ln }}
              </div>
            </div>
            <div v-if="i < stages.length - 1" class="flex items-center text-slate-300 select-none">→</div>
          </template>
        </div>
        <div class="mt-3 flex items-center gap-2 text-[11px] text-slate-400 min-w-[880px]">
          <span class="inline-block h-px flex-1 bg-slate-200"></span>
          <span>数据流向：外站 → 适配 → 取流 → 暂存 → 归档 → 后处理/对外</span>
          <span class="inline-block h-px flex-1 bg-slate-200"></span>
        </div>
      </div>
    </div>

    <!-- Infra 横切面 -->
    <div class="card border overflow-hidden">
      <div class="card-head px-5 py-3 flex items-center gap-2">
        <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-slate-600 text-white">INFRA</span>
        <span class="text-sm font-semibold text-slate-700">基础设施</span>
        <span class="text-[11px] text-slate-400">被各层共享，不参与业务编排</span>
      </div>
      <div class="grid grid-cols-2 md:grid-cols-3 xl:grid-cols-6 gap-2 p-4">
        <div v-for="it in infra" :key="it.name" class="rounded-lg border border-slate-200 p-2.5">
          <div class="flex items-center gap-1.5">
            <span class="w-1.5 h-1.5 rounded-full" :class="it.ok ? 'bg-emerald-500' : 'bg-amber-500'"></span>
            <span class="text-xs font-semibold text-slate-700">{{ it.name }}</span>
          </div>
          <div class="mt-1 text-[10px] text-slate-400 leading-4">{{ it.note }}</div>
          <div class="mt-1 text-[11px] text-slate-600">{{ it.state }}</div>
        </div>
      </div>
    </div>

    <!-- 判读要点 -->
    <div class="card border overflow-hidden">
      <div class="card-head px-5 py-3 flex items-center gap-2">
        <span class="text-sm font-semibold text-slate-700">判读要点</span>
        <span v-if="sys?.disk_low" class="text-[11px] text-red-600">磁盘水位告警中</span>
      </div>
      <ul class="px-5 py-3 space-y-1.5">
        <li v-for="(t, i) in tips" :key="i" class="flex gap-2 text-[11px] text-slate-500">
          <span class="text-slate-300 tabular-nums">{{ i + 1 }}.</span>
          <span>{{ t }}</span>
        </li>
      </ul>
    </div>
  </div>
</template>
