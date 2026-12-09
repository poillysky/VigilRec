<!-- 全局确认框，配合 `ui.confirmModal()` 使用（禁止原生 confirm）。 -->
<script setup lang="ts">
import { ui, uiState } from '../stores/ui'

const state = uiState
</script>

<template>
  <transition name="fade">
    <div
      v-if="state.confirm"
      class="fixed inset-0 bg-slate-900/40 backdrop-blur-[2px] flex items-center justify-center z-[90] px-4"
      @click.self="ui.resolveConfirm(false)"
    >
      <div class="bg-white rounded-2xl shadow-2xl ring-1 ring-slate-900/5 w-full max-w-sm overflow-hidden">
        <div class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2">
          <span
            class="w-1 h-3.5 rounded-full"
            :class="state.confirm.danger ? 'bg-rose-500' : 'bg-indigo-500'"
          ></span>
          <h3 class="text-sm font-semibold text-slate-800">
            {{ state.confirm.title || '确认' }}
          </h3>
        </div>
        <p class="px-5 py-4 text-sm text-slate-600 leading-relaxed whitespace-pre-wrap">{{ state.confirm.message }}</p>
        <div class="px-5 py-3 border-t border-slate-100 bg-slate-50/40 flex justify-end gap-2">
          <button
            v-if="!state.confirm.hideCancel"
            type="button"
            class="px-4 py-2 rounded-lg border border-slate-200 bg-white text-slate-600 text-sm hover:bg-slate-50"
            @click="ui.resolveConfirm(false)"
          >
            {{ state.confirm.cancelText || '取消' }}
          </button>
          <button
            type="button"
            class="px-4 py-2 rounded-lg text-white text-sm font-medium shadow-sm"
            :class="state.confirm.danger ? 'bg-rose-600 hover:bg-rose-700' : 'bg-blue-600 hover:bg-blue-700'"
            @click="ui.resolveConfirm(true)"
          >
            {{ state.confirm.confirmText || '确定' }}
          </button>
        </div>
      </div>
    </div>
  </transition>
</template>

<style scoped>
.fade-enter-from,
.fade-leave-to {
  opacity: 0;
}
.fade-enter-active,
.fade-leave-active {
  transition: opacity 0.15s;
}
</style>
