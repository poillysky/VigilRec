<script setup lang="ts">
// 自绘开关，替代原生 checkbox（红线：禁止原生表单控件）。
withDefaults(
  defineProps<{
    modelValue: boolean
    disabled?: boolean
    label?: string
    size?: 'sm' | 'md'
  }>(),
  { disabled: false, label: '', size: 'md' },
)
const emit = defineEmits<{ 'update:modelValue': [v: boolean] }>()

function toggle(v: boolean): void {
  emit('update:modelValue', !v)
}
function onKey(e: KeyboardEvent, v: boolean): void {
  if (e.key === ' ' || e.key === 'Enter') {
    e.preventDefault()
    toggle(v)
  }
}
</script>

<template>
  <button
    type="button"
    :disabled="disabled"
    :aria-checked="modelValue"
    :aria-label="label || undefined"
    role="switch"
    class="inline-flex items-center gap-2 select-none"
    :class="disabled ? 'opacity-50 cursor-not-allowed' : 'cursor-pointer'"
    @click="toggle(modelValue)"
    @keydown="onKey($event, modelValue)"
  >
    <span
      class="rounded-full transition-colors relative shrink-0"
      :class="[size === 'sm' ? 'w-8 h-5' : 'w-10 h-6', modelValue ? 'bg-blue-600' : 'bg-slate-300']"
    >
      <span
        class="absolute bg-white rounded-full shadow transition-transform"
        :class="[
          size === 'sm' ? 'top-0.5 left-0.5 w-4 h-4' : 'top-0.5 left-0.5 w-5 h-5',
          modelValue ? (size === 'sm' ? 'translate-x-3' : 'translate-x-4') : '',
        ]"
      />
    </span>
    <span v-if="label || $slots.default" class="text-xs font-medium">
      <slot>{{ label }}</slot>
    </span>
  </button>
</template>
