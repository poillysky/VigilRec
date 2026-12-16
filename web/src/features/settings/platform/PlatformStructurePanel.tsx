'use client'

import { Fragment, useEffect, useState } from 'react'
import { api } from '@/lib/api/client'
import type {
  AddModel,
  Platform,
  SelectorOption,
  SelectorSpec,
} from '@/lib/api/types'
import { cn } from '@/lib/utils'
import { InfoRow } from './InfoRow'

const TONE_CLS: Record<string, string> = {
  amber: 'bg-amber-500 text-white',
  sky: 'bg-sky-500 text-white',
  violet: 'bg-violet-500 text-white',
  rose: 'bg-rose-500 text-white',
  emerald: 'bg-emerald-500 text-white',
  muted: 'bg-slate-400 text-white',
}

const STATUS_CLS: Record<string, string> = {
  green: 'bg-emerald-50 text-emerald-600',
  fuchsia: 'bg-fuchsia-50 text-fuchsia-600',
  orange: 'bg-orange-50 text-orange-600',
  amber: 'bg-amber-50 text-amber-600',
  indigo: 'bg-indigo-50 text-indigo-600',
  cyan: 'bg-cyan-50 text-cyan-600',
  red: 'bg-red-50 text-red-600',
  slate: 'bg-slate-100 text-slate-500',
}

const KIND_LABEL: Record<string, string> = {
  select: '下拉',
  cascade: '级联',
  tri_state: '三态',
}

function Rows({ rows }: { rows: Array<{ label: string; value: string; title?: string }> }) {
  return (
    <div className="ios-group">
      {rows.map((r, i) => (
        <Fragment key={r.label}>
          {i > 0 && <div className="mx-4 h-px bg-[var(--hairline)]" />}
          <InfoRow label={r.label} value={r.value} title={r.title} />
        </Fragment>
      ))}
    </div>
  )
}

function OptionChips({ options, empty }: { options: SelectorOption[]; empty: string }) {
  if (options.length === 0) {
    return <div className="px-4 py-3 text-[13px] text-[var(--mute)]">{empty}</div>
  }
  return (
    <div className="flex max-h-48 flex-wrap gap-1.5 overflow-y-auto px-4 py-3">
      {options.map((o) => (
        <span
          key={`${o.parent ?? ''}-${o.value}`}
          className="inline-flex max-w-full items-center gap-1 truncate rounded-full bg-[var(--ios-fill)] px-2 py-0.5 text-[12px] text-[var(--ink)]"
          title={o.hint ? `${o.label} · ${o.hint}` : o.label}
        >
          <span className="truncate">{o.label}</span>
          {o.hint && <span className="shrink-0 text-[10px] text-[var(--mute)]">{o.hint}</span>}
        </span>
      ))}
    </div>
  )
}

/** 级联维度拆成两级展示：父级（大分类/大洲）与子级（子分类/地区），不混在一起。 */
function CascadeOptions({
  spec,
  options,
  empty,
}: {
  spec: SelectorSpec
  options: SelectorOption[]
  empty: string
}) {
  const parents = options.filter((o) => !o.parent)
  const children = options.filter((o) => !!o.parent)
  return (
    <>
      <div className="px-4 pt-2.5 text-[12px] text-[var(--mute)]">
        {spec.group_label ?? '父级'}
      </div>
      <OptionChips options={parents} empty={empty} />
      <div className="px-4 pt-2.5 text-[12px] text-[var(--mute)]">{spec.label}</div>
      <OptionChips options={children} empty={empty} />
    </>
  )
}

/** 服务端动态选项不逐项拉取展示，只标注来源形态。 */
function DynamicNote() {
  return <div className="px-4 py-3 text-[13px] text-[var(--mute)]">动态下发</div>
}

/**
 * 「结构」页：只读展示该平台**真实**的结构与规则（不提供编辑）。
 *
 * 数据全部来自后端能力矩阵（fields / room_types / live_statuses / auth /
 * capabilities）与 add-model 描述，前端不硬编码平台名，也不复用「全局词表」
 * 冒充平台实际能力。
 */
export function PlatformStructurePanel({ platform }: { platform: Platform | null }) {
  const [model, setModel] = useState<AddModel | null>(null)
  const [modelErr, setModelErr] = useState(false)

  const platformId = platform?.id ?? ''

  useEffect(() => {
    if (!platformId) return
    let cancelled = false
    /* eslint-disable react-hooks/set-state-in-effect */
    setModel(null)
    setModelErr(false)
    /* eslint-enable react-hooks/set-state-in-effect */
    void api
      .getAddModel(platformId)
      .then((m) => {
        if (!cancelled) setModel(m)
      })
      .catch(() => {
        if (!cancelled) setModelErr(true)
      })
    return () => {
      cancelled = true
    }
  }, [platformId])

  if (!platform) {
    return (
      <div className="card px-4 py-8 text-center text-[14px] text-[var(--mute)]">平台不存在</div>
    )
  }

  const spec = model?.candidate ?? null
  const selectors: SelectorSpec[] = spec?.selectors ?? []
  const optionsOf = (s: SelectorSpec): SelectorOption[] =>
    s.options.type === 'static' ? s.options.options : []

  // 登录方式与凭据需求按字段 / 能力真实推导，避免出现「无需凭据却显示 Cookie 登录」
  const fieldKeys = new Set((platform.fields ?? []).map((f) => f.key))
  const hasAccount = fieldKeys.has('username') || fieldKeys.has('password')
  const hasCookie = fieldKeys.has('cookie')
  const accountLogin = platform.auth?.login ?? false
  const guestLogin = platform.auth?.guest ?? false
  const methods: string[] = []
  if (!platform.needs_credential && hasCookie) methods.push('免登录')
  if (hasAccount) {
    methods.push(accountLogin && guestLogin ? '账号登录 / 游客登录' : '账号登录')
  } else if (guestLogin) {
    methods.push(accountLogin ? '游客登录' : '仅游客登录')
  }
  if (hasCookie) {
    methods.push(platform.needs_credential && !hasAccount ? 'Cookie 登录' : 'Cookie 可选')
  }
  if (methods.length === 0) methods.push('免登录')

  const credentialNeed = platform.needs_credential
    ? hasAccount || hasCookie
      ? '必需'
      : '必需（游客身份）'
    : hasAccount || hasCookie
      ? '否（凭据可选）'
      : '否'

  const platformType =
    platform.kind === 'transport' ? '收流通道' : platform.aggregator ? '聚合平台' : '单平台'

  const infoRows = [
    { label: '平台类型', value: platformType },
    {
      label: '取流形态',
      value: platform.aggregator
        ? '多协议聚合（按子平台）'
        : platform.form_label || platform.form || '—',
    },
    { label: '取流协议', value: (platform.protocols ?? []).join(' / ') || '—' },
    { label: '凭据需求', value: credentialNeed },
    { label: '登录方式', value: methods.join(' / ') },
    {
      label: '在线列表',
      value: platform.capabilities?.room_list ? '支持（按下方筛选规则）' : '不支持（方式一输入解析）',
    },
    {
      label: '列表搜索',
      value: platform.capabilities?.candidate_search
        ? '支持（候选列表按关键词搜索）'
        : platform.capabilities?.room_list
          ? '不支持（候选列表仅本地过滤）'
          : '不支持（无在线列表，方式一按输入解析）',
    },
  ]

  const statuses = platform.live_statuses ?? []

  return (
    <div className="flex flex-col gap-4">
      <div>
        <div className="ios-group-title">平台信息</div>
        <Rows rows={infoRows} />
      </div>

      <div>
        <div className="ios-group-title">房间类型</div>
        <div className="ios-group">
          {platform.room_types && platform.room_types.length > 0 ? (
            <div className="flex flex-wrap gap-2 px-4 py-3">
              {platform.room_types.map((t) => (
                <span
                  key={t.value}
                  className={cn(
                    'rounded-full px-2 py-0.5 text-[12px] font-medium',
                    TONE_CLS[t.tone] ?? TONE_CLS.muted,
                  )}
                >
                  {t.label}
                </span>
              ))}
            </div>
          ) : (
            <InfoRow label="房型分级" value="该平台无房型分级（按直播状态区分）" />
          )}
        </div>
      </div>

      <div>
        <div className="ios-group-title">直播状态</div>
        <div className="ios-group">
          {statuses.length > 0 ? (
            <div className="flex flex-wrap gap-1.5 px-4 py-3">
              {statuses.map((s) => (
                <span
                  key={s.value}
                  className={cn(
                    'rounded-full px-2 py-0.5 text-[12px]',
                    STATUS_CLS[s.color] ?? STATUS_CLS.slate,
                  )}
                  title={`${s.label} (${s.value})`}
                >
                  {s.label}
                </span>
              ))}
            </div>
          ) : (
            <InfoRow label="直播状态" value="该平台不做直播状态判定（仅收流通道）" />
          )}
        </div>
      </div>

      <div>
        <div className="ios-group-title">筛选规则</div>
        <div className="ios-group">
          {modelErr ? (
            <InfoRow label="规则" value="读取失败" />
          ) : !model ? (
            <InfoRow label="规则" value="读取中…" />
          ) : spec ? (
            <>
              <InfoRow
                label="服务端搜索"
                value={spec.search ? '支持（跨页回溯 + 本地过滤）' : '不支持'}
              />
              <div className="mx-4 h-px bg-[var(--hairline)]" />
              <InfoRow
                label="分页方式"
                value={spec.paging === 'offset' ? 'offset 分页（next_offset）' : '一次返回全量'}
              />
              {selectors.map((s) => (
                <Fragment key={s.key}>
                  <div className="mx-4 h-px bg-[var(--hairline)]" />
                  {s.options.type === 'dynamic' ? (
                    s.kind === 'cascade' ? (
                      <>
                        <div className="px-4 pt-2.5 text-[12px] text-[var(--mute)]">
                          {s.group_label ?? '父级'}
                        </div>
                        <DynamicNote />
                        <div className="px-4 pt-2.5 text-[12px] text-[var(--mute)]">
                          {s.label}
                        </div>
                        <DynamicNote />
                      </>
                    ) : (
                      <>
                        <div className="flex items-center justify-between gap-2 px-4 pt-2.5 text-[12px] text-[var(--mute)]">
                          <span>
                            {s.label} · {KIND_LABEL[s.kind] ?? s.kind}
                          </span>
                          {s.hint && <span className="truncate">{s.hint}</span>}
                        </div>
                        <DynamicNote />
                      </>
                    )
                  ) : s.kind === 'cascade' ? (
                    <>
                      <CascadeOptions spec={s} options={optionsOf(s)} empty="无选项" />
                      {s.hint && (
                        <div className="px-4 pb-1 text-[11px] text-[var(--mute)]">{s.hint}</div>
                      )}
                    </>
                  ) : (
                    <>
                      <div className="flex items-center justify-between gap-2 px-4 pt-2.5 text-[12px] text-[var(--mute)]">
                        <span>
                          {s.label} · {KIND_LABEL[s.kind] ?? s.kind}
                        </span>
                        {s.hint && <span className="truncate">{s.hint}</span>}
                      </div>
                      <OptionChips options={optionsOf(s)} empty="无选项" />
                    </>
                  )}
                </Fragment>
              ))}
            </>
          ) : (
            <InfoRow label="筛选规则" value="无在线列表：方式一按输入逐条解析候选" />
          )}
        </div>
      </div>

      {platform.aggregator && selectors.some((s) => s.key === 'sub') && (
        <div>
          <div className="ios-group-title">子平台</div>
          <div className="ios-group">
            <InfoRow label="子平台" value="动态下发" />
          </div>
        </div>
      )}
    </div>
  )
}
