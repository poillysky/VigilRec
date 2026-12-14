// 封面「1x1 占位」的统一补拉。
//
// # 为什么需要
//
// 后端取图失败（代理瞬断、上游 RST、超时）时返回 **200 + 1x1 透明 PNG** 而不是
// 404/5xx：这样 `<img>` 不触发 `@error`，布局也不会塌。代价是前端**看不出失败**
// ——`<img>` 是好的，只是内容透明，用户看到一排空白（FC2 必须走代理，尤其明显）。
//
// 所以所有封面 `<img>` 都要在 `@load` 里用 `naturalWidth` 识别占位，并按指数
// 退避补拉：后端网络类失败负缓存 15s，第一次等 16s 正好错过它。
//
// 这一层与「真实 404」的 `@error` 分支互补：`@error` 处理坏 URL/同名兜底，
// 这里处理「成功了但拿到占位」。

import { ref } from 'vue'

/** 后端占位图的边长（像素）。 */
const PLACEHOLDER_SIDE = 1

/** 补拉延迟阶梯（ms）：16s 错过 15s 负缓存，之后逐步放宽，最多 3 次。 */
const RETRY_DELAYS: readonly number[] = [16_000, 90_000, 300_000]

export function useCoverPlaceholderRetry() {
  /** 封面键 → 已补拉次数（也是 `_r` 后缀的值）。 */
  const retryCount = ref<Map<string, number>>(new Map())

  function timesOf(key: string): number {
    return retryCount.value.get(key) ?? 0
  }

  /** 给封面 URL 追加 `_r=N`（N>0 时）：换 URL 才会绕开浏览器长缓存重取。 */
  function withRetry(base: string, key: string): string {
    const n = timesOf(key)
    if (!n) return base
    return `${base}${base.includes('?') ? '&' : '?'}_r=${n}`
  }

  /** 补拉次数 +1（失败重试路径也用它），返回新的次数。 */
  function bump(key: string): number {
    const n = (retryCount.value.get(key) ?? 0) + 1
    const next = new Map(retryCount.value)
    next.set(key, n)
    retryCount.value = next
    return n
  }

  /** 清掉计数（换成同名兜底或彻底放弃时）。 */
  function reset(key: string): void {
    if (!retryCount.value.has(key)) return
    const next = new Map(retryCount.value)
    next.delete(key)
    retryCount.value = next
  }

  /** `<img>@load`：识别 1x1 占位，按阶梯排队补拉一次。 */
  function noteLoaded(key: string, ev: Event): void {
    const img = ev.target as HTMLImageElement | null
    if (!img || img.naturalWidth > PLACEHOLDER_SIDE) return
    const n = timesOf(key)
    if (n >= RETRY_DELAYS.length) return
    window.setTimeout(() => {
      // 期间可能已被 error 路径接管（计数已变），按最新次数再判断一次。
      if (timesOf(key) !== n) return
      bump(key)
    }, RETRY_DELAYS[n])
  }

  return { retryCount, timesOf, withRetry, bump, reset, noteLoaded }
}
