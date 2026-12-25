export function InfoRow({
  label,
  value,
  title,
  tone,
  suffix,
}: {
  label: string
  value: string
  title?: string
  /** 值的语义配色：`ok` 绿色（如已登录/连通），缺省保持弱化灰。 */
  tone?: 'ok'
  /** 值后追加的次要状态文案（如「未开通会员」），弱化灰显示。 */
  suffix?: string
}) {
  return (
    <div className="flex min-h-[48px] items-center gap-3 px-4">
      <span className="min-w-0 flex-1 text-[15px] text-[var(--ink)]">{label}</span>
      <span
        className="min-w-0 max-w-[62%] truncate text-right text-[14px]"
        title={title ?? (suffix ? `${value} · ${suffix}` : value)}
      >
        <span className={tone === 'ok' ? 'text-emerald-600' : 'text-[var(--mute)]'}>
          {value}
        </span>
        {suffix ? <span className="text-[var(--mute)]"> · {suffix}</span> : null}
      </span>
    </div>
  )
}
