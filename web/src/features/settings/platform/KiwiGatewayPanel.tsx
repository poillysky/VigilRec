'use client'

import { InfoRow } from './InfoRow'

/**
 * Kiwi 网关链路（鲍鱼 / 多彩共用）——只读展示当前的真实链路参数。
 *
 * 链路（2026-12-18 v37 实测，App 同款）：
 *   1. UDP 53 直问 223.6.6.6（App 写死的公共 DNS）→ 查登记子域
 *      `0c03735124fa3812a340469dbe3b29f1.aliyunl.com` → 106.55.158.133
 *   2. UDP 8003 引导（handler 0302，device_json）→ 返回节点池
 *   3. 节点池 `kiwi_go` gid==67 节点 → 房间列表 / 详情 / 登录 / Agora 签发
 */
export function KiwiGatewayPanel() {
  return (
    <div className="flex flex-col gap-3">
      <div className="ios-group-title">Kiwi 网关（鲍鱼 / 多彩共用）</div>
      <div className="ios-group">
        <InfoRow label="引导 DNS" value="223.6.6.6" />
        <InfoRow
          label="登记子域"
          value="0c03735124fa3812a340469dbe3b29f1.aliyunl.com"
          title="0c03735124fa3812a340469dbe3b29f1.aliyunl.com → 106.55.158.133"
        />
        <InfoRow label="引导端口" value="8003 (UDP)" />
        <InfoRow label="节点池路由" value="kiwi_go · gid==67" />
      </div>
      <div className="px-1 text-[13px] text-[var(--mute)]">
        链路：223.6.6.6 DNS 查登记子域 → 106.55.158.133 → UDP 8003 引导 → 节点池 kiwi_go
        gid==67 节点（房间列表/详情、登录、Agora 签发共用）。
      </div>
    </div>
  )
}
