// 封面图统一入口。
//
// 全站**不再直连任何外站图片域名**，一律走 `/api/cover?u=<原 URL>`：
// 后端取一次、落盘 `data/covers/`，之后直接读盘（见 `crates/httpd/src/cover_cache.rs`）。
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
export function coverUrl(raw: string | null | undefined): string | null {
  const u = (raw ?? '').trim()
  if (!u) return null
  // 已经是我们自己的地址就不重复包装（后端返回的就是 `/api/cover?...` 时）。
  if (u.startsWith('/api/cover')) return u
  const q = `/api/cover?u=${encodeURIComponent(u)}`
  const token = getToken()
  return token ? `${q}&token=${encodeURIComponent(token)}` : q
}
