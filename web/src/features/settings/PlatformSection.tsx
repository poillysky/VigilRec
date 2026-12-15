'use client'

import { useCallback, useEffect, useMemo, useState } from 'react'
import { CheckCircle2, Eye, EyeOff, Loader2, Plus, ShieldCheck, Trash2 } from 'lucide-react'
import { api } from '@/lib/api/client'
import type {
  AgoraSignTestResult,
  Platform,
  PlatformField,
  PlatformHealth,
  ProxyStatus,
} from '@/lib/api/types'
import { useAppStore } from '@/lib/stores/app'
import { AppPush } from '@/components/ui/AppPush'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { ConfigFields, type ConfigField } from './ConfigFields'
import { SelectField } from '@/components/ui/SelectField'
import { SwToggle } from '@/components/ui/SwToggle'
import type { MouflonKey, MouflonView } from '@/lib/api/types'
import {
  PLATFORM_CATEGORY_LABELS,
  PLATFORM_CATEGORY_ORDER,
  platformCategoryOf,
  type PlatformCategoryKey,
} from '@/lib/platformCategory'
import { isFullBleedLogo, platformLogo, platformLogoWidth } from '@/lib/platformLogo'
import { cn } from '@/lib/utils'

/** 字段 key → 中文标签（对照旧 web 的 FIELD_LABELS）。 */
const FIELD_LABELS: Record<string, string> = {
  username: '账号',
  password: '密码',
  app_id: '应用 ID',
  quality: '清晰度',
  preferred_codec: '优先编码',
  language: '地区 / 语言',
  cookie: 'Cookie',
  host: '接口域名',
  preferred_resolution: '目标画质',
  prefers_higher_resolution: '画质回退方向',
  mouflon_keys: 'MOUFLON 密钥',
}

/** 下拉项 value → 中文名（后端只给裸值）。 */
const OPTION_LABELS: Record<string, string> = {
  origin: '原画（最高码率）',
  uhd: '超高清',
  hd: '高清',
  sd: '标清',
  ld: '流畅（最低）',
  '': '自动（最高可用）',
  '150Kbps': '150K',
  '400Kbps': '400K',
  '1.2Mbps': '1.2M',
  '2Mbps': '2M',
  '3Mbps': '3M（最高）',
  sound: '纯音频',
  h264: 'H.264（兼容最好）',
  h265: 'H.265（更省带宽）',
  auto: '自动（服务端选最优）',
  'en-US': '英文 en-US（国际主播池）',
  'zh-CN': '中文 zh-CN（含国内主播）',
  true: '优先取高',
  false: '优先取低',
  '0': '不限制',
  '2160': '2160p',
  '1440': '1440p',
  '1080': '1080p',
  '720': '720p',
  '540': '540p',
  '480': '480p',
  '360': '360p',
  '240': '240p',
}

function fieldLabel(f: PlatformField): string {
  return FIELD_LABELS[f.key] ?? f.key
}

function fieldOptions(f: PlatformField): Array<{ value: string; label: string }> {
  return (f.options ?? []).map((o) => ({ value: o, label: OPTION_LABELS[o] ?? o }))
}

function selectValue(f: PlatformField, cur: string): string {
  return f.options?.includes(cur) ? cur : f.default || f.options?.[0] || ''
}

/** 平台凭据管理：分类卡片 → 平台详情（凭据 / 登录 / 健康检查）。 */
export function PlatformSection({
  onOpen,
  category,
  onCategoryChange,
}: {
  onOpen: (id: string) => void
  category: PlatformCategoryKey
  onCategoryChange: (key: PlatformCategoryKey) => void
}) {
  const platforms = useAppStore((s) => s.platforms)
  const refreshPlatforms = useAppStore((s) => s.refreshPlatforms)

  useEffect(() => {
    void refreshPlatforms().catch(() => undefined)
  }, [refreshPlatforms])

  const groups = useMemo(() => {
    const out: Record<PlatformCategoryKey, Platform[]> = {
      domestic: [],
      overseas: [],
      private: [],
      direct: [],
    }
    for (const p of platforms) {
      if (p.kind === 'transport') continue
      out[platformCategoryOf(p)].push(p)
    }
    return out
  }, [platforms])

  const tabs = PLATFORM_CATEGORY_ORDER.filter((key) => groups[key].length > 0)
  const activeTab = tabs.includes(category) ? category : tabs[0]

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      {tabs.length > 0 && (
        <div className="inline-flex w-full rounded-[9px] bg-[var(--ios-fill)] p-0.5">
          {tabs.map((key) => (
            <button
              key={key}
              type="button"
              onClick={() => onCategoryChange(key)}
              className={cn(
                'flex-1 rounded-[7px] py-1.5 text-[13px] font-medium transition-colors',
                activeTab === key ? 'bg-white text-[#007aff] shadow-sm' : 'text-[var(--mute)]',
              )}
            >
              {PLATFORM_CATEGORY_LABELS[key]}
            </button>
          ))}
        </div>
      )}
      {PLATFORM_CATEGORY_ORDER.map((key) => {
        const items = groups[key]
        if (key !== activeTab || !items.length) return null
        return (
          <div key={key}>
            <div className="ios-group">
              {items.map((p, i) => {
                const logo = platformLogo(p.id)
                return (
                  <button
                    key={p.id}
                    type="button"
                    onClick={() => onOpen(p.id)}
                    className={cn(
                      'flex min-h-[52px] w-full items-center gap-3 px-4 text-left active:bg-[var(--ios-fill)]',
                      i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]',
                    )}
                  >
                    <span
                      className={cn(
                        'flex h-8 shrink-0 items-center justify-center overflow-hidden rounded-[9px]',
                        platformLogoWidth(p.id),
                        !logo && 'bg-[var(--ios-fill)] text-[13px] font-semibold text-[var(--mute)]',
                      )}
                    >
                      {logo ? (
                        <img
                          src={logo}
                          alt=""
                          className={cn(
                            'h-full w-full rounded-[9px]',
                            isFullBleedLogo(p.id) ? 'object-cover' : 'object-contain',
                          )}
                        />
                      ) : (
                        (p.name || p.id).slice(0, 1)
                      )}
                    </span>
                    <span className="min-w-0 flex-1">
                      <span className="block truncate text-[16px] text-[var(--ink)]">
                        {p.name || p.id}
                      </span>
                      <span className="block truncate text-[11px] text-[var(--mute)]">
                        {p.form_label || p.form || p.protocols.join('/')}
                        {p.needs_credential ? ' · 需凭据' : ''}
                      </span>
                    </span>
                    <span
                      className={cn(
                        'shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium',
                        !p.enabled
                          ? 'bg-slate-100 text-slate-500'
                          : p.has_credential
                            ? 'bg-emerald-50 text-emerald-600'
                            : 'bg-amber-50 text-amber-600',
                      )}
                    >
                      {!p.enabled ? '已停用' : p.has_credential ? '已配置' : '未配置'}
                    </span>
                  </button>
                )
              })}
            </div>
          </div>
        )
      })}
      {platforms.length === 0 && (
        <div className="card px-4 py-8 text-center text-[14px] text-[var(--mute)]">读取平台能力矩阵…</div>
      )}
    </div>
  )
}

/* ─────────────────────────────────────────────────── 平台详情 ── */

export function PlatformEditor({ platformId, onBack }: { platformId: string; onBack: () => void }) {
  const platforms = useAppStore((s) => s.platforms)
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const refreshPlatforms = useAppStore((s) => s.refreshPlatforms)
  const refreshConfig = useAppStore((s) => s.refreshConfig)
  const { toast } = useOverlay()

  const platform = platforms.find((p) => p.id === platformId) ?? null
  const cfg = ((settings.platforms_cfg ?? {}) as Record<string, Record<string, unknown>>)[platformId] ?? {}

  const [draft, setDraft] = useState<Record<string, string>>({})
  const [peek, setPeek] = useState<Record<string, string>>({})
  const [busy, setBusy] = useState(false)
  const [health, setHealth] = useState<PlatformHealth | null>(null)
  const [checking, setChecking] = useState(false)
  const [authState, setAuthState] = useState<string>('')
  /** 登录成功后让登录态 effect 重新拉一次 */
  const [authTick, setAuthTick] = useState(0)
  /** 子面板：凭据 / 高级 profile / 子平台代理 / MOLFON 密钥 */
  const [panel, setPanel] = useState<'cred' | 'advanced' | 'subproxy' | 'mouflon'>('cred')
  const [agora, setAgora] = useState<AgoraSignTestResult | null>(null)
  const [testingSign, setTestingSign] = useState(false)

  useEffect(() => {
    void refreshConfig().catch(() => undefined)
  }, [refreshConfig])

  // 登录态：按平台取（authTick 变化时重拉）
  useEffect(() => {
    void (async () => {
      try {
        if (platformId === 'baoyu' || platformId === 'duocai') {
          const s = platformId === 'baoyu' ? await api.baoyuState() : await api.duocaiState()
          setAuthState(
            s.active === 'member' ? '会员已登录' : s.active === 'guest' ? '游客模式' : '未登录',
          )
        } else if (platformId === 'pandatv') {
          const s = await api.pandatvState()
          if (s.net_fail) setAuthState('检查失败')
          else if (!s.is_login) setAuthState('未登录')
          else setAuthState(s.is_adult ? '已登录 · 19+' : '已登录 · 未 19+ 认证')
        } else if (platformId === 'soop') {
          const s = await api.soopState()
          if (s.net_fail) setAuthState('检查失败')
          else if (!s.is_login) setAuthState('未登录')
          else setAuthState(s.nick || s.login_id ? `已登录 · ${s.nick || s.login_id}` : '已登录')
        } else {
          setAuthState('')
        }
      } catch {
        // 登录态查询失败不阻塞页面
        setAuthState('检查失败')
      }
    })()
  }, [platformId, authTick])

  const valueOf = (key: string): string =>
    draft[key] ?? (cfg[key] === undefined || cfg[key] === null ? '' : String(cfg[key]))

  async function saveField(key: string, value: unknown): Promise<void> {
    setBusy(true)
    try {
      await updateField(`platforms_cfg.${platformId}.${key}`, value)
      setDraft((d) => {
        const next = { ...d }
        delete next[key]
        return next
      })
      toast('已保存', 'success')
      await refreshPlatforms()
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  async function reveal(key: string): Promise<void> {
    if (peek[key] !== undefined) {
      setPeek((p) => {
        const next = { ...p }
        delete next[key]
        return next
      })
      return
    }
    if (key !== 'password' && key !== 'cookie') {
      toast('该字段不支持回读明文', 'warn')
      return
    }
    try {
      const r = await api.readSecret(`platforms_cfg.${platformId}.${key}`)
      setPeek((p) => ({ ...p, [key]: r.value }))
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  async function checkHealth(): Promise<void> {
    setChecking(true)
    try {
      setHealth(await api.platformHealth(platformId))
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setChecking(false)
    }
  }

  /** 登录前先把账号密码落盘：登录接口读的是已保存配置。 */
  async function persistCredential(): Promise<void> {
    if (!isCredLogin && !isAggLogin) return
    const username = (draft.username ?? '').trim()
    if (username && username !== '***' && username !== String(cfg.username ?? '').trim()) {
      await updateField(`platforms_cfg.${platformId}.username`, username)
    }
    const pw = draft.password
    if (typeof pw === 'string' && pw.trim() && pw.trim() !== '***' && pw.trim() !== String(cfg.password ?? '')) {
      await updateField(`platforms_cfg.${platformId}.password`, pw.trim())
    }
  }

  async function login(): Promise<void> {
    setBusy(true)
    try {
      await persistCredential()
      const r =
        platformId === 'baoyu'
          ? await api.baoyuLogin()
          : platformId === 'duocai'
            ? await api.duocaiLogin()
            : platformId === 'pandatv'
              ? await api.pandatvLogin()
              : platformId === 'soop'
                ? await api.soopLogin()
                : { ok: true, message: '' }
      if (r.ok) toast(r.message || '登录成功', 'success')
      else toast(r.message || '登录失败', 'error')
      await refreshPlatforms()
      setAuthTick((n) => n + 1)
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  async function guestLogin(): Promise<void> {
    setBusy(true)
    try {
      if (platformId === 'baoyu') await api.baoyuGuestLogin()
      else if (platformId === 'duocai') await api.duocaiGuestLogin()
      toast('已切换游客', 'success')
      setAuthTick((n) => n + 1)
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  const isCredLogin = platformId === 'pandatv' || platformId === 'soop'
  const isAggLogin = platformId === 'baoyu' || platformId === 'duocai'
  const fields = (platform?.fields ?? []).filter((f: PlatformField) => f.key !== 'mouflon_keys')
  /** 登录区的账号 / 密码，不在「凭据 / 参数」里重复渲染（多彩无账号密码）。 */
  const hasCredFields = isCredLogin || platformId === 'baoyu'
  const credLoginFields = hasCredFields
    ? fields.filter((f: PlatformField) => f.key === 'username' || f.key === 'password')
    : []
  const paramFields = hasCredFields
    ? fields.filter((f: PlatformField) => f.key !== 'username' && f.key !== 'password')
    : fields

  return (
    <AppPush title={platform?.name || platformId} onBack={onBack} scrollMode="top" bodyClassName="settings-push-body">
      <div className="flex flex-col gap-4 pb-8 pt-2">
        <div className="inline-flex w-full rounded-[9px] bg-[var(--ios-fill)] p-0.5">
          {(
            [
              ['cred', '凭据'],
              ...(platformId === 'stripchat' ? [['mouflon', '密钥'] as const] : []),
              ...(platformId === 'baoyu' ? [['subproxy', '子代理'] as const] : []),
              ['advanced', '高级'],
            ] as Array<[typeof panel, string]>
          ).map(([key, label]) => (
            <button
              key={key}
              type="button"
              onClick={() => setPanel(key)}
              className={cn(
                'flex-1 rounded-[7px] py-1.5 text-[13px] font-medium transition-colors',
                panel === key ? 'bg-white text-[#007aff] shadow-sm' : 'text-[var(--mute)]',
              )}
            >
              {label}
            </button>
          ))}
        </div>

        {panel === 'advanced' && <AdvancedPanel platformId={platformId} />}
        {panel === 'subproxy' && platformId === 'baoyu' && <SubProxyPanel platformId={platformId} />}
        {panel === 'mouflon' && <MouflonPanel platformId={platformId} />}

        {panel === 'cred' && (
        <>
        {/* 开关 */}
        <div className="ios-group">
          <SwitchRow
            label="启用该平台"
            value={cfg.enabled !== false}
            onChange={(v) => void saveField('enabled', v)}
          />
          <div className="ml-4 h-px bg-[var(--hairline)]" />
          <SwitchRow
            label="走代理"
            value={cfg.use_proxy === true}
            onChange={(v) => void saveField('use_proxy', v)}
          />
        </div>

        {/* 登录区：账密登录（Pandatv / SOOP）+ 聚合平台（鲍鱼 / 多彩） */}
        {platform?.capabilities?.login && (
          <div>
            <div className="ios-group-title">用户名密码登录</div>
            <div className="ios-group">
              <div className="flex min-h-[48px] items-center gap-3 px-4">
                <span className="min-w-0 flex-1 text-[15px] text-[var(--ink)]">当前状态</span>
                <span className="shrink-0 text-[14px] text-[var(--mute)]">{authState || '未检查'}</span>
              </div>
              {credLoginFields.map((f) => {
                const secret = f.key === 'password'
                const shown = peek[f.key] ?? valueOf(f.key)
                return (
                  <div key={f.key}>
                    <div className="ml-4 h-px bg-[var(--hairline)]" />
                    <div className="px-4 py-2.5">
                      <div className="mb-1 flex items-center justify-between">
                        <span className="text-[12px] text-[var(--mute)]">{fieldLabel(f)}</span>
                        {secret && (
                          <button
                            type="button"
                            aria-label={peek[f.key] ? '隐藏' : '显示明文'}
                            onClick={() => void reveal(f.key)}
                          >
                            {peek[f.key] ? (
                              <EyeOff size={15} className="text-[var(--mute)]" />
                            ) : (
                              <Eye size={15} className="text-[var(--mute)]" />
                            )}
                          </button>
                        )}
                      </div>
                      <input
                        type={secret && !peek[f.key] ? 'password' : 'text'}
                        value={shown}
                        placeholder={secret ? '请输入密码' : '请输入账号'}
                        autoCapitalize="none"
                        autoCorrect="off"
                        spellCheck={false}
                        onChange={(e) => setDraft((d) => ({ ...d, [f.key]: e.target.value }))}
                        onBlur={(e) => {
                          if (draft[f.key] === undefined) return
                          void saveField(f.key, e.target.value)
                        }}
                        className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
                      />
                    </div>
                  </div>
                )
              })}
              <div className="ml-4 h-px bg-[var(--hairline)]" />
              <div className="flex gap-2 px-4 py-3">
                {isCredLogin && (
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => void login()}
                    className="h-10 flex-1 rounded-[10px] bg-[#007aff] text-[15px] font-semibold text-white disabled:opacity-50"
                  >
                    {busy ? '登录中…' : '登录'}
                  </button>
                )}
                {isAggLogin && platformId === 'baoyu' && (
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => void login()}
                    className="h-10 flex-1 rounded-[10px] bg-[#007aff] text-[15px] font-semibold text-white disabled:opacity-50"
                  >
                    {busy ? '登录中…' : '会员登录'}
                  </button>
                )}
                {isAggLogin && (
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => void guestLogin()}
                    className="h-10 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[15px] font-medium text-[var(--ink)] disabled:opacity-50"
                  >
                    {busy ? '登录中…' : '游客登录'}
                  </button>
                )}
              </div>
            </div>
          </div>
        )}

        {/* 凭据字段 */}
        <div>
          <div className="ios-group-title">凭据 / 参数</div>
          <div className="ios-group">
            {paramFields.length === 0 ? (
              <div className="px-4 py-4 text-[14px] text-[var(--mute)]">该平台无需配置</div>
            ) : (
              paramFields.map((f, i) => {
                const secret = f.key === 'password' || f.key === 'cookie'
                const shown = peek[f.key] ?? valueOf(f.key)
                return (
                  <div key={f.key}>
                    {i > 0 && <div className="ml-4 h-px bg-[var(--hairline)]" />}
                    <div className="px-4 py-2.5">
                      <div className="mb-1 flex items-center justify-between">
                        <span className="text-[12px] text-[var(--mute)]">{fieldLabel(f)}</span>
                        {secret && (
                          <button
                            type="button"
                            aria-label={peek[f.key] ? '隐藏' : '显示明文'}
                            onClick={() => void reveal(f.key)}
                          >
                            {peek[f.key] ? (
                              <EyeOff size={15} className="text-[var(--mute)]" />
                            ) : (
                              <Eye size={15} className="text-[var(--mute)]" />
                            )}
                          </button>
                        )}
                      </div>
                      {f.type === 'select' ? (
                        <SelectField
                          value={selectValue(f, shown)}
                          options={fieldOptions(f)}
                          onChange={(v) => void saveField(f.key, v)}
                        />
                      ) : f.type === 'textarea' ? (
                        <textarea
                          rows={3}
                          value={shown}
                          placeholder={
                            f.key === 'cookie'
                              ? '从浏览器开发者工具复制整段 Cookie'
                              : f.default
                                ? `留空使用 ${f.default}`
                                : `请输入${fieldLabel(f)}`
                          }
                          onChange={(e) => setDraft((d) => ({ ...d, [f.key]: e.target.value }))}
                          onBlur={(e) => {
                            if (draft[f.key] === undefined) return
                            void saveField(f.key, e.target.value)
                          }}
                          className="w-full resize-none rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
                        />
                      ) : (
                        <input
                          type={secret && !peek[f.key] ? 'password' : 'text'}
                          value={shown}
                          placeholder={
                            f.default
                              ? `留空使用 ${f.default}`
                              : `请输入${fieldLabel(f)}`
                          }
                          autoCapitalize="none"
                          autoCorrect="off"
                          spellCheck={false}
                          onChange={(e) => setDraft((d) => ({ ...d, [f.key]: e.target.value }))}
                          onBlur={(e) => {
                            if (draft[f.key] === undefined) return
                            void saveField(f.key, e.target.value)
                          }}
                          className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
                        />
                      )}
                    </div>
                  </div>
                )
              })
            )}
          </div>
        </div>

        {/* Agora 音频策略 */}
        {platformId === 'agora' && (
          <ConfigFields
            fields={[
              {
                path: 'agora.audio_mode',
                label: '音频策略',
                kind: 'select',
                options: [
                  { value: 'copy', label: '直接拷贝（零转码）' },
                  { value: 'aac', label: '转 AAC 128k' },
                ],
              },
            ]}
          />
        )}

        {/* Agora 现场签名 */}
        {platformId === 'agora' && (
          <div>
            <div className="ios-group-title">签名测试</div>
            <div className="ios-group">
              <button
                type="button"
                disabled={testingSign}
                onClick={() => {
                  setTestingSign(true)
                  void api
                    .agoraSignTest()
                    .then((r) => {
                      setAgora(r)
                      toast('已签发 token', 'success')
                    })
                    .catch((e) => toast((e as Error).message, 'error'))
                    .finally(() => setTestingSign(false))
                }}
                className="flex min-h-[48px] w-full items-center gap-2 px-4 text-left active:bg-[var(--ios-fill)]"
              >
                {testingSign ? (
                  <Loader2 size={16} className="animate-spin text-[var(--mute)]" />
                ) : (
                  <ShieldCheck size={16} className="text-[var(--mute)]" />
                )}
                <span className="text-[15px] text-[var(--ink)]">用 identity_file 现场签一次 token</span>
              </button>
              {agora && (
                <>
                  <div className="ml-4 h-px bg-[var(--hairline)]" />
                  <div className="px-4 py-3 text-[13px] text-[var(--mute)]">
                    <div>app_id：{agora.app_id}</div>
                    <div>channel：{agora.channel || '—'} · uid：{agora.uid || '—'}</div>
                    <div className="font-mono text-[11px]">
                      token {agora.token_prefix}…（{agora.token_len} 字节）
                    </div>
                    <div>耗时 {agora.elapsed_ms} ms</div>
                  </div>
                </>
              )}
            </div>
          </div>
        )}

        {/* 健康检查 */}
        <div>
          <div className="ios-group-title">连通性</div>
          <div className="ios-group">
            <button
              type="button"
              disabled={checking}
              onClick={() => void checkHealth()}
              className="flex min-h-[48px] w-full items-center gap-2 px-4 text-left active:bg-[var(--ios-fill)]"
            >
              {checking ? (
                <Loader2 size={16} className="animate-spin text-[var(--mute)]" />
              ) : (
                <ShieldCheck size={16} className="text-[var(--mute)]" />
              )}
              <span className="text-[15px] text-[var(--ink)]">检查平台域名连通性</span>
            </button>
            {health && (
              <>
                <div className="ml-4 h-px bg-[var(--hairline)]" />
                <div className="px-4 py-3 text-[13px]">
                  <div className="flex items-center gap-1.5">
                    <CheckCircle2
                      size={14}
                      className={health.ok ? 'text-emerald-500' : 'text-red-500'}
                    />
                    <span className={health.ok ? 'text-emerald-600' : 'text-red-500'}>
                      {health.ok ? '连通' : '异常'} {health.passed}/{health.total}
                      {health.use_proxy ? ' · 走代理' : ' · 直连'}
                    </span>
                  </div>
                  {health.hint && <div className="mt-1 text-[12px] text-[var(--mute)]">{health.hint}</div>}
                  {health.targets.slice(0, 6).map((t) => (
                    <div key={t.url} className="mt-1 truncate font-mono text-[11px] text-[var(--mute)]">
                      {t.ok ? '✓' : '✗'} {t.url}
                      {t.latency_ms != null ? ` · ${t.latency_ms}ms` : ''}
                    </div>
                  ))}
                </div>
              </>
            )}
          </div>
        </div>
        </>
        )}
      </div>
    </AppPush>
  )
}

function SwitchRow({
  label,
  value,
  onChange,
}: {
  label: string
  value: boolean
  onChange: (v: boolean) => void
}) {
  return <SwToggle label={label} checked={value} onChange={onChange} />
}

/* ─────────────────────────────────────────────── 高级 profile ── */

/** profile 叶子路径（去掉 `profiles.<id>.` 前缀）→ 中文标签。 */
const PROFILE_FIELD_LABELS: Record<string, string> = {
  kind: '站点类型',
  poll_base_sec: '轮询间隔（秒）',
  storage_root: '存储根目录',
  pipeline_ref: '后处理管道',
  'probe_budget.max_inflight': '探测并发上限',
  'probe_budget.min_interval_ms': '探测最小间隔（毫秒）',
  'retention.max_retain_days': '最长留存（天）',
  'retention.max_total_gb': '域总量上限（GB）',
  'retention.max_items': '单主播保留场次',
  'retention.delete_suspect_first': '优先清理可疑归档',
  'disk_watermark.warn_pct': '剩余告警阈值（%）',
  'disk_watermark.stop_pct': '停止录制阈值（%）',
  'disk_watermark.reserve_bytes': '硬预留缓冲（GB）',
  'nsfw_guard.blur_thumbnails': '缩略图打码',
  'nsfw_guard.skip_sensitive_frames': '跳过敏感帧采样',
  'nsfw_guard.require_confirm': '展示原图需二次确认',
  'nsfw_guard.blur_radius': '打码半径',
}

/** 把 `profiles.<id>` 下所有叶子摊平成配置字段（不猜 key，完全跟随后端结构）。 */
function flattenProfile(value: unknown, prefix: string, out: ConfigField[]): void {
  if (value && typeof value === 'object' && !Array.isArray(value)) {
    const entries = Object.entries(value as Record<string, unknown>)
    if (entries.length === 0) return
    for (const [k, v] of entries) flattenProfile(v, prefix ? `${prefix}.${k}` : k, out)
    return
  }
  if (value === null || value === undefined) return
  const leaf = prefix.split('.').slice(-1)[0]
  const suffix = prefix.split('.').slice(2).join('.')
  if (leaf === 'kind') {
    out.push({
      path: prefix,
      label: PROFILE_FIELD_LABELS.kind,
      kind: 'select',
      options: [
        { value: 'fsw', label: '常规域' },
        { value: 'nsfw', label: '成人域' },
      ],
    })
    return
  }
  out.push({
    path: prefix,
    label: PROFILE_FIELD_LABELS[suffix] ?? leaf,
    kind: typeof value === 'boolean' ? 'bool' : typeof value === 'number' ? 'number' : 'text',
    hint: PROFILE_FIELD_HINTS[suffix],
    zeroIsDefault: PROFILE_ZERO_IS_DEFAULT.has(suffix),
  })
}

/** 高级 profile 的分组（按 profile 内的二级前缀）。 */
const PROFILE_GROUPS: Array<{ prefix: string; title: string }> = [
  { prefix: '', title: '基础' },
  { prefix: 'probe_budget', title: '探测预算' },
  { prefix: 'retention', title: '留存与清理' },
  { prefix: 'disk_watermark', title: '磁盘水位' },
  { prefix: 'nsfw_guard', title: '打码与敏感帧' },
]

/** 只有真实「不限制」的字段才备注 0 的语义。 */
const PROFILE_FIELD_HINTS: Record<string, string> = {
  'retention.max_retain_days': '0 = 不限制',
  'retention.max_total_gb': '0 = 不限制',
  'retention.max_items': '0 = 不限制',
}

/** 0 = 用默认的字段：界面直接显示默认数值（不写 0）。 */
const PROFILE_ZERO_IS_DEFAULT = new Set([
  'poll_base_sec',
  'probe_budget.max_inflight',
  'probe_budget.min_interval_ms',
  'nsfw_guard.blur_radius',
])

/** 0 = 用默认 的字段对应的默认数值（poll_base_sec 另取 recorder.interval）。 */
const PROFILE_ZERO_DEFAULTS: Record<string, number> = {
  'probe_budget.max_inflight': 1,
  'probe_budget.min_interval_ms': 250,
  'nsfw_guard.blur_radius': 12,
}

const PROFILE_LABEL_ORDER = Object.keys(PROFILE_FIELD_LABELS)

function AdvancedPanel({ platformId }: { platformId: string }) {
  const settings = useAppStore((s) => s.settings)
  const profiles = (settings.profiles ?? {}) as Record<string, unknown>
  const own = profiles[platformId]

  if (!own || typeof own !== 'object') {
    return (
      <div className="card px-4 py-8 text-center text-[14px] text-[var(--mute)]">
        该平台没有独立 profile，继承 default 域配置。
      </div>
    )
  }

  const fields: ConfigField[] = []
  flattenProfile(own, `profiles.${platformId}`, fields)

  const rel = (f: ConfigField): string => f.path.slice(`profiles.${platformId}.`.length)
  const recInterval = Number((settings.recorder as { interval?: number } | undefined)?.interval ?? 20)
  // 存储根默认为全局 output.staging 的上一级（与后端 `storage_root = <root>` 的展开一致）
  const output = (settings.output ?? {}) as { staging?: string }
  const staging = typeof output.staging === 'string' ? output.staging.trim().replace(/\/+$/, '') : ''
  const cut = staging.lastIndexOf('/')
  const effectiveStorageRoot = cut > 0 ? staging.slice(0, cut) : staging
  for (const f of fields) {
    if (rel(f) === 'disk_watermark.reserve_bytes') f.unitScale = 1024 ** 3
    if (PROFILE_ZERO_IS_DEFAULT.has(rel(f))) {
      const d = rel(f) === 'poll_base_sec' ? recInterval : PROFILE_ZERO_DEFAULTS[rel(f)]
      if (d !== undefined) f.defaultValue = String(d)
    }
    if (rel(f) === 'storage_root' && effectiveStorageRoot) f.defaultValue = effectiveStorageRoot
    if (rel(f) === 'pipeline_ref') f.defaultValue = '全局管道'
  }
  const rank = (f: ConfigField): number => {
    const i = PROFILE_LABEL_ORDER.indexOf(rel(f))
    return i < 0 ? 999 : i
  }
  const groups = PROFILE_GROUPS.map((g) => ({
    title: g.title,
    fields: fields
      .filter((f) => {
        const r = rel(f)
        if (g.prefix === '') return !r.includes('.')
        return r === g.prefix || r.startsWith(`${g.prefix}.`)
      })
      .sort((a, b) => rank(a) - rank(b)),
  })).filter((g) => g.fields.length > 0)

  return (
    <div className="flex flex-col gap-4">
      {groups.map((g) => (
        <ConfigFields key={g.title} title={g.title} fields={g.fields} hidePath />
      ))}
    </div>
  )
}

/* ─────────────────────────────────────────────── 子平台代理 ── */

function SubProxyPanel({ platformId }: { platformId: string }) {
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const { toast } = useOverlay()
  const [plats, setPlats] = useState<Array<{ id: number; name: string; channel: string }>>([])

  const cfg = ((settings.platforms_cfg ?? {}) as Record<string, Record<string, unknown>>)[platformId] ?? {}
  const subProxies = (cfg.sub_proxies ?? {}) as Record<string, boolean>

  useEffect(() => {
    void (async () => {
      try {
        const r = platformId === 'duocai' ? await api.duocaiPlatforms() : await api.baoyuPlatforms()
        setPlats(r.platforms as unknown as Array<{ id: number; name: string; channel: string }>)
      } catch (e) {
        toast((e as Error).message, 'error')
      }
    })()
  }, [platformId, toast])

  function mode(id: number): string {
    const m = subProxies[String(id)]
    return m === true ? 'on' : m === false ? 'off' : 'default'
  }

  async function setMode(id: number, v: string): Promise<void> {
    const next = { ...subProxies }
    if (v === 'default') delete next[String(id)]
    else next[String(id)] = v === 'on'
    try {
      await updateField(`platforms_cfg.${platformId}.sub_proxies`, next)
      toast('已保存', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  return (
    <div className="flex flex-col gap-3">
      <div className="ios-group-title">子平台代理</div>
      {plats.length === 0 ? (
        <div className="card px-4 py-8 text-center text-[14px] text-[var(--mute)]">读取子平台…</div>
      ) : (
        <div className="ios-group">
          {plats.map((p, i) => (
            <div key={p.id}>
              {i > 0 && <div className="ml-4 h-px bg-[var(--hairline)]" />}
              <div className="flex min-h-[48px] items-center gap-3 px-4 py-1.5">
                <span className="min-w-0 flex-1 truncate text-[15px] text-[var(--ink)]">
                  {p.name || p.channel || p.id}
                </span>
                <div className="w-[130px] shrink-0">
                  <SelectField
                    value={mode(p.id)}
                    options={[
                      { value: 'default', label: '跟随默认' },
                      { value: 'on', label: '走代理' },
                      { value: 'off', label: '直连' },
                    ]}
                    title="代理方式"
                    onChange={(v) => void setMode(p.id, v)}
                  />
                </div>
              </div>
            </div>
          ))}
        </div>
      )}
      <p className="px-1 text-[12px] leading-relaxed text-[var(--mute)]">
        显式项优先；未配置时跟随平台的「走代理」开关。
      </p>
    </div>
  )
}

/* ─────────────────────────────────────────────── MOLFON 密钥 ── */

export function MouflonPanel({ platformId }: { platformId?: string }) {
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const { toast } = useOverlay()
  const [keys, setKeys] = useState<MouflonKey[]>([])
  const [view, setView] = useState<MouflonView | null>(null)
  const [newPkey, setNewPkey] = useState('')
  const [newPdkey, setNewPdkey] = useState('')
  const [busy, setBusy] = useState(false)

  const cfg = platformId
    ? (((settings.platforms_cfg ?? {}) as Record<string, Record<string, unknown>>)[platformId] ?? {})
    : {}
  const extra = (cfg.extra ?? {}) as Record<string, unknown>
  const selected = platformId
    ? String(extra.mouflon_keys ?? '')
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean)
    : []

  const load = useCallback(async (): Promise<void> => {
    try {
      const [list, info] = await Promise.all([api.mouflonKeys(), api.mouflon()])
      setKeys(list)
      setView(info)
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }, [toast])

  useEffect(() => {
    /* eslint-disable-next-line react-hooks/set-state-in-effect */
    void load()
  }, [load])

  async function toggle(pkey: string): Promise<void> {
    if (!platformId) return
    const next = selected.includes(pkey)
      ? selected.filter((k) => k !== pkey)
      : [...selected, pkey]
    try {
      await updateField(`platforms_cfg.${platformId}.extra.mouflon_keys`, next.join(','))
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  async function add(): Promise<void> {
    const pkey = newPkey.trim()
    if (!pkey) return
    setBusy(true)
    try {
      await api.mouflonAddKey(pkey, newPdkey.trim() || undefined)
      setNewPkey('')
      setNewPdkey('')
      await load()
      toast('已添加', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  async function remove(pkey: string): Promise<void> {
    setBusy(true)
    try {
      await api.mouflonRemoveKey(pkey)
      await load()
      toast('已移除', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  async function sync(): Promise<void> {
    setBusy(true)
    try {
      const r = await api.mouflonSync()
      toast(`已同步 ${r.added ?? 0} 条`, 'success')
      await load()
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="flex flex-col gap-3">
      <ConfigFields
        title="Worker 配置"
        fields={[
          {
            path: 'mouflon.worker_url',
            label: 'Worker 地址',
            kind: 'text',
            placeholder: 'https://your-worker.example.com/keys（留空只用内置表）',
            wide: true,
          },
          { path: 'mouflon.sync_interval', label: '同步间隔（秒）', kind: 'number', min: 0 },
          {
            path: 'mouflon.auth_token',
            label: '鉴权令牌（Auth Token）',
            kind: 'text',
            placeholder: view?.has_auth_token ? '已设置（不回显，留空不改）' : '未设置',
          },
        ]}
        hidePath
      />
      <div className="ios-group-title">密钥表（全局共享）</div>
      {view && (
        <div className="card flex flex-wrap gap-x-4 gap-y-1 px-4 py-2.5 text-[11px] text-[var(--mute)]">
          <span>共 <b className="text-[var(--ink)]">{view.keys}</b> 条</span>
          <span>内置 <b className="text-[var(--ink)]">{view.builtin}</b></span>
          <span>含 keystream <b className="text-[var(--ink)]">{view.with_keystream}</b></span>
          <span>同步间隔 <b className="text-[var(--ink)]">{view.sync_interval}s</b></span>
          <span>{view.has_auth_token ? '已授权' : '未授权'}</span>
        </div>
      )}
      <div className="ios-group">
        {keys.length === 0 ? (
          <div className="px-4 py-6 text-center text-[14px] text-[var(--mute)]">密钥表为空</div>
        ) : (
          keys.map((k, i) => {
            const on = selected.includes(k.pkey)
            return (
              <div
                key={k.pkey}
                className={cn('flex items-center gap-2 px-4 py-2.5', i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]')}
              >
                {platformId ? (
                  <button
                    type="button"
                    onClick={() => void toggle(k.pkey)}
                    className="flex min-w-0 flex-1 items-center gap-2 text-left"
                  >
                    <span
                      className={cn(
                        'flex h-5 w-5 shrink-0 items-center justify-center rounded-full border',
                        on ? 'border-[#007aff] bg-[#007aff] text-white' : 'border-slate-300 bg-white',
                      )}
                    >
                      {on && <CheckCircle2 size={12} />}
                    </span>
                    <span className="min-w-0 flex-1 truncate font-mono text-[13px] text-[var(--ink)]">
                      {k.pkey}
                    </span>
                  </button>
                ) : (
                  <span className="min-w-0 flex-1 truncate font-mono text-[13px] text-[var(--ink)]">
                    {k.pkey}
                  </span>
                )}
                <button
                  type="button"
                  aria-label="移除"
                  disabled={busy}
                  onClick={() => void remove(k.pkey)}
                  className="header-icon-btn text-slate-400"
                >
                  <Trash2 size={16} />
                </button>
              </div>
            )
          })
        )}
      </div>

      <div className="flex gap-2">
        <input
          value={newPkey}
          onChange={(e) => setNewPkey(e.target.value)}
          placeholder="pkey"
          className="min-w-0 flex-1 rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
        />
        <input
          value={newPdkey}
          onChange={(e) => setNewPdkey(e.target.value)}
          placeholder="pdkey（可选）"
          className="min-w-0 flex-1 rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
        />
        <button
          type="button"
          disabled={busy}
          onClick={() => void add()}
          className="shrink-0 rounded-[10px] bg-[#007aff] px-3 text-white disabled:opacity-50"
          aria-label="添加密钥"
        >
          <Plus size={18} />
        </button>
      </div>

      <button
        type="button"
        disabled={busy}
        onClick={() => void sync()}
        className="h-11 w-full rounded-[10px] bg-[var(--ios-fill)] text-[15px] font-medium text-[#007aff] disabled:opacity-50"
      >
        从云端同步密钥表
      </button>

    </div>
  )
}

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
              onBlur={() => onCommit(values)}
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
    const names = new Set<string>(Object.keys((profiles.default?.platform_proxies ?? {}) as object))
    for (const k of Object.keys(cfgPlats)) names.add(k)
    for (const p of platformList) if ((p.kind ?? 'platform') === 'platform') names.add(p.id)
    return [...names].filter((n) => n !== 'generic').sort()
  })()

  function platformProxyOf(platform: string, leg: string): string {
    for (const id of [platform, 'default']) {
      const pp = profiles[id]?.platform_proxies as Record<string, Record<string, unknown>> | undefined
      const v = pp?.[platform]?.[leg]
      if (typeof v === 'string' && v !== '') return v
    }
    return ''
  }

  async function savePlatformProxy(platform: string, leg: string): Promise<void> {
    const raw = (draft[`pp.${platform}.${leg}`] ?? platformProxyOf(platform, leg)).trim()
    try {
      await updateField(`profiles.${platform}.platform_proxies.${platform}.${leg}`, raw)
      toast('已保存', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  async function commitList(field: string, next: string[]): Promise<void> {
    try {
      await updateField(field, next.map((x) => x.trim()).filter(Boolean))
      toast('已保存', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  const legs = status?.legs ?? []

  async function saveLeg(leg: string, value: string): Promise<void> {
    try {
      await updateField(`net.proxies.${leg}`, value)
      toast('已保存', 'success')
      await load()
    } catch (e) {
      toast((e as Error).message, 'error')
    }
  }

  async function saveAuth(leg: string): Promise<void> {
    const u = draft[`auth.${leg}.username`] ?? ''
    const p = draft[`auth.${leg}.password`] ?? ''
    if (!!u !== !!p) {
      toast('用户名与密码要成对填写', 'warn')
      return
    }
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
      <div className="inline-flex w-full rounded-[9px] bg-[var(--ios-fill)] p-0.5">
        {PROXY_TABS.map((t) => (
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
                  className="rounded-lg px-2 py-0.5 text-[12px] font-medium text-[#007aff] active:bg-[var(--ios-fill)] disabled:opacity-50"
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
                  if (draft[`leg.${leg.leg}`] === undefined) return
                  void saveLeg(leg.leg, e.target.value)
                }}
                className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[12px] text-[var(--ink)] outline-none"
              />
              {auth?.[leg.leg] !== undefined && (
                <div className="mt-2 flex gap-2">
                  <input
                    value={draft[`auth.${leg.leg}.username`] ?? ''}
                    placeholder="用户名"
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
                    placeholder="密码"
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, [`auth.${leg.leg}.password`]: e.target.value }))
                    }
                    className="min-w-0 flex-1 rounded-[10px] bg-[var(--ios-fill)] px-3 py-1.5 text-[13px] text-[var(--ink)] outline-none"
                  />
                  <button
                    type="button"
                    onClick={() => void saveAuth(leg.leg)}
                    className="shrink-0 rounded-[10px] bg-[#007aff] px-3 text-[13px] font-medium text-white"
                  >
                    保存
                  </button>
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
                <div className="grid grid-cols-3 gap-1.5">
                  {['api', 'cdn', 'browse'].map((leg) => (
                    <input
                      key={leg}
                      value={draft[`pp.${p}.${leg}`] ?? platformProxyOf(p, leg)}
                      placeholder={leg}
                      onChange={(e) =>
                        setDraft((d) => ({ ...d, [`pp.${p}.${leg}`]: e.target.value }))
                      }
                      onBlur={() => void savePlatformProxy(p, leg)}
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
          onCommit={(next) => void commitList('net.proxy_backups', next)}
        />
        <StringListField
          label="ECH 借用域名"
          values={echDraft ?? echHosts}
          placeholder="stripchat.com"
          onChange={setEchDraft}
          onCommit={(next) => void commitList('net.ech_hosts', next)}
        />
      </div>
      )}

      {tab === 'limits' && (
        <ConfigFields
          fields={[
            { path: 'net.proxies.expected_exit_loc', label: '期望出口地区', kind: 'text' },
            { path: 'net.limits.global_concurrency', label: '全局并发上限', kind: 'number', min: 1 },
            { path: 'net.limits.per_host_rps', label: '单主机 RPS', kind: 'number', min: 1 },
            { path: 'net.limits.per_platform_rps', label: '单平台 RPS', kind: 'number', min: 1 },
          ]}
        />
      )}
    </div>
  )
}
