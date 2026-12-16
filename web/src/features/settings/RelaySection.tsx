'use client'

import { useEffect, useState } from 'react'
import { Copy, Download, Info, Radio } from 'lucide-react'
import { api } from '@/lib/api/client'
import { useAppStore } from '@/lib/stores/app'
import { useOverlay } from '@/components/overlay/OverlayContext'
import { SwToggle } from '@/components/ui/SwToggle'
import { ConfigFields, type ConfigField } from './ConfigFields'

const RELAY_FIELDS: ConfigField[] = [
  {
    path: 'relay.public_url',
    label: '对外访问地址',
    kind: 'text',
    hint: '可选',
    placeholder: 'https://example.com',
  },
  {
    path: 'relay.bind',
    label: '独立监听地址',
    kind: 'text',
    hint: '留空随机端口',
    placeholder: '127.0.0.1:0',
  },
]

/** 生成 32 位十六进制随机访问令牌（开启转发且未配置时自动写入）。 */
function randomToken(): string {
  const bytes = new Uint8Array(16)
  crypto.getRandomValues(bytes)
  return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')
}

/** 直播转发：HLS/DASH → HTTP-FLV 转推 + Rex 单文件 JS 模块。 */
export function RelaySection() {
  const settings = useAppStore((s) => s.settings)
  const updateField = useAppStore((s) => s.updateField)
  const { toast } = useOverlay()
  const [saving, setSaving] = useState(false)
  const [downloading, setDownloading] = useState(false)
  const [rexLink, setRexLink] = useState('')
  const [collectionLink, setCollectionLink] = useState('')

  const relay = (settings.relay ?? {}) as Record<string, unknown>
  const enabled = relay.enabled === true

  useEffect(() => {
    if (!enabled) return
    let alive = true
    api
      .relayRexLink()
      .then((r) => {
        if (!alive) return
        setRexLink(r.url)
        setCollectionLink(r.collection_url)
      })
      .catch(() => {
        if (alive) {
          setRexLink('')
          setCollectionLink('')
        }
      })
    return () => {
      alive = false
    }
  }, [enabled])

  async function copyLink(link: string): Promise<void> {
    if (!link) return
    try {
      await navigator.clipboard.writeText(link)
      toast('已复制导入链接', 'success')
    } catch {
      toast('复制失败，请长按链接手动复制', 'warn')
    }
  }

  async function toggle(next: boolean): Promise<void> {
    if (saving) return
    setSaving(true)
    try {
      // 首次开启时自动生成访问令牌：系统开了登录鉴权时，Rex 模块需要它来
      // 只读访问房间列表/封面；令牌只内嵌进生成的 JS，不在界面明文展示。
      const hasToken = typeof relay.token === 'string' && relay.token.trim() !== ''
      if (next && !hasToken) {
        await updateField('relay.token', randomToken())
      }
      await updateField('relay.enabled', next)
      toast(next ? '直播转发已开启' : '直播转发已关闭', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setSaving(false)
    }
  }

  async function downloadPlugin(): Promise<void> {
    if (downloading) return
    setDownloading(true)
    try {
      const js = await api.relayRexScript()
      const blob = new Blob([js], { type: 'application/javascript;charset=utf-8' })
      const url = URL.createObjectURL(blob)
      const a = document.createElement('a')
      a.href = url
      a.download = 'vigilrec-rex.js'
      document.body.appendChild(a)
      a.click()
      a.remove()
      URL.revokeObjectURL(url)
      toast('Rex 插件已下载', 'success')
    } catch (e) {
      toast((e as Error).message, 'error')
    } finally {
      setDownloading(false)
    }
  }

  return (
    <div className="flex flex-col gap-4 pb-8 pt-2">
      <div className="card flex items-center gap-3 p-4">
        <span className="flex h-11 w-11 shrink-0 items-center justify-center rounded-[12px] bg-emerald-500/15 text-emerald-600">
          <Radio size={21} />
        </span>
        <span className="min-w-0 flex-1">
          <span className="block text-[17px] font-semibold text-[var(--ink)]">直播转发</span>
          <span className="mt-0.5 flex items-center gap-1.5 text-[12px] text-[var(--mute)]">
            <span
              className={`inline-block h-1.5 w-1.5 rounded-full ${enabled ? 'bg-emerald-500' : 'bg-[var(--mute)]'}`}
            />
            {enabled
              ? '全平台直播实时转推为 HTTP-FLV（Rex 可看全量直播间）'
              : '未开启，开启后可供 Rex 等播放器直接观看'}
          </span>
        </span>
        <SwToggle
          checked={enabled}
          disabled={saving}
          ariaLabel="启用直播转发"
          onChange={(next) => void toggle(next)}
        />
      </div>

      {!enabled ? (
        <div className="ios-group">
          <div className="flex items-start gap-3 px-4 py-3">
            <Info size={16} className="mt-0.5 shrink-0 text-[var(--mute)]" />
            <div className="min-w-0 flex-1 text-[13px] leading-relaxed text-[var(--mute)]">
              开启后会把直播实时转成 HTTP-FLV，并暴露两个 Rex 播放器模块导入入口；访问令牌会自动生成并内嵌进模块
              JS，无需手动配置。
            </div>
          </div>
          <div className="ml-4 h-px bg-[var(--hairline)]" />
          <div className="px-4 py-3 text-[13px] text-[var(--mute)]">
            首页会出现「VigilRec 直播间」分区，点击房间即可观看（HTTP-FLV，软件解码）。
          </div>
        </div>
      ) : (
        <>
          <ConfigFields
            title="转发设置"
            fields={RELAY_FIELDS}
            note="对外访问地址：反代 HTTPS 时填 https://域名（只填源地址，不带路径；留空则按访问域名自动推断）。独立监听地址留空使用随机端口。"
          />

          <div>
            <div className="ios-group-title">Rex 插件</div>
            <div className="ios-group">
              <div className="flex items-start gap-3 px-4 py-3">
                <span className="flex h-8 w-8 shrink-0 items-center justify-center rounded-[9px] bg-sky-500/15 text-sky-500">
                  <Radio size={16} />
                </span>
                <div className="min-w-0 flex-1">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-[15px] text-[var(--ink)]">导入链接</span>
                    <button
                      type="button"
                      disabled={!rexLink}
                      onClick={() => void copyLink(rexLink)}
                      className="flex shrink-0 items-center gap-1 rounded-full px-2 py-1 text-[12px] font-medium text-[var(--brand)] active:bg-[var(--ios-fill)] disabled:opacity-40"
                    >
                      <Copy size={13} />
                      复制
                    </button>
                  </div>
                  <div className="mt-1.5 rounded-[10px] bg-[var(--ios-fill)] px-3 py-2">
                    <input
                      type="text"
                      readOnly
                      value={rexLink || '生成中…'}
                      onFocus={(e) => e.currentTarget.select()}
                      className="w-full min-w-0 bg-transparent font-mono text-[12px] text-[var(--ink)] outline-none"
                    />
                  </div>
                </div>
              </div>

              {collectionLink && (
                <>
                  <div className="ml-4 h-px bg-[var(--hairline)]" />
                  <div className="flex items-start gap-3 px-4 py-3">
                    <span className="flex h-8 w-8 shrink-0 items-center justify-center rounded-[9px] bg-indigo-500/15 text-indigo-500">
                      <Radio size={16} />
                    </span>
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center justify-between gap-2">
                        <span className="text-[15px] text-[var(--ink)]">合集链接</span>
                        <button
                          type="button"
                          onClick={() => void copyLink(collectionLink)}
                          className="flex shrink-0 items-center gap-1 rounded-full px-2 py-1 text-[12px] font-medium text-[var(--brand)] active:bg-[var(--ios-fill)]"
                        >
                          <Copy size={13} />
                          复制
                        </button>
                      </div>
                      <div className="mt-1.5 rounded-[10px] bg-[var(--ios-fill)] px-3 py-2">
                        <input
                          type="text"
                          readOnly
                          value={collectionLink}
                          onFocus={(e) => e.currentTarget.select()}
                          className="w-full min-w-0 bg-transparent font-mono text-[12px] text-[var(--ink)] outline-none"
                        />
                      </div>
                    </div>
                  </div>
                </>
              )}

              <div className="ml-4 h-px bg-[var(--hairline)]" />
              <div className="flex items-center gap-3 px-4 py-3">
                <span className="flex h-8 w-8 shrink-0 items-center justify-center rounded-[9px] bg-emerald-500/15 text-emerald-600">
                  <Download size={16} />
                </span>
                <span className="min-w-0 flex-1">
                  <span className="block text-[15px] text-[var(--ink)]">下载 JS 文件</span>
                  <span className="mt-0.5 block text-[11px] text-[var(--mute)]">
                    保存为 vigilrec-rex.js，可离线导入
                  </span>
                </span>
                <button
                  type="button"
                  disabled={downloading}
                  onClick={() => void downloadPlugin()}
                  className="flex shrink-0 items-center gap-1.5 rounded-full bg-[var(--brand)]/10 px-3 py-1.5 text-[13px] font-medium text-[var(--brand)] active:bg-[var(--brand)]/20 disabled:opacity-50"
                >
                  <Download size={14} />
                  {downloading ? '生成中…' : '下载 .js'}
                </button>
              </div>
            </div>
          </div>

          <div className="ios-group">
            <div className="flex items-start gap-3 px-4 py-3">
              <Info size={16} className="mt-0.5 shrink-0 text-[var(--mute)]" />
              <div className="min-w-0 flex-1 text-[13px] leading-relaxed text-[var(--mute)]">
                复制导入链接后粘贴到 Rex 的模块导入入口即可添加，无需下载文件。模块按平台提供全部平台的完整直播间列表与分类筛选，点击房间即可观看（HTTP-FLV，软件解码）。
              </div>
            </div>
          </div>
        </>
      )}
    </div>
  )
}
