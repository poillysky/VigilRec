<!-- 后处理（E-01）：队列 worker 配置 + 管道处理项。 -->
<script setup lang="ts">
import { computed } from 'vue'
import FieldRow from '../../components/FieldRow.vue'
import SelDropdown from '../../components/SelDropdown.vue'
import SwToggle from '../../components/SwToggle.vue'
import { ui } from '../../stores/ui'
import { useConfigForm } from './useConfigForm'

const props = defineProps<{ sec: string }>()
void props

const { obj, section, num, flag, draft, setDraft, setField } = useConfigForm()

/**
 * 「管道」页的处理项来自 `config.yml` 的 `pipeline.stages`。
 *
 * 顺序就是后端 `from_config` 生成节点的顺序。启停写 `stages[i].enabled`；
 * 节点参数写 `stages[i].options.<key>`，只暴露内建节点真正消费的四个键
 * （`at_sec` / `codec` / `bitrate` / `keep_original`）。
 */
interface PipelineStageView {
  name: string
  enabled: boolean
  options: Record<string, unknown>
}
const pipelineStages = computed<PipelineStageView[]>(() => {
  const raw = section('pipeline').stages
  if (!Array.isArray(raw)) return []
  return raw.map((s) => {
    const o = obj(s)
    const opts = o.options && typeof o.options === 'object' ? (o.options as Record<string, unknown>) : {}
    return {
      name: typeof o.name === 'string' ? o.name : '',
      enabled: o.enabled === true,
      options: opts,
    }
  })
})

const AUDIO_CODECS = [
  { value: 'aac', label: 'AAC（默认）' },
  { value: 'libmp3lame', label: 'MP3' },
]

const pipelineLabels: Record<string, string> = {
  gen_srt: '生成时间字幕',
  extract_cover: '抽取封面',
  emby_metadata: 'Emby 元数据',
  audio_convert: '音频转码',
}
function stageLabel(name: string): string {
  return pipelineLabels[name] ?? (name || '未命名')
}
function toggleStage(i: number, v: boolean): void {
  void setField(`pipeline.stages[${i}].enabled`, v)
}
/** 阶段参数读值：数字型返回 number | ''，字符串型返回 string。 */
function optNum(s: PipelineStageView, key: string): number | '' {
  const v = s.options[key]
  return typeof v === 'number' ? v : ''
}
function optStr(s: PipelineStageView, key: string): string {
  const v = s.options[key]
  return typeof v === 'string' ? v : ''
}
function optBool(s: PipelineStageView, key: string): boolean {
  return s.options[key] === true
}
function setStageOption(i: number, key: string, value: unknown): void {
  void setField(`pipeline.stages[${i}].options.${key}`, value)
}
function setStageNum(i: number, key: string, ev: Event): void {
  const raw = (ev.target as HTMLInputElement).value.trim()
  if (!raw) return
  const n = Number(raw)
  if (!Number.isFinite(n) || n < 0) {
    ui.warn('请输入非负数字')
    return
  }
  setStageOption(i, key, n)
}
function setStageStr(i: number, key: string, ev: Event): void {
  const raw = (ev.target as HTMLInputElement).value.trim()
  if (!raw) return
  setStageOption(i, key, raw)
}

</script>

<template>
<div v-show="sec === 'queue'" data-sec="queue" class="card border overflow-hidden">
  <div class="card-head px-5 py-3 flex items-center gap-2">
    <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-purple-600 text-white">QUEUE</span>
    <span class="text-sm font-semibold text-slate-700">队列</span>
    <span class="ml-auto text-[11px] text-slate-400">通用 worker 配置</span>
  </div>
  <div class="px-5 py-2">
    <FieldRow label="并发 worker">
      <input class="cfgnum" type="number" min="1" :value="draft('post.workers', num('post', 'workers', 2))"
        @input="setDraft('post.workers', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="按 CPU 自适应并发">
      <SwToggle :model-value="flag('post', 'adaptive_concurrency')" @update:model-value="(v) => setField('post.adaptive_concurrency', v)" />
    </FieldRow>
    <FieldRow label="CPU 高水位（%）">
      <input class="cfgnum" type="number" min="1" max="100" step="1"
        :disabled="!flag('post', 'adaptive_concurrency')"
        :value="draft('post.cpu_high_pct', num('post', 'cpu_high_pct', 80))"
        @input="setDraft('post.cpu_high_pct', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="CPU 低水位（%）">
      <input class="cfgnum" type="number" min="0" max="100" step="1"
        :disabled="!flag('post', 'adaptive_concurrency')"
        :value="draft('post.cpu_low_pct', num('post', 'cpu_low_pct', 55))"
        @input="setDraft('post.cpu_low_pct', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
  </div>
</div>

<!-- 后处理管道（具体处理项） -->
<div v-show="sec === 'pipeline'" data-sec="pipeline" class="card border overflow-hidden">
  <div class="card-head px-5 py-3 flex items-center gap-2">
    <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-purple-600 text-white">PIPE</span>
    <span class="text-sm font-semibold text-slate-700">管道</span>
  </div>
  <div class="px-5 py-2">
    <div v-if="!pipelineStages.length" class="py-4 text-sm text-slate-500">
      未配置任何处理项
    </div>
    <div class="flex flex-col gap-2">
      <div
        v-for="(s, i) in pipelineStages"
        :key="`${s.name}-${i}`"
        class="rounded-xl border border-slate-100 px-3.5 py-3 transition-colors hover:border-slate-200 hover:bg-slate-50/40"
      >
        <div class="flex items-center gap-3">
          <span class="w-5 h-5 rounded-full bg-slate-100 text-[10px] font-bold text-slate-500 flex items-center justify-center shrink-0 tabular-nums">
            {{ i + 1 }}
          </span>
          <span class="text-[13px] font-semibold text-slate-700">{{ stageLabel(s.name) }}</span>
          <code class="text-[10px] font-mono text-slate-400 bg-slate-100/70 px-1.5 py-0.5 rounded">{{ s.name }}</code>
          <div class="ml-auto shrink-0 flex justify-end w-[300px]">
            <SwToggle :model-value="s.enabled" @update:model-value="(v) => toggleStage(i, v)" />
          </div>
        </div>

        <div v-if="s.name === 'extract_cover'" class="mt-2.5 ml-8 flex items-center gap-3">
          <span class="flex-1 text-[11px] text-slate-400">取帧秒数（空 = 自动中点）</span>
          <div class="shrink-0 flex justify-end w-[300px]">
            <input
              class="cfgnum"
              type="number"
              min="0"
              step="0.1"
              :value="optNum(s, 'at_sec')"
              @change="setStageNum(i, 'at_sec', $event)"
            />
          </div>
        </div>

        <div v-if="s.name === 'audio_convert'" class="mt-2.5 ml-8 flex flex-col gap-2 border-l-2 border-slate-100 pl-3">
          <div class="flex items-center gap-3">
            <span class="flex-1 text-[11px] text-slate-400">目标编码</span>
            <div class="shrink-0 flex justify-end w-[300px]">
              <SelDropdown
                class="w-44"
                :model-value="optStr(s, 'codec') || 'aac'"
                :options="AUDIO_CODECS"
                @update:model-value="(v) => setStageOption(i, 'codec', v)"
              />
            </div>
          </div>
          <div class="flex items-center gap-3">
            <span class="flex-1 text-[11px] text-slate-400">码率</span>
            <div class="shrink-0 flex justify-end w-[300px]">
              <input
                class="cfgnum"
                type="text"
                placeholder="128k"
                :value="optStr(s, 'bitrate')"
                @change="setStageStr(i, 'bitrate', $event)"
              />
            </div>
          </div>
          <div class="flex items-center gap-3">
            <span class="flex-1 text-[11px] text-slate-400">保留原文件</span>
            <div class="shrink-0 flex justify-end w-[300px]">
              <SwToggle
                :model-value="optBool(s, 'keep_original')"
                @update:model-value="(v) => setStageOption(i, 'keep_original', v)"
              />
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</div>

</template>
