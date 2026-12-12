<!-- 概览（E-01）：磁盘水位 / 运行 KPI / 进程采样 / 录制累计 / 告警与出口。 -->
<script setup lang="ts">
import { useAppStore } from '../../stores/app'
import { useAlertStatus } from './useAlertStatus'
import { useDiskStats } from './useDiskStats'
import { useOverviewData } from './useOverviewData'
import { useProxyStatus } from './useProxyStatus'

const store = useAppStore()
const { fmtBytes, levelOf, roleLabel, usedPct, barCls, diskBad, diskWarn, diskCls,
  maxUsedPct, freeGB, totalGB, usedGB } = useDiskStats()
const { kpis, recKpis, procRows } = useOverviewData()
const { proxy, proxyBusy, proxyTested, testLeg, legLabel, failureLabel, proxyCls, proxySub } =
  useProxyStatus()
const { alert, alertBusy, alertSub, alertCls, alertConfigured, alertTested, testAlert } = useAlertStatus()
</script>

<template>
  <!-- 磁盘水位（staging 为主盘，多个域时全部列出） -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-slate-600 text-white">DISK</span>
      <span class="text-sm font-semibold text-slate-700">磁盘水位</span>
      <span class="text-[11px] text-slate-400">{{ store.disk.length }} 块盘</span>
      <span
        class="ml-auto inline-flex items-center gap-1.5 text-[11px] font-medium px-2 py-0.5 rounded-full"
        :class="
          diskBad
            ? 'text-red-600 bg-red-50'
            : diskWarn
              ? 'text-amber-600 bg-amber-50'
              : 'text-emerald-600 bg-emerald-50'
        "
      >
        <span
          class="w-1.5 h-1.5 rounded-full"
          :class="diskBad ? 'bg-red-500' : diskWarn ? 'bg-amber-500' : 'bg-emerald-500'"
        ></span>
        已用 {{ maxUsedPct.toFixed(1) }}%
      </span>
    </div>

    <div class="px-5 py-4">
    <!-- 总览：三段横向刻度 -->
    <div class="grid grid-cols-3 gap-3 mb-4">
      <div class="rounded-xl bg-gradient-to-br from-slate-50 to-white border border-slate-100 px-3.5 py-3">
        <div class="text-[11px] text-slate-500 mb-1">剩余可用</div>
        <div class="text-xl font-semibold tabular-nums tracking-tight" :class="diskCls">
          {{ freeGB.toFixed(1) }}
          <span class="text-xs font-normal text-slate-400 ml-0.5">GB</span>
        </div>
      </div>
      <div class="rounded-xl bg-gradient-to-br from-slate-50 to-white border border-slate-100 px-3.5 py-3">
        <div class="text-[11px] text-slate-500 mb-1">已用</div>
        <div class="text-xl font-semibold tabular-nums tracking-tight text-slate-700">
          {{ usedGB.toFixed(1) }}
          <span class="text-xs font-normal text-slate-400 ml-0.5">GB</span>
        </div>
      </div>
      <div class="rounded-xl bg-gradient-to-br from-slate-50 to-white border border-slate-100 px-3.5 py-3">
        <div class="text-[11px] text-slate-500 mb-1">总容量</div>
        <div class="text-xl font-semibold tabular-nums tracking-tight text-slate-700">
          {{ totalGB.toFixed(1) }}
          <span class="text-xs font-normal text-slate-400 ml-0.5">GB</span>
        </div>
      </div>
    </div>

    <div
      v-if="store.sys?.disk_low"
      class="mb-3 flex items-center gap-1.5 text-[11px] text-red-600 bg-red-50 rounded-lg px-3 py-2"
    >
      <span class="w-1.5 h-1.5 rounded-full bg-red-500 animate-pulse"></span>
      低于阈值，已暂停开新录制
    </div>

    <!-- 逐盘明细 -->
    <div class="flex flex-col gap-1.5">
      <div
        v-for="(d, i) in store.disk"
        :key="i"
        class="rounded-xl border border-slate-100 px-3.5 py-2.5 transition-colors hover:border-slate-200 hover:bg-slate-50/60"
      >
        <div class="flex items-baseline gap-2">
          <span
            class="w-1.5 h-1.5 rounded-full shrink-0 translate-y-[-2px]"
            :class="
              levelOf(d) === 'stop'
                ? 'bg-red-500'
                : levelOf(d) === 'warn'
                  ? 'bg-amber-500'
                  : 'bg-emerald-500'
            "
          ></span>
          <span class="text-[13px] font-medium text-slate-700">{{ roleLabel(d.role) }}</span>
          <span
            class="text-[11px] font-mono tabular-nums ml-auto"
            :class="
              levelOf(d) === 'stop'
                ? 'text-red-600 font-semibold'
                : levelOf(d) === 'warn'
                  ? 'text-amber-600 font-semibold'
                  : 'text-slate-600'
            "
          >
            {{ usedPct(d) }}%
          </span>
        </div>
        <div class="mt-1.5 flex items-center gap-2">
          <div class="flex-1 h-1 rounded-full bg-slate-100 overflow-hidden">
            <div
              class="h-full rounded-full transition-all duration-500"
              :class="barCls(d)"
              :style="{ width: `${Math.min(usedPct(d), 100)}%` }"
            />
          </div>
          <span class="text-[11px] font-mono tabular-nums text-slate-500 shrink-0">
            {{ fmtBytes(d.free) }} 可用
          </span>
          <span class="text-[11px] font-mono tabular-nums text-slate-400 shrink-0">
            / {{ fmtBytes(d.total) }}
          </span>
        </div>
        <div v-if="d.error" class="mt-1 text-[11px] text-red-500">{{ d.error }}</div>
      </div>
      <div
        v-if="!store.disk.length"
        class="py-6 text-center text-[11px] text-slate-400"
      >
        暂无磁盘数据
      </div>
    </div>
    </div>
  </div>

  <!-- 运行状态 KPI -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-emerald-600 text-white">STATUS</span>
      <span class="text-sm font-semibold text-slate-700">运行状态</span>
      <span class="ml-auto text-[11px] text-slate-500/90">每 5 秒刷新</span>
    </div>
    <div class="px-5 py-4 grid grid-cols-2 md:grid-cols-4 gap-2.5">
      <component
        :is="k.onClick ? 'button' : 'div'"
        v-for="k in kpis"
        :key="k.k"
        :title="k.hint"
        class="tile p-3.5 pl-4 text-left"
        :class="k.onClick ? 'cursor-pointer active:scale-[0.99]' : ''"
        @click="k.onClick?.()"
      >
        <div class="text-[11px] tracking-wide text-slate-500 mb-1.5">{{ k.k }}</div>
        <div class="text-2xl font-semibold tabular-nums tracking-tight" :class="k.c">{{ k.v }}</div>
        <div v-if="k.sub" class="text-[10px] text-slate-500 mt-0.5 truncate">{{ k.sub }}</div>
      </component>
    </div>
  </div>

  <!-- 进程采样 -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-indigo-600 text-white">PROCESS</span>
      <span class="text-sm font-semibold text-slate-700">进程采样</span>
      <span class="ml-auto text-[11px] text-slate-500/90">主进程 + 模块 + ffmpeg 分账</span>
    </div>
    <div class="px-5 py-4 grid grid-cols-2 sm:grid-cols-4 gap-2.5">
      <div v-for="p in procRows" :key="p.k" class="tile px-3 py-2 pl-4">
        <div class="text-[11px] text-slate-500">{{ p.k }}</div>
        <div class="text-sm font-semibold font-mono text-slate-800 mt-0.5">{{ p.v }}</div>
        <div class="h-1 rounded-full bg-slate-100 overflow-hidden mt-1.5">
          <div class="h-full rounded-full transition-all" :class="p.bar" :style="{ width: p.w }" />
        </div>
      </div>
    </div>
  </div>

  <!-- 录制累计 -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-blue-600 text-white">STATS</span>
      <span class="text-sm font-semibold text-slate-700">录制累计</span>
      <span class="ml-auto text-[11px] text-slate-500/90">累计统计</span>
    </div>
    <div class="px-5 py-4 grid grid-cols-2 sm:grid-cols-4 gap-2.5">
      <div
        v-for="k in recKpis"
        :key="k.k"
        class="tile p-3 pl-4"
      >
        <div class="text-[11px] tracking-wide text-slate-500 mb-1">{{ k.k }}</div>
        <div class="text-xl font-semibold tabular-nums tracking-tight" :class="k.c">{{ k.v }}</div>
      </div>
    </div>
  </div>

  <!-- 告警与出口：24h 无人值守的两个静默失败点 -->
  <div class="card border overflow-hidden">
    <div class="card-head px-5 py-3 flex items-center gap-2">
      <span class="text-[10px] font-bold px-1.5 py-0.5 rounded bg-amber-600 text-white">ALERT</span>
      <span class="text-sm font-semibold text-slate-700">告警与出口</span>
      <span class="ml-auto text-[11px] tabular-nums" :class="proxyCls">{{ proxySub }}</span>
    </div>

    <div class="px-5 py-4">
    <!-- 告警渠道 -->
    <div class="rounded-xl border border-slate-200/70 bg-slate-50/40 px-3.5 py-3">
      <div class="flex items-center gap-2.5">
        <span
          class="w-1.5 h-1.5 rounded-full shrink-0"
          :class="alertConfigured ? 'bg-emerald-500' : 'bg-red-500 animate-pulse'"
        ></span>
        <span class="text-[13px] font-semibold text-slate-700">告警渠道</span>
        <span class="text-[11px] tabular-nums" :class="alertCls">{{ alertSub }}</span>
        <button
          class="ml-auto px-2.5 py-1 rounded-lg border border-slate-200 text-[11px] font-medium text-slate-600 hover:border-blue-300 hover:text-blue-600 disabled:opacity-50"
          :disabled="alertBusy || !alert?.channels"
          @click="testAlert"
        >
          {{ alertBusy ? '发送中…' : '发送测试' }}
        </button>
      </div>
      <div v-if="!alertConfigured" class="mt-2 text-[11px] text-red-600 bg-red-50 rounded-lg px-2 py-1.5">
        未配置任何告警渠道，录制异常只会进通知中心、不会推送到手机。
      </div>
      <div v-if="alert?.list.length" class="mt-2 flex items-center gap-1.5 flex-wrap">
        <span
          v-for="c in alert.list"
          :key="c.label"
          class="text-[10px] px-1.5 py-[1px] rounded-full font-medium"
          :class="alertTested[c.label]
            ? (alertTested[c.label].ok ? 'bg-emerald-50 text-emerald-600' : 'bg-red-50 text-red-600')
            : 'bg-slate-100 text-slate-600'"
          :title="alertTested[c.label]?.error ?? c.label"
        >
          {{ c.kind }}{{ alertTested[c.label] ? (alertTested[c.label].ok ? ' ✓' : ' ✗') : '' }}
        </span>
        <span class="text-[10px] text-slate-400">去重窗口 {{ Math.round((alert.min_interval_ms ?? 0) / 1000) }}s</span>
      </div>
    </div>

    <!-- 代理三腿 -->
    <div class="mt-2 flex flex-col gap-2">
      <div
        v-for="l in proxy?.legs ?? []"
        :key="l.leg"
        class="rounded-xl border border-slate-200/70 bg-slate-50/40 px-3.5 py-2.5"
      >
        <div class="flex items-center gap-2.5">
          <span
            class="w-1.5 h-1.5 rounded-full shrink-0"
            :class="proxyTested[l.leg]
              ? (proxyTested[l.leg].ok ? 'bg-emerald-500' : 'bg-red-500')
              : l.degraded ? 'bg-amber-500' : 'bg-slate-300'"
          ></span>
          <span class="text-[13px] font-semibold text-slate-700">{{ legLabel(l.leg) }}</span>
          <span class="text-[11px] font-mono text-slate-400/90">{{ l.leg }}</span>
          <span class="text-[11px] px-1.5 py-[1px] rounded-full bg-slate-100 text-slate-600">
            {{ l.direct ? '直连' : '代理' }}
          </span>
          <span v-if="!l.direct" class="text-[11px] font-mono text-slate-500 truncate max-w-[220px]">{{ l.endpoint }}</span>
          <span v-if="l.degraded" class="text-[11px] text-amber-600 tabular-nums">降级 {{ l.degraded }}</span>
          <span
            v-if="proxyTested[l.leg]"
            class="text-[11px] tabular-nums"
            :class="proxyTested[l.leg].ok ? 'text-emerald-600' : 'text-red-600'"
          >
            {{ proxyTested[l.leg].ok ? `${proxyTested[l.leg].latency_ms}ms` : failureLabel(proxyTested[l.leg].failure) }}
            <template v-if="proxyTested[l.leg].exit_loc"> · {{ proxyTested[l.leg].exit_loc }}</template>
          </span>
          <button
            class="ml-auto px-2.5 py-1 rounded-lg border border-slate-200 text-[11px] font-medium text-slate-600 hover:border-blue-300 hover:text-blue-600 disabled:opacity-50"
            :disabled="proxyBusy === l.leg"
            @click="testLeg(l.leg)"
          >
            {{ proxyBusy === l.leg ? '探测中…' : '探测' }}
          </button>
        </div>
        <div v-if="proxyTested[l.leg] && !proxyTested[l.leg].ok" class="text-[11px] text-red-500 mt-1.5">
          {{ proxyTested[l.leg].hint }}
        </div>
      </div>
      <div v-if="!proxy" class="text-xs text-slate-400 py-1">暂无代理状态</div>
    </div>
    </div>
  </div>

</template>
