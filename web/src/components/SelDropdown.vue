<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue'

// 自绘下拉选择，替代原生 <select>（红线：禁止原生表单控件）。
//
// 菜单用 `position: fixed` + 按钮 `getBoundingClientRect()` 坐标渲染，避免被
// 祖先的 `overflow-hidden/auto` 裁剪——系统设置页的卡片与滚动容器会剪掉
// 绝对定位菜单，导致「下拉看不全」。
//
// 选项能力沿用 VigilRec 契约：`hint`（右侧说明）、`disabled`、`size`。
export interface Opt {
  value: string
  label: string
  hint?: string
  disabled?: boolean
}
// 兼容旧命名。
export type DropdownOption = Opt

const props = withDefaults(
  defineProps<{
    modelValue: string
    options: Opt[]
    placeholder?: string
    disabled?: boolean
    size?: 'xs' | 'sm' | 'md'
    class?: string
  }>(),
  { placeholder: '请选择', disabled: false, size: 'md', class: '' },
)

const emit = defineEmits<{ 'update:modelValue': [v: string] }>()

const open = ref(false)
const root = ref<HTMLElement | null>(null)
const menuStyle = ref<Record<string, string>>({})
const activeIndex = ref(-1)

const current = computed(() => props.options.find((o) => o.value === props.modelValue) ?? null)
const label = computed(() => current.value?.label ?? props.placeholder)

function positionMenu(): void {
  const el = root.value
  if (!el) return
  const r = el.getBoundingClientRect()
  const spaceBelow = window.innerHeight - r.bottom
  const rowH = props.size === 'xs' ? 28 : props.size === 'sm' ? 34 : 40
  const estHeight = Math.min(props.options.length * rowH + 12, 288)
  const openUp = spaceBelow < estHeight + 8 && r.top > spaceBelow
  // 宽度按内容自适应，按钮宽度只作为下限。
  //
  // 原先写死 `width = 按钮宽度`：带 `hint` 的选项（如「常规域 / 不启用成人策略」）
  // 一行放不下，`shrink-0` 的 hint 撑出容器后被 `overflow-auto` 直接裁掉，
  // 看上去就是「下拉框样式异常、文字缺一半」。窄按钮 + 长说明是常态，
  // 不能要求调用方去估宽度。
  const maxW = Math.min(360, window.innerWidth - 16)
  const style: Record<string, string> = {
    minWidth: `${Math.ceil(r.width)}px`,
    width: 'max-content',
    maxWidth: `${Math.max(Math.ceil(r.width), maxW)}px`,
  }
  style.top = openUp ? `${r.top - estHeight - 4}px` : `${r.bottom + 4}px`
  // 右侧放不下就改成右对齐按钮右缘、向左展开；只 clamp 左侧会把菜单顶出屏幕。
  if (r.left + maxW > window.innerWidth - 8) {
    style.right = `${Math.max(8, Math.ceil(window.innerWidth - r.right))}px`
  } else {
    style.left = `${Math.ceil(r.left)}px`
  }
  menuStyle.value = style
}

function toggle(): void {
  if (props.disabled) return
  open.value = !open.value
  if (open.value) {
    activeIndex.value = props.options.findIndex((o) => o.value === props.modelValue)
    void nextTick(positionMenu)
    window.addEventListener('scroll', positionMenu, true)
    window.addEventListener('resize', positionMenu)
  } else {
    removeWin()
  }
}

function pick(o: Opt): void {
  if (o.disabled) return
  emit('update:modelValue', o.value)
  open.value = false
  removeWin()
}

function removeWin(): void {
  window.removeEventListener('scroll', positionMenu, true)
  window.removeEventListener('resize', positionMenu)
}

function onDoc(e: MouseEvent): void {
  if (root.value && !root.value.contains(e.target as Node)) {
    open.value = false
    removeWin()
  }
}

function move(delta: number): void {
  if (!props.options.length) return
  let i = activeIndex.value
  for (let n = 0; n < props.options.length; n += 1) {
    i = (i + delta + props.options.length) % props.options.length
    if (!props.options[i]?.disabled) break
  }
  activeIndex.value = i
}

function onKey(e: KeyboardEvent): void {
  if (props.disabled) return
  if (!open.value && (e.key === 'Enter' || e.key === ' ' || e.key === 'ArrowDown')) {
    e.preventDefault()
    toggle()
    return
  }
  if (!open.value) return
  if (e.key === 'Escape') {
    open.value = false
    removeWin()
  } else if (e.key === 'ArrowDown') {
    e.preventDefault()
    move(1)
  } else if (e.key === 'ArrowUp') {
    e.preventDefault()
    move(-1)
  } else if (e.key === 'Enter' || e.key === ' ') {
    e.preventDefault()
    const o = props.options[activeIndex.value]
    if (o) pick(o)
  }
}

watch(
  () => props.disabled,
  (v) => {
    if (v && open.value) {
      open.value = false
      removeWin()
    }
  },
)

onMounted(() => document.addEventListener('mousedown', onDoc))
onUnmounted(() => {
  document.removeEventListener('mousedown', onDoc)
  removeWin()
})
</script>

<template>
  <div ref="root" class="relative" :class="props.class">
    <button
      type="button"
      class="w-full flex items-center justify-between gap-2 bg-white border border-slate-300 rounded-lg transition-colors hover:border-slate-400 focus:outline-none focus:ring-2 focus:ring-blue-200 disabled:opacity-50 disabled:cursor-not-allowed"
      :class="size === 'xs' ? 'px-2 py-1 text-[11px]' : size === 'sm' ? 'px-2.5 py-1.5 text-sm' : 'px-3 py-2 text-sm'"
      :disabled="disabled"
      @click="toggle"
      @keydown="onKey"
    >
      <span class="truncate" :class="current ? 'text-slate-800' : 'text-slate-500'">{{ label }}</span>
      <span class="text-slate-500 text-xs transition-transform shrink-0" :class="open ? 'rotate-180' : ''">
        ▾
      </span>
    </button>
    <transition name="dd">
      <div
        v-if="open"
        :style="menuStyle"
        class="fixed z-[9999] bg-white border border-slate-200 rounded-lg shadow-lg p-1.5 max-h-72 overflow-auto flex flex-col gap-0.5"
      >
        <div
          v-for="(o, i) in options"
          :key="o.value"
          class="px-3 py-2 text-sm rounded-md leading-tight flex items-center gap-2 transition-colors"
          :class="[
            size === 'xs' ? 'px-2 py-1.5 text-[11px]' : '',
            o.disabled
              ? 'text-slate-400 cursor-not-allowed'
              : 'cursor-pointer',
            o.value === modelValue && !o.disabled ? 'bg-blue-50 text-blue-600 font-medium' : '',
            !o.disabled && o.value !== modelValue ? 'text-slate-700 hover:bg-slate-100' : '',
            i === activeIndex && open ? 'ring-1 ring-blue-200' : '',
          ]"
          @click="pick(o)"
        >
          <span class="flex-1 truncate">{{ o.label }}</span>
          <!-- hint 允许收缩换行：宽度已被 maxWidth 卡住时，宁可说明折两行，
               也不要它撑破菜单再被 overflow 裁掉。 -->
          <span v-if="o.hint" class="text-[11px] text-slate-500 shrink text-right">{{ o.hint }}</span>
        </div>
        <div v-if="!options.length" class="px-3 py-2 text-sm text-slate-500">无可选项</div>
      </div>
    </transition>
  </div>
</template>

<style scoped>
.dd-enter-from,
.dd-leave-to {
  opacity: 0;
  transform: translateY(-4px);
}
.dd-enter-active,
.dd-leave-active {
  transition: all 0.15s;
}
</style>
