'use client'

import { useEffect } from 'react'
import { AppFrame } from '@/components/layout/AppFrame'
import { AuthScreen } from '@/features/auth/AuthScreen'
import { useAuth } from './AuthProvider'

/**
 * 认证门闸。
 *
 * VigilRec 是单页 hash 路由（pathname 恒为 `/`），所以不需要 Next 路由跳转，
 * 只按认证状态决定渲染登录页还是业务壳。
 */
export function AuthGate({ children }: { children: React.ReactNode }) {
  const { status, refresh } = useAuth()

  useEffect(() => {
    // 从后台切回前台时复核一次会话（token 可能已在服务端失效）
    const onVisible = () => {
      if (document.visibilityState === 'visible') void refresh()
    }
    document.addEventListener('visibilitychange', onVisible)
    return () => document.removeEventListener('visibilitychange', onVisible)
  }, [refresh])

  if (status === 'loading') {
    return (
      <AppFrame>
        <div className="auth-boot" aria-busy="true" aria-label="加载中" />
      </AppFrame>
    )
  }

  if (status === 'offline') {
    return (
      <AppFrame>
        <div className="auth-viewport">
          <div className="auth-offline" role="alert">
            <p className="auth-offline__title">无法连接服务器</p>
            <p className="auth-offline__hint">请检查网络，或确认 vigilrecd 是否在运行。</p>
            <button type="button" className="auth-offline__retry" onClick={() => void refresh()}>
              重试
            </button>
          </div>
        </div>
      </AppFrame>
    )
  }

  if (status === 'anonymous') {
    return (
      <AppFrame>
        <div className="auth-viewport">
          <AuthScreen />
        </div>
      </AppFrame>
    )
  }

  return <>{children}</>
}
