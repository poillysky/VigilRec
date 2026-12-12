// 房间表格的行内读取函数（E-02）。
//
// 表格组件只做渲染：所有「这个房间现在是什么状态」的判定仍留在页面（它们同时
// 被卡片视图与弹窗使用），通过这个接口整体传入，避免 17 个函数变成 17 个 props。

import type { Room } from '../../api/types'

/** 行内读取函数集合。 */
export interface RoomRowApi {
  coverOf(room: Room): string | null
  onRoomCoverError(room: Room): void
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
