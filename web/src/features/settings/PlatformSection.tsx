'use client'

import { useEffect, useMemo, useState } from 'react'
import { Eye, EyeOff, Loader2, ShieldCheck } from 'lucide-react'
import { api } from '@/lib/api/client'
import type {
  AgoraSignTestResult,
  Platform,
  PlatformAccountSnapshot,
  PlatformCookieCheckOutcome,
  PlatformField,
} from '@/lib/api/types'
import { useAppStore } from '@/lib/stores/app'
import { AppPush } from '@/components/ui/AppPush'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { ConfigFields } from './ConfigFields'
import { SelectField } from '@/components/ui/SelectField'
import { SwToggle } from '@/components/ui/SwToggle'
import {
  PLATFORM_CATEGORY_LABELS,
  PLATFORM_CATEGORY_ORDER,
  platformCategoryOf,
  type PlatformCategoryKey,
} from '@/lib/platformMeta'
import {
  isFullBleedLogo,
  platformFieldLabel,
  platformFieldOptions,
  platformLogo,
  platformLogoWidth,
  platformRank,
  platformSelectValue,
} from '@/lib/platformMeta'
import { cn } from '@/lib/utils'
import { AdvancedPanel } from './platform/AdvancedPanel'
import { PlatformStructurePanel } from './platform/PlatformStructurePanel'
import { InfoRow } from './platform/InfoRow'
import { SubProxyPanel } from './platform/SubProxyPanel'
import { KiwiGatewayPanel } from './platform/KiwiGatewayPanel'
import { MouflonPanel } from './platform/MouflonPanel'
export { ProxyPanel } from './platform/ProxyPanel'
export { MouflonPanel } from './platform/MouflonPanel'

/** 平台凭据管理：分类卡片 → 平台详情（通用 / 进阶 / 结构 / 高级）。 */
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
  const pluginRegistry = useAppStore((s) => s.pluginRegistry)
  const refreshPlatforms = useAppStore((s) => s.refreshPlatforms)
  const { toast } = useOverlay()
  const [updatingPlugins, setUpdatingPlugins] = useState(false)

  useEffect(() => {
    void refreshPlatforms().catch(() => undefined)
  }, [refreshPlatforms])

  const checkPluginUpdates = async () => {
    if (updatingPlugins) return
    setUpdatingPlugins(true)
    try {
      const r = await api.updatePlatformPlugins()
      await refreshPlatforms()
      if (!r.ok) {
        toast(r.error || '平台插件检查失败', 'error')
        return
      }
      const updated = r.report?.updated.length ?? 0
      const failed = r.report?.failed.length ?? 0
      if (updated > 0) {
        toast(`已更新 ${updated} 个平台插件${failed ? `，${failed} 个失败` : ''}`, failed ? 'warn' : 'success')
      } else if (failed > 0) {
        toast(`${failed} 个平台插件更新失败，已保留本地/内置版本`, 'warn')
      } else {
        toast('平台插件已是最新版本', 'success')
      }
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setUpdatingPlugins(false)
    }
  }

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
    for (const key of PLATFORM_CATEGORY_ORDER) {
      out[key].sort((a, b) => platformRank(a.id) - platformRank(b.id))
    }
    return out
  }, [platforms])

  const tabs = PLATFORM_CATEGORY_ORDER.filter((key) => groups[key].length > 0)
  const activeTab = tabs.includes(category) ? category : tabs[0]

  const versionedCount = platforms.filter((p) => p.kind !== 'transport' && p.version).length
  const remoteConfigured = !!pluginRegistry?.index_url?.trim()

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <div className="flex items-center justify-between gap-2 px-1">
        <span className="min-w-0 truncate text-[12px] text-[var(--mute)]">
          平台插件 {versionedCount > 0 ? `${versionedCount} 个` : '1.0.0'}
          {remoteConfigured ? ' · 已配置自动更新源' : ' · 内置 1.0.0'}
        </span>
        <button
          type="button"
          onClick={() => void checkPluginUpdates()}
          disabled={updatingPlugins}
          className="flex shrink-0 items-center gap-1 rounded-full border border-[var(--hairline)] px-3 py-1 text-[12px] text-[var(--ink)] active:opacity-60 disabled:opacity-50"
        >
          {updatingPlugins && <Loader2 size={12} className="animate-spin" />}
          检查更新
        </button>
      </div>
      {tabs.length > 0 && (
        <div className="seg">
          {tabs.map((key) => (
            <button
              key={key}
              type="button"
              onClick={() => onCategoryChange(key)}
              className={cn(
                'seg__item',
                activeTab === key ? 'seg__item--active' : 'text-[var(--mute)]',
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
                        {p.aggregator
                          ? '聚合多协议'
                          : p.form_label || p.form || p.protocols.join('/')}
                        {p.needs_credential ? ' · 需凭据' : ''}
                        {p.version ? ` · v${p.version}` : ''}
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
        <div className="card px-4 py-8 text-center text-[14px] text-[var(--mute)]">
          读取平台能力矩阵…
        </div>
      )}
    </div>
  )
}

/* ─────────────────────────────────────────────────── 平台详情 ── */

type PanelKey = 'common' | 'extra' | 'structure' | 'advanced'

export function PlatformEditor({ platformId, onBack }: { platformId: string; onBack: () => void }) {
  const platforms = useAppStore((s) => s.platforms)
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const refreshPlatforms = useAppStore((s) => s.refreshPlatforms)
  const refreshConfig = useAppStore((s) => s.refreshConfig)
  const { toast } = useOverlay()

  const platform = platforms.find((p) => p.id === platformId) ?? null
  const cfg = ((settings.platforms_cfg ?? {}) as Record<string, Record<string, unknown>>)[
    platformId
  ] ?? {}

  const [draft, setDraft] = useState<Record<string, string>>({})
  const [peek, setPeek] = useState<Record<string, string>>({})
  const [busy, setBusy] = useState(false)
  const [checking, setChecking] = useState(false)
  const [accountState, setAccountState] = useState<{
    platform: string
    snapshot: PlatformAccountSnapshot
  } | null>(null)
  const [authFailedState, setAuthFailedState] = useState<string | null>(null)
  const [authTick, setAuthTick] = useState(0)
  const [panel, setPanel] = useState<PanelKey>('common')
  const [agora, setAgora] = useState<AgoraSignTestResult | null>(null)
  const [testingSign, setTestingSign] = useState(false)
  // 手机验证码登录（无账号密码表单的平台，如多彩）
  const [smsMobile, setSmsMobile] = useState('')
  const [smsCode, setSmsCode] = useState('')
  const [smsSending, setSmsSending] = useState(false)
  const [smsCooldown, setSmsCooldown] = useState(0)
  const [cookieChecking, setCookieChecking] = useState(false)
  const [cookieResult, setCookieResult] = useState<PlatformCookieCheckOutcome | null>(null)

  useEffect(() => {
    if (smsCooldown <= 0) return
    const t = setTimeout(() => setSmsCooldown((n) => n - 1), 1000)
    return () => clearTimeout(t)
  }, [smsCooldown])

  useEffect(() => {
    void refreshConfig().catch(() => undefined)
  }, [refreshConfig])

  // 统一账号快照：所有平台走同一接口（能力位 + 登录态都在里面）
  useEffect(() => {
    let cancelled = false
    void api
      .platformAccount(platformId)
      .then((s) => {
        if (!cancelled) {
          setAccountState({ platform: platformId, snapshot: s })
          setAuthFailedState(null)
          // 账号已登录时，把该平台账号手机号回填到短信登录输入框。
          const mobile = s.mobile?.trim()
          if (s.kind === 'member' && mobile) setSmsMobile(mobile)
        }
      })
      .catch(() => {
        if (!cancelled) setAuthFailedState(platformId)
      })
    return () => {
      cancelled = true
    }
  }, [platformId, authTick])

  const account = accountState?.platform === platformId ? accountState.snapshot : null
  const credentialLogin = platform?.auth?.credential ?? account?.credential_login ?? false
  const authState =
    authFailedState === platformId
      ? '检查失败'
      : account
        ? account.label
          ? `${account.label}${account.detail ? ` · ${account.detail}` : ''}`
          : '未检查'
        : '未检查'
  // 会员权益紧随「账号已登录」显示（未开通/到期/剩余天数都在同一个状态后缀里）。
  const memberDays = account?.member_days ?? 0
  const memberState =
    account?.kind === 'member' && credentialLogin
      ? memberDays > 0
        ? `会员剩余 ${memberDays} 天`
        : account.member_expire_at
          ? `会员到期 ${account.member_expire_at}`
          : '未开通会员'
      : ''
  // 仅账号密码登录平台（如鲍鱼）展示剩余观影次数（服务端 view_times，会员免次）；
  // 多彩等手机验证码/游客平台无观影次数概念，不能显示「剩余 0 次」。
  const viewState =
    account && credentialLogin && (account.kind === 'member' || account.kind === 'guest')
      ? account.is_vip
        ? '剩余不限'
        : `剩余 ${account.view_times ?? 0} 次`
      : ''
  const authSuffix = [memberState, viewState].filter(Boolean).join(' · ')

  const valueOf = (key: string): string => {
    if (draft[key] !== undefined) return draft[key]
    const extra = (cfg.extra ?? {}) as Record<string, unknown>
    const v = cfg[key] !== undefined && cfg[key] !== null ? cfg[key] : extra[key]
    return v === undefined || v === null ? '' : String(v)
  }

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
      const r = await api.platformHealth(platformId)
      if (r.hint) {
        toast(r.hint, 'info')
        return
      }
      const mode = r.use_proxy ? '走代理' : '直连'
      const bad = r.targets.find((t) => !t.ok)
      const msg = `${r.ok ? '连通' : '异常'} ${r.passed}/${r.total} · ${mode}${bad ? `（${bad.url} 不通）` : ''}`
      toast(msg, r.ok ? 'success' : 'error')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setChecking(false)
    }
  }

  /** 登录前先把账号密码落盘：登录接口读的是已保存配置。 */
  async function persistCredential(): Promise<void> {
    const username = (draft.username ?? '').trim()
    if (username && username !== '***' && username !== String(cfg.username ?? '').trim()) {
      await updateField(`platforms_cfg.${platformId}.username`, username)
    }
    const pw = draft.password
    if (
      typeof pw === 'string' &&
      pw.trim() &&
      pw.trim() !== '***' &&
      pw.trim() !== String(cfg.password ?? '')
    ) {
      await updateField(`platforms_cfg.${platformId}.password`, pw.trim())
    }
  }

  async function login(): Promise<void> {
    setBusy(true)
    try {
      await persistCredential()
      const r = await api.platformLogin(platformId)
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
      const r = await api.platformGuest(platformId)
      if (r.ok) {
        toast(r.message || '已切换游客', 'success')
        await refreshPlatforms()
        await refreshConfig().catch(() => undefined)
      } else toast(r.message || '游客登录失败', 'error')
      setAuthTick((n) => n + 1)
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  /** 手动换新机：随机新设备号游客登录并切换持久身份。 */
  async function rotateDevice(): Promise<void> {
    setBusy(true)
    try {
      const r = await api.platformNewDevice(platformId)
      if (r.ok) {
        toast(r.message || '已切换新机', 'success')
        setSmsMobile('')
        setSmsCode('')
        setSmsCooldown(0)
        await refreshPlatforms()
        await refreshConfig().catch(() => undefined)
      } else toast(r.message || '换新机失败', 'error')
      setAuthTick((n) => n + 1)
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  /** 多账号 Cookie 校验 + 余额检测。 */
  async function checkCookies(): Promise<void> {
    setCookieChecking(true)
    try {
      const r = await api.platformCookieCheck(platformId)
      setCookieResult(r)
      if (r.ok) toast(r.message || 'Cookie 校验完成', 'success')
      else toast(r.message || 'Cookie 校验失败', 'error')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setCookieChecking(false)
    }
  }

  /** 发登录短信验证码（手机验证码登录平台）。 */
  async function sendSms(): Promise<void> {
    const mobile = smsMobile.trim()
    if (!/^1\d{10}$/.test(mobile)) {
      toast('请输入 11 位手机号', 'error')
      return
    }
    setSmsSending(true)
    try {
      const r = await api.platformSms(platformId, mobile)
      if (r.ok) {
        toast(r.message || '验证码已发送', 'success')
        setSmsCooldown(60)
      } else toast(r.message || '发送失败', 'error')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setSmsSending(false)
    }
  }

  /** 手机号+验证码账号登录。 */
  async function loginBySms(): Promise<void> {
    const mobile = smsMobile.trim()
    const code = smsCode.trim()
    if (!/^1\d{10}$/.test(mobile)) {
      toast('请输入 11 位手机号', 'error')
      return
    }
    if (!code) {
      toast('请输入验证码', 'error')
      return
    }
    setBusy(true)
    try {
      const r = await api.platformLoginCode(platformId, mobile, code)
      if (r.ok) {
        toast(r.message || '登录成功', 'success')
        await refreshPlatforms()
        await refreshConfig().catch(() => undefined)
      } else toast(r.message || '登录失败', 'error')
      setAuthTick((n) => n + 1)
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  const rawFields = platform?.fields ?? []
  const fields = rawFields.filter((f: PlatformField) => f.key !== 'mouflon_keys')
  const hasMouflon = rawFields.some((f) => f.key === 'mouflon_keys')
  const hasSubProxy = platform?.ui_features?.includes('sub_proxy') ?? false
  const hasKiwi = platform?.ui_features?.includes('kiwi_gateway') ?? false
  const hasCookieCheck = platform?.ui_features?.includes('cookie_check') ?? false
  const sectionOf = (f: PlatformField): string => f.section || 'extension'
  const ORDER = [
    'username',
    'password',
    'cookie',
    'quality',
    'preferred_codec',
    'prefers_higher_resolution',
    'language',
    'host',
    'app_id',
  ]
  const sortFields = (list: PlatformField[]): PlatformField[] =>
    [...list].sort((a, b) => {
      const ia = ORDER.indexOf(a.key)
      const ib = ORDER.indexOf(b.key)
      return (ia < 0 ? 999 : ia) - (ib < 0 ? 999 : ib)
    })
  /** 通用参数：所有平台同一套语义（账号 / 画质 / 接口域名）。 */
  const COMMON_KEYS = new Set(['username', 'password', 'cookie', 'quality', 'host'])
  const commonFields = fields.filter((f) => COMMON_KEYS.has(f.key))
  const extraFields = sortFields(fields.filter((f) => !COMMON_KEYS.has(f.key)))
  const inCommon = (sec: string): PlatformField[] =>
    sortFields(commonFields.filter((f) => sectionOf(f) === sec))
  const cookieFields = sortFields(commonFields.filter((f) => f.key === 'cookie'))
  const accountFields = sortFields(
    commonFields.filter((f) => f.key === 'username' || f.key === 'password'),
  )
  const playbackFields = inCommon('playback')
  const connectionFields = inCommon('connection')
  const supportsCookie = cookieFields.length > 0
  // 登录 / 游客能力是静态声明（platform.auth），先用它立即渲染按钮，
  // 不等 /account 网络探测回来，避免按钮「慢一拍」出现造成布局跳动。
  const loginSupported = platform?.auth?.login ?? account?.login_supported ?? false
  const guestSupported = platform?.auth?.guest ?? account?.guest_supported ?? false
  const supportsPassword =
    Boolean(platform?.capabilities?.login) ||
    accountFields.length > 0 ||
    loginSupported ||
    guestSupported
  /** 仅游客平台（如多彩）：账号登录先按统一卡片占位，后续接入。 */
  const loginPlaceholder = guestSupported && !loginSupported && accountFields.length === 0
  /** 无账号密码表单、走手机验证码登录的平台（如多彩）。 */
  const codeLogin = loginSupported && !credentialLogin

  function renderField(f: PlatformField, i: number) {
    const secret = f.secret || f.key === 'password' || f.key === 'cookie'
    const shown = peek[f.key] ?? valueOf(f.key)
    const label = platformFieldLabel(f)
    const placeholder =
      f.placeholder ||
      (f.key === 'cookie'
        ? '从浏览器开发者工具复制整段 Cookie'
        : f.default
          ? `留空使用 ${f.default}`
          : `请输入${label}`)
    return (
      <div key={f.key}>
        {i > 0 && <div className="mx-4 h-px bg-[var(--hairline)]" />}
        <div className="px-4 py-2.5">
          <div className="mb-1 flex items-center justify-between">
            <span className="text-[12px] text-[var(--mute)]">{label}</span>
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
              value={platformSelectValue(f, shown)}
              options={platformFieldOptions(f)}
              onChange={(v) => void saveField(f.key, v)}
            />
          ) : f.type === 'textarea' ? (
            <textarea
              rows={3}
              value={shown}
              placeholder={placeholder}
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
              placeholder={placeholder}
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
  }

  return (
    <AppPush
      title={platform?.name || platformId}
      onBack={onBack}
      scrollMode="top"
      bodyClassName="settings-push-body"
    >
      <div className="flex flex-col gap-4 pb-8 pt-2">
        <div className="seg">
          {(
            [
              ['common', '通用'],
              ['extra', '进阶'],
              ['structure', '结构'],
              ['advanced', '高级'],
            ] as Array<[PanelKey, string]>
          ).map(([key, label]) => (
            <button
              key={key}
              type="button"
              onClick={() => setPanel(key)}
              className={cn('seg__item', panel === key ? 'seg__item--active' : 'text-[var(--mute)]')}
            >
              {label}
            </button>
          ))}
        </div>

        {panel === 'advanced' && <AdvancedPanel platformId={platformId} />}

        {panel === 'structure' && <PlatformStructurePanel platform={platform} />}

        {panel === 'extra' && (
          <>
            {extraFields.length > 0 && (
              <div>
                <div className="ios-group-title">平台专属参数</div>
                <div className="ios-group">{extraFields.map((f, i) => renderField(f, i))}</div>
              </div>
            )}
            {hasMouflon && <MouflonPanel platformId={platformId} />}
            {hasSubProxy && <SubProxyPanel platformId={platformId} />}
            {hasKiwi && <KiwiGatewayPanel />}
            {platform?.kind === 'transport' && (
              <>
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
                      <span className="text-[15px] text-[var(--ink)]">现场签一次 token</span>
                    </button>
                    {agora && (
                      <>
                        <div className="ml-4 h-px bg-[var(--hairline)]" />
                        <div className="px-4 py-3 text-[13px] text-[var(--mute)]">
                          <div>app_id：{agora.app_id}</div>
                          <div>
                            channel：{agora.channel || '—'} · uid：{agora.uid || '—'}
                          </div>
                          <div className="font-mono text-[11px]">
                            token {agora.token_prefix}…（{agora.token_len} 字节）
                          </div>
                          <div>耗时 {agora.elapsed_ms} ms</div>
                        </div>
                      </>
                    )}
                  </div>
                </div>
              </>
            )}
            {extraFields.length === 0 &&
              !hasMouflon &&
              !hasSubProxy &&
              !hasKiwi &&
              platform?.kind !== 'transport' && (
                <div>
                  <div className="ios-group-title">进阶</div>
                  <div className="ios-group">
                    <InfoRow label="平台专属参数" value="该平台无额外进阶配置" />
                  </div>
                </div>
              )}
          </>
        )}

        {panel === 'common' && (
          <>
            {/* 基础开关 */}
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

            {/* 统一模板 · 画质与播放（登录之上） */}
            <div>
              <div className="ios-group-title">画质与播放</div>
              <div className="ios-group">
                {playbackFields.length > 0 ? (
                  playbackFields.map((f, i) => renderField(f, i))
                ) : (
                  <>
                    <InfoRow label="画质" value="自动（最高可用）" />
                    <div className="mx-4 h-px bg-[var(--hairline)]" />
                    <InfoRow label="说明" value="该平台不提供画质档位" />
                  </>
                )}
              </div>
            </div>

            {/* 统一模板 · 账号登录卡片（用户名密码 / 手机验证码） */}
            <div>
              <div className="ios-group-title">{codeLogin ? '账号登录' : '用户名密码登录'}</div>
              <div className="ios-group">
                {supportsPassword ? (
                  <>
                    {platform?.capabilities?.login && (
                      <InfoRow
                        label="当前状态"
                        value={authState || '未检查'}
                        suffix={authSuffix || undefined}
                        tone={account?.is_login ? 'ok' : undefined}
                      />
                    )}
                    {!platform?.capabilities?.login &&
                      guestSupported &&
                      accountFields.length === 0 && (
                        <InfoRow label="说明" value="该平台仅支持游客登录" />
                      )}
                    {loginPlaceholder && (
                      <>
                        <div className="mx-4 h-px bg-[var(--hairline)]" />
                        <div className="px-4 py-2.5">
                          <div className="mb-1 text-[12px] text-[var(--mute)]">账号</div>
                          <input
                            disabled
                            placeholder="账号登录暂未支持，后续实现"
                            className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none opacity-60"
                          />
                        </div>
                        <div className="mx-4 h-px bg-[var(--hairline)]" />
                        <div className="px-4 py-2.5">
                          <div className="mb-1 text-[12px] text-[var(--mute)]">密码</div>
                          <input
                            disabled
                            type="password"
                            placeholder="••••••••"
                            className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none opacity-60"
                          />
                        </div>
                      </>
                    )}
                    {accountFields.map((f, i) =>
                      renderField(f, i + (platform?.capabilities?.login ? 1 : 0)),
                    )}
                    {codeLogin && (
                      <>
                        <div className="mx-4 h-px bg-[var(--hairline)]" />
                        <div className="px-4 py-2.5">
                          <div className="mb-1 text-[12px] text-[var(--mute)]">手机号</div>
                          <input
                            type="tel"
                            inputMode="numeric"
                            value={smsMobile}
                            onChange={(e) =>
                              setSmsMobile(e.target.value.replace(/\D/g, '').slice(0, 11))
                            }
                            placeholder="请输入 11 位手机号"
                            autoCapitalize="none"
                            autoCorrect="off"
                            spellCheck={false}
                            className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
                          />
                        </div>
                        <div className="mx-4 h-px bg-[var(--hairline)]" />
                        <div className="px-4 py-2.5">
                          <div className="mb-1 flex items-center justify-between">
                            <span className="text-[12px] text-[var(--mute)]">验证码</span>
                            <button
                              type="button"
                              disabled={smsSending || smsCooldown > 0}
                              onClick={() => void sendSms()}
                              className="text-[12px] font-medium text-[var(--brand)] disabled:opacity-50"
                            >
                              {smsSending
                                ? '发送中…'
                                : smsCooldown > 0
                                  ? `${smsCooldown}s 后重发`
                                  : '获取验证码'}
                            </button>
                          </div>
                          <input
                            type="text"
                            inputMode="numeric"
                            value={smsCode}
                            onChange={(e) =>
                              setSmsCode(e.target.value.replace(/\D/g, '').slice(0, 6))
                            }
                            placeholder="请输入短信验证码"
                            autoCapitalize="none"
                            autoCorrect="off"
                            spellCheck={false}
                            className="w-full rounded-[10px] bg-[var(--ios-fill)] px-3 py-2 font-mono text-[13px] text-[var(--ink)] outline-none"
                          />
                        </div>
                      </>
                    )}
                    {(loginSupported || guestSupported) && (
                      <>
                        <div className="mx-4 h-px bg-[var(--hairline)]" />
                        <div className="flex gap-2 px-4 py-3">
                          {loginSupported ? (
                            <button
                              type="button"
                              disabled={busy}
                              onClick={() => void (codeLogin ? loginBySms() : login())}
                              className="h-10 flex-1 rounded-[10px] bg-[var(--brand)] text-[15px] font-semibold text-white disabled:opacity-50"
                            >
                              {busy ? '登录中…' : '账号登录'}
                            </button>
                          ) : (
                            loginPlaceholder && (
                              <button
                                type="button"
                                onClick={() => toast('账号登录暂未支持，后续实现', 'info')}
                                className="h-10 flex-1 rounded-[10px] bg-[var(--brand)] text-[15px] font-semibold text-white"
                              >
                                账号登录
                              </button>
                            )
                          )}
                          {guestSupported && (
                            <button
                              type="button"
                              disabled={busy}
                              onClick={() => void guestLogin()}
                              className="h-10 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[15px] font-medium text-[var(--ink)] disabled:opacity-50"
                            >
                              {busy ? '登录中…' : '游客登录'}
                            </button>
                          )}
                          {codeLogin && (
                            <button
                              type="button"
                              disabled={busy}
                              onClick={() => void rotateDevice()}
                              className="h-10 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[15px] font-medium text-[var(--ink)] disabled:opacity-50"
                            >
                              {busy ? '切换中…' : '换新机'}
                            </button>
                          )}
                        </div>
                      </>
                    )}
                  </>
                ) : (
                  <div className="px-4 py-4 text-[14px] text-[var(--mute)]">暂未支持</div>
                )}
              </div>
            </div>

            {/* 统一模板 · Cookie 登录卡片 */}
            <div>
              <div className="ios-group-title">Cookie 登录</div>
              <div className="ios-group">
                {supportsCookie ? (
                  <>
                    <InfoRow
                      label="Cookie 状态"
                      value={valueOf('cookie').trim() ? '已保存' : '未保存'}
                    />
                    {cookieFields.map((f, i) => renderField(f, i + 1))}
                    {hasCookieCheck && (
                      <>
                        <div className="mx-4 h-px bg-[var(--hairline)]" />
                        <div className="px-4 py-3">
                          <div className="flex items-center justify-between gap-2">
                            <div className="min-w-0">
                              <div className="text-[12px] text-[var(--mute)]">
                                多账号 Cookie（每行一个，可 # 注释）
                              </div>
                            </div>
                            <button
                              type="button"
                              disabled={cookieChecking}
                              onClick={() => void checkCookies()}
                              className="shrink-0 text-[12px] font-medium text-[var(--brand)] disabled:opacity-50"
                            >
                              {cookieChecking ? '检测中…' : '检测 Cookie / 余额'}
                            </button>
                          </div>
                          {cookieResult && (
                            <div className="mt-2 space-y-1.5">
                              <div className="text-[12px] text-[var(--mute)]">
                                {cookieResult.message}
                              </div>
                              {cookieResult.accounts.map((a) => (
                                <div
                                  key={a.index}
                                  className="flex items-center justify-between gap-3 rounded-[8px] bg-[var(--ios-fill)] px-3 py-2 text-[12px]"
                                >
                                  {a.valid ? (
                                    <>
                                      <span className="min-w-0 truncate text-[var(--ink)]">
                                        {a.username}
                                        <span className="ml-1.5 font-mono text-[11px] text-[var(--mute)]">
                                          ID {a.user_id}
                                        </span>
                                      </span>
                                      <span className="shrink-0 font-mono text-emerald-600">
                                        余额 {a.coins}
                                      </span>
                                    </>
                                  ) : (
                                    <span className="min-w-0 truncate text-amber-600">
                                      #{a.index + 1} {a.error || 'Cookie 无效'}
                                    </span>
                                  )}
                                </div>
                              ))}
                            </div>
                          )}
                        </div>
                      </>
                    )}
                  </>
                ) : (
                  <div className="px-4 py-4 text-[14px] text-[var(--mute)]">暂未支持</div>
                )}
              </div>
            </div>

            {/* 统一模板 · 网络与连接 */}
            <div>
              <div className="ios-group-title">网络与连接</div>
              <div className="ios-group">
                {connectionFields.length > 0 ? (
                  connectionFields.map((f, i) => renderField(f, i))
                ) : (
                  <InfoRow label="接口域名" value="使用平台内置地址" />
                )}
              </div>
            </div>

            {/* 连通性 */}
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
