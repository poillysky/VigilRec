<!-- 切分归档（E-01）：合并开关 / 合并方式 / 磁盘水位（全局域）。 -->
<script setup lang="ts">
import { computed } from 'vue'
import FieldRow from '../../components/FieldRow.vue'
import SelDropdown from '../../components/SelDropdown.vue'
import SwToggle from '../../components/SwToggle.vue'
import { useConfigForm } from './useConfigForm'
import { useProfileForm } from './useProfileForm'

const { str, num, flag, numPath, draft, setDraft, setField } = useConfigForm()
const { pdrafts, pdraft, setPdraft, commitProfile, commitBytesGb } = useProfileForm()

const mergeModes = [
  { value: 'parts', label: '按片数' },
  { value: 'duration', label: '按时长大小' },
]
const mergeMethodOptions = [
  { value: 'copy', label: '直拼（快·无损）' },
  { value: 'reencode', label: '重编（最丝滑）' },
]
const mergeOn = computed(() => flag('output', 'archive_merge_enabled'))
const mergeDuration = computed(() => str('output', 'archive_merge_mode') === 'duration')
const deleteSource = computed({
  get: () => !flag('output', 'keep_source'),
  set: (v: boolean) => setField('output.keep_source', !v),
})

</script>

<template>
  <div class="space-y-4">
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-emerald-600 text-white">ARCHIVE</span>
      <span class="text-sm font-semibold text-slate-700">落盘归档</span>
    </div>
    <div class="px-5 py-2">
      <FieldRow label="归档后删除原件">
        <SwToggle :model-value="deleteSource" :disabled="mergeOn" @update:model-value="(v) => deleteSource = v" />
      </FieldRow>
      <FieldRow label="自动合并分片为成品">
        <SwToggle :model-value="flag('output', 'archive_merge_enabled')" @update:model-value="(v) => setField('output.archive_merge_enabled', v)" />
      </FieldRow>
      <template v-if="mergeOn">
        <FieldRow label="合并方式（直拼快无损·重编最丝滑）">
          <SelDropdown
            :model-value="flag('output', 'archive_merge_copy') ? 'copy' : 'reencode'"
            :options="mergeMethodOptions"
            class="w-44"
            @update:model-value="(v) => setField('output.archive_merge_copy', v === 'copy')"
          />
        </FieldRow>
        <FieldRow label="合并模式">
          <SelDropdown
            :model-value="str('output', 'archive_merge_mode') || 'duration'"
            :options="mergeModes"
            class="w-44"
            @update:model-value="(v) => setField('output.archive_merge_mode', v)"
          />
        </FieldRow>
        <template v-if="!mergeDuration">
          <FieldRow label="每几个分片合成一个成品">
            <input class="cfgnum" type="number" min="1" :value="draft('output.archive_merge_parts_per_group', num('output', 'archive_merge_parts_per_group', 3))"
              @input="setDraft('output.archive_merge_parts_per_group', ($event.target as HTMLInputElement).value)" />
          </FieldRow>
        </template>
        <template v-else>
          <FieldRow label="合并触发最低时长（秒）">
            <input class="cfgnum" type="number" min="0" :value="draft('output.archive_merge_max_duration_sec', num('output', 'archive_merge_max_duration_sec', 7200))"
              @input="setDraft('output.archive_merge_max_duration_sec', ($event.target as HTMLInputElement).value)" />
          </FieldRow>
          <FieldRow label="合并触发最低体积（MB）">
            <input class="cfgnum" type="number" min="0" :value="draft('output.archive_merge_max_size_mb', num('output', 'archive_merge_max_size_mb', 2048))"
              @input="setDraft('output.archive_merge_max_size_mb', ($event.target as HTMLInputElement).value)" />
          </FieldRow>
        </template>
        <FieldRow label="合并后删除原始分片">
          <SwToggle :model-value="flag('output', 'archive_merge_delete_parts')" @update:model-value="(v) => setField('output.archive_merge_delete_parts', v)" />
        </FieldRow>
      </template>
      <FieldRow label="最小归档体积（MB）">
        <input class="cfgnum" type="number" min="0" :value="draft('output.min_archive_mb', num('output', 'min_archive_mb'))"
          @input="setDraft('output.min_archive_mb', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
    </div>
  </div>

  <!-- 磁盘水位（全局） -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-amber-600 text-white">DISK</span>
      <span class="text-sm font-semibold text-slate-700">磁盘水位（全局）</span>
      <span class="ml-auto text-[11px] text-slate-400">默认档，平台可覆盖</span>
    </div>
    <div class="px-5 py-2">
      <FieldRow label="告警水位（% · 全局）">
        <input
          class="cfgnum"
          type="number"
          min="0"
          max="100"
          :value="pdraft('profiles.default.disk_watermark.warn_pct', numPath('profiles.default.disk_watermark.warn_pct', 15))"
          @input="setPdraft('profiles.default.disk_watermark.warn_pct', ($event.target as HTMLInputElement).value)"
          @blur="commitProfile('profiles.default.disk_watermark.warn_pct', pdrafts['profiles.default.disk_watermark.warn_pct'], 'num')"
          @keyup.enter="commitProfile('profiles.default.disk_watermark.warn_pct', pdrafts['profiles.default.disk_watermark.warn_pct'], 'num')"
        />
      </FieldRow>
      <FieldRow label="停录水位（% · 全局）">
        <input
          class="cfgnum"
          type="number"
          min="0"
          max="100"
          :value="pdraft('profiles.default.disk_watermark.stop_pct', numPath('profiles.default.disk_watermark.stop_pct', 5))"
          @input="setPdraft('profiles.default.disk_watermark.stop_pct', ($event.target as HTMLInputElement).value)"
          @blur="commitProfile('profiles.default.disk_watermark.stop_pct', pdrafts['profiles.default.disk_watermark.stop_pct'], 'num')"
          @keyup.enter="commitProfile('profiles.default.disk_watermark.stop_pct', pdrafts['profiles.default.disk_watermark.stop_pct'], 'num')"
        />
      </FieldRow>
      <FieldRow label="硬预留空间（GB · 全局）">
        <input
          class="cfgnum"
          type="number"
          min="0"
          :value="pdraft('profiles.default.disk_watermark.reserve_bytes', Math.round(numPath('profiles.default.disk_watermark.reserve_bytes', 5368709120) / 1024 ** 3))"
          @input="setPdraft('profiles.default.disk_watermark.reserve_bytes', ($event.target as HTMLInputElement).value)"
          @blur="commitBytesGb('profiles.default.disk_watermark.reserve_bytes', pdrafts['profiles.default.disk_watermark.reserve_bytes'])"
          @keyup.enter="commitBytesGb('profiles.default.disk_watermark.reserve_bytes', pdrafts['profiles.default.disk_watermark.reserve_bytes'])"
        />
      </FieldRow>
    </div>
  </div>
  </div>
</template>
