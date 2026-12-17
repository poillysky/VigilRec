'use client'

import { useMemo, useState } from 'react'
import { useAppStore } from '@/lib/stores/app'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { SwToggle } from '@/components/ui/SwToggle'
import { cn } from '@/lib/utils'
import { ConfigFields, type ConfigField } from './ConfigFields'

/**
 * 取流协议分区：顶部三级大滑块（全局 / 常规 / 私有），常规与私有下再分协议小滑块。
 *
 * - 常规：HLS / FLV / RTMP（网页/CDN/直链类协议）
 * - 私有：AGORA / BIGO NATIVE（平台私有直连通道）
 */
const RECORD_GROUPS = [
  { key: 'global', label: '全局' },
  { key: 'regular', label: '常规' },
  { key: 'private', label: '私有' },
] as const

type RecordGroupKey = (typeof RECORD_GROUPS)[number]['key']

const REGULAR_TABS = [
  { key: 'hls', label: 'HLS' },
  { key: 'flv', label: 'FLV' },
  { key: 'rtmp', label: 'RTMP' },
] as const

type RegularTabKey = (typeof REGULAR_TABS)[number]['key']

const PRIVATE_TABS = [
  { key: 'agora', label: 'AGORA' },
  { key: 'bigo_native', label: 'BIGO NATIVE' },
] as const

type PrivateTabKey = (typeof PRIVATE_TABS)[number]['key']

/** 全局参数：取流节奏 / 并发 / 重试，对所有协议生效。 */
const RECORD_GLOBAL_FIELDS: ConfigField[] = [
  { path: 'recorder.interval', label: '探测间隔（秒）', kind: 'number', min: 10 },
  { path: 'recorder.max_concurrent', label: '并发录制上限', kind: 'number', min: 1 },
  { path: 'recorder.min_valid_duration', label: '最短有效时长（秒）', kind: 'number', min: 0 },
  { path: 'recorder.stall_timeout', label: '卡流超时（秒）', kind: 'number', min: 5 },
  {
    path: 'recorder.stall_err_divisor',
    label: '卡流容错除数',
    kind: 'number',
    min: 0,
    hint: 'CDN 故障时缩短卡流超时',
  },
  { path: 'recorder.start_gate_seconds', label: '同平台启动间隔（秒）', kind: 'number', min: 0 },
  { path: 'recorder.min_file_size_mb', label: '最小成品体积（MB）', kind: 'number', min: 1 },
  { path: 'recorder.max_retries', label: '失败重试上限', kind: 'number', min: 0 },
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
  { path: 'record.segment_timeout_sec', label: '单片下载超时（秒）', kind: 'number', min: 1 },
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

/** AGORA：WebRTC 取流（仅开放有真实读取点的字段）。 */
const AGORA_FIELDS: ConfigField[] = [
  {
    path: 'agora.audio_mode',
    label: '音频策略',
    kind: 'select',
    options: [
      { value: 'copy', label: '直接拷贝（零转码）' },
      { value: 'aac', label: '转 AAC 128k' },
    ],
  },
  { path: 'agora.cloud_proxy', label: '云代理探测（TURN 中继）', kind: 'bool' },
]

/** RTMP：ffmpeg 拉流；读写超时复用 `recorder.flv.rw_timeout_sec`，切分参数归归档配置。 */
const RTMP_FIELDS: ConfigField[] = [
  {
    path: 'recorder.flv.rw_timeout_sec',
    label: '读写超时（秒）',
    kind: 'number',
    min: 0,
    zeroIsDefault: true,
    defaultValue: '15',
  },
]

/** BIGO NATIVE：原生 TCP 私有协议；当前复用全局重试与 FLV 重连退避参数（均有真实读取点）。 */
const BIGO_NATIVE_FIELDS: ConfigField[] = [
  {
    path: 'recorder.max_retries',
    label: '失败重试上限',
    kind: 'number',
    min: 0,
    zeroIsDefault: true,
    defaultValue: '3',
  },
  {
    path: 'recorder.flv.reconnect_delay_max',
    label: '重连最大延迟（秒）',
    kind: 'number',
    min: 0,
    zeroIsDefault: true,
    defaultValue: '5',
  },
]

const BIGO_NATIVE_NOTE =
  '原生取流走 BIGO 私有 TCP 协议；「原生优先 / 网页优先」在「平台设置 → BIGO → 进阶」的 native 字段配置。'

export function RecordSection() {
  const [group, setGroup] = useState<RecordGroupKey>('global')
  const [regularTab, setRegularTab] = useState<RegularTabKey>('hls')
  const [privateTab, setPrivateTab] = useState<PrivateTabKey>('agora')

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <div className="seg">
        {RECORD_GROUPS.map((g) => (
          <button
            key={g.key}
            type="button"
            onClick={() => setGroup(g.key)}
            className={cn(
              'seg__item',
              group === g.key ? 'seg__item--active' : 'text-[var(--mute)]',
            )}
          >
            {g.label}
          </button>
        ))}
      </div>

      {group === 'regular' && (
        <div className="seg">
          {REGULAR_TABS.map((t) => (
            <button
              key={t.key}
              type="button"
              onClick={() => setRegularTab(t.key)}
              className={cn(
                'seg__item',
                regularTab === t.key ? 'seg__item--active' : 'text-[var(--mute)]',
              )}
            >
              {t.label}
            </button>
          ))}
        </div>
      )}

      {group === 'private' && (
        <div className="seg">
          {PRIVATE_TABS.map((t) => (
            <button
              key={t.key}
              type="button"
              onClick={() => setPrivateTab(t.key)}
              className={cn(
                'seg__item',
                privateTab === t.key ? 'seg__item--active' : 'text-[var(--mute)]',
              )}
            >
              {t.label}
            </button>
          ))}
        </div>
      )}

      {group === 'global' && <ConfigFields fields={RECORD_GLOBAL_FIELDS} />}
      {group === 'regular' && regularTab === 'hls' && <ConfigFields fields={HLS_FIELDS} />}
      {group === 'regular' && regularTab === 'flv' && <ConfigFields fields={FLV_FIELDS} />}
      {group === 'regular' && regularTab === 'rtmp' && <ConfigFields fields={RTMP_FIELDS} />}
      {group === 'private' && privateTab === 'agora' && <ConfigFields fields={AGORA_FIELDS} />}
      {group === 'private' && privateTab === 'bigo_native' && (
        <ConfigFields fields={BIGO_NATIVE_FIELDS} note={BIGO_NATIVE_NOTE} />
      )}
    </div>
  )
}

/** 切分与归档分区：归档合并 / 切片与存储 / 磁盘水位（滑块切换）。 */
const ARCHIVE_TABS = [
  { key: 'store', label: '切片与存储' },
  { key: 'merge', label: '归档模式' },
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

/** 单片转移模式：每个切片封口即直接转移归档，不合并。
 * `输出.keep_source` 用反转开关展示为「转移后删除原片」，不在通用字段里直出。 */
const SINGLE_TRANSFER_FIELDS: ConfigField[] = [
  { path: 'output.min_archive_mb', label: '最小归档体积（MB）', kind: 'number', min: 0 },
]

/** 切分合并转移模式：按分组参数凑片后合并成一个成品再转移。 */
const MERGE_TRANSFER_FIELDS: ConfigField[] = [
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
  const [switching, setSwitching] = useState(false)
  const [savingKeep, setSavingKeep] = useState(false)
  const [savingCopy, setSavingCopy] = useState(false)
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const { toast } = useOverlay()
  const output = (settings.output ?? {}) as Record<string, unknown>
  const mergeMode = output.archive_merge_mode
  const mergeEnabled = output.archive_merge_enabled !== false
  const keepSource = output.keep_source === true
  const copyMerge = output.archive_merge_copy !== false

  // 两种模式互斥：单片转移或切分合并转移，只显示当前模式的配置。
  const mergeFields = useMemo(() => {
    if (!mergeEnabled) return SINGLE_TRANSFER_FIELDS
    return MERGE_TRANSFER_FIELDS.filter((f) => {
      if (f.path === 'output.archive_merge_parts_per_group') return mergeMode !== 'duration'
      if (
        f.path === 'output.archive_merge_max_duration_sec' ||
        f.path === 'output.archive_merge_max_size_mb'
      )
        return mergeMode === 'duration'
      return true
    })
  }, [mergeEnabled, mergeMode])

  async function switchMode(next: boolean): Promise<void> {
    if (switching || next === mergeEnabled) return
    setSwitching(true)
    try {
      await updateField('output.archive_merge_enabled', next)
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setSwitching(false)
    }
  }

  async function toggleMergeCopy(isCopy: boolean): Promise<void> {
    if (savingCopy) return
    setSavingCopy(true)
    try {
      await updateField('output.archive_merge_copy', isCopy)
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setSavingCopy(false)
    }
  }

  async function toggleDeleteSource(next: boolean): Promise<void> {
    if (savingKeep) return
    setSavingKeep(true)
    try {
      // 开关正向语义是「转移后删除原片」，配置存的是反向的 keep_source。
      await updateField('output.keep_source', !next)
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setSavingKeep(false)
    }
  }

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <div className="seg">
        {ARCHIVE_TABS.map((t) => (
          <button
            key={t.key}
            type="button"
            onClick={() => setTab(t.key)}
            className={cn(
              'seg__item',
              tab === t.key ? 'seg__item--active' : 'text-[var(--mute)]',
            )}
          >
            {t.label}
          </button>
        ))}
      </div>

      {tab === 'merge' && (
        <div className="flex flex-col gap-3">
          <div className="ios-group">
            <div className="flex min-h-[48px] items-center gap-3 px-4 py-1.5">
              <span className="min-w-0 flex-1 text-[15px] text-[var(--ink)]">落盘转移模式</span>
            </div>
            <div>
              <div className="ml-4 h-px bg-[var(--hairline)]" />
              <SwToggle
                checked={!mergeEnabled}
                disabled={switching}
                ariaLabel="单片转移"
                onChange={(next) => void switchMode(!next)}
                label="单片转移"
              />
            </div>
            <div>
              <div className="ml-4 h-px bg-[var(--hairline)]" />
              <SwToggle
                checked={mergeEnabled}
                disabled={switching}
                ariaLabel="切分合并转移"
                onChange={(next) => void switchMode(next)}
                label="切分合并转移"
              />
            </div>
          </div>
          {!mergeEnabled && (
            <ConfigFields
              fields={mergeFields}
              leading={
                <SwToggle
                  checked={!keepSource}
                  disabled={savingKeep}
                  ariaLabel="转移后删除原片"
                  onChange={(next) => void toggleDeleteSource(next)}
                  label="转移后删除原片"
                />
              }
            />
          )}
          {mergeEnabled && (
            <ConfigFields
              fields={mergeFields}
              leading={
                <div className="flex min-h-[48px] items-center gap-3 px-4 py-1.5">
                  <span className="min-w-0 flex-1 text-[15px] text-[var(--ink)]">合并方式</span>
                  <span
                    role="group"
                    aria-label="合并方式：直拼或重编"
                    className="flex shrink-0 overflow-hidden rounded-[6px] border border-[var(--hairline)] bg-[var(--ios-fill)]"
                  >
                    <button
                      type="button"
                      disabled={savingCopy}
                      aria-pressed={copyMerge}
                      onClick={() => void toggleMergeCopy(true)}
                      className={cn(
                        'min-w-[56px] px-3 py-1.5 text-[13px] font-medium transition-colors disabled:opacity-50',
                        copyMerge
                          ? 'bg-[var(--brand)] text-white'
                          : 'text-[var(--mute)] active:bg-[var(--hairline)]',
                      )}
                    >
                      直拼
                    </button>
                    <button
                      type="button"
                      disabled={savingCopy}
                      aria-pressed={!copyMerge}
                      onClick={() => void toggleMergeCopy(false)}
                      className={cn(
                        'min-w-[56px] border-l border-[var(--hairline)] px-3 py-1.5 text-[13px] font-medium transition-colors disabled:opacity-50',
                        !copyMerge
                          ? 'bg-[var(--brand)] text-white'
                          : 'text-[var(--mute)] active:bg-[var(--hairline)]',
                      )}
                    >
                      重编
                    </button>
                  </span>
                </div>
              }
            />
          )}
        </div>
      )}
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
            optional: true,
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
            {
              path: `pipeline.stages[${i}].options.bitrate`,
              label: '码率（空 = 默认 128k）',
              kind: 'text',
              placeholder: '128k',
              optional: true,
            },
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
      <div className="seg">
        {PIPELINE_TABS.map((t) => (
          <button
            key={t.key}
            type="button"
            onClick={() => setTab(t.key)}
            className={cn(
              'seg__item',
              tab === t.key ? 'seg__item--active' : 'text-[var(--mute)]',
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
