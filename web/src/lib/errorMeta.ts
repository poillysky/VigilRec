/**
 * 错误码 → 易懂中文（唯一字典模块）。
 *
 * 原始 code 保留在 `errLabel` 调用方的 `title` 里便于排查；平台专属前缀
 * （如 `bigo.*`）经 `platformErrorLabel` 统一处理，不在业务组件里写平台判断。
 */
import type { RoomRuntime } from '@/lib/api/types'
import { platformErrorLabel } from '@/lib/platformMeta'

export const ERR_LABELS: Record<string, string> = {
  offline: '当前离线',
  probe_failed: '探测失败',
  stage_timeout: '探测超时',
  network: '网络异常',
  upstream: '平台接口异常',
  session_failed: '收流失败',
  rate_limited: '被平台限流',
  permission_denied: '无权录制',
  auth_expired: '登录已失效',
  unsupported: '不支持的流格式',
  decrypt_failed: '解密失败',
  download_failed: '下载失败',
  store_failed: '写盘失败',
  not_found: '房间不存在',
  unknown: '未知错误',
}

export function errLabel(rt: RoomRuntime): string {
  const e = rt.last_error
  if (!e) return ''
  const code = String(e.code ?? '').toLowerCase()
  if (ERR_LABELS[code]) return ERR_LABELS[code]
  if (code.startsWith('agora')) return '收流服务异常'
  const platformLabel = platformErrorLabel(code)
  if (platformLabel) return platformLabel
  if (String(e.message ?? '').includes('needLogin')) return '需要登录'
  return '探测异常'
}
