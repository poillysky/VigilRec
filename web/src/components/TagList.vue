<script setup lang="ts">
import { ref, watch } from 'vue'

// 可增删的字符串标签列表（如代理平台、通知事件类型）。
const props = defineProps<{ modelValue: string[]; placeholder?: string }>()
const emit = defineEmits<{ 'update:modelValue': [v: string[]] }>()

const list = ref<string[]>([...(props.modelValue || [])])
const draft = ref('')

watch(() => props.modelValue, v => { list.value = [...(v || [])] }, { deep: true })

function flush() { emit('update:modelValue', [...list.value]) }
function add() {
  const v = draft.value.trim()
  if (!v || list.value.includes(v)) { draft.value = ''; return }
  list.value.push(v); draft.value = ''; flush()
}
function remove(i: number) { list.value.splice(i, 1); flush() }
</script>

<template>
  <div>
    <div class="flex flex-wrap gap-1.5 mb-2">
      <span v-for="(t, i) in list" :key="t"
        class="inline-flex items-center gap-1 px-2 py-1 rounded-md bg-slate-100 text-slate-600 text-xs">
        {{ t }}
        <button type="button" @click="remove(i)" class="text-slate-500 hover:text-red-500 leading-none">×</button>
      </span>
      <span v-if="!list.length" class="text-xs text-slate-400">（空）</span>
    </div>
    <div class="flex gap-2">
      <input v-model="draft" :placeholder="placeholder || '添加…'" @keydown.enter.prevent="add"
        class="flex-1 px-2.5 py-1.5 border border-slate-300 rounded-md text-sm focus:outline-none focus:ring-2 focus:ring-blue-200" />
      <button type="button" @click="add"
        class="px-3 py-1.5 rounded-md border border-slate-300 text-slate-600 text-sm hover:bg-slate-50">添加</button>
    </div>
  </div>
</template>
