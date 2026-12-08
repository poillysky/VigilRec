// 通知中心 i18n 文案表（docs/2-分层设计/18-通知与告警分发.md §7）。
//
// 后端 push_i18n 透传的 message_key 有两种形态：
//   - 裸键 `disk_low`（BusEvent.message_key 的历史形态，也是本文的索引键）；
//   - 带命名空间 `notify.disk_low`（Event::i18n_key / push_i18n.message_key）。
// 这里统一收敛：查表前先剥掉 `notify.` 前缀，两种形态命中同一条文案。
// 未收录的 key 原样返回——新增告警键时先看到裸键，比显示「未知通知」更利于排查。

/** 已知通知键 → 中文显示文案。 */
export const NOTIFY_MESSAGES: Record<string, string> = {
  disk_low: '磁盘空间不足',
  disk_ok: '磁盘空间已恢复',
  disk_error: '磁盘探测失败',
  cookie_invalid: '平台鉴权失效',
  // auth_expired 是 cookie_invalid 在旧渠道/运维口径里的别名。
  auth_expired: '登录凭据已过期',
  decrypt_failed: '解密失败',
  permanent_error: '不可恢复错误',
  room_backoff: '房间进入退避',
  room_phase: '房间阶段切换',
  stream_changed: '直播流切换重连',
  proxy_degraded: '代理质量下降',
  proxy_exit_mismatch: '代理出口地区异常',
  recording_gaps_growing: '录制缺口持续增长',
  ffmpeg_fallback_spike: 'ffmpeg 兜底激增',
  record_start: '开始录制',
  record_stop: '录制结束',
  title_changed: '直播间标题变更',
  host_changed: '主播信息变更',
}

/**
 * 把 message_key 翻译成中文文案。
 *
 * 剥前缀只认 `notify.` 一次，避免 `notify.notify.disk_low` 这类畸形键
 * 被静默收敛——畸形数据应该原样暴露。
 */
export function notifyMessageKey(key: string | null | undefined): string {
  if (!key) return ''
  const bare = key.startsWith('notify.') ? key.slice('notify.'.length) : key
  return NOTIFY_MESSAGES[bare] ?? key
}
