'use client'

import { useCallback, useEffect, useState } from 'react'
import { Loader2, Plus, Send, Trash2 } from 'lucide-react'
import { api } from '@/lib/api/client'
import type { AlertStatus, AlertTestReply, CacheStatus, CoverStat } from '@/lib/api/types'
import { useAppStore } from '@/lib/stores/app'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { AppCenterModal } from '@/components/ui/AppCenterModal'
import { usePanelAction } from '@/hooks/usePanelAction'
import { cn } from '@/lib/utils'

/* ───────────────────────────────────────────────────────────── 告警 ── */

/** 告警渠道状态 / 测试。配置本身仍在 config.yml（改错会静默失效，不适合手机上手改）。 */
export function AlertSection() {
  const { toast } = useOverlay()
  const { run, busy } = usePanelAction()
  const settings = useAppStore((s) => s.settings)
  const refreshConfig = useAppStore((s) => s.refreshConfig)
  const [status, setStatus] = useState<AlertStatus | null>(null)
  const [test, setTest] = useState<AlertTestReply | null>(null)
  const [editing, setEditing] = useState(false)
  const [webhook, setWebhook] = useState('')
  const [minInterval, setMinInterval] = useState('300')
  const [notifyOn, setNotifyOn] = useState('')
  const [channels, setChannels] = useState<Array<{ kind: string; url: string; extra: string }>>([])
  const [busySaving, setBusySaving] = useState(false)

  const alertCfg = (settings.alert ?? {}) as Record<string, unknown>

  function openEditor(): void {
    const raw = Array.isArray(alertCfg.channels) ? (alertCfg.channels as unknown[]) : []
    setWebhook(typeof alertCfg.webhook === 'string' ? alertCfg.webhook : '')
    setMinInterval(String(typeof alertCfg.min_interval === 'number' ? alertCfg.min_interval : 300))
    setNotifyOn(Array.isArray(alertCfg.notify_on) ? (alertCfg.notify_on as string[]).join(', ') : '')
    setChannels(
      raw.map((c) => {
        const o = (c ?? {}) as Record<string, unknown>
        return {
          kind: typeof o.kind === 'string' && o.kind ? o.kind : 'generic',
          url: typeof o.url === 'string' ? o.url : '',
          extra: typeof o.extra === 'string' ? o.extra : '',
        }
      }),
    )
    setEditing(true)
  }

  async function saveAlert(): Promise<void> {
    setBusySaving(true)
    try {
      const r = await api.alertUpdate({
        webhook,
        min_interval: Math.max(0, Math.trunc(Number(minInterval) || 0)),
        notify_on: notifyOn
          .split(',')
          .map((x) => x.trim())
          .filter(Boolean),
        channels: channels.map((c) => ({
          kind: c.kind.trim() || 'generic',
          url: c.url.trim(),
          extra: c.extra.trim(),
        })),
      })
      toast(`告警配置已保存，${r.channels} 个渠道生效`, 'success')
      await refreshConfig().catch(() => undefined)
      await load()
      setEditing(false)
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusySaving(false)
    }
  }

  const load = useCallback(async (): Promise<void> => {
    try {
      setStatus(await api.alertStatus())
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }, [toast])

  useEffect(() => {
    void load()
  }, [load])

  async function sendTest(): Promise<void> {
    await run(
      '测试失败',
      async () => {
        const r = await api.alertTest()
        setTest(r)
        toast(r.ok ? '测试消息已发送' : '部分渠道失败', r.ok ? 'success' : 'warn')
        await load()
      },
      (e) => toast((e as Error).message, 'error'),
    )
  }

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <Group title="状态">
        {!status ? (
          <div className="px-4 py-4 text-[14px] text-[var(--mute)]">读取中…</div>
        ) : (
          <>
            <Row
              label="渠道"
              value={status.channels > 0 ? `${status.channels} 个` : '未配置'}
              tone={status.channels > 0 ? 'ok' : 'warn'}
            />
            <Divider />
            <Row label="已发送" value={`${status.sent}`} />
            <Divider />
            <Row label="失败" value={`${status.failed}`} tone={status.failed > 0 ? 'bad' : undefined} />
            <Divider />
            <Row label="去重窗口" value={`${Math.round(status.min_interval_ms / 1000)}s`} />
          </>
        )}
      </Group>

      {status && status.list.length > 0 && (
        <Group title="渠道">
          {status.list.map((c, i) => (
            <div key={`${c.label}-${c.kind}`} className={cn(i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]')}>
              <Row label={c.label || c.kind} value={c.kind} />
            </div>
          ))}
        </Group>
      )}

      <button
        type="button"
        disabled={busy || !status?.channels}
        onClick={() => void sendTest()}
        className="flex h-12 w-full items-center justify-center gap-2 rounded-[12px] bg-white text-[16px] font-semibold text-[var(--brand)] active:opacity-70 disabled:opacity-40"
      >
        {busy ? <Loader2 size={17} className="animate-spin" /> : <Send size={17} />}
        {busy ? '发送中…' : '发送测试消息'}
      </button>

      {test && (
        <div className="card px-4 py-3 text-[13px]">
          <div className="mb-1 text-[12px] text-[var(--mute)]">测试结果</div>
          {test.hint && <div className="text-amber-600">{test.hint}</div>}
          {test.results.map((r) => (
            <div key={r.label} className="mt-1 flex items-center gap-2">
              <span className={r.ok ? 'text-emerald-600' : 'text-red-500'}>{r.ok ? '✓' : '✗'}</span>
              <span className="min-w-0 flex-1 truncate text-[var(--ink)]">{r.label}</span>
              <span className="shrink-0 truncate text-[11px] text-[var(--mute)]">{r.error || r.code || `${r.attempts} 次`}</span>
            </div>
          ))}
        </div>
      )}

      <div className="ios-group">
        <button
          type="button"
          onClick={() => (editing ? setEditing(false) : openEditor())}
          className="flex min-h-[48px] w-full items-center gap-2 px-4 text-left active:bg-[var(--ios-fill)]"
        >
          <span className="min-w-0 flex-1 text-[15px] text-[var(--ink)]">编辑告警配置</span>
          <span className="text-[13px] text-[var(--brand)]">{editing ? '收起' : '展开'}</span>
        </button>
      </div>

      {editing && (
        <div className="flex flex-col gap-3">
          <Group title="通用">
            <Field label="Webhook">
              <input
                value={webhook}
                onChange={(e) => setWebhook(e.target.value)}
                placeholder="*** = 沿用已保存的值"
                autoCapitalize="none"
                spellCheck={false}
                className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
              />
            </Field>
            <Divider />
            <Field label="去重窗口（秒）">
              <input
                type="number"
                min={0}
                value={minInterval}
                onChange={(e) => setMinInterval(e.target.value)}
                className="cfgnum"
              />
            </Field>
            <Divider />
            <Field label="通知事件">
              <input
                value={notifyOn}
                onChange={(e) => setNotifyOn(e.target.value)}
                placeholder="磁盘、鉴权失效等事件键，逗号分隔；留空 = 全部"
                className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 text-[13px] text-[var(--ink)] outline-none"
              />
            </Field>
          </Group>

          <div>
            <div className="ios-group-title">渠道</div>
            <div className="ios-group">
              {channels.length === 0 ? (
                <div className="px-4 py-4 text-[13px] text-[var(--mute)]">还没有渠道</div>
              ) : (
                channels.map((c, i) => (
                  <div key={i} className={cn('px-4 py-3', i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]')}>
                    <div className="mb-1.5 flex items-center gap-2">
                      <input
                        value={c.kind}
                        onChange={(e) =>
                          setChannels((prev) =>
                            prev.map((x, j) => (j === i ? { ...x, kind: e.target.value } : x)),
                          )
                        }
                        placeholder="kind"
                        className="w-[100px] rounded-[8px] bg-[var(--ios-fill)] px-2 py-1 font-mono text-[12px] text-[var(--ink)] outline-none"
                      />
                      <button
                        type="button"
                        aria-label="删除渠道"
                        onClick={() => setChannels((prev) => prev.filter((_, j) => j !== i))}
                        className="ml-auto text-red-500"
                      >
                        <Trash2 size={15} />
                      </button>
                    </div>
                    <input
                      value={c.url}
                      onChange={(e) =>
                        setChannels((prev) =>
                          prev.map((x, j) => (j === i ? { ...x, url: e.target.value } : x)),
                        )
                      }
                      placeholder="渠道地址（*** = 沿用）"
                      autoCapitalize="none"
                      spellCheck={false}
                      className="mb-1.5 w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[12px] text-[var(--ink)] outline-none"
                    />
                    <input
                      value={c.extra}
                      onChange={(e) =>
                        setChannels((prev) =>
                          prev.map((x, j) => (j === i ? { ...x, extra: e.target.value } : x)),
                        )
                      }
                      placeholder="extra（可选，JSON 串）"
                      spellCheck={false}
                      className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[12px] text-[var(--ink)] outline-none"
                    />
                  </div>
                ))
              )}
              <button
                type="button"
                onClick={() => setChannels((prev) => [...prev, { kind: 'generic', url: '', extra: '' }])}
                className="flex min-h-[44px] w-full items-center gap-1.5 px-4 text-[14px] text-[var(--brand)] active:bg-[var(--ios-fill)]"
              >
                <Plus size={15} />
                添加渠道
              </button>
            </div>
          </div>

          <button
            type="button"
            disabled={busySaving}
            onClick={() => void saveAlert()}
            className="h-12 w-full rounded-[12px] bg-[var(--brand)] text-[16px] font-semibold text-white disabled:opacity-50"
          >
            {busySaving ? '保存中…' : '保存告警配置'}
          </button>
        </div>
      )}

      <p className="px-1 text-[12px] leading-relaxed text-[var(--mute)]">
        凭据只写不回显：地址里显示 `***` 表示沿用已保存的值，原样提交即可。
      </p>
    </div>
  )
}

/* ───────────────────────────────────────────────────────────── 缓存 ── */

const CACHE_TABS = [
  { key: 'renewable', label: '可再生缓存' },
  { key: 'cover', label: '封面缓存' },
] as const

type CacheTabKey = (typeof CACHE_TABS)[number]['key']

/** 可再生缓存（ML 样本/模型、CDN 评分账）与封面缓存。 */
export function CacheSection() {
  const { toast } = useOverlay()
  const { run, busy } = usePanelAction()
  const refreshSystem = useAppStore((s) => s.refreshSystem)
  const [cache, setCache] = useState<CacheStatus | null>(null)
  const [cover, setCover] = useState<CoverStat | null>(null)
  const [tab, setTab] = useState<CacheTabKey>('renewable')
  const [confirm, setConfirm] = useState<'cache' | 'cover' | null>(null)

  const load = useCallback(async (): Promise<void> => {
    try {
      const [c, v] = await Promise.all([api.cache(), api.coverStat()])
      setCache(c)
      setCover(v)
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }, [toast])

  useEffect(() => {
    /* eslint-disable-next-line react-hooks/set-state-in-effect */
    void load()
  }, [load])

  async function clearCache(): Promise<void> {
    await run(
      '清理失败',
      async () => {
        const r = await api.clearCache()
        toast(`已释放 ${fmtBytes(r.freed_bytes)}，删除 ${r.removed} 个文件`, 'success')
        await load()
        await refreshSystem().catch(() => undefined)
      },
      (e) => toast((e as Error).message, 'error'),
    )
    setConfirm(null)
  }

  async function clearCovers(): Promise<void> {
    // `DELETE /api/cover` 回的是清空后的 stat（files 恒为 0），清理数量取清前值。
    const removed = cover?.files ?? 0
    await run(
      '清理失败',
      async () => {
        await api.clearCovers()
        toast(`已清理 ${removed} 个封面`, 'success')
        await load()
        await refreshSystem().catch(() => undefined)
      },
      (e) => toast((e as Error).message, 'error'),
    )
    setConfirm(null)
  }

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <div className="seg">
        {CACHE_TABS.map((t) => (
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

      {tab === 'renewable' && (
        <>
          <Group>
            {!cache ? (
          <div className="px-4 py-4 text-[14px] text-[var(--mute)]">读取中…</div>
        ) : (
          <>
            <Row label="占用" value={fmtBytes(cache.bytes)} />
            <Divider />
            <Row label="文件" value={`${cache.files}`} />
            <Divider />
            <Row label="ML 样本" value={`${cache.cdn_samples + cache.schedule_samples}`} />
            <Divider />
            <Row
              label="模型"
              value={`${cache.cdn_model ? 'CDN' : ''}${cache.cdn_model && cache.schedule_model ? ' · ' : ''}${cache.schedule_model ? '排期' : ''}` || '无'}
            />
            <Divider />
            <Row label="目录" value={cache.dir} />
          </>
        )}
      </Group>

      <button
        type="button"
        disabled={busy}
        onClick={() => setConfirm('cache')}
        className="flex h-12 w-full items-center justify-center gap-2 rounded-[12px] bg-white text-[16px] font-semibold text-red-500 active:opacity-70 disabled:opacity-50"
      >
        {busy ? <Loader2 size={17} className="animate-spin" /> : <Trash2 size={17} />}
        清理可再生缓存
      </button>
        </>
      )}

      {tab === 'cover' && (
        <>
          <Group>
            {!cover ? (
              <div className="px-4 py-4 text-[14px] text-[var(--mute)]">读取中…</div>
            ) : (
              <>
                <Row label="条目" value={`${cover.entries}`} />
                <Divider />
                <Row label="文件" value={`${cover.files}`} />
                <Divider />
                <Row label="占用" value={fmtBytes(cover.bytes)} />
              </>
            )}
          </Group>

      <button
        type="button"
        disabled={busy}
        onClick={() => setConfirm('cover')}
        className="flex h-12 w-full items-center justify-center gap-2 rounded-[12px] bg-white text-[16px] font-semibold text-red-500 active:opacity-70 disabled:opacity-50"
      >
        <Trash2 size={17} />
        清理封面缓存
      </button>
        </>
      )}

      <AppCenterModal
        open={confirm !== null}
        title={confirm === 'cover' ? '清理封面缓存' : '清理可再生缓存'}
        onClose={() => {
          if (!busy) setConfirm(null)
        }}
      >
        <p className="text-[14px] leading-relaxed text-[var(--ink)]">
          {confirm === 'cover'
            ? '将清空已缓存的封面图片与名字索引，之后列表会重新从外站取图。不可恢复。'
            : '将清空 ML 样本/模型与 CDN 选路评分账，之后会重新冷启动学习。不影响录像与状态库，不可恢复。'}
        </p>
        <div className="mt-4 flex gap-2">
          <button
            type="button"
            disabled={busy}
            onClick={() => setConfirm(null)}
            className="h-11 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[15px] font-medium text-[var(--ink)] disabled:opacity-50"
          >
            取消
          </button>
          <button
            type="button"
            disabled={busy}
            onClick={() => void (confirm === 'cover' ? clearCovers() : clearCache())}
            className="h-11 flex-1 rounded-[10px] bg-[#ff3b30] text-[15px] font-semibold text-white disabled:opacity-50"
          >
            {busy ? '清理中…' : '清理'}
          </button>
        </div>
      </AppCenterModal>
    </div>
  )
}

/* ─────────────────────────────────────────────────────────── 小部件 ── */

function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="px-4 py-2.5">
      <div className="mb-1 text-[12px] text-[var(--mute)]">{label}</div>
      {children}
    </div>
  )
}

function Group({ title, children }: { title?: string; children: React.ReactNode }) {
  return (
    <div>
      {title ? <div className="ios-group-title">{title}</div> : null}
      <div className="ios-group">{children}</div>
    </div>
  )
}

function Divider() {
  return <div className="ml-4 h-px bg-[var(--hairline)]" />
}

function Row({
  label,
  value,
  tone,
}: {
  label: string
  value: string
  tone?: 'ok' | 'warn' | 'bad'
}) {
  const color =
    tone === 'ok'
      ? 'text-emerald-600'
      : tone === 'warn'
        ? 'text-amber-600'
        : tone === 'bad'
          ? 'text-red-500'
          : 'text-[var(--ink)]'
  return (
    <div className="flex items-center gap-3 px-4 py-3">
      <span className="min-w-0 flex-1 truncate text-[15px] text-[var(--ink)]">{label}</span>
      <span className={cn('max-w-[55%] shrink-0 truncate text-[15px] font-medium', color)}>{value}</span>
    </div>
  )
}

function fmtBytes(n: number): string {
  if (n >= 1024 ** 3) return `${(n / 1024 ** 3).toFixed(2)} GB`
  if (n >= 1024 ** 2) return `${(n / 1024 ** 2).toFixed(1)} MB`
  return `${(n / 1024).toFixed(0)} KB`
}
