<!-- 文件夹选择器：给「存储根目录」这类字段挑真实目录。
     数据源是 `/api/fs/list`（后端 PathGuard 白名单内的根与子目录），
     支持输入路径回车跳转、上一级、点文件夹逐层进入。 -->
<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api } from '../api/client'
import type { DirEntry } from '../api/types'
import { describeError } from '../stores/ui'

const props = defineProps<{
  /** 初始目录；空串 = 默认根。 */
  initial: string
  platformLabel: string
}>()

const emit = defineEmits<{
  close: []
  pick: [path: string]
}>()

const path = ref('')
const entries = ref<DirEntry[]>([])
const parent = ref<string | null>(null)
const busy = ref(false)
const error = ref('')

async function load(p: string): Promise<void> {
  busy.value = true
  error.value = ''
  try {
    const l = await api.fsList(p)
    path.value = l.path
    parent.value = l.parent
    entries.value = l.entries.filter((e) => e.is_dir)
  } catch (e) {
    error.value = describeError(e)
  } finally {
    busy.value = false
  }
}

onMounted(async () => {
  const init = props.initial.trim()
  if (init) {
    await load(init)
    return
  }
  // 未配置时从媒体根开始（staging 的上一级），直接看到实际文件夹。
  await load('.')
  if (parent.value) await load(parent.value)
})
</script>

<template>
  <Teleport to="body">
    <!-- 弹层由父级 v-if 控制挂载，Transition 只负责入场淡入。 -->
    <transition name="fade">
      <!-- eslint-disable-next-line vue/require-toggle-inside-transition -->
      <div
        class="fixed inset-0 z-[100] flex items-center justify-center bg-slate-900/40 backdrop-blur-[2px] px-4"
        @click.self="emit('close')"
      >
        <div
          class="bg-white rounded-2xl shadow-2xl ring-1 ring-slate-900/5 w-full max-w-xl max-h-[82vh] flex flex-col overflow-hidden"
          role="dialog"
          aria-modal="true"
        >
          <div class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2 shrink-0">
            <span class="w-2 h-2 rounded-full bg-blue-500"></span>
            <span class="text-base font-semibold text-slate-800">选择存储根目录</span>
            <span class="text-[11px] px-1.5 py-0.5 rounded bg-slate-100 text-slate-500">
              {{ platformLabel }}
            </span>
            <button
              type="button"
              class="ml-auto w-7 h-7 shrink-0 flex items-center justify-center rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors text-lg leading-none"
              @click="emit('close')"
            >
              ×
            </button>
          </div>

          <div class="px-4 pt-3 flex items-center gap-2 shrink-0">
            <input
              v-model="path"
              class="flex-1 min-w-0 px-3 py-2 border border-slate-300 rounded-lg text-sm focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
              placeholder="输入目录绝对路径，回车跳转"
              @keyup.enter="load(path)"
            />
            <button
              type="button"
              class="px-3 py-2 rounded-lg border border-slate-200 text-xs text-slate-600 hover:bg-slate-50 shrink-0"
              :disabled="busy"
              @click="load(path)"
            >
              刷新
            </button>
          </div>

          <p v-if="error" class="px-4 pt-2 text-[11px] text-red-600 break-all shrink-0">
            {{ error }}
          </p>

          <div class="mx-4 mt-3 mb-4 rounded-xl border border-slate-200/80 overflow-auto flex-1 min-h-0">
            <button
              v-if="parent"
              type="button"
              class="w-full flex items-center gap-2 px-3 py-2.5 text-left border-b border-slate-100 text-slate-500 hover:bg-slate-50"
              @click="load(parent)"
            >
              <span class="text-xs">↰</span>
              <span class="text-xs">上一级</span>
            </button>
            <button
              v-for="e in entries"
              :key="e.path"
              type="button"
              class="w-full flex items-center gap-2 px-3 py-2.5 text-left border-b border-slate-100 last:border-0 hover:bg-slate-50"
              @click="load(e.path)"
            >
              <svg viewBox="0 0 24 24" class="w-4 h-4 shrink-0 text-blue-500" fill="currentColor">
                <path d="M3 6a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6z" />
              </svg>
              <span class="text-xs text-slate-700 truncate flex-1">{{ e.name }}</span>
              <span class="text-slate-300 text-sm shrink-0">›</span>
            </button>
            <p v-if="!entries.length && !busy" class="px-3 py-6 text-center text-xs text-slate-400">
              该目录下没有子文件夹
            </p>
          </div>

          <div class="px-5 py-3 border-t border-slate-100 bg-slate-50/40 flex items-center gap-2 shrink-0">
            <button
              type="button"
              class="px-3 py-2 rounded-lg border border-slate-200 text-xs text-slate-600 hover:bg-slate-100"
              @click="emit('pick', '')"
            >
              使用全局（留空）
            </button>
            <button
              type="button"
              class="ml-auto px-3 py-2 rounded-lg border border-slate-200 text-xs text-slate-600 hover:bg-slate-100"
              @click="emit('close')"
            >
              取消
            </button>
            <button
              type="button"
              class="px-4 py-2 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700"
              @click="emit('pick', path)"
            >
              选择此文件夹
            </button>
          </div>
        </div>
      </div>
    </transition>
  </Teleport>
</template>
