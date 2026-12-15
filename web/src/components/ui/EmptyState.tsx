'use client'

import type { ReactNode } from 'react'

type Art = 'tv' | 'folder' | 'logs' | 'search'

/** 浅色线稿插画（替代 emoji，风格对齐参考项目：细线条 + 浅蓝填充）。 */
function Art({ kind }: { kind: Art }) {
  const stroke = '#8EC5FF'
  const fill = '#BFDCFF'
  const common = { fill: 'none', stroke, strokeWidth: 2, strokeLinecap: 'round' as const, strokeLinejoin: 'round' as const }

  if (kind === 'folder') {
    return (
      <svg viewBox="0 0 96 96" className="h-[88px] w-[88px]" aria-hidden>
        <rect x="14" y="28" width="68" height="46" rx="8" {...common} />
        <path d="M14 40h68" {...common} />
        <path d="M26 22h16l6 6H26z" fill={fill} stroke={stroke} strokeWidth={2} strokeLinejoin="round" />
        <path d="M34 52h12M34 62h24" {...common} />
      </svg>
    )
  }
  if (kind === 'logs') {
    return (
      <svg viewBox="0 0 96 96" className="h-[88px] w-[88px]" aria-hidden>
        <rect x="22" y="16" width="52" height="64" rx="8" {...common} />
        <path d="M34 34h28M34 46h28M34 58h16" {...common} />
        <rect x="56" y="54" width="22" height="18" rx="5" fill={fill} stroke={stroke} strokeWidth={2} />
      </svg>
    )
  }
  if (kind === 'search') {
    return (
      <svg viewBox="0 0 96 96" className="h-[88px] w-[88px]" aria-hidden>
        <circle cx="44" cy="42" r="20" {...common} />
        <path d="M59 57l16 16" {...common} />
      </svg>
    )
  }
  return (
    <svg viewBox="0 0 96 96" className="h-[88px] w-[88px]" aria-hidden>
      <rect x="16" y="22" width="64" height="40" rx="8" {...common} />
      <path d="M40 70h16M48 62v8" {...common} />
      <rect x="50" y="42" width="20" height="26" rx="6" fill={fill} stroke={stroke} strokeWidth={2} />
      <circle cx="60" cy="50" r="3.5" fill="#fff" stroke={stroke} strokeWidth={1.8} />
      <path d="M30 38h10" {...common} />
    </svg>
  )
}

/**
 * 空状态：浅色线稿 + 一行主文案 + 一行说明 + 可选胶囊按钮。
 * 胶囊按钮对齐参考项目（白底、全圆、轻阴影）。
 */
export function EmptyState({
  art = 'tv',
  title,
  hint,
  action,
}: {
  art?: Art
  title: string
  hint?: string
  action?: ReactNode
}) {
  return (
    <div className="flex flex-col items-center px-6 pb-10 pt-12 text-center">
      <Art kind={art} />
      <p className="mt-4 text-[17px] font-semibold tracking-[-0.01em] text-[var(--ink)]">{title}</p>
      {hint ? (
        <p className="mt-1.5 max-w-[300px] text-[13px] leading-relaxed text-[var(--mute)]">{hint}</p>
      ) : null}
      {action ? <div className="mt-5 flex flex-col items-center gap-2.5">{action}</div> : null}
    </div>
  )
}
