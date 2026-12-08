<!-- 缓存管理弹窗。
     从设置页「运行状态」的「缓存」卡片点开：把原先分散的两类缓存
     （运行时 ML 样本/模型 + 封面图）合到一个弹窗里，逐项展示占用并分别清理。
     就绪数据与清理逻辑仍由父组件持有，这里只做展示与触发，避免两处各自查询。 -->
<script setup lang="ts">
import { computed } from 'vue'
import type { CacheStatus, CoverStat } from '../api/types'

const props = defineProps<{
  cache: CacheStatus | null
  covers: CoverStat | null
  cacheBusy: boolean
  coversBusy: boolean
}>()

/** 只展示盘上真实存在的缓存文件；未生成的由底部「模型 ✓/✗」表达。 */
const itemList = computed(() => (props.cache?.items ?? []).filter((i) => i.exists))

const emit = defineEmits<{
  close: []
  clearCache: []
  clearCover: []
}>()

function fmtBytes(n: number | undefined | null): string {
  if (n === undefined || n === null) return '—'
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB']
  let v = n
  let i = 0
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i += 1
  }
  return `${v.toFixed(i === 0 ? 0 : 1)} ${units[i]}`
}

/** 只取文件名，路径里的目录对用户没有意义。 */
function baseName(p: string): string {
  const idx = Math.max(p.lastIndexOf('/'), p.lastIndexOf('\\'))
  return idx >= 0 ? p.slice(idx + 1) : p
}

function onBackdrop(e: MouseEvent): void {
  if (e.target === e.currentTarget) emit('close')
}
</script>

<template>
  <Teleport to="body">
    <div
      class="fixed inset-0 z-[85] bg-slate-900/40 backdrop-blur-[2px] px-4 flex items-center justify-center"
      @click="onBackdrop"
    >
      <div
        class="bg-white rounded-2xl shadow-2xl ring-1 ring-slate-900/5 w-full max-w-lg max-h-[85vh] flex flex-col overflow-hidden"
      >
        <!-- 头 -->
        <div class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2">
          <span class="w-2 h-2 rounded-full bg-indigo-500"></span>
          <h3 class="text-base font-semibold text-slate-800">缓存</h3>
          <span class="text-[11px] text-slate-400">查看占用 · 按类清理</span>
          <button
            type="button"
            class="ml-auto w-7 h-7 shrink-0 flex items-center justify-center rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors text-lg leading-none"
            @click="emit('close')"
          >
            ×
          </button>
        </div>

        <!-- 内容 -->
        <div class="px-5 py-4 overflow-y-auto space-y-4">
          <!-- 运行时缓存：ML 样本 / 模型 + CDN 评分账 -->
          <section class="rounded-xl border border-slate-200/80 overflow-hidden">
            <div class="px-4 py-2.5 bg-slate-50/70 flex items-center gap-2">
              <span class="text-[12px] font-semibold text-slate-700">ML 样本与模型</span>
              <span class="text-[10px] text-slate-400">CDN 选路评分 + 开播规律</span>
              <span class="ml-auto text-[11px] text-slate-500 tabular-nums">
                {{ cache ? `${fmtBytes(cache.bytes)} · ${cache.files} 个文件` : '读取中…' }}
              </span>
            </div>
            <div class="px-4 py-2">
              <div v-if="cache && itemList.length" class="space-y-1">
                <div
                  v-for="it in itemList"
                  :key="it.path"
                  class="flex items-center gap-2 text-[11px]"
                >
                  <span class="truncate text-slate-600">
                    {{ baseName(it.path) }}
                  </span>
                  <span class="ml-auto tabular-nums text-slate-400 shrink-0">{{ fmtBytes(it.bytes) }}</span>
                </div>
              </div>
              <div v-else class="text-[11px] text-slate-400 py-1">暂无缓存文件</div>
              <div class="mt-1.5 flex items-center gap-3 text-[10px] text-slate-400">
                <span>CDN 选路样本 {{ cache?.cdn_samples ?? 0 }}</span>
                <span>开播规律样本 {{ cache?.schedule_samples ?? 0 }}</span>
                <span>{{ cache?.cdn_model ? 'CDN 模型 ✓' : 'CDN 模型 ✗' }}</span>
                <span>{{ cache?.schedule_model ? '规律模型 ✓' : '规律模型 ✗' }}</span>
              </div>
            </div>
            <div class="px-4 py-2 bg-slate-50/40 flex items-center gap-2">
              <span class="text-[10px] text-slate-400">删除只丢学习进度，不动录像与状态库</span>
              <button
                type="button"
                class="ml-auto text-[11px] px-2.5 py-1 rounded-md border border-slate-200 text-slate-600 hover:border-red-300 hover:text-red-600 disabled:opacity-50"
                :disabled="cacheBusy || !(cache?.files ?? 0)"
                @click="emit('clearCache')"
              >
                {{ cacheBusy ? '清理中…' : '清理' }}
              </button>
            </div>
          </section>

          <!-- 封面缓存 -->
          <section class="rounded-xl border border-slate-200/80 overflow-hidden">
            <div class="px-4 py-2.5 bg-slate-50/70 flex items-center gap-2">
              <span class="text-[12px] font-semibold text-slate-700">封面缓存</span>
              <span class="text-[10px] text-slate-400">各平台封面图</span>
              <span class="ml-auto text-[11px] text-slate-500 tabular-nums">
                {{ covers ? `${covers.files} 张 · ${fmtBytes(covers.bytes)}` : '读取中…' }}
              </span>
            </div>
            <div class="px-4 py-2 flex items-center gap-2">
              <span class="text-[10px] text-slate-400">删除后下次打开列表会重新向外站取一次</span>
              <button
                type="button"
                class="ml-auto text-[11px] px-2.5 py-1 rounded-md border border-slate-200 text-slate-600 hover:border-red-300 hover:text-red-600 disabled:opacity-50"
                :disabled="coversBusy || !(covers?.files ?? 0)"
                @click="emit('clearCover')"
              >
                {{ coversBusy ? '清空中…' : '清空' }}
              </button>
            </div>
          </section>
        </div>
      </div>
    </div>
  </Teleport>
</template>
