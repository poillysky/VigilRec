<script setup lang="ts">
import FieldRow from '../../components/FieldRow.vue'
import SelDropdown from '../../components/SelDropdown.vue'
import type { Platform } from '../../api/types'
import { useAppStore } from '../../stores/app'
import { useConfigForm } from './useConfigForm'

/** 平台/解密视图数据由页面计算后传入：这些分组依赖平台能力矩阵，
 *  只在设置页装配一次，避免组件各自重复推导。 */
interface CrackStep {
  t: string
  d?: string
}
interface BaoyuChild {
  code: string
  name: string
  route: string
  steps: CrackStep[]
}
interface DecryptGroup {
  key: string
  title: string
  dot: string
  grad: string
  items: Platform[]
}

defineProps<{
  sec: string
  decryptGroups: DecryptGroup[]
  transportList: Platform[]
  crackSteps: (p: Platform) => CrackStep[]
  baoyuChildren: BaoyuChild[]
  webrtcSteps: CrackStep[]
  audioModes: Array<{ value: string; label: string }>
  platformIcon: (id: string) => string
  isFullBleed: (id: string) => boolean
  iconWidth: (id: string, square: string) => string
  signTesting: boolean
  signTestResult: string
}>()
const emit = defineEmits<{ sign: [] }>()

const store = useAppStore()
const { str, setField } = useConfigForm()
</script>

<template>
<div v-show="sec === 'decrypt'" data-sec="decrypt" class="card border overflow-hidden">
  <div class="card-head px-5 py-3 flex items-center gap-2">
    <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-fuchsia-600 text-white">DECRYPT</span>
    <span class="text-sm font-semibold text-slate-700">直播平台解密</span>
  </div>
  <div class="px-5 py-4 flex flex-col gap-5">
    <div v-for="grp in decryptGroups" :key="grp.key">
      <div class="flex items-center gap-2 mb-2.5">
        <span class="w-1.5 h-1.5 rounded-full" :class="grp.dot"></span>
        <span class="text-sm font-semibold text-slate-700">{{ grp.title }}</span>
        <span class="text-xs text-slate-400">{{ grp.items.length }} 个</span>
      </div>
      <div class="flex flex-col gap-2">
        <div
          v-for="p in grp.items"
          :key="p.id"
          class="rounded-xl border border-slate-200/90 bg-white overflow-hidden"
        >
          <!-- 平台头 -->
          <div class="px-3.5 py-2.5 flex items-center gap-2 flex-wrap border-b border-slate-100">
            <div
              class="h-7 rounded-lg flex items-center justify-center shrink-0 ring-1 ring-white/40"
              :class="[
                iconWidth(p.id, 'w-7'),
                isFullBleed(p.id)
                  ? 'overflow-hidden'
                  : platformIcon(p.id)
                    ? 'bg-white p-0.5'
                    : 'text-white text-[11px] font-bold bg-gradient-to-br',
                platformIcon(p.id) ? '' : grp.grad,
              ]"
            >
              <img
                v-if="platformIcon(p.id)"
                :src="platformIcon(p.id)"
                alt=""
                class="w-full h-full"
                :class="isFullBleed(p.id) ? 'object-cover' : 'object-contain'"
              />
              <template v-else>{{ (p.name || p.id).slice(0, 1) }}</template>
            </div>
            <span class="text-[13px] font-semibold text-slate-800">{{ p.name || p.id }}</span>
            <span class="text-[10px] px-1.5 py-[1px] rounded-full bg-slate-100 text-slate-600 font-medium">
              {{ p.form_label || p.form || '未声明' }}
            </span>
            <span
              v-if="p.needs_crypto_module"
              class="text-[10px] px-1.5 py-[1px] rounded-full bg-amber-50 text-amber-600 font-medium"
            >专用解密</span>
            <span
              v-else-if="p.needs_webrtc"
              class="text-[10px] px-1.5 py-[1px] rounded-full bg-violet-50 text-violet-600 font-medium"
            >RTP 解包</span>
            <span
              v-else-if="p.is_hls"
              class="text-[10px] px-1.5 py-[1px] rounded-full bg-cyan-50 text-cyan-600 font-medium"
            >标准分片</span>
            <span
              v-else
              class="text-[10px] px-1.5 py-[1px] rounded-full bg-slate-50 text-slate-500 font-medium"
            >直链下载</span>
            <span class="text-[10px] font-mono text-slate-400">{{ (p.protocols || []).join(' · ') }}</span>
            <span class="ml-auto text-[10px] text-slate-400 truncate max-w-[220px]" :title="p.reuses">
              {{ p.reuses || '—' }}
            </span>
          </div>
          <!-- 破解步骤（拓扑链路）；鲍鱼聚合平台按子平台细分 -->
          <div v-if="p.id === 'baoyu'" class="px-3.5 py-3 flex flex-col gap-2">
            <div class="flex items-center gap-1.5 text-[10px] text-slate-400">
              <span class="w-1.5 h-1.5 rounded-full bg-violet-400"></span>
              聚合平台，按 plat_id 分流到各子平台
            </div>
            <div
              v-for="c in baoyuChildren"
              :key="c.code"
              class="rounded-lg border border-slate-100 bg-slate-50/40 px-2.5 py-2"
            >
              <div class="flex items-center gap-2 flex-wrap">
                <span class="text-[11px] font-semibold text-slate-700">{{ c.name }}</span>
                <span class="text-[9px] font-mono px-1 py-[1px] rounded bg-white border border-slate-200 text-slate-400">
                  plat_id {{ c.code }}
                </span>
                <span class="text-[10px] text-slate-500">{{ c.route }}</span>
              </div>
              <div class="mt-1.5 flex items-stretch overflow-x-auto">
                <template v-for="(s, i) in c.steps" :key="i">
                  <div class="shrink-0 rounded-md border border-slate-100 bg-white px-2 py-1.5">
                    <div class="flex items-center gap-1.5 min-w-0">
                      <span class="w-3.5 h-3.5 rounded-full text-[8px] font-bold text-white flex items-center justify-center shrink-0 bg-violet-400">
                        {{ i + 1 }}
                      </span>
                      <span class="text-[10px] font-semibold text-slate-700 truncate">{{ s.t }}</span>
                    </div>
                  </div>
                  <div
                    v-if="i < c.steps.length - 1"
                    class="w-4 shrink-0 flex items-center justify-center text-slate-300 text-[10px]"
                  >→</div>
                </template>
              </div>
            </div>
          </div>
          <div v-else class="px-3.5 py-3 flex items-stretch overflow-x-auto">
            <template v-for="(s, i) in crackSteps(p)" :key="i">
              <div class="shrink-0 rounded-lg border border-slate-100 bg-slate-50/60 px-2.5 py-2">
                <div class="flex items-center gap-1.5 min-w-0">
                  <span
                    class="w-4 h-4 rounded-full text-[9px] font-bold text-white flex items-center justify-center shrink-0 bg-gradient-to-br"
                    :class="grp.grad"
                  >{{ i + 1 }}</span>
                  <span class="text-[11px] font-semibold text-slate-700 truncate">{{ s.t }}</span>
                </div>
              </div>
              <div
                v-if="i < crackSteps(p).length - 1"
                class="w-5 shrink-0 flex items-center justify-center text-slate-300 text-xs"
              >→</div>
            </template>
          </div>
        </div>
      </div>
    </div>

    <div v-if="!decryptGroups.length" class="py-10 text-center text-xs text-slate-400">
      {{ store.platforms.length ? '没有已登记的平台' : '加载中…' }}
    </div>
  </div>
</div>

<!-- 拉流参数：HLS / FLV / RTP 三张独立卡片 -->
<div v-show="sec === 'agora'" data-sec="agora" class="card border overflow-hidden">
  <div class="card-head px-5 py-3 flex items-center gap-2">
    <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-violet-600 text-white">RTC</span>
    <span class="text-sm font-semibold text-slate-700">Agora / WebRTC</span>
    <span class="ml-auto text-[11px] text-slate-400">SRTP 收流与音频处理</span>
  </div>
  <div class="px-5 py-4 flex flex-col gap-3">
    <!-- 收流链路拓扑：Agora 没有房间号概念，不放进 platformList，单独画在这里 -->
    <div class="rounded-xl border border-slate-200/90 bg-white overflow-hidden">
      <div class="px-3.5 py-2.5 flex items-center gap-2 flex-wrap border-b border-slate-100">
        <div class="w-7 h-7 rounded-lg flex items-center justify-center shrink-0 text-white text-[11px] font-bold bg-gradient-to-br from-violet-500 to-fuchsia-500">
          A
        </div>
        <span class="text-[13px] font-semibold text-slate-800">Agora / 半糖</span>
        <span class="text-[10px] px-1.5 py-[1px] rounded-full bg-violet-50 text-violet-600 font-medium">WebRTC</span>
        <span class="text-[10px] px-1.5 py-[1px] rounded-full bg-amber-50 text-amber-600 font-medium">kiwi 签发</span>
        <span class="text-[10px] font-mono text-slate-400">webrtc · srtp</span>
        <span class="ml-auto text-[10px] text-slate-400 truncate max-w-[220px]" title="05-L1 §3.5e.2">
          05-L1 §3.5e.2
        </span>
      </div>
      <div class="px-3.5 py-3 flex flex-wrap items-stretch gap-y-2">
        <template v-for="(s, i) in webrtcSteps" :key="i">
          <!-- 步骤与箭头绑成一个不可拆的单元，换行时箭头不会单独掉到下一行 -->
          <div class="flex items-center shrink-0">
            <div class="rounded-lg border border-slate-100 bg-slate-50/60 px-2.5 py-2">
              <div class="flex items-center gap-1.5 min-w-0">
                <span class="w-4 h-4 rounded-full text-[9px] font-bold text-white flex items-center justify-center shrink-0 bg-gradient-to-br from-violet-500 to-fuchsia-500">
                  {{ i + 1 }}
                </span>
                <span class="text-[11px] font-semibold text-slate-700 truncate">{{ s.t }}</span>
              </div>
            </div>
            <div
              v-if="i < webrtcSteps.length - 1"
              class="w-5 flex items-center justify-center text-slate-300 text-xs"
            >→</div>
          </div>
        </template>
      </div>
    </div>

    <!-- 音频编码 -->
    <section v-if="transportList.length" class="rounded-xl border border-slate-200/80 overflow-hidden">
      <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-100 flex items-center gap-2">
        <span class="w-1 h-3.5 rounded-full bg-emerald-500"></span>
        <span class="text-xs font-semibold text-slate-700">音频编码</span>
        <span class="ml-auto text-[10px] font-medium px-2 py-0.5 rounded-full bg-emerald-50 text-emerald-600">
          推荐 copy · 零转码
        </span>
      </div>
      <div class="px-4">
        <FieldRow label="音频处理">
          <SelDropdown
            :model-value="str('agora', 'audio_mode') || 'copy'"
            :options="audioModes"
            @update:model-value="(v: string) => setField('agora.audio_mode', v)"
          />
        </FieldRow>
      </div>
    </section>

    <!-- 半糖签名自检 -->
    <section v-if="transportList.length" class="rounded-xl border border-slate-200/80 overflow-hidden">
      <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-100 flex items-center gap-2">
        <span class="w-1 h-3.5 rounded-full bg-amber-500"></span>
        <span class="text-xs font-semibold text-slate-700">半糖签名</span>
        <span class="text-[11px] text-slate-400">kiwi · 9875</span>
      </div>
      <div class="px-4 py-3 flex items-center gap-3">
        <span class="text-[11px] leading-snug text-slate-500 flex-1 min-w-0">
          取半糖在线列表第一个房间，用真实频道现场签发一次 token。
        </span>
        <button
          type="button"
          class="shrink-0 px-3 py-1.5 rounded-lg text-xs font-medium border border-slate-300 bg-white text-slate-700 transition-colors hover:border-slate-400 disabled:opacity-50 disabled:cursor-not-allowed"
          :disabled="signTesting"
          @click="emit('sign')"
        >
          {{ signTesting ? '签发中…' : '半糖签名测试' }}
        </button>
      </div>
      <div v-if="signTestResult" class="px-4 pb-3 text-[11px] font-mono leading-snug text-slate-500 break-all">
        {{ signTestResult }}
      </div>
    </section>
  </div>
</div>

<!-- 网络与代理 -->
</template>
