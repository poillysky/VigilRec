'use client'

import { useMemo } from 'react'
import { ChevronRight } from 'lucide-react'
import { useAppStore } from '@/lib/stores/app'
import type { DiskEntry } from '@/lib/api/types'
import { cn } from '@/lib/utils'

interface Layer {
  id: string
  tag: string
  name: string
  desc: string
  metric: string
  unit: string
  tint: 'indigo' | 'sky' | 'emerald' | 'teal' | 'amber' | 'rose' | 'slate'
  rows: Array<{ k: string; v: string }>
  details: Array<{ k: string; v: string }>
  /** 与下一层的跨层契约（文档 §1 分层总图）。 */
  edge?: string
  bar?: number | null
}

const TINT: Record<Layer['tint'], string> = {
  indigo: 'bg-indigo-500/15 text-indigo-500',
  sky: 'bg-sky-500/15 text-sky-500',
  emerald: 'bg-emerald-500/15 text-emerald-600',
  teal: 'bg-teal-500/15 text-teal-600',
  amber: 'bg-amber-500/15 text-amber-600',
  rose: 'bg-rose-500/15 text-rose-500',
  slate: 'bg-slate-500/15 text-slate-500',
}

const BAR: Record<Layer['tint'], string> = {
  indigo: 'bg-indigo-500',
  sky: 'bg-sky-500',
  emerald: 'bg-emerald-500',
  teal: 'bg-teal-500',
  amber: 'bg-amber-500',
  rose: 'bg-rose-500',
  slate: 'bg-slate-500',
}

function numOf(v: unknown, dflt = 0): number {
  return typeof v === 'number' && Number.isFinite(v) ? v : dflt
}

function shortPath(p?: string): string {
  if (!p) return '—'
  const parts = p.replace(/\/+$/, '').split('/')
  return parts.length <= 2 ? p : `…/${parts.slice(-2).join('/')}`
}

function fmtBytes(n?: number): string {
  if (!n) return '—'
  if (n >= 1024 ** 3) return `${(n / 1024 ** 3).toFixed(0)} GB`
  return `${(n / 1024 ** 2).toFixed(0)} MB`
}

function pct(d?: DiskEntry): string {
  if (!d || d.total === undefined || d.free === undefined) return '—'
  if (d.used_pct !== undefined) return `${Math.round(d.used_pct)}%`
  return d.total > 0 ? `${Math.round(((d.total - d.free) / d.total) * 100)}%` : '—'
}

function useLayers(): Layer[] {
  const rooms = useAppStore((s) => s.rooms)
  const platforms = useAppStore((s) => s.platforms)
  const disk = useAppStore((s) => s.disk)
  const sys = useAppStore((s) => s.sys)
  const stats = useAppStore((s) => s.stats)
  const settings = useAppStore((s) => s.settings)
  const sseState = useAppStore((s) => s.sseState)
  const configVersion = useAppStore((s) => s.configVersion)

  return useMemo<Layer[]>(() => {
    const rec = (settings.recorder ?? {}) as Record<string, unknown>
    const record = (settings.record ?? {}) as Record<string, unknown>
    const out = (settings.output ?? {}) as Record<string, unknown>
    const post = (settings.post ?? {}) as Record<string, unknown>

    const live = rooms.filter(
      (r) => r.runtime?.online || r.runtime?.live_status === 'live',
    )
    const recording = rooms.filter((r) => r.runtime?.state === 'Recording')
    const armed = rooms.filter((r) => r.runtime?.armed)

    const protocolMix = new Map<string, number>()
    for (const r of rooms) {
      const p = r.runtime?.stream_plan?.protocol
      if (p) protocolMix.set(p, (protocolMix.get(p) ?? 0) + 1)
    }
    const protoText =
      [...protocolMix.entries()].map(([p, n]) => `${p}×${n}`).join(' · ') || '无在播'

    const staging = disk.find((d) => d.role === 'staging')
    const archive = disk.find((d) => d.role === 'archive')

    const pipelineRoot = (settings.pipeline ?? {}) as Record<string, unknown>
    const pipeline = Array.isArray(pipelineRoot.stages) ? pipelineRoot.stages : []
    const pipelineOn = pipeline.filter(
      (s) => s && typeof s === 'object' && (s as Record<string, unknown>).enabled === true,
    ).length
    const pipelineNames = pipeline
      .filter((s) => s && typeof s === 'object')
      .map((s) => {
        const st = s as Record<string, unknown>
        return `${String(st.name ?? '-')}${st.enabled === true ? '' : '(关)'}`
      })
      .join(' · ')
    const hasGenSrt = pipeline.some(
      (s) =>
        s &&
        typeof s === 'object' &&
        (s as Record<string, unknown>).name === 'gen_srt' &&
        (s as Record<string, unknown>).enabled === true,
    )

    const proc = stats?.process ?? null

    return [
      {
        id: 'l1',
        tag: 'L1',
        name: '平台适配',
        desc: '探测 / 签名 / 解析播放信息 / 平台私有密钥还原',
        metric: `${rooms.length}`,
        unit: '房间',
        tint: 'indigo',
        edge: '取流计划 + 密钥解码器',
        rows: [
          { k: '平台', v: `${platforms.length}` },
          { k: '已武装', v: `${armed.length}` },
          { k: '在线', v: `${live.length}` },
        ],
        details: [
          { k: '接入平台', v: `${platforms.length} 个` },
          { k: '房间总数', v: `${sys?.rooms_total ?? rooms.length}` },
          { k: '已武装', v: `${armed.length} 个（开播即录）` },
          { k: '在线 / 录制中', v: `${live.length} / ${recording.length}` },
          { k: '失败 / 暂停', v: `${sys?.rooms_failed ?? 0} / ${sys?.rooms_paused ?? 0}` },
          { k: '探测间隔', v: `${numOf(rec.interval)} 秒` },
          { k: '并发上限', v: `${sys?.max_concurrent ?? '—'}` },
          { k: '起录闸门', v: `${numOf(rec.start_gate_seconds)} 秒` },
        ],
      },
      {
        id: 'l2',
        tag: 'L2',
        name: '协议取流',
        desc: 'HLS / DASH / FLV / RTMP / Agora 与安全切点',
        metric: `${recording.length}`,
        unit: '路录制',
        tint: 'sky',
        edge: '分片封口',
        rows: [
          { k: '活跃会话', v: `${stats?.sessions.active ?? 0}` },
          { k: '协议', v: protoText },
        ],
        details: [
          { k: '协议分布', v: protoText },
          {
            k: '活跃会话 / 会话总数',
            v: `${stats?.sessions.active ?? 0} / ${stats?.sessions.total ?? 0}`,
          },
          { k: '轮询间隔', v: `${numOf(record.poll_interval_ms)} ms` },
          { k: '空轮次上限', v: `${numOf(record.empty_round_limit)}` },
          { k: '待写入上限', v: `${numOf(record.pending_limit)}` },
          { k: '分片失败上限', v: `${numOf(record.segment_fail_limit)}` },
          { k: '断流超时', v: `${numOf(rec.stall_timeout)} 秒` },
        ],
      },
      {
        id: 'l3a',
        tag: 'L3a',
        name: '热落盘 staging',
        desc: '命名 / Writer / part 台账 / 封口',
        metric: pct(staging),
        unit: '已用',
        tint: 'emerald',
        edge: '分片封口',
        rows: [
          { k: '路径', v: shortPath(staging?.path) },
          { k: '可用', v: fmtBytes(staging?.free) },
          { k: '水位', v: staging?.low ? '低水位' : '正常' },
        ],
        details: [
          { k: '落盘目录', v: staging?.path ?? '—' },
          { k: '已用 / 总量', v: `${pct(staging)} · ${fmtBytes(staging?.free)} / ${fmtBytes(staging?.total)}` },
          { k: '水位状态', v: staging?.low ? '低水位告警（已暂停起录）' : '正常' },
          { k: '切片时长', v: `${numOf(rec.max_duration)} 秒（0 = 不限）` },
          { k: '切片体积', v: `${numOf(rec.max_size_mb)} MB（0 = 不限）` },
          { k: '写队列', v: `${numOf(record.write_queue)} 槽` },
          { k: '最小成品体积', v: `${Math.max(numOf(rec.min_file_size_mb), numOf(out.min_archive_mb))} MB` },
        ],
        bar: staging?.used_pct ?? null,
      },
      {
        id: 'l3b',
        tag: 'L3b',
        name: '冷归档 archive',
        desc: '分组 / 合并 / 校验 / 转移 / 清理',
        metric: pct(archive),
        unit: '已用',
        tint: 'teal',
        edge: '成品就绪',
        rows: [
          { k: '路径', v: shortPath(archive?.path) },
          { k: '可用', v: fmtBytes(archive?.free) },
          { k: '容器', v: String(out.container ?? 'mp4') },
        ],
        details: [
          { k: '归档目录', v: archive?.path ?? '—' },
          { k: '已用 / 总量', v: `${pct(archive)} · ${fmtBytes(archive?.free)} / ${fmtBytes(archive?.total)}` },
          { k: '成品容器', v: String(out.container ?? 'mp4') },
          { k: '合并开关', v: out.archive_merge_enabled === false ? '关闭' : '开启' },
          { k: '组间隔阈值', v: `${numOf(out.archive_merge_gap_sec)} 秒` },
          { k: '直拼优先', v: out.archive_merge_copy === false ? '否（直接重编码）' : '是（失败降级重编码）' },
          { k: '保留源片', v: out.keep_source ? '是' : '否' },
        ],
        bar: archive?.used_pct ?? null,
      },
      {
        id: 'l4',
        tag: 'L4',
        name: '后处理队列',
        desc: '元数据 / 封面 / 上传 / 通知 / 重试',
        metric: `${numOf(post.workers)}`,
        unit: 'worker',
        tint: 'amber',
        edge: '运行策略（只读快照）',
        rows: [
          { k: '完成 / 失败', v: `${stats?.post.completed ?? 0} / ${stats?.post.failed ?? 0}` },
          { k: 'ffmpeg', v: `${proc?.ffmpeg_count ?? 0} 进程` },
        ],
        details: [
          { k: 'worker 数', v: `${numOf(post.workers)}` },
          { k: '已完成 / 失败', v: `${stats?.post.completed ?? 0} / ${stats?.post.failed ?? 0}` },
          { k: '管道阶段', v: `${pipelineOn} / ${pipeline.length} 启用${pipelineNames ? `：${pipelineNames}` : ''}` },
          { k: 'SRT 生成', v: hasGenSrt ? '开' : '关' },
          { k: 'ffmpeg 进程', v: `${proc?.ffmpeg_count ?? 0}` },
          { k: '累计录制', v: `${stats?.recordings.total ?? 0} 场` },
          { k: '累计体积', v: fmtBytes(stats?.recordings.total_size) },
        ],
      },
      {
        id: 'l5',
        tag: 'L5',
        name: '调度与控制面',
        desc: '配置快照 / 调度 / 平台分桶 / 熔断 / 观测',
        metric: `${Math.round((stats?.uptime ?? 0) / 60)}`,
        unit: '分钟',
        tint: 'rose',
        rows: [
          { k: 'SSE', v: sseState || '—' },
          { k: '配置', v: `v${configVersion}` },
          { k: '告警', v: sys?.alert_enabled ? '已启用' : '未配置' },
        ],
        details: [
          { k: '运行时长', v: `${Math.round((stats?.uptime ?? 0) / 60)} 分钟` },
          { k: '主进程 CPU / 内存', v: `${proc ? Math.round(proc.main_cpu) : 0}% · ${proc ? Math.round(proc.main_memory / 1024 ** 2) : 0} MB` },
          { k: 'SSE 状态', v: sseState || '—' },
          { k: '配置版本', v: `v${configVersion}` },
          { k: '告警渠道', v: sys?.alert_enabled ? '已启用' : '未配置' },
          { k: '磁盘水位', v: sys?.disk_low ? '低水位' : '正常' },
          { k: '失败 / 暂停房间', v: `${sys?.rooms_failed ?? 0} / ${sys?.rooms_paused ?? 0}` },
        ],
      },
      {
        id: 'infra',
        tag: 'INF',
        name: '基础设施（横向）',
        desc: 'net · state · media · notify · observe · task · clock',
        metric: '7',
        unit: '模块',
        tint: 'slate',
        rows: [],
        details: [
          { k: 'net', v: '网络 / 指纹 / 代理 / 限流' },
          { k: 'state', v: 'redb 状态库' },
          { k: 'media / media-ffmpeg', v: '容器 / 探测' },
          { k: 'notify / mtproto', v: '通知' },
          { k: 'observe', v: '指标' },
          { k: 'task', v: '最底层基础设施（只依赖 config）' },
          { k: 'clock', v: '全项目唯一 std 时钟入口' },
        ],
      },
    ]
  }, [configVersion, disk, platforms.length, rooms, settings, sseState, stats, sys])
}

/** 取流拓扑：一条纵向运行链路（L1 → L2 → L3a/L3b → L4 → L5）。 */
export function TopologySection({ onOpen }: { onOpen: (id: string) => void }) {
  const layers = useLayers()
  const chain = layers.filter((l) => l.id !== 'infra')
  const infra = layers.find((l) => l.id === 'infra')

  return (
    <div className="flex flex-col gap-2 pb-8 pt-2">
      {chain.map((l, idx) => (
        <div key={l.id} className="flex flex-col">
          <button
            type="button"
            onClick={() => onOpen(l.id)}
            className="card flex w-full items-center gap-3 px-4 py-3 text-left active:bg-[var(--ios-fill)]"
          >
            <span className={cn('flex h-9 w-9 shrink-0 items-center justify-center rounded-[9px] text-[11px] font-bold', TINT[l.tint])}>
              {l.tag}
            </span>
            <span className="min-w-0 flex-1">
              <span className="block truncate text-[15px] font-semibold text-[var(--ink)]">{l.name}</span>
              <span className="mt-0.5 block truncate text-[11px] text-[var(--mute)]">{l.desc}</span>
            </span>
            <ChevronRight size={16} className="shrink-0 text-[var(--mute)]" />
          </button>
          {idx < chain.length - 1 && (
            <div className="flex flex-col items-center pt-2">
              <span className="h-2 w-px bg-[var(--hairline)]" />
              {l.edge && <span className="text-[10px] text-[var(--mute)]">{l.edge}</span>}
              <span className="h-2 w-px bg-[var(--hairline)]" />
            </div>
          )}
        </div>
      ))}
      {infra && (
        <>
          <div className="ios-group-title mt-3">横向基础设施</div>
          <button
            type="button"
            onClick={() => onOpen(infra.id)}
            className="card flex w-full items-center gap-3 px-4 py-3 text-left active:bg-[var(--ios-fill)]"
          >
            <span className={cn('flex h-9 w-9 shrink-0 items-center justify-center rounded-[9px] text-[11px] font-bold', TINT[infra.tint])}>
              {infra.tag}
            </span>
            <span className="min-w-0 flex-1">
              <span className="block truncate text-[15px] font-semibold text-[var(--ink)]">{infra.name}</span>
              <span className="mt-0.5 block truncate text-[11px] text-[var(--mute)]">{infra.desc}</span>
            </span>
            <ChevronRight size={16} className="shrink-0 text-[var(--mute)]" />
          </button>
        </>
      )}
    </div>
  )
}

/** 单个阶段的完整明细页。 */
export function TopologyDetail({ id }: { id: string }) {
  const layers = useLayers()
  const l = layers.find((x) => x.id === id)

  if (!l) {
    return <div className="px-4 py-8 text-center text-[14px] text-[var(--mute)]">未找到该阶段</div>
  }

  const bar = l.bar != null ? Math.min(Math.max(l.bar, 0), 100) : null

  return (
    <div className="flex flex-col gap-5 pb-8 pt-2">
      <div className="card flex items-center gap-3 p-4">
        <span className={cn('flex h-11 w-11 shrink-0 items-center justify-center rounded-[12px] text-[13px] font-bold', TINT[l.tint])}>
          {l.tag}
        </span>
        <div className="min-w-0 flex-1">
          <div className="truncate text-[17px] font-semibold text-[var(--ink)]">{l.name}</div>
          <div className="mt-0.5 text-[12px] text-[var(--mute)]">{l.desc}</div>
        </div>
        <div className="shrink-0 text-right">
          <div className="text-[20px] font-semibold tabular-nums text-[var(--ink)]">{l.metric}</div>
          <div className="text-[11px] text-[var(--mute)]">{l.unit}</div>
        </div>
      </div>

      {bar != null && (
        <div className="card px-4 py-3">
          <div className="mb-2 flex items-center justify-between text-[12px] text-[var(--mute)]">
            <span>磁盘水位</span>
            <span className="font-medium tabular-nums text-[var(--ink)]">{bar}%</span>
          </div>
          <div className="h-1.5 w-full overflow-hidden rounded-full bg-[var(--ios-fill)]">
            <div className={cn('h-full', BAR[l.tint])} style={{ width: `${bar}%` }} />
          </div>
        </div>
      )}

      <div>
        <div className="ios-group-title">阶段明细</div>
        <div className="ios-group">
          {l.details.map((d, i) => (
            <div
              key={d.k}
              className={cn(
                'flex items-start gap-3 px-4 py-3',
                i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]',
              )}
            >
              <span className="min-w-0 flex-1 text-[14px] text-[var(--mute)]">{d.k}</span>
              <span className="max-w-[60%] shrink-0 break-all text-right text-[14px] text-[var(--ink)]">
                {d.v}
              </span>
            </div>
          ))}
        </div>
      </div>
    </div>
  )
}
