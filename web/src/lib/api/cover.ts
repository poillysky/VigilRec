// 封面图统一入口。
//
// 全站**不再直连任何外站图片域名**，一律走 `/api/cover?u=<原 URL>`：
// 后端取一次、落盘 `data/state/covers/`，之后直接读盘（见 `crates/httpd/src/cover_cache.rs`）。
//
// 这么做的三个理由：
// 1. 外站封面会失效（鲍鱼 9 个子平台里 7 个已经 404），缓存住之后不会再每次
//    打开弹窗都重打一遍 404；
// 2. 列表首屏不用等外站 CDN；
// 3. 不把用户 IP / Referer 送给每个封面域名。
//
// `<img>` 无法自定义请求头，所以 token 只能走 query。后端 `token_from_request`
// 本来就认 `?token=`（SSE 也是这么做的），复用同一条通路。

import { getToken } from './client'

/** 包装成带缓存的封面地址；`raw` 为空时返回 `null`（调用方据此走占位块）。 */
export function coverUrl(
  raw: string | null | undefined,
  platform?: string | null,
): string | null {
  const u = (raw ?? '').trim()
  if (!u) return null
  // 已经是我们自己的地址就不重复包装（后端返回的就是 `/api/cover?...` 时）。
  if (u.startsWith('/api/cover')) return u
  let q = `/api/cover?u=${encodeURIComponent(u)}`
  const token = getToken()
  if (token) q += `&token=${encodeURIComponent(token)}`
  // 带上平台：后端按 `platforms.<p>.use_proxy` 决定这张封面走不走代理。
  const p = (platform ?? '').trim()
  if (p) q += `&p=${encodeURIComponent(p)}`
  return q
}

/**
 * 按**主播名**取封面：`/api/cover?n=<主播名>`。
 *
 * 多彩现在有真封面（`duocai-img://` 伪 URL，后端直连 7955 取图解密）；仅当房间
 * 没有封面时才回退到这里——按归一化名查本地名字索引：**本地命中即零外站**。
 *
 * `name` 为空返回 `null`（调用方走首字母占位块）。
 */
export function coverNameUrl(
  name: string | null | undefined,
  platform?: string | null,
): string | null {
  const n = (name ?? '').trim()
  if (!n) return null
  let q = `/api/cover?n=${encodeURIComponent(n)}`
  const token = getToken()
  if (token) q += `&token=${encodeURIComponent(token)}`
  const p = (platform ?? '').trim()
  if (p) q += `&p=${encodeURIComponent(p)}`
  return q
}
