'use client'

import { useCallback, useEffect, useRef, useState } from 'react'
import { Video } from 'lucide-react'
import { cn } from '@/lib/utils'

/** 后端占位图的边长（像素）。 */
const PLACEHOLDER_SIDE = 1

/** 补拉延迟阶梯（ms）：16s 错过 15s 负缓存，之后逐步放宽，最多 3 次。 */
const RETRY_DELAYS: readonly number[] = [16_000, 90_000, 300_000]

/**
 * 封面「1×1 占位」补拉。
 *
 * 后端取图失败时返回 **200 + 1×1 透明 PNG** 而不是 404：`<img>` 不触发 error、
 * 布局也不塌，但用户看到一排空白（FC2 必须走代理时尤其明显）。这里在 `onLoad`
 * 用 `naturalWidth` 识别占位，按指数退避换 URL（加 `_r=N` 绕开浏览器长缓存）重取。
 */
export function SmartCover({
  src,
  alt = '',
  className,
  referrerPolicy,
}: {
  src: string
  alt?: string
  className?: string
  referrerPolicy?: 'no-referrer' | 'origin'
}) {
  const [times, setTimes] = useState(0)
  const [failed, setFailed] = useState(false)
  const timer = useRef<number | null>(null)

  useEffect(() => {
    return () => {
      if (timer.current !== null) window.clearTimeout(timer.current)
    }
  }, [])

  const url = times > 0 ? `${src}${src.includes('?') ? '&' : '?'}_r=${times}` : src

  const onLoad = useCallback(
    (e: React.SyntheticEvent<HTMLImageElement>) => {
      const img = e.currentTarget
      if (img.naturalWidth > PLACEHOLDER_SIDE) return
      if (times >= RETRY_DELAYS.length) return
      if (timer.current !== null) return
      timer.current = window.setTimeout(() => {
        timer.current = null
        setTimes((n) => n + 1)
      }, RETRY_DELAYS[times])
    },
    [times],
  )

  if (failed) {
    return (
      <span className={cn('flex items-center justify-center opacity-35', className)}>
        <Video size={20} strokeWidth={1.6} />
      </span>
    )
  }

  return (
    <img
      src={url}
      alt={alt}
      referrerPolicy={referrerPolicy}
      className={className}
      onLoad={onLoad}
      onError={() => setFailed(true)}
    />
  )
}
