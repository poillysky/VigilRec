<!-- 平台高级设置二级弹窗。
     每个平台一份完整 profile；字段直接落在 `profiles.<platform>.*`，
     不再有「通用 + 覆盖」两层。 -->
<script setup lang="ts">
import { computed, ref } from 'vue'
import { useAppStore } from '../stores/app'
import { describeError, ui } from '../stores/ui'
import SelDropdown from './SelDropdown.vue'
import SwToggle from './SwToggle.vue'
import FieldRow from './FieldRow.vue'
import FolderPickerModal from './FolderPickerModal.vue'

const props = defineProps<{
  platform: string
  platformLabel: string
}>()

const emit = defineEmits<{ close: [] }>()

const store = useAppStore()
const settings = computed(() => store.settings as Record<string, unknown>)

function obj(v: unknown): Record<string, unknown> {
  return v && typeof v === 'object' ? (v as Record<string, unknown>) : {}
}

const profiles = computed(() => obj(settings.value.profiles))
const profile = computed(() => {
  const own = obj(profiles.value[props.platform])
  return Object.keys(own).length ? own : obj(profiles.value.default)
})

function psub(group: string): Record<string, unknown> {
  if (!group) return profile.value
  return obj(profile.value[group])
}
function pstr(group: string, key: string): string {
  const v = psub(group)[key]
  return typeof v === 'string' ? v : ''
}
function pnum(group: string, key: string, fallback = 0): number {
  const v = psub(group)[key]
  return typeof v === 'number' ? v : fallback
}
function pflag(group: string, key: string, fallback = false): boolean {
  const v = psub(group)[key]
  return typeof v === 'boolean' ? v : fallback
}

const kindOptions = [
  { value: 'fsw', label: '常规域' },
  { value: 'nsfw', label: '成人域' },
]
const profileKind = computed(() => (pstr('', 'kind') === 'nsfw' ? 'nsfw' : 'fsw'))

const prefix = computed(() => `profiles.${props.platform}`)
function pf(name: string): string {
  return `${prefix.value}.${name}`
}

/** 存储根目录：点开文件夹选择器，选中的绝对路径写回 profile。 */
const folderOpen = ref(false)

/**
 * 未配置时实际生效的存储根：全局 `output.staging` 的上一级。
 *
 * 直接显示地址而不是「跟随全局」四个字——用户要看的是路径本身。
 */
const effectiveStorageRoot = computed(() => {
  const st = obj(settings.value.output).staging
  const s = typeof st === 'string' ? st.trim().replace(/\/+$/, '') : ''
  if (!s) return ''
  const i = s.lastIndexOf('/')
  return i > 0 ? s.slice(0, i) : s
})

function onFolderPick(path: string): void {
  folderOpen.value = false
  void setProfileField(pf('storage_root'), path)
}

const drafts = ref<Record<string, string>>({})
function pdraft(field: string, value: string | number): string {
  return drafts.value[field] ?? String(value)
}
function setPdraft(field: string, value: string): void {
  drafts.value[field] = value
}

async function commitProfile(field: string, raw: string | undefined, kind: 'str' | 'num'): Promise<void> {
  if (raw === undefined) return
  let value: string | number
  if (kind === 'num') {
    const n = Number(raw)
    if (!Number.isFinite(n) || n < 0) {
      ui.warn('请输入非负整数')
      return
    }
    value = Math.trunc(n)
  } else {
    value = raw.trim()
  }
  try {
    await store.updateField(field, value)
    delete drafts.value[field]
    ui.ok('已保存')
  } catch (e) {
    ui.err(describeError(e))
  }
}


async function setProfileField(field: string, value: unknown): Promise<void> {
  try {
    await store.updateField(field, value)
    ui.ok('已保存')
  } catch (e) {
    ui.err(describeError(e))
  }
}
</script>

<template>
  <FolderPickerModal
    v-if="folderOpen"
    :initial="pstr('', 'storage_root')"
    :platform-label="platformLabel"
    @close="folderOpen = false"
    @pick="onFolderPick"
  />

  <Teleport to="body">
    <!-- 弹层由父级 v-if 控制挂载，Transition 只负责入场淡入。 -->
    <transition name="fade">
      <!-- eslint-disable-next-line vue/require-toggle-inside-transition -->
      <div
        class="fixed inset-0 z-[90] flex items-center justify-center bg-slate-900/40 backdrop-blur-[2px] px-4"
        @click.self="emit('close')"
      >
        <div
          class="bg-white rounded-2xl shadow-2xl ring-1 ring-slate-900/5 w-full max-w-2xl max-h-[85vh] flex flex-col overflow-hidden"
          role="dialog"
          aria-modal="true"
        >
          <div class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2 shrink-0">
            <span class="w-2 h-2 rounded-full bg-violet-500"></span>
            <span class="text-base font-semibold text-slate-800">{{ platformLabel }} · 高级设置</span>
            <span class="text-[11px] px-1.5 py-0.5 rounded bg-slate-100 text-slate-500">仅本平台</span>
            <button
              type="button"
              class="ml-auto w-7 h-7 shrink-0 flex items-center justify-center rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors text-lg leading-none"
              @click="emit('close')"
            >
              ×
            </button>
          </div>

          <div class="px-5 py-4 overflow-auto flex-1 min-h-0 flex flex-col gap-3.5">
            <section class="shrink-0 rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-indigo-500"></span>
                <span class="text-xs font-semibold text-slate-700">运行参数</span>
              </div>
              <div class="px-4 py-1">
                <FieldRow label="站点类型">
                  <SelDropdown
                    :model-value="profileKind"
                    :options="kindOptions"
                    @update:model-value="(v) => setProfileField(pf('kind'), v)"
                  />
                </FieldRow>
                <FieldRow label="轮询间隔（秒）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('poll_base_sec'), pnum('', 'poll_base_sec'))"
                    @input="setPdraft(pf('poll_base_sec'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('poll_base_sec'), drafts[pf('poll_base_sec')], 'num')"
                    @keyup.enter="commitProfile(pf('poll_base_sec'), drafts[pf('poll_base_sec')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="存储根目录">
                  <button
                    type="button"
                    class="group w-full flex items-center gap-2 bg-white border border-slate-300 rounded-lg pl-3 pr-1.5 py-1.5 hover:border-blue-300 focus:outline-none focus:ring-2 focus:ring-blue-200 transition-colors"
                    @click="folderOpen = true"
                  >
                    <svg viewBox="0 0 24 24" class="w-4 h-4 shrink-0 text-blue-500" fill="currentColor">
                      <path d="M3 6a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6z" />
                    </svg>
                    <span
                      class="truncate text-left flex-1 text-sm"
                      :class="
                        pstr('', 'storage_root') || effectiveStorageRoot
                          ? 'text-slate-800 font-mono text-xs'
                          : 'text-slate-400'
                      "
                    >
                      {{ pstr('', 'storage_root') || effectiveStorageRoot || '未配置' }}
                    </span>
                    <span
                      class="shrink-0 px-2.5 py-1 rounded-md border border-slate-300 bg-slate-50 text-[11px] font-medium text-slate-600 group-hover:border-blue-300 group-hover:bg-blue-50 group-hover:text-blue-700 transition-colors"
                    >
                      选择目录
                    </span>
                  </button>
                </FieldRow>
                <FieldRow label="后处理管道">
                  <span class="text-xs text-slate-400">跟随全局管道（当前仅支持一套）</span>
                </FieldRow>
              </div>
            </section>

            <section class="shrink-0 rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-amber-500"></span>
                <span class="text-xs font-semibold text-slate-700">磁盘与留存</span>
              </div>
              <div class="px-4 py-1">
                <FieldRow label="探测并发上限（需重启生效）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('probe_budget.max_inflight'), pnum('probe_budget', 'max_inflight'))"
                    @input="setPdraft(pf('probe_budget.max_inflight'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('probe_budget.max_inflight'), drafts[pf('probe_budget.max_inflight')], 'num')"
                    @keyup.enter="commitProfile(pf('probe_budget.max_inflight'), drafts[pf('probe_budget.max_inflight')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="探测最小间隔（毫秒，需重启生效）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('probe_budget.min_interval_ms'), pnum('probe_budget', 'min_interval_ms'))"
                    @input="setPdraft(pf('probe_budget.min_interval_ms'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('probe_budget.min_interval_ms'), drafts[pf('probe_budget.min_interval_ms')], 'num')"
                    @keyup.enter="commitProfile(pf('probe_budget.min_interval_ms'), drafts[pf('probe_budget.min_interval_ms')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="最长留存（天）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('retention.max_retain_days'), pnum('retention', 'max_retain_days'))"
                    @input="setPdraft(pf('retention.max_retain_days'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('retention.max_retain_days'), drafts[pf('retention.max_retain_days')], 'num')"
                    @keyup.enter="commitProfile(pf('retention.max_retain_days'), drafts[pf('retention.max_retain_days')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="域总量上限（GB）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('retention.max_total_gb'), pnum('retention', 'max_total_gb'))"
                    @input="setPdraft(pf('retention.max_total_gb'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('retention.max_total_gb'), drafts[pf('retention.max_total_gb')], 'num')"
                    @keyup.enter="commitProfile(pf('retention.max_total_gb'), drafts[pf('retention.max_total_gb')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="单主播保留场次">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    :value="pdraft(pf('retention.max_items'), pnum('retention', 'max_items'))"
                    @input="setPdraft(pf('retention.max_items'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('retention.max_items'), drafts[pf('retention.max_items')], 'num')"
                    @keyup.enter="commitProfile(pf('retention.max_items'), drafts[pf('retention.max_items')], 'num')"
                  />
                </FieldRow>
                <FieldRow label="优先清理可疑归档">
                  <SwToggle
                    :model-value="pflag('retention', 'delete_suspect_first', true)"
                    @update:model-value="(v) => setProfileField(pf('retention.delete_suspect_first'), v)"
                  />
                </FieldRow>
              </div>
            </section>

            <section class="shrink-0 rounded-xl border border-slate-200/80 overflow-hidden">
              <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
                <span class="w-1 h-3.5 rounded-full bg-rose-500"></span>
                <span class="text-xs font-semibold text-slate-700">敏感内容防护</span>
              </div>
              <div class="px-4 py-1">
                <FieldRow label="缩略图打码">
                  <SwToggle
                    :model-value="pflag('nsfw_guard', 'blur_thumbnails', profileKind === 'nsfw')"
                    @update:model-value="(v) => setProfileField(pf('nsfw_guard.blur_thumbnails'), v)"
                  />
                </FieldRow>
                <FieldRow label="跳过敏感帧采样">
                  <SwToggle
                    :model-value="pflag('nsfw_guard', 'skip_sensitive_frames', profileKind === 'nsfw')"
                    @update:model-value="(v) => setProfileField(pf('nsfw_guard.skip_sensitive_frames'), v)"
                  />
                </FieldRow>
                <FieldRow label="展示原图需二次确认">
                  <SwToggle
                    :model-value="pflag('nsfw_guard', 'require_confirm', profileKind === 'nsfw')"
                    @update:model-value="(v) => setProfileField(pf('nsfw_guard.require_confirm'), v)"
                  />
                </FieldRow>
                <FieldRow label="打码半径（0 = 默认）">
                  <input
                    class="cfgnum"
                    type="number"
                    min="0"
                    max="200"
                    :value="pdraft(pf('nsfw_guard.blur_radius'), pnum('nsfw_guard', 'blur_radius'))"
                    @input="setPdraft(pf('nsfw_guard.blur_radius'), ($event.target as HTMLInputElement).value)"
                    @blur="commitProfile(pf('nsfw_guard.blur_radius'), drafts[pf('nsfw_guard.blur_radius')], 'num')"
                    @keyup.enter="commitProfile(pf('nsfw_guard.blur_radius'), drafts[pf('nsfw_guard.blur_radius')], 'num')"
                  />
                </FieldRow>
              </div>
            </section>
          </div>
        </div>
      </div>
    </transition>
  </Teleport>
</template>
