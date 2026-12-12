<script setup lang="ts">
import FieldRow from '../../components/FieldRow.vue'
import SwToggle from '../../components/SwToggle.vue'
import { useConfigForm } from './useConfigForm'

defineProps<{ sec: string }>()
const { num, flag, numPath, draft, setDraft, setField } = useConfigForm()
</script>

<template>
<div v-show="sec === 'record'" data-sec="record" class="card border overflow-hidden">
  <div class="card-head px-5 py-3 flex items-center gap-2">
    <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-slate-600 text-white">GLOBAL</span>
    <span class="text-sm font-semibold text-slate-700">全局参数</span>
    <span class="ml-auto text-[11px] text-slate-400">取流节奏 / 并发 / 重试，对所有协议生效</span>
  </div>
  <div class="px-5 py-2">
    <FieldRow label="探测间隔（秒）">
      <input class="cfgnum" type="number" min="10" :value="draft('recorder.interval', num('recorder', 'interval', 20))"
        @input="setDraft('recorder.interval', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="全局并发录制上限">
      <input class="cfgnum" type="number" min="1" :value="draft('recorder.max_concurrent', num('recorder', 'max_concurrent', 4))"
        @input="setDraft('recorder.max_concurrent', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="最短有效时长（秒）">
      <input class="cfgnum" type="number" min="0" :value="draft('recorder.min_valid_duration', num('recorder', 'min_valid_duration'))"
        @input="setDraft('recorder.min_valid_duration', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="停滞判定（秒）">
      <input class="cfgnum" type="number" min="5" :value="draft('recorder.stall_timeout', num('recorder', 'stall_timeout', 45))"
        @input="setDraft('recorder.stall_timeout', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="CDN 故障加速倍数">
      <input class="cfgnum" type="number" min="0" :value="draft('recorder.stall_err_divisor', num('recorder', 'stall_err_divisor', 3))"
        @input="setDraft('recorder.stall_err_divisor', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="串行启动闸门（秒）">
      <input class="cfgnum" type="number" min="0" :value="draft('recorder.start_gate_seconds', num('recorder', 'start_gate_seconds', 3))"
        @input="setDraft('recorder.start_gate_seconds', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="最小有效体积（MB）">
      <input class="cfgnum" type="number" min="0" :value="draft('recorder.min_file_size_mb', num('recorder', 'min_file_size_mb', 1))"
        @input="setDraft('recorder.min_file_size_mb', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="断流重试次数">
      <input class="cfgnum" type="number" min="0" :value="draft('recorder.max_retries', num('recorder', 'max_retries'))"
        @input="setDraft('recorder.max_retries', ($event.target as HTMLInputElement).value)" />
    </FieldRow>
    <FieldRow label="仅录制音频">
      <SwToggle :model-value="flag('recorder', 'audio_only')" @update:model-value="(v) => setField('recorder.audio_only', v)" />
    </FieldRow>
  </div>
</div>

<!-- 取流协议（HLS / FLV / RTMP 等平台无关的拉流引擎） -->

<div v-show="sec === 'pull'" data-sec="pull" class="flex flex-col gap-4">
  <!-- HLS 分片 -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-cyan-600 text-white">HLS</span>
      <span class="text-sm font-semibold text-slate-700">HLS 分片</span>
      <span class="ml-auto text-[11px] text-slate-400">m3u8 轮询与分片下载</span>
    </div>
    <div class="px-5 py-2">
      <FieldRow label="分片并发数">
        <input class="cfgnum" type="number" min="1" :value="draft('recorder.segment_concurrency', num('recorder', 'segment_concurrency', 4))"
          @input="setDraft('recorder.segment_concurrency', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <FieldRow label="开播档位等待（秒）">
        <input class="cfgnum" type="number" min="0" :value="draft('recorder.quality_wait_secs', num('recorder', 'quality_wait_secs', 15))"
          @input="setDraft('recorder.quality_wait_secs', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <FieldRow label="档位等待重拉间隔（秒）">
        <input class="cfgnum" type="number" min="1" :value="draft('recorder.quality_wait_poll_secs', num('recorder', 'quality_wait_poll_secs', 1))"
          @input="setDraft('recorder.quality_wait_poll_secs', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <FieldRow label="播放列表轮询（毫秒）">
        <input class="cfgnum" type="number" min="200" :value="draft('record.poll_interval_ms', num('record', 'poll_interval_ms', 1200))"
          @input="setDraft('record.poll_interval_ms', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <FieldRow label="写队列上限">
        <input class="cfgnum" type="number" min="16" :value="draft('record.write_queue', num('record', 'write_queue', 256))"
          @input="setDraft('record.write_queue', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <FieldRow label="连续空轮判下播">
        <input class="cfgnum" type="number" min="1" :value="draft('record.empty_round_limit', num('record', 'empty_round_limit', 10))"
          @input="setDraft('record.empty_round_limit', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <FieldRow label="连续失败重建 Session">
        <input class="cfgnum" type="number" min="1" :value="draft('record.pending_limit', num('record', 'pending_limit', 20))"
          @input="setDraft('record.pending_limit', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <FieldRow label="单分片失败跳过阈值">
        <input class="cfgnum" type="number" min="1" :value="draft('record.segment_fail_limit', num('record', 'segment_fail_limit', 5))"
          @input="setDraft('record.segment_fail_limit', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
    </div>
  </div>

  <!-- DASH：独立解析，分片录制复用 HLS 引擎 -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">DASH</span>
      <span class="text-sm font-semibold text-slate-700">DASH / MPD</span>
      <span class="ml-auto text-[11px] text-slate-400">独立解析 MPD，复用分片引擎</span>
    </div>
    <div class="px-5 py-4 text-[12px] leading-relaxed text-slate-500">
      MPD 会展开成与 HLS 同形的分片清单，录制阶段复用上面 HLS 的分片并发、播放列表轮询、写队列与判停阈值；DASH 当前没有独立可调参数。
    </div>
  </div>

  <!-- FLV 直连 -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-orange-600 text-white">FLV</span>
      <span class="text-sm font-semibold text-slate-700">FLV 直链</span>
      <span class="ml-auto text-[11px] text-slate-400">原生解析器</span>
    </div>
    <div class="px-5 py-2">
      <FieldRow label="读超时基线（秒）">
        <input class="cfgnum" type="number" min="0" :value="draft('recorder.flv.rw_timeout_sec', numPath('recorder.flv.rw_timeout_sec'))"
          @input="setDraft('recorder.flv.rw_timeout_sec', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <FieldRow label="重连退避上限（秒）">
        <input class="cfgnum" type="number" min="0" :value="draft('recorder.flv.reconnect_delay_max', numPath('recorder.flv.reconnect_delay_max'))"
          @input="setDraft('recorder.flv.reconnect_delay_max', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <FieldRow label="单次读缓冲（KB）">
        <input class="cfgnum" type="number" min="0" :value="draft('recorder.flv.buf_size_kb', numPath('recorder.flv.buf_size_kb'))"
          @input="setDraft('recorder.flv.buf_size_kb', ($event.target as HTMLInputElement).value)" />
      </FieldRow>
      <p class="text-[11px] leading-relaxed text-slate-400 pt-2">
        FLV 由原生解析器直连拉流（不是 ffmpeg）。填 0 使用内置默认：读超时 15s、退避上限 5s（收敛 1–30）、读缓冲 64KB（收敛 32–256）。保存后下一轮连接生效。
      </p>
    </div>
  </div>

  <!-- RTMP 直推 -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-rose-600 text-white">RTMP</span>
      <span class="text-sm font-semibold text-slate-700">RTMP 直推</span>
      <span class="ml-auto text-[11px] text-slate-400">ffmpeg 协议终结</span>
    </div>
    <div class="px-5 py-4 text-[12px] leading-relaxed text-slate-500">
      RTMP 由 ffmpeg 作为协议终结器（`-c copy` 转封装后交给切分引擎），读超时、重连退避与读缓冲复用上面 FLV 的三项参数（`recorder.flv.*`）；RTMP 当前没有独立可调参数。
    </div>
  </div>

  <!-- RTP 收流 -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-teal-600 text-white">RTP</span>
      <span class="text-sm font-semibold text-slate-700">RTP 收流（Agora）</span>
      <span class="ml-auto text-[11px] text-slate-400">Agora WebRTC · 裸 RTP / SRTP</span>
    </div>
    <div class="px-5 py-4 text-[12px] leading-relaxed text-slate-500">
      RTP 收流由接收器按 SDP 自动协商（ICE / DTLS / SRTP 与重排窗口均取内置值），当前没有需要手动调整的协议参数。
    </div>
  </div>
</div>

<!-- Agora 分类参数 -->

</template>
