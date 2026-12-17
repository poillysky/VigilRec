'use client'

import { useCallback, useEffect, useState } from 'react'
import { api } from '@/lib/api/client'
import type { ProxyStatus } from '@/lib/api/types'
import { useAppStore } from '@/lib/stores/app'
import { ConfigFields } from '../ConfigFields'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { cn } from '@/lib/utils'

function StringListField({
  label,
  values,
  placeholder,
  onChange,
  onCommit,
}: {
  label: string
  values: string[]
  placeholder: string
  onChange: (next: string[]) => void
  onCommit: (next: string[]) => void
}) {
  return (
    <div className="px-4 py-3 shadow-[inset_0_0.5px_0_0_var(--hairline)] first:shadow-none">
      <div className="mb-1.5 flex items-center justify-between">
        <span className="text-[13px] font-medium text-[var(--ink)]">{label}</span>
        <span className="text-[11px] text-[var(--mute)]">{values.length} 条</span>
      </div>
      <div className="flex flex-col gap-1.5">
        {values.map((v, i) => (
          <div key={i} className="flex items-center gap-1.5">
            <input
              value={v}
              placeholder={placeholder}
              autoCapitalize="none"
              spellCheck={false}
              onChange={(e) => onChange(values.map((x, k) => (k === i ? e.target.value : x)))}
              onBlur={(e) =>
                onCommit(values.map((x, k) => (k === i ? e.target.value : x)))
              }
              className="min-w-0 flex-1 rounded-[8px] bg-[var(--ios-fill)] px-2 py-1.5 text-[12px] text-[var(--ink)] outline-none"
            />
            <button
              type="button"
              onClick={() => {
                const next = values.filter((_, k) => k !== i)
                onChange(next)
                onCommit(next)
              }}
              className="shrink-0 rounded-md px-2 py-1 text-[12px] text-[#ff3b30]"
            >
              删
            </button>
          </div>
        ))}
        <button
          type="button"
          onClick={() => onChange([...values, ''])}
          className="self-start rounded-lg border border-dashed border-[var(--hairline)] px-2.5 py-1 text-[12px] text-[var(--mute)]"
        >
          + 加一条
        </button>
      </div>
    </div>
  )
}

/* ─────────────────────────────────────────────── 代理出口配置 ── */

const PROXY_TABS = [
  { key: 'legs', label: '出口腿' },
  { key: 'platform', label: '平台出口' },
  { key: 'failover', label: '故障切换' },
  { key: 'limits', label: '出口限流' },
] as const

type ProxyTabKey = (typeof PROXY_TABS)[number]['key']

/**
 * 代理出口（分腿 URL / 认证 / 期望出口 / 备份 / ECH / 限流）。
 *
 * 从「网络与代理」分区拆出来：这些字段偶尔才动一次，动了要能当场测。
 */
export function ProxyPanel() {
  const { toast } = useOverlay()
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const refreshConfig = useAppStore((s) => s.refreshConfig)
  const [status, setStatus] = useState<ProxyStatus | null>(null)
  const [busyLeg, setBusyLeg] = useState<string | null>(null)
  const [authBusy, setAuthBusy] = useState<string | null>(null)
  const [draft, setDraft] = useState<Record<string, string>>({})
  const [tab, setTab] = useState<ProxyTabKey>('legs')

  const load = useCallback(async (): Promise<void> => {
    try {
      setStatus(await api.proxyStatus())
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }, [toast])

  useEffect(() => {
    // 订阅后端代理状态后回填，属于 effect 的正当用途
    /* eslint-disable-next-line react-hooks/set-state-in-effect */
    void load()
    void refreshConfig().catch(() => undefined)
  }, [load, refreshConfig])

  const net = (settings.net ?? {}) as Record<string, unknown>
  const proxies = (net.proxies ?? {}) as Record<string, unknown>
  const auth = (net.proxy_auth ?? {}) as Record<string, unknown>
  const backups = Array.isArray(net.proxy_backups) ? (net.proxy_backups as string[]) : []
  const echHosts = Array.isArray(net.ech_hosts) ? (net.ech_hosts as string[]) : []
  const profiles = (settings.profiles ?? {}) as Record<string, Record<string, unknown>>
  const cfgPlats = (settings.platforms_cfg ?? {}) as Record<string, unknown>
  const platformList = useAppStore((s) => s.platforms)
  const [backupsDraft, setBackupsDraft] = useState<string[] | null>(null)
  const [echDraft, setEchDraft] = useState<string[] | null>(null)

  const platformProxyRows = (() => {
    // 只列已有 Profile 的平台：后端写 profiles.<id>.platform_proxies 要求
    // 该 profile 存在（normalize 会为已配置/有房间的平台生成）。
    const names = new Set<string>()
    for (const k of Object.keys((profiles.default?.platform_proxies ?? {}) as object)) {
      if (profiles[k]) names.add(k)
    }
    for (const k of Object.keys(cfgPlats)) if (profiles[k]) names.add(k)
    for (const p of platformList) {
      if ((p.kind ?? 'platform') === 'platform' && profiles[p.id]) names.add(p.id)
    }
    return [...names].filter((n) => n !== 'generic').sort()
  })()

  function platformProxyOf(platform: string, leg: string): string {
    const pp = profiles[platform]?.platform_proxies as
      | Record<string, Record<string, unknown>>
      | undefined
    const v = pp?.[platform]?.[leg]
    return typeof v === 'string' ? v : ''
  }

  async function savePlatformProxy(platform: string, leg: string, value: string): Promise<void> {
    const key = `pp.${platform}.${leg}`
    const raw = value.trim()
    try {
      await updateField(`profiles.${platform}.platform_proxies.${platform}.${leg}`, raw)
      setDraft((d) => {
        const next = { ...d }
        delete next[key]
        return next
      })
      toast('已保存', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  async function commitList(field: string, next: string[], onDone?: () => void): Promise<void> {
    try {
      await updateField(field, next.map((x) => x.trim()).filter(Boolean))
      onDone?.()
      toast('已保存', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  const legs = status?.legs ?? []
  const hasAuth = (leg: string): boolean =>
    status?.legs.some((l) => l.leg === leg && l.has_auth) ?? false

  async function saveLeg(leg: string, value: string): Promise<void> {
    try {
      await updateField(`net.proxies.${leg}`, value)
      setDraft((d) => {
        const next = { ...d }
        delete next[`leg.${leg}`]
        return next
      })
      toast('已保存', 'success')
      await load()
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  async function saveAuth(leg: string): Promise<void> {
    const u = draft[`auth.${leg}.username`] ?? ''
    const p = draft[`auth.${leg}.password`] ?? ''
    if (!u && !p) {
      toast(hasAuth(leg) ? '已配置认证；清除请点「清除认证」' : '请填写用户名与密码', 'warn')
      return
    }
    if (!!u !== !!p) {
      toast('用户名与密码要成对填写', 'warn')
      return
    }
    if (authBusy) return
    setAuthBusy(leg)
    try {
      await api.proxyAuth(leg, u, p)
      setDraft((d) => {
        const next = { ...d }
        delete next[`auth.${leg}.username`]
        delete next[`auth.${leg}.password`]
        return next
      })
      toast('认证已更新', 'success')
      await refreshConfig()
      await load()
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setAuthBusy(null)
    }
  }

  async function clearAuth(leg: string): Promise<void> {
    if (authBusy) return
    setAuthBusy(leg)
    try {
      await api.proxyAuth(leg, '', '')
      setDraft((d) => {
        const next = { ...d }
        delete next[`auth.${leg}.username`]
        delete next[`auth.${leg}.password`]
        return next
      })
      toast('认证已清除', 'success')
      await refreshConfig()
      await load()
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setAuthBusy(null)
    }
  }

  async function testLeg(leg: string): Promise<void> {
    setBusyLeg(leg)
    try {
      const r = await api.proxyTest(leg)
      const text = r.ok
        ? `✓ ${r.latency_ms}ms · ${r.exit_ip ?? '—'}${r.exit_loc ? ` (${r.exit_loc})` : ''}`
        : `✗ ${r.failure || r.error || '失败'}${r.hint ? ` · ${r.hint}` : ''}`
      toast(text, r.ok ? 'success' : 'error')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusyLeg(null)
    }
  }

  return (
    <div className="flex flex-col gap-4">
      <div className="seg">
        {PROXY_TABS.map((t) => (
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

      {tab === 'legs' && (legs.length === 0 ? (
        <div className="card px-4 py-6 text-center text-[14px] text-[var(--mute)]">读取代理状态…</div>
      ) : (
        <div className="ios-group">
          {legs.map((leg, i) => (
            <div key={leg.leg} className={cn('px-4 py-3', i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]')}>
              <div className="mb-1 flex items-center justify-between">
                <span className="text-[13px] font-medium text-[var(--ink)]">{leg.leg}</span>
                <button
                  type="button"
                  disabled={busyLeg === leg.leg}
                  onClick={() => void testLeg(leg.leg)}
                  className="rounded-lg px-2 py-0.5 text-[12px] font-medium text-[var(--brand)] active:bg-[var(--ios-fill)] disabled:opacity-50"
                >
                  {busyLeg === leg.leg ? '测试中…' : '测试'}
                </button>
              </div>
              <input
                value={
                  draft[`leg.${leg.leg}`] ??
                  (typeof proxies?.[leg.leg] === 'string' ? String(proxies[leg.leg]) : '')
                }
                placeholder="http://user:pass@host:port（留空 = 直连）"
                autoCapitalize="none"
                autoCorrect="off"
                spellCheck={false}
                onChange={(e) => setDraft((d) => ({ ...d, [`leg.${leg.leg}`]: e.target.value }))}
                onBlur={(e) => {
                  const cur =
                    typeof proxies?.[leg.leg] === 'string' ? String(proxies[leg.leg]) : ''
                  if (e.target.value === cur) return
                  void saveLeg(leg.leg, e.target.value)
                }}
                className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[12px] text-[var(--ink)] outline-none"
              />
              {auth?.[leg.leg] !== undefined && (
                <div className="mt-2 flex gap-2">
                  <input
                    value={draft[`auth.${leg.leg}.username`] ?? ''}
                    placeholder={hasAuth(leg.leg) ? '已配置（重填以替换）' : '用户名'}
                    autoCapitalize="none"
                    spellCheck={false}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, [`auth.${leg.leg}.username`]: e.target.value }))
                    }
                    className="min-w-0 flex-1 rounded-[10px] bg-[var(--ios-fill)] px-3 py-1.5 text-[13px] text-[var(--ink)] outline-none"
                  />
                  <input
                    type="password"
                    value={draft[`auth.${leg.leg}.password`] ?? ''}
                    placeholder={hasAuth(leg.leg) ? '已配置' : '密码'}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, [`auth.${leg.leg}.password`]: e.target.value }))
                    }
                    className="min-w-0 flex-1 rounded-[10px] bg-[var(--ios-fill)] px-3 py-1.5 text-[13px] text-[var(--ink)] outline-none"
                  />
                  <button
                    type="button"
                    disabled={authBusy === leg.leg}
                    onClick={() => void saveAuth(leg.leg)}
                    className="shrink-0 rounded-[10px] bg-[var(--brand)] px-3 text-[13px] font-medium text-white disabled:opacity-50"
                  >
                    保存
                  </button>
                  {hasAuth(leg.leg) && (
                    <button
                      type="button"
                      disabled={authBusy === leg.leg}
                      onClick={() => void clearAuth(leg.leg)}
                      className="shrink-0 rounded-[10px] px-2 text-[12px] font-medium text-[#ff3b30] active:bg-[var(--ios-fill)] disabled:opacity-50"
                    >
                      清除
                    </button>
                  )}
                </div>
              )}
            </div>
          ))}
        </div>
      ))}

      {tab === 'platform' && platformProxyRows.length > 0 && (
        <div className="ios-group">
            {platformProxyRows.map((p, i) => (
              <div
                key={p}
                className={cn('px-4 py-3', i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]')}
              >
                <div className="mb-1.5 text-[13px] font-medium text-[var(--ink)]">{p}</div>
                <div className="grid grid-cols-2 gap-1.5">
                  {['api', 'cdn', 'browse', 'upload'].map((leg) => (
                    <input
                      key={leg}
                      value={draft[`pp.${p}.${leg}`] ?? platformProxyOf(p, leg)}
                      placeholder={leg}
                      onChange={(e) =>
                        setDraft((d) => ({ ...d, [`pp.${p}.${leg}`]: e.target.value }))
                      }
                      onBlur={(e) => {
                        if (e.target.value === platformProxyOf(p, leg)) return
                        void savePlatformProxy(p, leg, e.target.value)
                      }}
                      className="w-full rounded-[8px] bg-[var(--ios-fill)] px-2 py-1.5 text-[12px] text-[var(--ink)] outline-none"
                    />
                  ))}
                </div>
              </div>
            ))}
          </div>
      )}

      {tab === 'failover' && (
        <div className="ios-group">
        <StringListField
          label="备份代理"
          values={backupsDraft ?? backups}
          placeholder="socks5://127.0.0.1:1081"
          onChange={setBackupsDraft}
          onCommit={(next) =>
            void commitList('net.proxy_backups', next, () => setBackupsDraft(null))
          }
        />
        <StringListField
          label="ECH 借用域名"
          values={echDraft ?? echHosts}
          placeholder="stripchat.com"
          onChange={setEchDraft}
          onCommit={(next) => void commitList('net.ech_hosts', next, () => setEchDraft(null))}
        />
      </div>
      )}

      {tab === 'limits' && (
        <ConfigFields
          fields={[
            { path: 'net.proxies.expected_exit_loc', label: '期望出口地区', kind: 'text' },
            { path: 'net.limits.global_concurrency', label: '全局并发上限', kind: 'number', min: 1 },
            { path: 'net.limits.per_host_rps', label: '单主机 RPS', kind: 'number', min: 1 },
            {
              path: 'net.limits.per_platform_rps',
              label: '单平台 RPS',
              kind: 'number',
              min: 0,
              hint: '不启用平台级限流',
            },
          ]}
        />
      )}
    </div>
  )
}
