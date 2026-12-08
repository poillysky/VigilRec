<script setup lang="ts">
// 一行配置字段：左侧标题，右侧控件插槽。
//
// 布局刻意做成「标题左、控件右」的固定两列：配置页有 37 行字段，标题宽度
// 随文字长短变化会让右侧控件边缘参差，扫读时无法纵向对齐。左侧 `flex-1`
// 吃满剩余宽度，右侧固定 `w-[300px]`，所有行的控件左边缘落在同一条竖线上。
//
// `hint` prop 保留但不再渲染：老大要求「副标题描述都删了」。留着是因为
// 它出现在调用处就是「这里原本有解释」，以后要恢复直接传即可，不必改组件。
withDefaults(defineProps<{ label: string; hint?: string; wide?: boolean; auto?: boolean }>(), {
  hint: '',
  wide: false,
  auto: false,
})
</script>

<template>
  <div
    class="flex items-center gap-4 py-2.5 border-b border-slate-100 last:border-0"
    :class="wide ? 'flex-col items-stretch md:flex-row md:items-center' : ''"
  >
    <div class="flex-1 min-w-0">
      <div class="text-[13px] font-medium text-slate-700 truncate">{{ label }}</div>
    </div>
    <div class="shrink-0 flex justify-end" :class="auto ? 'w-auto max-w-full' : (wide ? 'w-full md:w-[300px]' : 'w-[300px]')">
      <slot />
    </div>
  </div>
</template>
