'use client'

import { cn } from '@/lib/utils'

/**
 * iOS 风格开关（自绘，禁原生 input）。
 *
 * 传 `label` 时渲染成整行可点行（左侧标题 + 右侧开关）；
 * 不传时只渲染开关本体，供卡片行内联使用。
 */
export function SwToggle({
  checked,
  onChange,
  label,
  ariaLabel,
  disabled,
  className,
}: {
  checked: boolean
  onChange: (next: boolean) => void
  label?: React.ReactNode
  ariaLabel?: string
  disabled?: boolean
  className?: string
}) {
  const track = (
    <span
      className={cn(
        'relative block h-[31px] w-[51px] shrink-0 rounded-full transition-colors duration-200',
        checked ? 'bg-[#34c759]' : 'bg-[#dcdce2]',
      )}
    >
      <span
        className={cn(
          'absolute top-[2px] h-[27px] w-[27px] rounded-full bg-white shadow-[0_2px_5px_rgba(0,0,0,0.18)] transition-all duration-200',
          checked ? 'left-[22px]' : 'left-[2px]',
        )}
      />
    </span>
  )

  if (label === undefined) {
    return (
      <button
        type="button"
        role="switch"
        aria-checked={checked}
        aria-label={ariaLabel}
        disabled={disabled}
        onClick={() => onChange(!checked)}
        className={cn('shrink-0 disabled:opacity-40', className)}
      >
        {track}
      </button>
    )
  }

  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={cn(
        'flex min-h-[52px] w-full items-center gap-3 px-4 text-left disabled:opacity-50',
        className,
      )}
    >
      <span className="min-w-0 flex-1 text-[16px] text-[var(--ink)]">{label}</span>
      {track}
    </button>
  )
}
