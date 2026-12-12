// 配置表单机制（E-01 第一步）：把「草稿 + 脏字段 + 逐字段保存」这套原语从
// SettingsView 里抽出来，页面与各域子组件共用同一份实现。
//
// 设计约束：
// - 单字段更新（不整份 PUT）：后端按字段粒度做乐观锁，一个冲突不影响其它字段；
// - 数字字段按配置里原有类型提交，避免 `"30"` 把 number 覆盖成 string；
// - 草稿只存未提交的文本，提交成功即删除，`dirty` 与顶部提示条同源。
import { computed, ref } from 'vue'
import { useAppStore } from '../../stores/app'
import { describeError, ui } from '../../stores/ui'

function createForm() {
  const store = useAppStore()

  const settings = computed(() => store.settings as Record<string, unknown>)

  function obj(v: unknown): Record<string, unknown> {
    return v && typeof v === 'object' ? (v as Record<string, unknown>) : {}
  }
  function section(name: string): Record<string, unknown> {
    return obj(settings.value[name])
  }
  function str(sec: string, key: string): string {
    const v = section(sec)[key]
    return typeof v === 'string' ? v : ''
  }
  function num(sec: string, key: string, fallback = 0): number {
    const v = section(sec)[key]
    return typeof v === 'number' ? v : fallback
  }
  function flag(sec: string, key: string): boolean {
    return section(sec)[key] === true
  }

  /** 按点号路径读当前配置值，用来判断该字段提交成数字还是字符串。 */
  function readPath(field: string): unknown {
    let cur: unknown = settings.value
    for (const p of field.split('.')) {
      if (cur && typeof cur === 'object') cur = (cur as Record<string, unknown>)[p]
      else return undefined
    }
    return cur
  }

  /** 按点号路径取数值：用于 `recorder.flv.*` 这类二级分组字段。 */
  function numPath(field: string, fallback = 0): number {
    const v = readPath(field)
    return typeof v === 'number' ? v : fallback
  }

  /** 脏字段集合：改了但还没提交的字段名，用于顶部提示条。 */
  const dirty = ref<Set<string>>(new Set())
  const drafts = ref<Record<string, string>>({})
  /** 顶部「保存」进行中，防重复点击。 */
  const saving = ref(false)

  function draft(field: string, value: string | number): string {
    return drafts.value[field] ?? String(value)
  }
  function setDraft(field: string, value: string): void {
    drafts.value[field] = value
    dirty.value = new Set(dirty.value).add(field)
  }

  /** 顶部「保存」：把所有未提交的草稿一次性提交。
      数字字段（配置里本来就是 number）转 number 提交，其余按 trim 后的字符串提交。 */
  async function saveAll(): Promise<void> {
    const fields = [...dirty.value]
    if (!fields.length) {
      ui.toast('没有需要保存的改动', 'info')
      return
    }
    saving.value = true
    let ok = 0
    const failed: string[] = []
    for (const f of fields) {
      const raw = drafts.value[f]
      if (raw === undefined) continue
      const isNum = typeof readPath(f) === 'number'
      if (isNum && (!Number.isFinite(Number(raw)) || Number(raw) < 0)) {
        failed.push(f)
        ui.warn(`${f}：请输入非负数字`)
        continue
      }
      try {
        await store.updateField(f, isNum ? Math.trunc(Number(raw)) : raw.trim())
        delete drafts.value[f]
        dirty.value.delete(f)
        ok += 1
      } catch (e) {
        failed.push(f)
        ui.err(`${f}：${describeError(e)}`)
      }
    }
    dirty.value = new Set(dirty.value)
    saving.value = false
    if (ok && !failed.length) ui.ok(`已保存 ${ok} 项`)
    else if (ok) ui.warn(`已保存 ${ok} 项，${failed.length} 项失败`)
    else if (failed.length) ui.err(`${failed.length} 项保存失败`)
  }

  /** 即时保存单字段：开关/下拉这类没有草稿态的控件直接落库。 */
  async function setField(field: string, value: unknown): Promise<void> {
    try {
      await store.updateField(field, value)
      ui.ok('已保存')
    } catch (e) {
      ui.err(describeError(e))
    }
  }

  return {
    settings,
    obj,
    section,
    str,
    num,
    flag,
    numPath,
    readPath,
    dirty,
    drafts,
    saving,
    draft,
    setDraft,
    saveAll,
    setField,
  }
}

type ConfigForm = ReturnType<typeof createForm>

let form: ConfigForm | null = null

/** 单例：一个设置页只应有一套未提交草稿与脏字段，页面与各域子组件共用。 */
export function useConfigForm(): ConfigForm {
  form ??= createForm()
  return form
}
