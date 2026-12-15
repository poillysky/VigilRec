'use client'

import { useCallback, useEffect, useRef, useState, type CSSProperties } from 'react'
import { createPortal } from 'react-dom'
import { Check, ChevronDown } from 'lucide-react'
import { cn } from '@/lib/utils'

interface SelectOption {
  value: string
  label: string
  /** 可选的次要说明（如「未配置凭据」） */
  hint?: string
}

const MENU_GAP = 8
const MENU_MIN_W = 220
const MENU_MAX_H = 320
const MENU_CHROME = 8
const MENU_ITEM_H = 44
const EDGE = 8

type Anchor = { left: number; width: number; top?: number; bottom?: number }

function resolveMenuRoot(): HTMLElement | null {
  if (typeof document === 'undefined') return null
  // 挂到 app-content：避开 tab-track 的 transform（否则 fixed 会以它为参照系）
  return (document.querySelector('.app-content') as HTMLElement | null) || document.body
}

/**
 * 自绘下拉（项目禁用原生表单控件外观）。
 *
 * 点按钮在**按钮正下方**展开浮层（空间不够时向上翻），而不是跳居中弹窗；
 * 因此滚动任意容器、窗口尺寸变化、点空白处都会收起。
 */
export function SelectField({
  value,
  options,
  placeholder = '请选择',
  title,
  disabled,
  onChange,
  className,
  style,
}: {
  value: string
  options: SelectOption[]
  placeholder?: string
  title?: string
  disabled?: boolean
  onChange: (value: string) => void
  className?: string
  style?: CSSProperties
}) {
  const [open, setOpen] = useState(false)
  const [anchor, setAnchor] = useState<Anchor | null>(null)
  const [root, setRoot] = useState<HTMLElement | null>(null)
  const btnRef = useRef<HTMLButtonElement>(null)
  const menuRef = useRef<HTMLDivElement>(null)
  /** 最近一次关闭的时间戳：真机上点遮罩关闭后，同一次触摸的 click 会落到按钮上，需防重开 */
  const closedAt = useRef(0)
  const current = options.find((o) => o.value === value)

  const reposition = useCallback(() => {
    const el = btnRef.current
    if (!el) return
    const r = el.getBoundingClientRect()
    const width = Math.max(r.width, MENU_MIN_W)
    const left = Math.min(Math.max(EDGE, r.left), window.innerWidth - width - EDGE)
    const estimated = Math.min(MENU_MAX_H, options.length * MENU_ITEM_H + MENU_CHROME)
    const below = window.innerHeight - r.bottom
    const openUp = below < estimated + MENU_GAP && r.top > below
    setAnchor(
      openUp
        ? { left, width, bottom: window.innerHeight - r.top + MENU_GAP }
        : { left, width, top: r.bottom + MENU_GAP },
    )
  }, [options.length])

  const close = useCallback(() => {
    closedAt.current = performance.now()
    setOpen(false)
  }, [])

  /** 打开前先量按钮位置：此时按钮已在 DOM 中，无需靠 effect 回填 */
  const toggleMenu = useCallback(() => {
    if (open) {
      close()
      return
    }
    // 真机：点遮罩关闭后同一次触摸的 click 会落到按钮上，短时间内不再重新打开
    if (performance.now() - closedAt.current < 300) return
    reposition()
    setRoot(resolveMenuRoot())
    setOpen(true)
  }, [open, reposition, close])

  useEffect(() => {
    if (!open) return
    const onScroll = (e: Event) => {
      // 菜单内部滚动不关闭
      if (menuRef.current && e.target instanceof Node && menuRef.current.contains(e.target)) return
      close()
    }
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') close()
    }
    window.addEventListener('resize', close)
    window.addEventListener('orientationchange', close)
    document.addEventListener('scroll', onScroll, true)
    document.addEventListener('keydown', onKey)
    return () => {
      window.removeEventListener('resize', close)
      window.removeEventListener('orientationchange', close)
      document.removeEventListener('scroll', onScroll, true)
      document.removeEventListener('keydown', onKey)
    }
  }, [open, close])

  // 打开时把当前选中项滚进可视区
  useEffect(() => {
    if (!open) return
    const active = menuRef.current?.querySelector('[data-active="1"]') as HTMLElement | null
    active?.scrollIntoView({ block: 'nearest' })
  }, [open])

  const menu =
    open && anchor ? (
      <>
        <div className="select-menu__scrim" onPointerDown={close} />
        <div
          ref={menuRef}
          className={cn('select-menu', anchor.bottom !== undefined && 'select-menu--up')}
          role="listbox"
          aria-label={title}
          style={{
            left: anchor.left,
            width: anchor.width,
            top: anchor.top,
            bottom: anchor.bottom,
            maxHeight: MENU_MAX_H,
          }}
        >
          {options.map((o) => {
            const active = o.value === value
            return (
              <button
                key={o.value}
                type="button"
                role="option"
                aria-selected={active}
                data-active={active ? '1' : undefined}
                className={cn('select-menu__item', active && 'select-menu__item--active')}
                onClick={() => {
                  onChange(o.value)
                  setOpen(false)
                }}
              >
                <span className="min-w-0 flex-1 truncate text-[16px] text-[var(--ink)]">{o.label}</span>
                {o.hint ? (
                  <span className="shrink-0 rounded-full bg-[var(--ios-fill)] px-2 py-0.5 text-[12px] leading-4 text-[var(--mute)]">
                    {o.hint}
                  </span>
                ) : null}
                <span className="flex w-5 shrink-0 items-center justify-center">
                  {active ? <Check size={18} strokeWidth={2.4} className="text-[var(--login-blue)]" /> : null}
                </span>
              </button>
            )
          })}
        </div>
      </>
    ) : null

  return (
    <>
      <button
        ref={btnRef}
        type="button"
        disabled={disabled}
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-label={title}
        onClick={toggleMenu}
        style={style}
        className={cn(
          'flex min-h-[44px] w-full items-center gap-2 rounded-[10px] bg-[var(--ios-fill)] px-3 text-left text-[16px] text-[var(--ink)] disabled:opacity-50',
          className,
        )}
      >
        <span className={cn('min-w-0 flex-1 truncate', !current && 'text-[var(--mute)]')}>
          {current ? current.label : placeholder}
        </span>
        <ChevronDown
          size={18}
          className={cn('shrink-0 opacity-45 transition-transform', open && 'rotate-180')}
        />
      </button>

      {root && menu ? createPortal(menu, root) : null}
    </>
  )
}
