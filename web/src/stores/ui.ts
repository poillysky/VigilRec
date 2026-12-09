// 全局交互服务：确认框 + Toast（红线：禁止原生 confirm/alert）。
//
// 采用 girlscam 的单例队列 + 响应式状态，由 `<ToastLayer>` / `<ConfirmModal>`
// 两个宿主组件渲染。任何地方（store、组件、路由守卫）都能 `await ui.confirmModal()`
// 或 `ui.toast()`，不用层层透传 props。
//
// 为了兼容 VigilRec 旧调用点，同时提供两套签名：
//   - girlscam 风格：`ui.toast(msg, kind)` / `ui.confirmModal({title, message})`
//   - VigilRec 风格：`ui.toast({message, kind})` / `ui.confirm({...})` / `ui.ok/err/warn`

import { reactive, readonly } from 'vue'

export type ToastKind = 'info' | 'ok' | 'warn' | 'err' | 'success' | 'error'

export interface ConfirmOptions {
  title?: string
  message: string
  confirmText?: string
  cancelText?: string
  /** 只读提示：隐藏「取消」，只留一个确认按钮。 */
  hideCancel?: boolean
  /** 危险操作：确认按钮用红色。 */
  danger?: boolean
}

export interface ToastOptions {
  message: string
  kind?: ToastKind
  /** 毫秒；0 表示不自动消失。 */
  duration?: number
}

interface PendingConfirm extends ConfirmOptions {
  id: number
  resolve: (ok: boolean) => void
}

export interface ToastItem {
  id: number
  message: string
  kind: ToastKind
}

interface UiState {
  confirm: PendingConfirm | null
  toasts: ToastItem[]
}

const state = reactive<UiState>({ confirm: null, toasts: [] })
let seq = 0

export const uiState = readonly(state)

/** 弹确认框，返回用户是否点了确认。 */
function confirmModal(opts: ConfirmOptions): Promise<boolean> {
  return new Promise<boolean>((resolve) => {
    seq += 1
    state.confirm = { ...opts, id: seq, resolve }
  })
}

/** 关闭当前确认框。 */
function resolveConfirm(ok: boolean): void {
  const cur = state.confirm
  if (!cur) return
  state.confirm = null
  cur.resolve(ok)
}

function toast(a: string | ToastOptions, b?: ToastKind): number {
  seq += 1
  const id = seq
  const opts: ToastOptions = typeof a === 'string' ? { message: a, kind: b ?? 'info' } : a
  state.toasts.push({ id, message: opts.message, kind: opts.kind ?? 'info' })
  const duration = opts.duration ?? 3200
  if (duration > 0) setTimeout(() => dismissToast(id), duration)
  return id
}

function dismissToast(id: number): void {
  const idx = state.toasts.findIndex((t) => t.id === id)
  if (idx !== -1) state.toasts.splice(idx, 1)
}

export const ui = {
  confirm: confirmModal,
  confirmModal,
  settleConfirm: (_id: number, ok: boolean) => resolveConfirm(ok),
  resolveConfirm,
  toast,
  dismissToast,
  ok: (message: string) => toast({ message, kind: 'ok' }),
  warn: (message: string) => toast({ message, kind: 'warn' }),
  err: (message: string) => toast({ message, kind: 'err', duration: 5000 }),
}

/** 把后端错误转成人话（保留 `code` 便于排查）。 */
export function describeError(e: unknown): string {
  if (e && typeof e === 'object' && 'message' in e) {
    const err = e as { message: string; code?: string }
    return err.code ? `${err.message}（${err.code}）` : err.message
  }
  return String(e)
}
