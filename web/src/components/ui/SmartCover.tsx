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
  loading,
}: {
  src: string
  alt?: string
  className?: string
  referrerPolicy?: 'no-referrer' | 'origin'
  loading?: 'lazy' | 'eager'
}) {
  const [state, setState] = useState<{ src: string; times: number; failed: boolean }>({
    src,
    times: 0,
    failed: false,
  })
  const timer = useRef<number | null>(null)

  // 用「状态里记住 src」派生重置，避免 src 变化时 setState 触发级联渲染或靠换
  // key 重挂载（重挂载会让 <img> 先空一帧再加载，封面刷新就闪烁）。
  const same = state.src === src
  const times = same ? state.times : 0
  const failed = same ? state.failed : false

  // src 变化或卸载时清理旧的重试定时器（不在这里 setState）。
  useEffect(() => {
    return () => {
      if (timer.current !== null) {
        window.clearTimeout(timer.current)
        timer.current = null
      }
    }
  }, [src])

  const url = times > 0 ? `${src}${src.includes('?') ? '&' : '?'}_r=${times}` : src

  const onLoad = useCallback(
    (e: React.SyntheticEvent<HTMLImageElement>) => {
      const img = e.currentTarget
      if (img.naturalWidth > PLACEHOLDER_SIDE) return
      if (times >= RETRY_DELAYS.length) return
      if (timer.current !== null) return
      timer.current = window.setTimeout(() => {
        timer.current = null
        setState((prev) =>
          prev.src === src ? { ...prev, times: prev.times + 1 } : { src, times: 1, failed: false },
        )
      }, RETRY_DELAYS[times])
    },
    [src, times],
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
      loading={loading}
      decoding="async"
      onLoad={onLoad}
      onError={() =>
        setState((prev) =>
          prev.src === src ? { ...prev, failed: true } : { src, times: 0, failed: true },
        )
      }
    />
  )
}
