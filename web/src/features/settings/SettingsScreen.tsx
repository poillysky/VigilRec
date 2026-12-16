'use client'

import { useCallback, useEffect, useState } from 'react'
import {
  BellRing,
  Check,
  ChevronRight,
  HardDrive,
  KeyRound,
  ListOrdered,
  LogOut,
  MonitorCog,
  Moon,
  Palette,
  Radio,
  ShieldCheck,
  Sun,
  Trash2,
  Wifi,
} from 'lucide-react'
import { api } from '@/lib/api/client'
import type { ProxyStatus } from '@/lib/api/types'
import { useAppStore } from '@/lib/stores/app'
import { useAuth } from '@/providers/AuthProvider'
import { AppCenterModal } from '@/components/ui/AppCenterModal'
import { AppPush } from '@/components/ui/AppPush'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { usePanelAction } from '@/hooks/usePanelAction'
import { getThemeMode, setThemeMode, subscribeTheme, type ThemeMode } from '@/lib/theme'
import { useSyncExternalStore } from 'react'
import type { TabRoute } from '@/shell'
import { makeHref } from '@/shell/nav/urlNav'
import { usePageHistory, useTabLocation, useTabUrlSync } from '@/shell/nav/useTabHistory'
import { cn } from '@/lib/utils'
import { ConfigFields } from './ConfigFields'
import { ArchiveSection, PipelineSection, RecordSection, SystemSection } from './sections'
import { PlatformEditor, PlatformSection, ProxyPanel } from './PlatformSection'
import { AlertSection, CacheSection } from './AlertCacheSection'
import { RelaySection } from './RelaySection'
import { TopologyDetail, TopologySection } from './TopologySection'
import type { PlatformCategoryKey } from '@/lib/platformMeta'

const SETTINGS_TAB: TabRoute = '/settings'
const SETTINGS_ROOT_HREF = makeHref(SETTINGS_TAB)

type SectionId =
  | 'overview'
  | 'topology'
  | 'platform'
  | 'record'
  | 'archive'
  | 'relay'
  | 'pipeline'
  | 'network'
  | 'system'
  | 'alert'
  | 'cache'
  | 'appearance'
  | 'account'

type Stack =
  | { kind: 'hub' }
  | { kind: 'section'; id: SectionId }
  | { kind: 'platform'; id: string }
  | { kind: 'topology'; id: string }

const SECTIONS: Array<{ id: SectionId; label: string; icon: typeof Radio }> = [
  { id: 'account', label: '账号', icon: LogOut },
  { id: 'appearance', label: '外观', icon: Palette },
  { id: 'overview', label: '系统概览', icon: HardDrive },
  { id: 'topology', label: '运行拓扑', icon: Radio },
  { id: 'platform', label: '平台管理', icon: KeyRound },
  { id: 'record', label: '取流协议', icon: MonitorCog },
  { id: 'archive', label: '切分与归档', icon: ListOrdered },
  { id: 'pipeline', label: '后处理管道', icon: Radio },
  { id: 'network', label: '网络与代理', icon: Wifi },
  { id: 'relay', label: '直播转发', icon: Radio },
  { id: 'system', label: '系统与观测', icon: MonitorCog },
  { id: 'alert', label: '告警', icon: BellRing },
  { id: 'cache', label: '缓存清理', icon: Trash2 },
]

export function SettingsScreen() {
  const [stack, setStack] = useState<Stack>({ kind: 'hub' })
  const [platformCategory, setPlatformCategory] = useState<PlatformCategoryKey>('domestic')
  const href =
    stack.kind === 'hub'
      ? SETTINGS_ROOT_HREF
      : stack.kind === 'platform'
        ? makeHref(SETTINGS_TAB, ['platform', stack.id])
        : stack.kind === 'topology'
          ? makeHref(SETTINGS_TAB, ['topology', stack.id])
          : makeHref(SETTINGS_TAB, [stack.id])

  useTabUrlSync(SETTINGS_TAB, href)
  useTabLocation(SETTINGS_TAB, (route) => {
    const [head, sub] = route.segments
    if (!head) {
      setStack({ kind: 'hub' })
      return
    }
    if (head === 'platform' && sub) {
      setStack({ kind: 'platform', id: sub })
      return
    }
    if (head === 'topology' && sub) {
      setStack({ kind: 'topology', id: sub })
      return
    }
    if (SECTIONS.some((s) => s.id === head)) {
      setStack({ kind: 'section', id: head as SectionId })
      return
    }
    setStack({ kind: 'hub' })
  })
  const history = usePageHistory(SETTINGS_TAB, SETTINGS_ROOT_HREF, () => setStack({ kind: 'hub' }))

  function open(id: SectionId): void {
    setStack({ kind: 'section', id })
    history.push(makeHref(SETTINGS_TAB, [id]))
  }

  function openPlatform(id: string): void {
    setStack({ kind: 'platform', id })
    history.push(makeHref(SETTINGS_TAB, ['platform', id]))
  }

  function openTopology(id: string): void {
    setStack({ kind: 'topology', id })
    history.push(makeHref(SETTINGS_TAB, ['topology', id]))
  }

  if (stack.kind === 'platform') {
    return <PlatformEditor platformId={stack.id} onBack={() => history.back()} />
  }

  if (stack.kind === 'topology') {
    return (
      <AppPush title="运行拓扑" onBack={() => history.back()} scrollMode="top" bodyClassName="settings-push-body">
        <TopologyDetail id={stack.id} />
      </AppPush>
    )
  }

  if (stack.kind === 'section') {
    const meta = SECTIONS.find((s) => s.id === stack.id)
    return (
      <AppPush title={meta?.label ?? '设置'} onBack={() => history.back()} scrollMode="top" bodyClassName="settings-push-body">
        {stack.id === 'overview' && <OverviewSection />}
        {stack.id === 'topology' && <TopologySection onOpen={openTopology} />}
        {stack.id === 'platform' && (
          <PlatformSection onOpen={openPlatform} category={platformCategory} onCategoryChange={setPlatformCategory} />
        )}
        {stack.id === 'record' && <RecordSection />}
        {stack.id === 'archive' && <ArchiveSection />}
        {stack.id === 'relay' && <RelaySection />}
        {stack.id === 'pipeline' && <PipelineSection />}
        {stack.id === 'network' && <NetworkSection />}
        {stack.id === 'system' && <SystemSection />}
        {stack.id === 'alert' && <AlertSection />}
        {stack.id === 'cache' && <CacheSection />}
        {stack.id === 'appearance' && <AppearanceSection />}
        {stack.id === 'account' && <AccountSection />}
      </AppPush>
    )
  }

  return (
    <div className="app-hub">
      <header className="app-page-head">
        <div className="app-page-head__side" />
        <h1 className="app-page-title">系统设置</h1>
        <div className="app-page-head__side app-page-head__side--right" />
      </header>

      <div className="app-hub__scroll">
        <div className="ios-group">
          {SECTIONS.map((s, i) => {
            const Icon = s.icon
            return (
              <button
                key={s.id}
                type="button"
                onClick={() => open(s.id)}
                className={cn(
                  'flex min-h-[56px] w-full items-center gap-3 px-4 text-left active:bg-[var(--ios-fill)]',
                  i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]',
                )}
              >
                <span className="flex h-[24px] w-[24px] shrink-0 items-center justify-center text-[var(--ink)]">
                  <Icon size={21} strokeWidth={1.8} />
                </span>
                <span className="min-w-0 flex-1 truncate text-[16px] text-[var(--ink)]">{s.label}</span>
                <ChevronRight size={16} className="shrink-0 text-[var(--mute)]" />
              </button>
            )
          })}
        </div>
      </div>
    </div>
  )
}

/* ───────────────────────────────────────────────────────────── 概览 ── */

function OverviewSection() {
  const [info, setInfo] = useState<Awaited<ReturnType<typeof api.info>> | null>(null)
  const disk = useAppStore((s) => s.disk)
  const sys = useAppStore((s) => s.sys)
  const stats = useAppStore((s) => s.stats)
  const rooms = useAppStore((s) => s.rooms)
  const sseState = useAppStore((s) => s.sseState)

  const recording = rooms.filter((r) => r.runtime?.state === 'Recording').length
  const live = rooms.filter((r) => r.runtime?.live_status === 'live').length
  const important = rooms.filter((r) => r.important).length
  const totalFree = disk.reduce((sum, d) => sum + (d.free ?? 0), 0)
  const uptimeSec = stats?.uptime ?? (info ? Math.floor(info.uptime_ms / 1000) : 0)

  useEffect(() => {
    void api
      .info()
      .then(setInfo)
      .catch(() => undefined)
  }, [])

  return (
    <div className="flex flex-col gap-5 pb-8 pt-2">
      <Group title="磁盘">
        {disk.length === 0 ? (
          <div className="px-4 py-4 text-[14px] text-[var(--mute)]">暂无磁盘数据</div>
        ) : (
          disk.map((d, i) => {
            const total = d.total ?? 0
            const free = d.free ?? 0
            const pct =
              d.used_pct !== undefined
                ? Math.round(d.used_pct)
                : total > 0
                  ? Math.round(((total - free) / total) * 100)
                  : 0
            const roleLabel = d.role === 'staging' ? '暂存' : d.role === 'archive' ? '归档' : d.role
            const roleTint =
              d.role === 'staging'
                ? 'bg-sky-500/15 text-sky-600'
                : d.role === 'archive'
                  ? 'bg-teal-500/15 text-teal-600'
                  : 'bg-[var(--ios-fill)] text-[var(--mute)]'
            return (
              <div
                key={`${d.path}-${d.role}`}
                className={cn('px-4 py-3', i > 0 && 'shadow-[inset_0_0.5px_0_0_var(--hairline)]')}
              >
                <div className="flex items-center gap-2">
                  <span
                    className={cn(
                      'shrink-0 rounded-full px-1.5 py-[1px] text-[10px] font-medium',
                      roleTint,
                    )}
                  >
                    {roleLabel}
                  </span>
                  <span className="min-w-0 flex-1 truncate text-[13px] text-[var(--ink)]">{d.path}</span>
                  <span
                    className={cn(
                      'shrink-0 text-[13px] font-semibold tabular-nums',
                      pct >= 90 ? 'text-red-500' : pct >= 75 ? 'text-amber-600' : 'text-[var(--ink)]',
                    )}
                  >
                    {pct}%
                  </span>
                </div>
                <div className="mt-2 h-1.5 overflow-hidden rounded-full bg-[var(--ios-fill)]">
                  <div
                    className={cn(
                      'h-full',
                      pct >= 90 ? 'bg-red-500' : pct >= 75 ? 'bg-amber-500' : 'bg-emerald-500',
                    )}
                    style={{ width: `${Math.min(pct, 100)}%` }}
                  />
                </div>
                <div className="mt-1.5 flex justify-between text-[11px] text-[var(--mute)]">
                  <span>可用 {fmtBytes(free)}</span>
                  <span>共 {fmtBytes(total)}</span>
                </div>
                {d.low && <div className="mt-1 text-[11px] text-red-500">低水位告警</div>}
              </div>
            )
          })
        )}
      </Group>

      <div>
        <div className="ios-group-title">运行指标</div>
        <div className="grid grid-cols-3 gap-2.5">
          <StatTile label="房间总数" value={rooms.length} />
          <StatTile label="正在录制" value={recording} tone="blue" />
          <StatTile label="在播" value={live} tone="emerald" />
        </div>
        <div className="mt-2.5 grid grid-cols-2 gap-2.5">
          <StatTile
            label="剩余空间"
            value={disk.length ? fmtBytes(totalFree) : '—'}
            tone={sys?.disk_low ? 'bad' : undefined}
          />
          <StatTile label="运行时长" value={fmtUptime(uptimeSec)} />
        </div>
      </div>

      {stats && (
        <div>
          <div className="ios-group-title">录制累计</div>
          <div className="grid grid-cols-3 gap-2.5">
            <StatTile label="录制总数" value={stats.recordings.total} />
            <StatTile label="成功" value={stats.recordings.finished} tone="emerald" />
            <StatTile label="失败房间" value={stats.rooms.failed} tone={stats.rooms.failed ? 'bad' : undefined} />
            <StatTile label="累计大小" value={fmtBytes(stats.recordings.total_size)} />
            <StatTile label="累计时长" value={fmtUptime(stats.recordings.total_duration)} />
            <StatTile label="重要房间" value={important} tone="amber" />
          </div>
        </div>
      )}

      {info && (
        <Group title="版本">
          <Row label="版本" value={`${info.version}${info.build ? ` (${info.build})` : ''}`} />
          <Divider />
          <Row label="运行平台" value={`${info.os}/${info.arch}`} />
          <Divider />
          <Row label="API 版本" value={info.api_version} />
        </Group>
      )}

      <Group title="状态">
        <Row
          label="实时连接"
          value={
            sseState === 'open'
              ? '正常'
              : sseState === 'retrying'
                ? '重连中'
                : sseState === 'closed'
                  ? '已断开'
                  : '连接中'
          }
          tone={sseState === 'open' ? 'ok' : sseState === 'closed' ? 'bad' : 'warn'}
        />
        {stats && (
          <>
            <Divider />
            <Row label="累计会话" value={`${stats.sessions.total}`} />
            <Divider />
            <Row label="活跃会话" value={`${stats.sessions.active}`} />
            <Divider />
            <Row
              label="缺口分片"
              value={`${stats.recordings.total_gaps}`}
              tone={stats.recordings.total_gaps ? 'warn' : undefined}
            />
          </>
        )}
        {sys && (
          <>
            <Divider />
            <Row label="并发上限" value={`${sys.max_concurrent}`} />
            <Divider />
            <Row label="磁盘告警" value={sys.disk_low ? '水位偏低' : '正常'} tone={sys.disk_low ? 'bad' : 'ok'} />
            <Divider />
            <Row label="告警渠道" value={sys.alert_enabled ? '已启用' : '未配置'} tone={sys.alert_enabled ? 'ok' : 'warn'} />
          </>
        )}
      </Group>
    </div>
  )
}

/* ───────────────────────────────────────────────────────── 网络代理 ── */

const NETWORK_TABS = [
  { key: 'base', label: '基础' },
  { key: 'exit', label: '出口配置' },
] as const

type NetworkTabKey = (typeof NETWORK_TABS)[number]['key']

function NetworkSection() {
  const { run, busy } = usePanelAction()
  const { toast } = useOverlay()
  const [status, setStatus] = useState<ProxyStatus | null>(null)
  const [tab, setTab] = useState<NetworkTabKey>('base')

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
  }, [load])

  async function testProxy(): Promise<void> {
    const legs = status?.legs ?? []
    if (!legs.length) return
    await run(
      '测试失败',
      async () => {
        const lines: string[] = []
        let allOk = true
        for (const leg of legs) {
          const r = await api.proxyTest(leg.leg)
          if (!r.ok) allOk = false
          lines.push(
            r.ok
              ? `${leg.leg} ✓ ${r.latency_ms}ms · ${r.exit_ip ?? '—'}${r.exit_loc ? ` (${r.exit_loc})` : ''}`
              : `${leg.leg} ✗ ${r.failure || r.error || '失败'}${r.hint ? ` · ${r.hint}` : ''}`,
          )
        }
        toast(lines.join('；'), allOk ? 'success' : 'error')
      },
      (e) => toast((e as Error).message, 'error'),
    )
  }

  return (
    <div className="flex flex-col gap-5 pb-8 pt-2">
      <div className="seg">
        {NETWORK_TABS.map((t) => (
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

      {tab === 'base' && (
        <ConfigFields
          fields={[
            {
              path: 'net.browser_profile',
              label: '浏览器指纹',
              kind: 'select',
              options: [
                { value: 'chrome', label: 'Chrome' },
                { value: 'safari', label: 'Safari' },
                { value: 'firefox', label: 'Firefox' },
              ],
            },
            { path: 'net.proxies.api', label: 'API 代理', kind: 'text', placeholder: 'http://user:pass@host:port', wide: true },
            {
              path: 'net.proxy_fallback',
              label: '代理全灭时',
              kind: 'select',
              options: [
                { value: 'direct', label: '直连兜底' },
                { value: 'fail', label: '直接报错' },
              ],
            },
          ]}
        />
      )}

      {tab === 'exit' && (
        <div className="rounded-[12px] bg-[var(--ios-cell)] p-3">
          <ProxyPanel />
        </div>
      )}

      <button
        type="button"
        disabled={busy}
        onClick={() => void testProxy()}
        className="h-12 w-full rounded-[12px] bg-white text-[16px] font-semibold text-[var(--brand)] active:opacity-70 disabled:opacity-50"
      >
        {busy ? '测试中…' : '测试代理连接'}
      </button>
    </div>
  )
}

/* ───────────────────────────────────────────────────────────── 外观 ── */

function AppearanceSection() {
  const mode = useSyncExternalStore(subscribeTheme, getThemeMode, () => 'light' as ThemeMode)
  const options: Array<{ value: ThemeMode; label: string; icon: typeof Sun }> = [
    { value: 'light', label: '浅色', icon: Sun },
    { value: 'dark', label: '深色', icon: Moon },
    { value: 'system', label: '跟随系统', icon: Palette },
  ]

  return (
    <div className="flex flex-col gap-5 pb-8 pt-2">
      <div>
        <div className="ios-group-title">主题</div>
        <div className="flex flex-col gap-2.5">
          {options.map((o) => {
            const Icon = o.icon
            const active = mode === o.value
            return (
              <button
                key={o.value}
                type="button"
                aria-pressed={active}
                onClick={() => setThemeMode(o.value)}
                className={cn(
                  'flex w-full flex-col items-center gap-2 rounded-[16px] border-2 bg-[var(--ios-cell)] p-2.5 transition-colors active:opacity-70',
                  active ? 'border-[var(--brand)]' : 'border-transparent shadow-[var(--shadow-card)]',
                )}
              >
                <ThemePreview mode={o.value} active={active} />
                <span
                  className={cn(
                    'flex flex-col items-center gap-1 text-[14px] font-medium',
                    active ? 'text-[var(--brand)]' : 'text-[var(--ink)]',
                  )}
                >
                  <Icon size={16} />
                  {o.label}
                </span>
              </button>
            )
          })}
        </div>
      </div>
    </div>
  )
}

function ThemePreview({ mode, active }: { mode: ThemeMode; active: boolean }) {
  const dark = mode === 'dark'
  return (
    <span
      className="relative block h-[72px] w-full overflow-hidden rounded-[10px]"
      style={{
        background:
          mode === 'system'
            ? 'linear-gradient(90deg,#f2f2f7 50%,#1c1c1e 50%)'
            : dark
              ? '#1c1c1e'
              : '#f2f2f7',
      }}
    >
      <span
        className="absolute left-2 right-2 top-2 h-4 rounded-[4px]"
        style={{ background: dark ? '#2c2c2e' : '#ffffff' }}
      />
      <span
        className="absolute bottom-2 left-2 right-2 h-[20px] rounded-[4px]"
        style={{ background: dark ? '#2c2c2e' : '#ffffff' }}
      />
      {active && (
        <span className="absolute right-1 top-1 flex h-4 w-4 items-center justify-center rounded-full bg-[var(--brand)] text-white">
          <Check size={10} strokeWidth={3} />
        </span>
      )}
    </span>
  )
}

/* ───────────────────────────────────────────────────────────── 账号 ── */

function AccountSection() {
  const { username, logout } = useAuth()
  const { toast } = useOverlay()
  const [u, setU] = useState(username)
  const [p, setP] = useState('')
  const [p2, setP2] = useState('')
  const [busy, setBusy] = useState(false)
  const [editing, setEditing] = useState(false)

  async function saveCreds(): Promise<void> {
    if (busy) return
    if (!u.trim()) {
      toast('请输入用户名', 'warn')
      return
    }
    if (p.length < 6 || !/[A-Za-z]/.test(p) || !/\d/.test(p)) {
      toast('密码至少 6 位，且同时含字母和数字', 'warn')
      return
    }
    if (p !== p2) {
      toast('两次输入的密码不一致', 'warn')
      return
    }
    setBusy(true)
    try {
      await api.authUpdateCredentials(u.trim(), p)
      // 后端会让旧会话全部失效，必须重新登录
      toast('凭据已更新，请重新登录', 'success')
      await logout()
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="flex flex-col gap-5 pb-8 pt-2">
      <div className="card flex items-center gap-4 p-4">
        <span className="flex h-16 w-16 shrink-0 items-center justify-center rounded-full bg-gradient-to-br from-[#5ac8fa] to-[var(--brand)] text-[24px] font-semibold text-white shadow-[0_8px_20px_rgba(0,122,255,0.3)]">
          {(username || 'V').slice(0, 1).toUpperCase()}
        </span>
        <div className="flex min-w-0 flex-1 flex-col items-start gap-1">
          <span className="max-w-full truncate text-[20px] font-semibold tracking-[-0.02em] text-[var(--ink)]">
            {username || '未设置用户名'}
          </span>
          <span className="inline-flex items-center gap-1 rounded-full bg-[rgba(0,122,255,0.1)] px-2 py-0.5 text-[11px] font-medium text-[var(--brand)]">
            <ShieldCheck size={11} />
            管理员
          </span>
        </div>
      </div>

      <div>
        <div className="ios-group-title">账号安全</div>
        <div className="ios-group">
          <button
            type="button"
            onClick={() => setEditing(true)}
            className="flex min-h-[52px] w-full items-center gap-3 px-4 text-left active:bg-[var(--ios-fill)]"
          >
            <span className="flex h-[30px] w-[30px] shrink-0 items-center justify-center rounded-[8px] bg-[rgba(0,122,255,0.1)] text-[var(--brand)]">
              <KeyRound size={17} />
            </span>
            <span className="min-w-0 flex-1 text-[16px] text-[var(--ink)]">修改密码</span>
            <ChevronRight size={18} className="shrink-0 text-[var(--mute)]" />
          </button>
        </div>
      </div>

      <div className="ios-group">
        <button
          type="button"
          className="flex min-h-[52px] w-full items-center justify-center gap-1.5 px-4 text-[16px] font-medium text-[#ff3b30] active:bg-[var(--ios-fill)]"
          onClick={() =>
            void logout()
              .then(() => toast('已退出', 'success'))
              .catch((e) => toast((e as Error).message, 'error'))
          }
        >
          <LogOut size={17} />
          退出登录
        </button>
      </div>

      <AppCenterModal
        open={editing}
        title="修改用户名 / 密码"
        onClose={() => {
          if (!busy) setEditing(false)
        }}
        footer={
          <div className="flex gap-2">
            <button
              type="button"
              disabled={busy}
              onClick={() => setEditing(false)}
              className="h-11 flex-1 rounded-[10px] bg-[var(--ios-fill)] text-[16px] font-medium text-[var(--ink)] disabled:opacity-50"
            >
              取消
            </button>
            <button
              type="button"
              disabled={busy}
              onClick={() => void saveCreds()}
              className="h-11 flex-1 rounded-[10px] bg-[var(--brand)] text-[16px] font-semibold text-white disabled:opacity-50"
            >
              {busy ? '保存中…' : '保存并重新登录'}
            </button>
          </div>
        }
      >
        <div className="flex flex-col gap-3">
          <div className="ios-group-title">修改用户名 / 密码</div>
          <div className="ios-group">
            <label className="flex min-h-[48px] items-center gap-3 px-4">
              <span className="w-[64px] shrink-0 text-[14px] text-[var(--mute)]">用户名</span>
              <input
                value={u}
                onChange={(e) => setU(e.target.value)}
                placeholder="当前用户名"
                autoCapitalize="none"
                autoCorrect="off"
                spellCheck={false}
                className="min-w-0 flex-1 !bg-transparent py-3 text-[16px] text-[var(--ink)] outline-none"
              />
            </label>
            <Divider />
            <label className="flex min-h-[48px] items-center gap-3 px-4">
              <span className="w-[64px] shrink-0 text-[14px] text-[var(--mute)]">新密码</span>
              <input
                type="password"
                value={p}
                onChange={(e) => setP(e.target.value)}
                placeholder="至少 6 位，含字母和数字"
                autoComplete="new-password"
                className="min-w-0 flex-1 !bg-transparent py-3 text-[16px] text-[var(--ink)] outline-none"
              />
            </label>
            <Divider />
            <label className="flex min-h-[48px] items-center gap-3 px-4">
              <span className="w-[64px] shrink-0 text-[14px] text-[var(--mute)]">确认</span>
              <input
                type="password"
                value={p2}
                onChange={(e) => setP2(e.target.value)}
                placeholder="再输一次新密码"
                autoComplete="new-password"
                className="min-w-0 flex-1 !bg-transparent py-3 text-[16px] text-[var(--ink)] outline-none"
              />
            </label>
          </div>
          <p className="px-1 text-[12px] text-[var(--mute)]">
            修改后旧登录会话全部失效，需用新凭据重新登录。
          </p>
        </div>
      </AppCenterModal>
    </div>
  )
}

/* ─────────────────────────────────────────────────────────── 小部件 ── */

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

function StatTile({
  label,
  value,
  tone = 'default',
}: {
  label: string
  value: number | string
  tone?: 'default' | 'blue' | 'emerald' | 'amber' | 'bad'
}) {
  const color =
    tone === 'blue'
      ? 'text-[var(--brand)]'
      : tone === 'emerald'
        ? 'text-emerald-600'
        : tone === 'amber'
          ? 'text-amber-600'
          : tone === 'bad'
            ? 'text-red-500'
            : 'text-[var(--ink)]'
  const size = String(value).length > 5 ? 'text-[17px]' : 'text-[22px]'
  const dot =
    tone === 'blue'
      ? 'bg-[var(--brand)]'
      : tone === 'emerald'
        ? 'bg-emerald-500'
        : tone === 'amber'
          ? 'bg-amber-500'
          : tone === 'bad'
            ? 'bg-red-500'
            : 'bg-[var(--hairline)]'
  return (
    <div className="card flex flex-col items-center justify-center gap-1 py-3">
      <span className={cn('font-semibold leading-none tabular-nums tracking-[-0.02em]', size, color)}>
        {value}
      </span>
      <span className="flex items-center gap-1 text-[12px] text-[var(--mute)]">
        <span className={cn('h-1 w-1 shrink-0 rounded-full', dot)} />
        {label}
      </span>
    </div>
  )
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
      ? 'bg-emerald-500/15 text-emerald-600'
      : tone === 'warn'
        ? 'bg-amber-500/15 text-amber-600'
        : tone === 'bad'
          ? 'bg-red-500/15 text-red-500'
          : 'text-[var(--ink)]'
  return (
    <div className="flex items-center gap-3 px-4 py-3">
      <span className="min-w-0 flex-1 truncate text-[15px] text-[var(--ink)]">{label}</span>
      <span
        className={cn(
          'shrink-0 font-medium',
          tone ? 'rounded-full px-2 py-0.5 text-[13px]' : 'text-[15px]',
          color,
        )}
      >
        {value}
      </span>
    </div>
  )
}

function fmtBytes(n: number): string {
  const gb = n / 1024 ** 3
  if (gb >= 1) return `${gb.toFixed(0)} GB`
  return `${(n / 1024 ** 2).toFixed(0)} MB`
}

function fmtUptime(sec: number): string {
  const s = Math.max(0, Math.round(sec))
  if (s < 60) return `${s} 秒`
  const m = Math.floor(s / 60)
  if (m < 60) return `${m} 分钟`
  const h = Math.floor(m / 60)
  if (h < 24) return `${h} 小时 ${m % 60} 分`
  return `${Math.floor(h / 24)} 天 ${h % 24} 小时`
}
