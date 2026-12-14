// 取流拓扑的取数与链路组装：把 SSE 快照 / 配置 / 磁盘水位摊成一张图的节点列表。
// 只做「读快照 + 拼字符串」，不发请求、不建模；模板与弹层只消费结果。
import { computed } from 'vue'
import type { Room } from '../../api/types'
import { useAppStore } from '../../stores/app'
import { roomDisplayName } from '../../composables/useRoomRuntime'
import { useConfigForm } from '../../views/settings/useConfigForm'
import type { CrackStep, DecryptGroup, GraphNode } from './types'

export interface TopologySource {
  decryptGroups: DecryptGroup[]
  webrtcSteps: CrackStep[]
}

export function useTopologyChain(props: TopologySource) {
  const store = useAppStore()
  const { str } = useConfigForm()

  const sys = computed(() => store.sys)
  const stats = computed(() => store.stats)
  const rooms = computed<Room[]>(() => store.rooms)
  const live = computed(() =>
    rooms.value.filter((r) => r.runtime.online || r.runtime.live_status === 'live'),
  )
  const recording = computed(() => rooms.value.filter((r) => r.runtime.state === 'recording'))
  const armed = computed(() => rooms.value.filter((r) => r.runtime.armed))

  const protocolMix = computed(() => {
    const m = new Map<string, number>()
    for (const r of rooms.value) {
      const p = r.runtime.stream_plan?.protocol
      if (p) m.set(p, (m.get(p) ?? 0) + 1)
    }
    return [...m.entries()].sort((a, b) => b[1] - a[1])
  })

  function diskOf(role: string) {
    return store.disk.find((d) => d.role === role) ?? null
  }
  const staging = computed(() => diskOf('staging'))
  const archive = computed(() => diskOf('archive'))

  function cfg(name: string): Record<string, unknown> {
    const v = store.settings?.[name]
    return v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : {}
  }
  function numOf(v: unknown, dflt = 0): number {
    return typeof v === 'number' && Number.isFinite(v) ? v : dflt
  }
  function textOf(v: unknown, dflt = '—'): string {
    return typeof v === 'string' && v.trim() ? v : dflt
  }
  function pct(d: { used_pct?: number } | null): string {
    return d?.used_pct != null ? `${d.used_pct.toFixed(0)}%` : '—'
  }
  function freeText(d: { free?: number } | null): string {
    if (d?.free == null) return '—'
    const gb = d.free / 1024 ** 3
    return gb >= 1 ? `${gb.toFixed(0)}GB 可用` : `${(d.free / 1024 ** 2).toFixed(0)}MB 可用`
  }
  function totalText(d: { total?: number } | null): string {
    if (d?.total == null) return '—'
    return `${(d.total / 1024 ** 3).toFixed(0)}GB`
  }
  function shortPath(p?: string): string {
    if (!p) return '—'
    return p.length > 22 ? `…${p.slice(-21)}` : p
  }
  function roomLabel(r: Room): string {
    return roomDisplayName(r) || r.platform
  }

  const uptime = computed(() => {
    const s = sys.value?.uptime ?? 0
    if (!s) return '—'
    const d = Math.floor(s / 86400)
    const h = Math.floor((s % 86400) / 3600)
    const m = Math.floor((s % 3600) / 60)
    return d ? `${d}d${h}h` : h ? `${h}h${m}m` : `${m}m`
  })
  const cpu = computed(() => (store.load ? `${store.load.cpu.toFixed(0)}%` : '—'))
  const mem = computed(() => {
    const l = store.load
    if (!l || !l.mem_total) return '—'
    return `${(l.mem_used / 1024 ** 3).toFixed(1)}/${(l.mem_total / 1024 ** 3).toFixed(1)}GB`
  })

  const decryptCount = computed(() => props.decryptGroups.reduce((n, g) => n + g.items.length, 0))

  const baseStages = computed<Record<'l1' | 'l2' | 'l3a' | 'l3b' | 'l4' | 'l5', GraphNode>>(() => {
    const rec = cfg('recorder')
    const out = cfg('output')
    const record = cfg('record')
    const post = cfg('post')
    const pipeline = cfg('pipeline')
    const rpc = cfg('rpc')
    const pipelineStages = Array.isArray(pipeline.stages)
      ? (pipeline.stages as Array<Record<string, unknown>>)
      : []
    const pipelineOn = pipelineStages.filter((s) => s && s.name && s.enabled !== false).length
    const groupMode = textOf(out.archive_merge_mode, 'parts')
    const groupText =
      groupMode === 'duration'
        ? `${numOf(out.archive_merge_max_duration_sec)}s/${numOf(out.archive_merge_max_size_mb)}MB`
        : `${numOf(out.archive_merge_parts_per_group)} 片/组`
    const active = recording.value.slice(0, 2).map(roomLabel).join(' · ')

    return {
      l1: {
        id: 'l1',
        l: 'L1',
        name: '平台适配',
        desc: '探测解析，产出地址与协议',
        metric: `${rooms.value.length}`,
        unit: '房间',
        tint: 'indigo',
        rows: [
          { k: '平台', v: `${store.platforms.length}` },
          { k: '已武装', v: `${armed.value.length}` },
          { k: '在线', v: `${live.value.length}` },
          { k: '失败', v: `${sys.value?.rooms_failed ?? 0}` },
        ],
        details: [
          { k: '接入平台', v: `${store.platforms.length} 个` },
          { k: '房间总数', v: `${sys.value?.rooms_total ?? rooms.value.length}` },
          { k: '已武装', v: `${armed.value.length} 个（开播即录）` },
          { k: '在线 / 录制中', v: `${live.value.length} / ${recording.value.length}` },
          { k: '失败 / 暂停', v: `${sys.value?.rooms_failed ?? 0} / ${sys.value?.rooms_paused ?? 0}` },
          { k: '探测间隔', v: `${numOf(rec.interval)} 秒` },
          { k: '并发上限', v: `${sys.value?.max_concurrent ?? '—'}` },
          { k: '起录闸门', v: `${numOf(rec.start_gate_seconds)} 秒` },
        ],
        right: { title: '产物', items: ['StreamPlan'] },
      },
      l2: {
        id: 'l2',
        l: 'L2',
        name: '协议取流',
        desc: 'HLS 分片 / FLV 直连 / WebRTC',
        metric: `${recording.value.length}`,
        unit: '路录制',
        tint: 'sky',
        rows: [
          { k: '并发上限', v: `${sys.value?.max_concurrent ?? '—'}` },
          { k: '活跃会话', v: `${stats.value?.sessions.active ?? 0}` },
          { k: '在录', v: active || '—' },
        ],
        details: [
          { k: '协议分布', v: protocolMix.value.map(([p, n]) => `${p}×${n}`).join(' · ') || '无在播' },
          { k: '活跃会话 / 会话总数', v: `${stats.value?.sessions.active ?? 0} / ${stats.value?.sessions.total ?? 0}` },
          { k: '轮询间隔', v: `${numOf(record.poll_interval_ms)} ms` },
          { k: '空轮次上限', v: `${numOf(record.empty_round_limit)}` },
          { k: '待写入上限', v: `${numOf(record.pending_limit)}` },
          { k: '分片失败上限', v: `${numOf(record.segment_fail_limit)}` },
          { k: '分片超时', v: `${numOf(record.segment_timeout_sec)} 秒` },
          { k: '断流超时', v: `${numOf(rec.stall_timeout)} 秒` },
        ],
        left: {
          title: '协议分布',
          items: protocolMix.value.length ? protocolMix.value.map(([p, n]) => `${p}×${n}`) : ['无在播'],
        },
        right: { title: '写入纪律', items: ['零转码', '按字节追加'] },
      },
      l3a: {
        id: 'l3a',
        l: 'L3a',
        name: '热落盘 staging',
        desc: '切片同盘写入',
        metric: pct(staging.value),
        unit: '已用',
        tint: 'emerald',
        rows: [
          { k: '路径', v: shortPath(staging.value?.path) },
          { k: '可用 / 总量', v: `${freeText(staging.value)} / ${totalText(staging.value)}` },
          { k: '水位', v: staging.value?.low ? '低水位' : '正常' },
        ],
        details: [
          { k: '落盘目录', v: staging.value?.path ?? '—' },
          { k: '已用 / 总量', v: `${pct(staging.value)} · ${freeText(staging.value)} / ${totalText(staging.value)}` },
          { k: '水位状态', v: staging.value?.low ? '低水位告警（已暂停起录）' : '正常' },
          { k: '切片时长', v: `${numOf(rec.max_duration)} 秒（0 = 不限）` },
          { k: '切片体积', v: `${numOf(rec.max_size_mb)} MB（0 = 不限）` },
          { k: '写队列', v: `${numOf(record.write_queue)} 槽` },
          { k: '最小成品体积', v: `${numOf(out.min_archive_mb)} MB` },
          { k: '域数量', v: `${store.disk.filter((d) => d.role === 'staging').length} 个` },
        ],
        bar: staging.value?.used_pct ?? null,
        right: {
          title: '切片阈值',
          items: [`${numOf(rec.max_duration)}s`, `${numOf(rec.max_size_mb)}MB`, `队列 ${numOf(record.write_queue)}`],
        },
      },
      l3b: {
        id: 'l3b',
        l: 'L3b',
        name: '冷归档 archive',
        desc: '按组合并，校验通过才删源片',
        metric: pct(archive.value),
        unit: '已用',
        tint: 'teal',
        rows: [
          { k: '路径', v: shortPath(archive.value?.path) },
          { k: '可用 / 总量', v: `${freeText(archive.value)} / ${totalText(archive.value)}` },
          { k: '容器', v: textOf(out.container, 'mp4') },
        ],
        details: [
          { k: '归档目录', v: archive.value?.path ?? '—' },
          { k: '已用 / 总量', v: `${pct(archive.value)} · ${freeText(archive.value)} / ${totalText(archive.value)}` },
          { k: '成品容器', v: textOf(out.container, 'mp4') },
          { k: '合并开关', v: out.archive_merge_enabled === false ? '关闭' : '开启' },
          { k: '分组方式', v: `${groupMode} · ${groupText}` },
          { k: '组间隔阈值', v: `${numOf(out.archive_merge_gap_sec)} 秒` },
          { k: '直拼优先', v: out.archive_merge_copy === false ? '否（直接重编码）' : '是（失败降级重编码）' },
          { k: '缺片守卫', v: `${textOf(out.archive_merge_missing_guard, 'warn')}（阈值 ${numOf(out.archive_merge_missing_max_ratio)}）` },
          { k: '保留源片', v: out.keep_source ? '是' : '否' },
        ],
        bar: archive.value?.used_pct ?? null,
        right: {
          title: '合并策略',
          items: [`${groupMode}`, groupText, textOf(out.archive_merge_missing_guard, 'warn')],
        },
      },
      l4: {
        id: 'l4',
        l: 'L4',
        name: '后处理队列',
        desc: 'SRT / 脚本 / 管道，与取流隔离',
        metric: `${numOf(post.workers)}`,
        unit: 'worker',
        tint: 'amber',
        rows: [
          { k: '完成 / 失败', v: `${stats.value?.post.completed ?? 0} / ${stats.value?.post.failed ?? 0}` },
          { k: 'ffmpeg', v: `${stats.value?.process?.ffmpeg_count ?? 0} 进程` },
        ],
        details: [
          { k: 'worker 数', v: `${numOf(post.workers)}` },
          { k: '队列容量', v: `${numOf(post.queue_size)}` },
          { k: '自适应并发', v: post.adaptive_concurrency ? '开' : '关' },
          { k: '已完成 / 失败', v: `${stats.value?.post.completed ?? 0} / ${stats.value?.post.failed ?? 0}` },
          { k: '管道阶段', v: `${pipelineOn} / ${pipelineStages.length} 启用` },
          { k: '阶段明细', v: pipelineStages.filter((s) => s && s.name).map((s) => `${String(s.name)}${s.enabled === false ? '（停）' : ''}`).join(' · ') || '—' },
          { k: 'SRT 生成', v: post.gen_srt ? '开' : '关' },
          { k: 'ffmpeg 进程', v: `${stats.value?.process?.ffmpeg_count ?? 0}` },
        ],
        left: { title: '管道阶段', items: [`${pipelineOn}/${pipelineStages.length} 启用`] },
        right: { title: '产物', items: ['字幕', '转码', '脚本'] },
      },
      l5: {
        id: 'l5',
        l: 'L5',
        name: '调度与控制面',
        desc: '编排 / 磁盘守卫 / 任务集',
        metric: uptime.value,
        unit: '运行',
        tint: 'rose',
        rows: [
          { k: 'CPU', v: cpu.value },
          { k: '内存', v: mem.value },
          { k: '监听', v: textOf(rpc.bind, '—') },
          { k: 'SSE', v: store.sseState || '—' },
          { k: '配置', v: `v${store.configVersion}` },
        ],
        details: [
          { k: '运行时长', v: uptime.value },
          { k: 'CPU / 内存', v: `${cpu.value} · ${mem.value}` },
          { k: '监听地址', v: textOf(rpc.bind, '—') },
          { k: 'SSE 状态', v: store.sseState || '—' },
          { k: '配置版本', v: `v${store.configVersion}` },
          { k: '事件缓存', v: `${store.events.length} 条` },
          { k: '告警渠道', v: sys.value?.alert_enabled ? '已启用' : '未配置' },
          { k: '磁盘水位', v: sys.value?.disk_low ? '低水位' : '正常' },
          { k: '失败 / 暂停房间', v: `${sys.value?.rooms_failed ?? 0} / ${sys.value?.rooms_paused ?? 0}` },
        ],
        left: { title: '对外', items: ['HTTP API', 'SSE'] },
        right: { title: '告警', items: [sys.value?.alert_enabled ? '已启用' : '未配置'] },
      },
    }
  })

  /** 整图节点顺序：从上到下就是一次完整运行的数据流。 */
  const chain = computed<GraphNode[]>(() => {
    const s = baseStages.value
    return [
      {
        id: 'origin',
        kind: 'origin',
        name: '外站直播间',
        desc: '平台页面 / 房间链接',
        metric: `${rooms.value.length}`,
        unit: '房间',
        tint: 'slate',
        rows: [
          { k: '接入平台', v: `${store.platforms.length}` },
          { k: '在线', v: `${live.value.length}` },
          { k: '已武装', v: `${armed.value.length}` },
        ],
        details: [
          { k: '接入平台', v: `${store.platforms.length} 个` },
          { k: '房间数 / 在线 / 武装', v: `${rooms.value.length} / ${live.value.length} / ${armed.value.length}` },
          { k: '入口形态', v: '房间链接、平台列表探测、聚合平台 plat_id 分流' },
          { k: '出口代理', v: 'api / cdn / upload 三腿，失败回退直连' },
          { k: '凭据存放', v: '仅本地 config.yml 与 data/，不进日志与文档' },
        ],
        left: { title: '入口', items: ['房间 URL', '列表探测'] },
        right: { title: '出口代理', items: ['api', 'cdn', 'upload'] },
      },
      {
        id: 'decrypt',
        kind: 'decrypt',
        name: '解密与签名',
        desc: '每个平台拿到明文流的真实路径',
        metric: `${decryptCount.value}`,
        unit: '平台',
        tint: 'fuchsia',
        details: [
          { k: '平台数', v: `${decryptCount.value} 个（不含通用直链）` },
          { k: '形态', v: '专用解密 / RTP 解包 / 标准分片 / 直链' },
          { k: '密钥来源', v: '页面参数、密钥 URI、kiwi token' },
          { k: '失败处置', v: '单片失败记缺口继续，不中断整场' },
          { k: '落盘纪律', v: '解密后原样直写，不转码' },
        ],
        left: { title: '形态', items: ['专用解密', 'RTP 解包', '标准分片', '直链'] },
        right: { title: '密钥来源', items: ['页面参数', '密钥 URI', 'kiwi token'] },
      },
      s.l1,
      s.l2,
      {
        id: 'agora',
        kind: 'agora',
        name: 'WebRTC 收流 · Agora / 半糖',
        desc: 'kiwi 签名 → join → SRTP 解包 → 组帧',
        metric: `${props.webrtcSteps.length}`,
        unit: '步',
        tint: 'violet',
        dashed: true,
        details: [
          ...props.webrtcSteps.map((s, i) => ({ k: `第 ${i + 1} 步 · ${s.t}`, v: s.d || '—' })),
          { k: '音频处理', v: str('agora', 'audio_mode') || 'copy（零转码）' },
        ],
        left: { title: '分支', items: ['L2 · WebRTC'] },
        right: { title: '音频', items: ['默认 copy'] },
      },
      s.l3a,
      s.l3b,
      s.l4,
      s.l5,
    ]
  })

  /** INFRA 横切带：只列状态，点开走同一套弹层。 */
  const infra = computed(() => [
    { name: 'net', note: '代理三腿 + 直连回退', state: store.connected ? '在线' : '离线', ok: store.connected },
    { name: 'state', note: 'redb 单写者 · 快照落盘', state: `v${store.configVersion}`, ok: true },
    { name: 'media', note: '切片 / 合并 · 零转码', state: '就绪', ok: true },
    { name: 'notify', note: '告警渠道', state: sys.value?.alert_enabled ? '启用' : '未配置', ok: !!sys.value?.alert_enabled },
    { name: 'observe', note: '事件流 · 指标导出', state: store.sseState || '—', ok: !!store.connected },
    { name: 'task', note: 'TaskSet 受控任务', state: '受管', ok: true },
  ])

  return { sys, stats, rooms, live, recording, mem, chain, infra, decryptCount }
}
