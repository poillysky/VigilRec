import type { Directive } from 'vue'

// 文本输入框宽度跟着内容走：配置模板、路径这类长文本在固定 300px 列里会被
// 截断，看不清全貌。用 canvas 按输入框自身的字体量文本宽度，再补上内边距与
// 边框，比 `size` 属性（按字符数估算）精确，也不依赖 `field-sizing` 的浏览器支持。
//
// 宽度上限交给调用处的 `max-w-full`：空间不够时收缩并允许框内滚动，
// 而不是把整行布局撑破。

const MIN_WIDTH = 120

type Ctx = CanvasRenderingContext2D | null

function resize(el: HTMLInputElement) {
  const ctx: Ctx = (resize as unknown as { ctx?: Ctx }).ctx
    ?? ((resize as unknown as { ctx?: Ctx }).ctx = document.createElement('canvas').getContext('2d'))
  if (!ctx) return
  const style = getComputedStyle(el)
  ctx.font = style.font
  const text = el.value || el.placeholder || ''
  const padding = parseFloat(style.paddingLeft) + parseFloat(style.paddingRight)
  const border = parseFloat(style.borderLeftWidth) + parseFloat(style.borderRightWidth)
  el.style.width = `${Math.max(MIN_WIDTH, Math.ceil(ctx.measureText(text).width + padding + border + 2))}px`
}

type WithHandler = HTMLInputElement & { _autoWidth?: () => void }

export const vAutoWidth: Directive<HTMLInputElement> = {
  mounted(el) {
    const input = el as WithHandler
    input._autoWidth = () => resize(input)
    resize(input)
    input.addEventListener('input', input._autoWidth)
  },
  updated(el) {
    resize(el)
  },
  unmounted(el) {
    const input = el as WithHandler
    if (input._autoWidth) input.removeEventListener('input', input._autoWidth)
  },
}
