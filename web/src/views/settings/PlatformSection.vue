<!-- 平台管理（E-01）：按分类列出平台卡片，点击打开平台配置弹窗。 -->
<script setup lang="ts">
import { useAppStore } from '../../stores/app'
import type { Platform } from '../../api/types'

interface Group {
  key: string
  title: string
  dot: string
  grad: string
  items: Platform[]
}

defineProps<{
  sec: string
  groups: Group[]
  credBadge: (p: Platform) => { text: string; cls: string }
  platformIcon: (id: string) => string
  isFullBleed: (id: string) => boolean
  iconWidth: (id: string, square: string) => string
}>()
const emit = defineEmits<{ open: [p: Platform] }>()

const store = useAppStore()
</script>

<template>
<div v-show="sec === 'platform'" data-sec="platform" class="card overflow-hidden">
  <div class="card-head px-5 py-3 flex items-center gap-2">
    <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">PLATFORM</span>
    <span class="text-sm font-semibold text-slate-700">平台管理</span>
  </div>
  <div class="px-5 py-4 flex flex-col gap-5">
    <div v-for="grp in groups" :key="grp.key">
      <div class="flex items-center gap-2 mb-2.5">
        <span class="w-1.5 h-1.5 rounded-full" :class="grp.dot"></span>
        <span class="text-sm font-semibold text-slate-700">{{ grp.title }}</span>
        <span class="text-xs text-slate-400">{{ grp.items.length }} 个</span>
      </div>
      <div class="grid grid-cols-2 md:grid-cols-4 gap-2">
        <button
          v-for="p in grp.items"
          :key="p.id"
          type="button"
          class="group text-left rounded-xl border border-slate-200/90 bg-white px-2.5 py-2 flex items-center gap-2 transition-all hover:border-indigo-300 hover:shadow-[0_6px_20px_-10px_rgba(79,70,229,0.35)] hover:-translate-y-px"
          @click="emit('open', p)"
        >
          <div
            class="h-8 rounded-[9px] flex items-center justify-center shrink-0"
            :class="[
              iconWidth(p.id, 'w-8'),
              isFullBleed(p.id)
                ? 'overflow-hidden'
                : platformIcon(p.id)
                  ? ''
                  : 'ring-1 ring-white/40 text-white text-xs font-bold bg-gradient-to-br shadow-[0_2px_6px_-2px_rgba(15,23,42,0.3)]',
              platformIcon(p.id) ? '' : grp.grad,
            ]"
          >
            <img
              v-if="platformIcon(p.id)"
              :src="platformIcon(p.id)"
              alt=""
              class="w-full h-full rounded-[9px]"
              :class="isFullBleed(p.id) ? 'object-cover' : 'object-contain'"
            />
            <template v-else>{{ (p.name || p.id).slice(0, 1) }}</template>
          </div>
          <div class="flex-1 min-w-0">
            <div class="flex items-center gap-1.5 min-w-0">
              <span
                class="w-1.5 h-1.5 rounded-full shrink-0"
                :class="p.enabled ? 'bg-emerald-500 shadow-[0_0_0_2.5px_rgba(16,185,129,0.16)]' : 'bg-slate-300'"
              ></span>
              <span class="text-[13px] font-semibold text-slate-800 truncate">{{ p.name || p.id }}</span>
            </div>
            <div class="mt-0.5 flex items-center gap-1 flex-wrap">
              <span
                v-for="proto in (p.protocols || [])"
                :key="proto"
                class="text-[9px] leading-none px-1.5 py-[2px] rounded bg-slate-100 text-slate-500 font-medium tracking-wide uppercase"
              >{{ proto }}</span>
            </div>
            <div class="mt-1 flex items-center gap-1.5 flex-wrap">
              <span
                class="text-[10px] px-1.5 py-[1px] rounded-full font-medium"
                :class="credBadge(p).cls"
              >
                {{ credBadge(p).text }}
              </span>
              <span class="text-[10px] px-1.5 py-[1px] rounded-full bg-slate-100 text-slate-500 font-medium">
                {{ p.use_proxy ? '走代理' : '直连' }}
              </span>
            </div>
          </div>
          <span class="text-slate-300 group-hover:text-indigo-400 text-base shrink-0 transition-colors">›</span>
        </button>
      </div>
      <div v-if="!grp.items.length" class="text-xs text-slate-300 py-2 pl-4">（暂无）</div>
    </div>
    <div v-if="!store.platforms.length" class="py-8 text-center text-slate-400 text-sm">加载中…</div>
  </div>
</div>

</template>
