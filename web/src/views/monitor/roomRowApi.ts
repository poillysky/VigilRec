// 房间表格的行内读取函数（E-02）。
//
// 表格组件只做渲染：所有「这个房间现在是什么状态」的判定仍留在页面（它们同时
// 被卡片视图与弹窗使用），通过这个接口整体传入，避免 17 个函数变成 17 个 props。

import type { Room } from '../../api/types'

/** 行内读取函数集合。 */
export interface RoomRowApi {
  /** 行内展示名：配置名 > 有效主播名 > 历史主播名 > 频道 ID。 */
  nameOf(room: Room): string
  /** 行内标题（退化成频道 ID 的脏值按空处理，显示「检测中…」）。 */
  roomTitleOf(room: Room): string
  coverOf(room: Room): string | null
  onRoomCoverError(room: Room): void
  /** 封面 `<img>` 载入后识别 1x1 占位并延迟补拉一次。 */
  onRoomCoverLoaded(room: Room, ev: Event): void
  errLabel(room: Room): string
  roomPlatformLabel(room: Room): string
  statusClass(room: Room): string
  isLive(room: Room): boolean
  showKind(room: Room): string | false | null
  statusDotClass(room: Room): string
  statusText(room: Room): string
  monitorClass(room: Room): string
  monitorText(room: Room): string
  isRec(room: Room): boolean
  isMonitored(room: Room): boolean
  isStopping(room: Room): boolean
  gapsOf(room: Room): number
  statusLine2(room: Room): string
  statusLine3(room: Room): string
}
