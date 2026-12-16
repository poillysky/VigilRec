'use client'

import { ConfigFields } from '../ConfigFields'

/**
 * Kiwi 网关参数（鲍鱼 / 多彩共用）。
 *
 * 读写全局 `config.kiwi.*`：主网关（房间列表/详情）、登录与 Agora 签发网关、
 * 节点池引导地址。两个平台的「进阶」页展示的是同一份配置。
 */
export function KiwiGatewayPanel() {
  return (
    <div className="flex flex-col gap-3">
      <ConfigFields
        title="Kiwi 网关（鲍鱼 / 多彩共用）"
        fields={[
          {
            path: 'kiwi.bootstrap_host',
            label: '节点池引导地址',
            kind: 'text',
            wide: true,
            placeholder: '75a89a88ffdd4b5eab6d58994a3854a0.aliyunl.com',
          },
          { path: 'kiwi.bootstrap_port', label: '节点池引导端口', kind: 'number', min: 1 },
          {
            path: 'kiwi.host',
            label: '房间列表/详情与 Agora 签发网关地址',
            kind: 'text',
            wide: true,
            placeholder: '123.207.49.60',
          },
          {
            path: 'kiwi.port',
            label: '房间列表/详情与 Agora 签发网关端口',
            kind: 'number',
            min: 1,
          },
          {
            path: 'kiwi.legacy_host',
            label: '登录 / Agora 兜底网关地址',
            kind: 'text',
            wide: true,
            placeholder: '162.14.199.148',
          },
          {
            path: 'kiwi.legacy_port',
            label: '登录 / Agora 兜底网关端口',
            kind: 'number',
            min: 1,
          },
        ]}
        note="链路：节点池引导 → 房间列表/详情与 Agora 签发（主网关）→ 登录 / Agora 兜底（旧网关）。鲍鱼与多彩共用同一套 Kiwi 网关；留空或端口 0 时回落内置默认，修改后下一次探测/签发生效。"
      />
    </div>
  )
}
