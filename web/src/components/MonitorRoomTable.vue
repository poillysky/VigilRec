<!-- 房间表格（E-02）：只接收行数据与行内读函数，动作全部 emit 回页面。
     表格自身不持有任何筛选/轮询状态，重渲染成本与页面逻辑解耦。 -->
<script setup lang="ts">
import SwToggle from './SwToggle.vue'
import type { Room } from '../api/types'
import type { RoomRowApi } from '../views/monitor/roomRowApi'

defineProps<{
  rooms: Room[]
  api: RoomRowApi
}>()
const emit = defineEmits<{
  toggle: [room: Room, enabled: boolean]
  toggleImportant: [room: Room]
  toggleMonitor: [room: Room]
  remove: [room: Room]
}>()
</script>

<template>
  <table class="w-full text-sm">
    <thead class="bg-slate-50 text-slate-500">
          <tr>
            <th class="px-4 py-2.5 font-medium text-center">启用</th>
            <th class="px-4 py-2.5 font-medium text-left">主播</th>
            <th class="px-4 py-2.5 font-medium text-left">直播间</th>
            <th class="px-4 py-2.5 font-medium text-center">平台</th>
            <th class="px-4 py-2.5 font-medium text-center">房间状态</th>
            <th class="px-4 py-2.5 font-medium text-center">监控状态</th>
            <th class="px-4 py-2.5 font-medium text-center">已录制</th>
            <th class="px-4 py-2.5 font-medium text-center">操作</th>
          </tr>
        </thead>
        <tbody>
          <tr
            v-for="room in rooms"
            :key="room.id"
            class="border-t border-slate-100 hover:bg-slate-50/60 transition-colors"
          >
            <!-- 启用 -->
            <td class="px-4 py-2.5 text-center align-middle whitespace-nowrap">
              <SwToggle :model-value="room.enabled" @update:model-value="(v) => emit('toggle', room, v)" />
            </td>
            <!-- 主播 -->
            <td class="px-4 py-2.5">
              <div class="flex items-center gap-2">
                <img
                  v-if="api.coverOf(room)"
                  :src="api.coverOf(room) ?? ''"
                  alt=""
                  class="w-7 h-7 rounded-md object-cover bg-slate-100 shrink-0"
                  referrerpolicy="no-referrer"
                  @error="api.onRoomCoverError(room)"
                />
                <span
                  v-else
                  class="w-7 h-7 rounded-md bg-slate-100 text-slate-400 text-[11px] font-semibold flex items-center justify-center shrink-0"
                >
                  {{ (room.name || room.runtime.host_name || '?').slice(0, 1) }}
                </span>
                <a
                  :href="room.live_url"
                  target="_blank"
                  rel="noreferrer"
                  class="font-medium text-slate-800 hover:text-blue-600 truncate max-w-[160px] block"
                  :title="room.name || room.runtime.host_name || room.live_url"
                >
                  {{ room.name || room.runtime.host_name || room.id.slice(0, 8) }}
                </a>
                <!-- 最近一次探测失败的易懂提示（原始 code 放 title，便于排查） -->
                <span
                  v-if="api.errLabel(room)"
                  class="text-[11px] text-red-500 shrink-0"
                  :title="`${room.runtime.last_error?.code ?? ''} ${room.runtime.last_error?.message ?? ''}`"
                >
                  {{ api.errLabel(room) }}
                </span>
              </div>
            </td>
            <!-- 直播间标题：探测拿到标题前别直接甩 URL（首屏闪一串链接），
                 空态显示「检测中…」，完整 URL 留在悬浮提示里便于核对。 -->
            <td
              class="px-4 py-2.5 text-slate-600 max-w-[280px] truncate"
              :title="room.runtime.room_name || room.live_url"
            >
              <span v-if="room.runtime.room_name">{{ room.runtime.room_name }}</span>
              <span v-else class="text-slate-400">检测中…</span>
            </td>
            <!-- 平台 -->
            <td class="px-4 py-2.5 text-center">
              <span class="inline-block px-2 py-0.5 rounded border border-slate-200 text-xs text-slate-500">
                {{ api.roomPlatformLabel(room) }}
              </span>
            </td>
            <!-- 房间状态：上游直播事实（在线/私秀/离线/需登录…） -->
            <td class="px-4 py-2.5 text-center align-middle whitespace-nowrap">
              <span class="text-xs font-medium inline-flex items-center gap-1.5" :class="api.statusClass(room)">
                <span v-if="api.isLive(room)" class="w-1.5 h-1.5 rounded-full bg-green-500"></span>
                <span v-else-if="api.showKind(room)" class="w-1.5 h-1.5 rounded-full" :class="api.statusDotClass(room)"></span>
                {{ api.statusText(room) }}
              </span>
            </td>
            <!-- 监控状态：正在录制 / 重试中 / 等待开播 / 停止监控（录制字节挂在下面）。
                 两行内容用 py-1 + leading-4/leading-3 压到与单行单元格同高（36px），
                 避免出现字节那行时把整行表格撑高。 -->
            <td class="px-4 py-1 text-center align-middle whitespace-nowrap">
              <div class="inline-flex items-center gap-1.5 leading-4">
                <span class="text-xs font-medium" :class="api.monitorClass(room)">{{ api.monitorText(room) }}</span>
                <span
                  v-if="api.isRec(room) && api.gapsOf(room) > 0"
                  class="text-[11px] text-amber-500 font-mono"
                  :title="`已丢 ${api.gapsOf(room)} 片（CDN 跳号）`"
                >
                  ⚠{{ api.gapsOf(room) }}片
                </span>
              </div>
              <div
                v-if="api.isRec(room) && api.statusLine2(room)"
                class="text-[11px] font-mono leading-3 text-red-400/80"
              >
                {{ api.statusLine2(room) }}
              </div>
            </td>
            <!-- 已录制：本次会话录制时长 -->
            <td class="px-4 py-2.5 text-center align-middle whitespace-nowrap">
              <span v-if="api.statusLine3(room)" class="text-xs font-mono text-red-400/80">{{ api.statusLine3(room) }}</span>
              <span v-else class="text-xs text-slate-300">-</span>
            </td>
            <!-- 操作 -->
            <td class="px-4 py-2.5 text-center whitespace-nowrap">
              <button
                :title="room.important ? '重要（点击取消）' : '标记为重要'"
                class="inline-flex items-center justify-center w-7 h-7 rounded-md align-middle transition-colors"
                :class="
                  room.important
                    ? 'text-amber-400 hover:bg-amber-50'
                    : 'text-slate-300 hover:text-amber-300 hover:bg-amber-50'
                "
                @click="emit('toggleImportant', room)"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4" :fill="room.important ? 'currentColor' : 'none'" stroke="currentColor" stroke-width="1.6">
                  <path d="M12 3.2l2.8 5.7 6.3.9-4.6 4.4 1.1 6.2-5.6-3-5.6 3 1.1-6.2L3 9.8l6.2-.9z" stroke-linejoin="round" />
                </svg>
              </button>
              <button
                v-if="api.isStopping(room)"
                title="封装转移中…"
                disabled
                class="inline-flex items-center justify-center w-7 h-7 rounded-md text-orange-500 cursor-default align-middle"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4 animate-spin" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round">
                  <path d="M21 12a9 9 0 1 1-6.2-8.56" />
                </svg>
              </button>
              <button
                v-else
                :disabled="!room.enabled"
                :title="
                  !room.enabled
                    ? '请先开启「启用」'
                    : api.isMonitored(room)
                      ? '停止监控：立即结束当前录制'
                      : '开启监控：立即尝试录制，之后开播自动录'
                "
                class="inline-flex items-center justify-center w-7 h-7 rounded-md align-middle transition-colors"
                :class="
                  !room.enabled
                    ? 'text-slate-300 cursor-not-allowed'
                    : api.isMonitored(room)
                      ? 'text-red-600 bg-red-50 hover:bg-red-100'
                      : 'text-emerald-700 bg-emerald-50 hover:bg-emerald-100'
                "
                @click="emit('toggleMonitor', room)"
              >
                <!-- 监控开关：图形随状态切换（■ 停止 / ▶ 监控），点击即有明确形态变化 -->
                <svg v-if="api.isMonitored(room)" viewBox="0 0 24 24" class="w-4 h-4" fill="currentColor">
                  <rect x="6" y="6" width="12" height="12" rx="1.5" />
                </svg>
                <svg v-else viewBox="0 0 24 24" class="w-4 h-4" fill="currentColor">
                  <path d="M8 5.4v13.2a1 1 0 0 0 1.53.85l10.2-6.6a1 1 0 0 0 0-1.7L9.53 4.55A1 1 0 0 0 8 5.4z" />
                </svg>
              </button>
              <button
                title="删除"
                class="inline-flex items-center justify-center w-7 h-7 rounded-md text-slate-400 hover:text-red-600 hover:bg-red-50 align-middle ml-1"
                @click="emit('remove', room)"
              >
                <svg viewBox="0 0 24 24" class="w-4 h-4" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                  <path d="M3 6h18M8 6V4h8v2M19 6l-1 14H6L5 6" />
                </svg>
              </button>
            </td>
          </tr>
        </tbody>
      </table>
</template>
