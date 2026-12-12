// 域 Profile 表单（E-01）：`profiles.<id>.*` 的读取原语与草稿提交。
//
// 与 `useConfigForm` 的分工：后者管全局段（`record`/`output`/`net`…），本文件
// 只管「某个域」的字段。两者都是单例——设置页同一时刻只编辑一个域，草稿需在
// 概览/录制/归档/平台各分区之间共享，否则切分区就会丢掉未提交的输入。
import { computed, ref } from 'vue'
import { useAppStore } from '../../stores/app'
import { describeError, ui } from '../../stores/ui'
import { useConfigForm } from './useConfigForm'

function createProfileForm() {
  const store = useAppStore()
  const { obj, settings } = useConfigForm()

  const profiles = computed<Record<string, Record<string, unknown>>>(() =>
    Object.fromEntries(Object.entries(obj(settings.value.profiles)).map(([id, v]) => [id, obj(v)])),
  )
  const profileIds = computed(() => Object.keys(profiles.value).sort())
  const selectedProfile = ref('')
  const activeProfile = computed(() => {
    const id =
      selectedProfile.value && profiles.value[selectedProfile.value] ? selectedProfile.value : profileIds.value[0]
    return id ?? ''
  })
  const currentProfile = computed(() => (activeProfile.value ? (profiles.value[activeProfile.value] ?? {}) : {}))

  /**
   * 取 profile 的某个分组；`group` 传空串表示 **profile 顶层**。
   *
   * `kind` / `storage_root` / `poll_base_sec` / `pipeline_ref` 都直接挂在
   * `ProfileConfig` 顶层，不属于任何分组。
   */
  function psub(group: string): Record<string, unknown> {
    if (!group) return currentProfile.value
    return obj(currentProfile.value[group])
  }
  function pstr(group: string, key: string): string {
    const v = psub(group)[key]
    return typeof v === 'string' ? v : ''
  }
  function pnum(group: string, key: string, fallback = 0): number {
    const v = psub(group)[key]
    return typeof v === 'number' ? v : fallback
  }
  /** 布尔字段：`Option<bool>` 未写时按域类型默认（成人域开启）。 */
  function pflag(group: string, key: string, fallback = false): boolean {
    const v = psub(group)[key]
    return typeof v === 'boolean' ? v : fallback
  }
  /** 字节字段按 GB 展示（`disk_watermark.reserve_bytes`）。 */
  function pgb(group: string, key: string): number {
    const v = psub(group)[key]
    return typeof v === 'number' ? Math.round(v / 1024 ** 3) : 0
  }

  const pdrafts = ref<Record<string, string>>({})
  function pdraft(field: string, value: string | number): string {
    return pdrafts.value[field] ?? String(value)
  }
  function setPdraft(field: string, value: string): void {
    pdrafts.value[field] = value
  }

  async function commitBytesGb(field: string, raw: string | undefined): Promise<void> {
    if (raw === undefined) return
    const n = Number(raw)
    if (!Number.isFinite(n) || n < 0) {
      ui.warn('请输入非负整数')
      return
    }
    try {
      await store.updateField(field, Math.trunc(n * 1024 ** 3))
      delete pdrafts.value[field]
      ui.ok('已保存')
    } catch (e) {
      ui.err(describeError(e))
    }
  }

  function pf(name: string): string {
    return `profiles.${activeProfile.value}.${name}`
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
      delete pdrafts.value[field]
      ui.ok('已保存')
    } catch (e) {
      ui.err(describeError(e))
    }
  }

  async function setProfileField(field: string, v: unknown): Promise<void> {
    try {
      await store.updateField(field, v)
      ui.ok('已保存')
    } catch (e) {
      ui.err(describeError(e))
    }
  }

  return {
    profiles,
    profileIds,
    selectedProfile,
    activeProfile,
    currentProfile,
    psub,
    pstr,
    pnum,
    pflag,
    pgb,
    pdrafts,
    pdraft,
    setPdraft,
    commitBytesGb,
    pf,
    commitProfile,
    setProfileField,
  }
}

type ProfileForm = ReturnType<typeof createProfileForm>

let form: ProfileForm | null = null

/** 单例：与 `useConfigForm()` 同理由页面与域组件共享。 */
export function useProfileForm(): ProfileForm {
  form ??= createProfileForm()
  return form
}
