<!-- MOUFLON 密钥表管理（二级弹窗）。
     从 `PlatformConfigModal` 里拆出来：外层弹窗只放「配置这个平台要填什么」
     （接口域名、Cookie、清晰度），密钥表这种**全局共享**的东西塞在同一张
     表单里会让两件事混在一起——它既不属于这个平台（一张表所有 Stripchat
     房间共用），又比其余字段重得多（勾选 / 同步 / 增删 / 删除确认）。

     本组件只负责两件事：
     1. 编辑全局密钥表（增 / 删 / 从 Worker 同步）——走 `/api/mouflon/*`；
     2. 勾选本平台优先匹配的 pkey 集合——结果通过 `update:selected` 回传，
        由父弹窗写进 `platforms_cfg.<id>.extra.mouflon_keys`。

     两者不混：密钥表在引擎内存（重启由内置 4 条 + Worker 重建），勾选集合
     在 config.yml 里持久化。 -->
<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import type { MouflonKey, MouflonView } from "../api/types";
import { api } from "../api/client";
import { useAppStore } from "../stores/app";
import { describeError, ui } from "../stores/ui";
import CheckBox from "./CheckBox.vue";

const props = defineProps<{
  /** 当前已选的 pkey（逗号分隔串）。 */
  modelValue: string;
  /** 平台中文名，用于标题。 */
  platformLabel: string;
}>();

const emit = defineEmits<{
  close: [];
  "update:modelValue": [value: string];
}>();

const store = useAppStore();

const keys = ref<MouflonKey[]>([]);
const view = ref<MouflonView | null>(null);
const loading = ref(false);
const syncing = ref(false);
const error = ref("");
const newPkey = ref("");
const newPdkey = ref("");

/** 两个标签页：Worker 配置 / 密钥表。默认落在「配置」——第一次进来通常是来配地址的。 */
type Tab = "worker" | "keys";
const tab = ref<Tab>("worker");

/** 已选集合。空串表示「不限制，用全部密钥」。 */
const selected = computed<string[]>(() =>
  props.modelValue
    .split(",")
    .map((x) => x.trim())
    .filter(Boolean),
);

/**
 * Worker 配置草稿。
 *
 * 三个键里 `worker_url` / `sync_interval` 走 `PUT /api/config` 的
 * `simple!` 分支；`auth_token` 走掩码分支（`crates/httpd/src/state.rs` 里
 * 掩码回写会被静默忽略，所以这里必须显示「留空表示不修改」而不是回显
 * `***`——否则用户以为 token 就是三个星号）。
 */
const workerUrl = ref("");
const authToken = ref("");
/** 明文显示 token（默认遮起来：Worker token 是写权限凭据）。 */
const showToken = ref(false);
/** 按需读回的 Worker Token 明文；不写进 authToken（那是待提交草稿）。 */
const peekedToken = ref<string | null>(null);
const peekBusy = ref(false);
const syncInterval = ref(0);
const savingWorker = ref(false);

function syncWorkerDraft(): void {
  const m = view.value;
  if (!m) return;
  workerUrl.value = m.worker_url;
  // token 永不回显：后端只给 has_auth_token，这里只显示占位
  authToken.value = "";
  syncInterval.value = m.sync_interval;
}

/**
 * 点眼睛：密文状态下先按需读回 Worker Token 明文。
 *
 * `GET /api/config` 只回 `***`，所以这里和平台密码走同一个
 * `POST /api/secret`（白名单里 `mouflon.auth_token` 是允许读的一条）。
 */
async function toggleToken(): Promise<void> {
  if (showToken.value) {
    showToken.value = false
    return;
  }
  if (peekedToken.value === null && !peekBusy.value && view.value?.has_auth_token) {
    peekBusy.value = true;
    try {
      const r = await api.readSecret("mouflon.auth_token");
      peekedToken.value = r.value;
    } catch (e) {
      ui.err(describeError(e));
      return;
    } finally {
      peekBusy.value = false;
    }
  }
  showToken.value = true;
}

/** token 输入框该显示什么：优先回读值，其次用户正在输入的草稿。 */
const tokenValue = computed(() => {
  if (authToken.value.length > 0) return authToken.value;
  return peekedToken.value ?? "";
});

/** 用户改写时丢掉旧的回读值，避免「看一眼后继续编辑」把两段拼在一起。 */
function onTokenInput(v: string): void {
  peekedToken.value = null;
  authToken.value = v;
}

async function saveWorker(): Promise<void> {
  savingWorker.value = true;
  error.value = "";
  try {
    const jobs: Array<Promise<unknown>> = [];
    if (workerUrl.value.trim() !== (view.value?.worker_url ?? "")) {
      jobs.push(
        store.updateField("mouflon.worker_url", workerUrl.value.trim()),
      );
    }
    if (syncInterval.value !== (view.value?.sync_interval ?? 0)) {
      jobs.push(store.updateField("mouflon.sync_interval", syncInterval.value));
    }
    // 只在用户真的填了才提交：留空 = 不改
    if (authToken.value.trim()) {
      jobs.push(
        store.updateField("mouflon.auth_token", authToken.value.trim()),
      );
    }
    if (!jobs.length) {
      ui.toast("没有需要保存的改动", "info");
      return;
    }
    await Promise.all(jobs);
    authToken.value = "";
    await load();
    syncWorkerDraft();
    ui.ok("Worker 配置已保存");
  } catch (e) {
    error.value = describeError(e);
  } finally {
    savingWorker.value = false;
  }
}

async function load(): Promise<void> {
  loading.value = true;
  error.value = "";
  try {
    const [list, info] = await Promise.all([api.mouflonKeys(), api.mouflon()]);
    keys.value = list;
    view.value = info;
    syncWorkerDraft();
  } catch (e) {
    error.value = describeError(e);
  } finally {
    loading.value = false;
  }
}

onMounted(load);

function emitSelection(next: string[]): void {
  // 按密钥表顺序输出：手写顺序会随点击次序漂移，diff 时看不出「到底改了什么」
  const ordered = keys.value.map((k) => k.pkey).filter((p) => next.includes(p));
  for (const p of next) if (!ordered.includes(p)) ordered.push(p);
  emit("update:modelValue", ordered.join(","));
}

function toggle(pkey: string): void {
  const cur = new Set(selected.value);
  if (cur.has(pkey)) cur.delete(pkey);
  else cur.add(pkey);
  emitSelection([...cur]);
}

function clearAll(): void {
  emit("update:modelValue", "");
}

async function syncWorker(): Promise<void> {
  syncing.value = true;
  error.value = "";
  try {
    const r = await api.mouflonSync();
    await load();
    ui.toast(
      r.added > 0
        ? `已从 Worker 补入 ${r.added} 条，共 ${r.total} 条`
        : `已是最全，共 ${r.total} 条`,
      r.added > 0 ? "ok" : "info",
    );
  } catch (e) {
    error.value = describeError(e);
  } finally {
    syncing.value = false;
  }
}

async function addKey(): Promise<void> {
  const pkey = newPkey.value.trim();
  if (!pkey) return;
  try {
    await api.mouflonAddKey(pkey, newPdkey.value.trim() || undefined);
    newPkey.value = "";
    newPdkey.value = "";
    await load();
    ui.ok("已加入密钥表");
  } catch (e) {
    error.value = describeError(e);
  }
}

async function removeKey(pkey: string): Promise<void> {
  const yes = await ui.confirm({
    title: "删除密钥",
    message: `从密钥表移除「${pkey}」？只影响本进程，重启后内置条目会回来。`,
    confirmText: "删除",
    danger: true,
  });
  if (!yes) return;
  try {
    await api.mouflonRemoveKey(pkey);
    await load();
    if (selected.value.includes(pkey)) toggle(pkey);
    ui.ok("已删除");
  } catch (e) {
    error.value = describeError(e);
  }
}

function onBackdrop(e: MouseEvent): void {
  if (e.target === e.currentTarget) emit("close");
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
        <div
          class="px-5 py-3.5 border-b border-slate-100 flex items-center gap-2"
        >
          <span class="w-2 h-2 rounded-full bg-violet-500"></span>
          <h3 class="text-base font-semibold text-slate-800">MOUFLON 密钥</h3>
          <span
            class="text-[11px] px-1.5 py-0.5 rounded-full bg-slate-100 text-slate-500"
          >
            {{ platformLabel }}
          </span>
          <button
            type="button"
            class="ml-auto w-7 h-7 shrink-0 flex items-center justify-center rounded-lg text-slate-400 hover:text-slate-700 hover:bg-slate-100 transition-colors text-lg leading-none"
            @click="emit('close')"
          >
            ×
          </button>
        </div>

        <!-- 标签页 -->
        <div class="px-5 pt-3">
          <div
            class="flex items-center gap-0.5 rounded-[9px] border border-slate-200/70 bg-slate-100/60 p-0.5"
          >
            <button
              v-for="t in [
                { id: 'worker', label: 'Worker 配置' },
                { id: 'keys', label: '密钥表' },
              ]"
              :key="t.id"
              type="button"
              class="flex-1 px-3 py-1.5 rounded-[7px] text-xs transition-colors"
              :class="
                tab === t.id
                  ? 'bg-white text-slate-900 font-medium shadow-[0_1px_2px_rgba(15,23,42,0.10)]'
                  : 'text-slate-500 hover:text-slate-700'
              "
              @click="tab = t.id as Tab"
            >
              {{ t.label }}
              <span
                v-if="t.id === 'keys'"
                class="ml-1 text-slate-400 tabular-nums"
              >
                {{ keys.length }}
              </span>
            </button>
          </div>
        </div>

        <div class="px-5 py-4 overflow-auto flex flex-col gap-3">
          <!-- Worker 配置 -->
          <section
            v-show="tab === 'worker'"
            class="rounded-xl border border-slate-200/80 overflow-hidden"
          >
            <div class="px-4 py-2.5 bg-slate-50/70 border-b border-slate-200/70 flex items-center gap-2">
              <span class="w-1 h-3.5 rounded-full bg-violet-500"></span>
              <span class="text-xs font-semibold text-slate-700">Worker 配置</span>
              <span
                v-if="view?.has_auth_token"
                class="text-[10px] px-1.5 py-[1px] rounded-full bg-emerald-50 text-emerald-600"
              >
                已鉴权
              </span>
              <button
                type="button"
                :disabled="savingWorker"
                class="ml-auto px-2.5 py-1 rounded-md border border-blue-300 text-blue-600 text-[11px] hover:bg-blue-50 disabled:opacity-40"
                @click="saveWorker"
              >
                {{ savingWorker ? "保存中…" : "保存配置" }}
              </button>
            </div>
            <div class="flex flex-col gap-2 p-3">
            <div class="flex items-center gap-2">
              <span class="w-16 shrink-0 text-[11px] text-slate-500">地址</span>
              <input
                v-model="workerUrl"
                placeholder="https://your-worker.example.com/keys（留空只用内置表）"
                class="flex-1 min-w-0 px-2.5 py-1.5 border border-slate-300 rounded-lg text-[11px] font-mono focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
              />
            </div>
            <div class="flex items-center gap-2">
              <span class="w-16 shrink-0 text-[11px] text-slate-500"
                >Token</span
              >
              <div class="relative flex-1 min-w-0">
                <input
                  :value="tokenValue"
                  @input="onTokenInput(($event.target as HTMLInputElement).value)"
                  :type="showToken ? 'text' : 'password'"
                  :placeholder="
                    view?.has_auth_token
                      ? '已设置，留空表示不修改'
                      : '可选，Bearer 鉴权'
                  "
                  class="w-full px-2.5 py-1.5 pr-8 border border-slate-300 rounded-lg text-[11px] font-mono focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
                />
                  <button
                    :disabled="peekBusy"
                    type="button"
                    class="absolute right-1 top-1/2 -translate-y-1/2 w-6 h-6 flex items-center justify-center rounded text-slate-400 hover:text-slate-700 hover:bg-slate-100"
                    :title="showToken ? '隐藏' : '显示'"
                    @click="toggleToken"
                  >
                    <svg viewBox="0 0 24 24" class="w-3.5 h-3.5" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">
                      <path d="M2 12s3.6-6.5 10-6.5S22 12 22 12s-3.6 6.5-10 6.5S2 12 2 12z" />
                      <circle cx="12" cy="12" r="2.6" />
                      <path v-if="showToken" d="M4 20 20 4" />
                    </svg>
                  </button>
              </div>
            </div>
            <div class="flex items-center gap-2">
              <span class="w-16 shrink-0 text-[11px] text-slate-500">间隔</span>
              <input
                v-model.number="syncInterval"
                type="number"
                min="0"
                class="w-24 px-2.5 py-1.5 border border-slate-300 rounded-lg text-[11px] font-mono focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
              />
              <span class="text-[11px] text-slate-400"
                >秒，0 = 仅启动时同步一次</span
              >
            </div>
            </div>
          </section>

          <!-- ===== 密钥表 ===== -->
          <template v-if="tab === 'keys'">
            <!-- 已选状态 -->
            <div class="flex items-center gap-2">
              <span class="text-xs text-slate-500">
                已选
                <span class="font-semibold text-slate-800 tabular-nums">{{
                  selected.length
                }}</span>
                / {{ keys.length }} 条
              </span>
              <span v-if="!selected.length" class="text-[11px] text-slate-400">
                （不限制，用全部）
              </span>
              <button
                v-if="selected.length"
                type="button"
                class="ml-auto text-[11px] text-slate-500 hover:text-slate-800"
                @click="clearAll"
              >
                清空选择
              </button>
            </div>

            <!-- 勾选列表 -->
            <div
              class="max-h-52 overflow-auto rounded-lg border border-slate-200 divide-y divide-slate-100"
            >
              <label
                v-for="k in keys"
                :key="k.pkey"
                class="flex items-center gap-2 px-3 py-2 cursor-pointer hover:bg-slate-50"
              >
                <CheckBox
                  :checked="selected.includes(k.pkey)"
                  @change="toggle(k.pkey)"
                />
                <span
                  class="flex-1 truncate text-[11px] font-mono text-slate-700"
                  :title="k.pkey"
                >
                  {{ k.pkey }}
                </span>
                <span
                  v-if="k.builtin"
                  class="text-[10px] px-1.5 py-[1px] rounded-full bg-slate-100 text-slate-500"
                >
                  内置
                </span>
                <span
                  v-if="k.has_keystream"
                  class="text-[10px] px-1.5 py-[1px] rounded-full bg-emerald-50 text-emerald-600"
                >
                  已恢复
                </span>
                <span
                  v-else
                  class="text-[10px] px-1.5 py-[1px] rounded-full bg-amber-50 text-amber-600"
                >
                  仅 pdkey
                </span>
                <button
                  type="button"
                  class="w-5 h-5 rounded text-slate-400 hover:text-red-600 hover:bg-red-50"
                  title="从密钥表删除"
                  @click.prevent="removeKey(k.pkey)"
                >
                  ×
                </button>
              </label>
              <div v-if="loading" class="px-3 py-3 text-[11px] text-slate-400">
                读取中…
              </div>
              <div
                v-else-if="!keys.length"
                class="px-3 py-3 text-[11px] text-slate-400"
              >
                密钥表为空
              </div>
            </div>

            <!-- 手动新增 -->
            <div class="flex items-center gap-2">
              <input
                v-model="newPkey"
                placeholder="pkey"
                class="flex-1 min-w-0 px-2.5 py-1.5 border border-slate-300 rounded-lg text-[11px] font-mono focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
              />
              <input
                v-model="newPdkey"
                placeholder="pdkey"
                class="flex-1 min-w-0 px-2.5 py-1.5 border border-slate-300 rounded-lg text-[11px] font-mono focus:outline-none focus:ring-2 focus:ring-blue-200 focus:border-blue-400"
              />
              <button
                type="button"
                :disabled="!newPkey.trim()"
                class="px-2.5 py-1.5 rounded-lg border border-blue-300 text-blue-600 text-[11px] hover:bg-blue-50 disabled:opacity-40"
                @click="addKey"
              >
                + 添加
              </button>
            </div>

            <p class="text-[11px] text-slate-400 leading-relaxed">
              密钥表在进程内存中，重启后由内置 4 条 + Worker
              重建；手动加的条目当次有效。
            </p>
          </template>

          <p v-if="error" class="text-[11px] text-red-600">{{ error }}</p>
        </div>

        <!-- 底 -->
        <div
          class="px-5 py-3 border-t border-slate-100 bg-slate-50/40 flex items-center gap-2 shrink-0"
        >
          <button
            type="button"
            :disabled="syncing"
            class="ml-auto px-3 py-1.5 rounded-lg border border-slate-200 text-slate-600 text-sm hover:bg-slate-50 disabled:opacity-50"
            @click="syncWorker"
          >
            {{ syncing ? "同步中…" : "从 Worker 同步" }}
          </button>
          <button
            type="button"
            class="px-4 py-1.5 rounded-lg bg-blue-600 text-white text-sm font-medium hover:bg-blue-700"
            @click="emit('close')"
          >
            完成
          </button>
        </div>
      </div>
    </div>
  </Teleport>
</template>
