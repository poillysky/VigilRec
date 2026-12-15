'use client'

import { useMemo, useState } from 'react'
import { useAppStore } from '@/lib/stores/app'
import { cn } from '@/lib/utils'
import { ConfigFields, type ConfigField } from './ConfigFields'

/** 录制参数分区：全局 / FLV / HLS / Agora / RTMP（滑块切换）。 */
const RECORD_TABS = [
  { key: 'global', label: '全局' },
  { key: 'flv', label: 'FLV' },
  { key: 'hls', label: 'HLS' },
  { key: 'agora', label: 'Agora' },
  { key: 'rtmp', label: 'RTMP' },
] as const

type RecordTabKey = (typeof RECORD_TABS)[number]['key']

/** 全局参数：取流节奏 / 并发 / 重试，对所有协议生效。 */
const RECORD_GLOBAL_FIELDS: ConfigField[] = [
  { path: 'recorder.interval', label: '探测间隔（秒）', kind: 'number', min: 10 },
  { path: 'recorder.max_concurrent', label: '并发录制上限', kind: 'number', min: 1 },
  { path: 'recorder.min_valid_duration', label: '最短有效时长（秒）', kind: 'number', min: 0 },
  { path: 'recorder.stall_timeout', label: '卡流超时（秒）', kind: 'number', min: 5 },
  { path: 'recorder.stall_err_divisor', label: '卡流容错除数', kind: 'number', min: 0 },
  { path: 'recorder.start_gate_seconds', label: '开播确认窗口（秒）', kind: 'number', min: 0 },
  { path: 'recorder.min_file_size_mb', label: '最小成品体积（MB）', kind: 'number', min: 0 },
  { path: 'recorder.max_retries', label: '失败重试次数', kind: 'number', min: 0 },
  { path: 'recorder.audio_only', label: '仅录制音频', kind: 'bool' },
]

/** HLS 分片：m3u8 轮询与分片下载（DASH 复用同组阈值）。 */
const HLS_FIELDS: ConfigField[] = [
  { path: 'recorder.segment_concurrency', label: '分片并发', kind: 'number', min: 1 },
  { path: 'recorder.quality_wait_secs', label: '画质等待（秒）', kind: 'number', min: 0 },
  { path: 'recorder.quality_wait_poll_secs', label: '画质轮询（秒）', kind: 'number', min: 1 },
  { path: 'record.poll_interval_ms', label: '录制轮询（毫秒）', kind: 'number', min: 100 },
  { path: 'record.write_queue', label: '写队列上限', kind: 'number', min: 16 },
  { path: 'record.empty_round_limit', label: '空轮上限', kind: 'number', min: 1 },
  { path: 'record.pending_limit', label: '挂起上限', kind: 'number', min: 1 },
  { path: 'record.segment_fail_limit', label: '分片失败上限', kind: 'number', min: 1 },
]

/** FLV 直链：原生解析器。 */
const FLV_FIELDS: ConfigField[] = [
  {
    path: 'recorder.flv.rw_timeout_sec',
    label: 'FLV 读写超时（秒）',
    kind: 'number',
    min: 0,
    zeroIsDefault: true,
    defaultValue: '15',
  },
  {
    path: 'recorder.flv.reconnect_delay_max',
    label: 'FLV 重连最大延迟（秒）',
    kind: 'number',
    min: 0,
    zeroIsDefault: true,
    defaultValue: '5',
  },
  {
    path: 'recorder.flv.buf_size_kb',
    label: 'FLV 缓冲（KB）',
    kind: 'number',
    min: 0,
    zeroIsDefault: true,
    defaultValue: '64',
  },
]

export function RecordSection() {
  const [tab, setTab] = useState<RecordTabKey>('global')

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <div className="inline-flex w-full rounded-[9px] bg-[var(--ios-fill)] p-0.5">
        {RECORD_TABS.map((t) => (
          <button
            key={t.key}
            type="button"
            onClick={() => setTab(t.key)}
            className={cn(
              'flex-1 rounded-[7px] py-1.5 text-[13px] font-medium transition-colors',
              tab === t.key ? 'bg-white text-[#007aff] shadow-sm' : 'text-[var(--mute)]',
            )}
          >
            {t.label}
          </button>
        ))}
      </div>

      {tab === 'global' && <ConfigFields fields={RECORD_GLOBAL_FIELDS} />}
      {tab === 'flv' && <ConfigFields fields={FLV_FIELDS} />}
      {tab === 'hls' && <ConfigFields fields={HLS_FIELDS} />}
    </div>
  )
}

/** 归档与水位分区：归档合并 / 切片与存储 / 磁盘水位（滑块切换）。 */
const ARCHIVE_TABS = [
  { key: 'store', label: '切片与存储' },
  { key: 'merge', label: '归档合并' },
  { key: 'watermark', label: '磁盘水位' },
] as const

type ArchiveTabKey = (typeof ARCHIVE_TABS)[number]['key']

const MERGE_MODE_OPTIONS = [
  { value: 'parts', label: '按片数' },
  { value: 'duration', label: '按时长大小' },
]

const MERGE_TIMELINE_OPTIONS = [
  { value: 'preserved', label: '保留原始时间轴' },
  { value: 'compressed', label: '压缩空洞' },
]

/** 归档合并（output 段）。 */
const ARCHIVE_MERGE_FIELDS: ConfigField[] = [
  { path: 'output.keep_source', label: '归档后保留原件（关=删除原件）', kind: 'bool' },
  { path: 'output.archive_merge_enabled', label: '自动合并分片为成品', kind: 'bool' },
  { path: 'output.archive_merge_copy', label: '直拼合并（开=直拼 关=重编）', kind: 'bool' },
  { path: 'output.archive_merge_mode', label: '合并模式', kind: 'select', options: MERGE_MODE_OPTIONS },
  { path: 'output.archive_merge_parts_per_group', label: '合并分组片数', kind: 'number', min: 1 },
  { path: 'output.archive_merge_max_duration_sec', label: '合并单组时长上限（秒）', kind: 'number', min: 0 },
  { path: 'output.archive_merge_max_size_mb', label: '合并单组体积上限（MB）', kind: 'number', min: 0 },
  { path: 'output.archive_merge_delete_parts', label: '合并后删除原始分片', kind: 'bool' },
  { path: 'output.archive_merge_timeline', label: '合并时间轴', kind: 'select', options: MERGE_TIMELINE_OPTIONS },
  { path: 'output.min_archive_mb', label: '最小归档体积（MB）', kind: 'number', min: 0 },
]

/** 切片阈值与目录 / 命名模板。 */
const ARCHIVE_STORE_FIELDS: ConfigField[] = [
  { path: 'output.staging', label: '暂存目录', kind: 'text', wide: true },
  { path: 'output.archive', label: '归档目录', kind: 'text', wide: true },
  { path: 'recorder.staging_template', label: '暂存路径模板', kind: 'text', wide: true },
  { path: 'recorder.file_template', label: '归档路径模板', kind: 'text', wide: true },
  { path: 'recorder.max_duration', label: '切片时长（秒）', kind: 'number', min: 0 },
  { path: 'recorder.max_size_mb', label: '切片体积（MB）', kind: 'number', min: 0 },
]

/** 磁盘水位（按域 profile）。 */
const WATERMARK_FIELDS: ConfigField[] = [
  { path: 'profiles.default.disk_watermark.warn_pct', label: '告警水位（% · 全局）', kind: 'number', min: 0 },
  { path: 'profiles.default.disk_watermark.stop_pct', label: '停录水位（% · 全局）', kind: 'number', min: 0 },
  {
    path: 'profiles.default.disk_watermark.reserve_bytes',
    label: '硬预留空间（GB · 全局）',
    kind: 'number',
    min: 0,
    unitScale: 1024 ** 3,
  },
]

export function ArchiveSection() {
  const [tab, setTab] = useState<ArchiveTabKey>('store')
  const settings = useAppStore((s) => s.settings)
  const mergeMode = ((settings.output ?? {}) as Record<string, unknown>).archive_merge_mode

  // 「按片数」只认 合并分组片数；「按时长大小」才用 时长/体积 上限。
  const mergeFields = useMemo(
    () =>
      ARCHIVE_MERGE_FIELDS.filter((f) => {
        if (f.path === 'output.archive_merge_parts_per_group') return mergeMode !== 'duration'
        if (
          f.path === 'output.archive_merge_max_duration_sec' ||
          f.path === 'output.archive_merge_max_size_mb'
        )
          return mergeMode === 'duration'
        return true
      }),
    [mergeMode],
  )

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <div className="inline-flex w-full rounded-[9px] bg-[var(--ios-fill)] p-0.5">
        {ARCHIVE_TABS.map((t) => (
          <button
            key={t.key}
            type="button"
            onClick={() => setTab(t.key)}
            className={cn(
              'flex-1 rounded-[7px] py-1.5 text-[13px] font-medium transition-colors',
              tab === t.key ? 'bg-white text-[#007aff] shadow-sm' : 'text-[var(--mute)]',
            )}
          >
            {t.label}
          </button>
        ))}
      </div>

      {tab === 'merge' && <ConfigFields fields={mergeFields} />}
      {tab === 'store' && <ConfigFields fields={ARCHIVE_STORE_FIELDS} />}
      {tab === 'watermark' && <ConfigFields fields={WATERMARK_FIELDS} />}
    </div>
  )
}

/** 后处理管道（post 段）。 */
const POST_FIELDS: ConfigField[] = [
  { path: 'post.workers', label: 'worker 数', kind: 'number', min: 1 },
  { path: 'post.adaptive_concurrency', label: '按 CPU 自适应并发', kind: 'bool' },
  { path: 'post.cpu_high_pct', label: 'CPU 高水位（%）', kind: 'number', min: 1 },
  { path: 'post.cpu_low_pct', label: 'CPU 低水位（%）', kind: 'number', min: 1 },
]

const PIPELINE_STAGE_LABELS: Record<string, string> = {
  gen_srt: '生成时间字幕',
  extract_cover: '抽取封面',
  emby_metadata: 'Emby 元数据',
  audio_convert: '音频转码',
}

const AUDIO_CODEC_OPTIONS = [
  { value: 'aac', label: 'AAC（默认）' },
  { value: 'libmp3lame', label: 'MP3' },
]

/** 「管道」页的处理项来自 config.yml 的 pipeline.stages：启停 + 内建节点的四个 options 键。 */
function PipelineStagesEditor() {
  const settings = useAppStore((s) => s.settings)

  const stages = useMemo(() => {
    const raw = ((settings.pipeline ?? {}) as Record<string, unknown>).stages
    if (!Array.isArray(raw)) return []
    return raw.map((s, i) => {
      const o = (s && typeof s === 'object' ? s : {}) as Record<string, unknown>
      return {
        index: i,
        name: typeof o.name === 'string' ? o.name : '',
        enabled: o.enabled === true,
      }
    })
  }, [settings])

  if (!stages.length) {
    return (
      <div className="ios-group px-4 py-4 text-[14px] text-[var(--mute)]">未配置任何处理项</div>
    )
  }

  return (
    <div className="flex flex-col gap-4">
      {stages.map((s) => {
        const i = s.index
        const label = PIPELINE_STAGE_LABELS[s.name] ?? (s.name || '未命名')
        const fields: ConfigField[] = [
          { path: `pipeline.stages[${i}].enabled`, label: `${i + 1} · ${label}`, kind: 'bool' },
        ]
        if (s.name === 'extract_cover') {
          fields.push({
            path: `pipeline.stages[${i}].options.at_sec`,
            label: '取帧秒数（空 = 自动中点）',
            kind: 'number',
            min: 0,
          })
        }
        if (s.name === 'audio_convert') {
          fields.push(
            {
              path: `pipeline.stages[${i}].options.codec`,
              label: '目标编码',
              kind: 'select',
              options: AUDIO_CODEC_OPTIONS,
            },
            { path: `pipeline.stages[${i}].options.bitrate`, label: '码率', kind: 'text', placeholder: '128k' },
            { path: `pipeline.stages[${i}].options.keep_original`, label: '保留原文件', kind: 'bool' },
          )
        }
        return <ConfigFields key={`${s.name}-${i}`} fields={fields} />
      })}
    </div>
  )
}

/** 后处理管道分区：队列 / 管道（滑块切换）。 */
const PIPELINE_TABS = [
  { key: 'queue', label: '队列' },
  { key: 'pipeline', label: '管道' },
] as const

type PipelineTabKey = (typeof PIPELINE_TABS)[number]['key']

export function PipelineSection() {
  const [tab, setTab] = useState<PipelineTabKey>('queue')

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <div className="inline-flex w-full rounded-[9px] bg-[var(--ios-fill)] p-0.5">
        {PIPELINE_TABS.map((t) => (
          <button
            key={t.key}
            type="button"
            onClick={() => setTab(t.key)}
            className={cn(
              'flex-1 rounded-[7px] py-1.5 text-[13px] font-medium transition-colors',
              tab === t.key ? 'bg-white text-[#007aff] shadow-sm' : 'text-[var(--mute)]',
            )}
          >
            {t.label}
          </button>
        ))}
      </div>

      {tab === 'queue' && <ConfigFields fields={POST_FIELDS} />}
      {tab === 'pipeline' && <PipelineStagesEditor />}
    </div>
  )
}

/** 系统与观测（observe 段）。 */
const SYSTEM_FIELDS: ConfigField[] = [
  { path: 'observe.prometheus', label: '开启 /metrics', kind: 'bool' },
  { path: 'observe.metrics_path', label: '指标路径', kind: 'text', placeholder: '/metrics' },
  { path: 'observe.room_label_len', label: '房间标签长度', kind: 'number', min: 4 },
]

export function SystemSection() {
  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <ConfigFields title="观测" fields={SYSTEM_FIELDS} />
    </div>
  )
}
