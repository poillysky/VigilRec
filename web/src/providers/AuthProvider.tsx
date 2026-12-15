'use client'

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react'
import { api, getToken, setToken } from '@/lib/api/client'

/** loading：探测中；anonymous：未登录/首次使用；authenticated：已登录；offline：服务端不可达 */
type Status = 'loading' | 'anonymous' | 'authenticated' | 'offline'

interface AuthContextValue {
  status: Status
  /** 已设置的用户名（首次使用为空） */
  username: string
  /** 后端还没设过密码 = 首次使用，必须走注册 */
  needsSetup: boolean
  login: (username: string, password: string) => Promise<void>
  /** 首次创建管理员账号（等价于「注册」） */
  setup: (username: string, password: string) => Promise<void>
  logout: () => Promise<void>
  refresh: () => Promise<void>
}

const AuthCtx = createContext<AuthContextValue | null>(null)

export function AuthProvider({ children }: { children: ReactNode }) {
  const [status, setStatus] = useState<Status>('loading')
  const [username, setUsername] = useState('')
  const [needsSetup, setNeedsSetup] = useState(false)

  const refresh = useCallback(async () => {
    try {
      const s = await api.authStatus()
      setNeedsSetup(!s.has_password)
      setUsername(s.username ?? '')
      setStatus(s.has_password && getToken() ? 'authenticated' : 'anonymous')
    } catch (e) {
      // 页面刷新 / HMR 主动取消的请求不是故障，保持原状态
      if ((e as Error)?.name === 'AbortError') return
      // 只有服务端明确拒绝才回登录；网络抖动进入 offline，避免把已登录用户踢回登录页
      setStatus((prev) => (prev === 'authenticated' ? prev : 'offline'))
    }
  }, [])

  useEffect(() => {
    let alive = true
    api.authStatus().then(
      (s) => {
        if (!alive) return
        setNeedsSetup(!s.has_password)
        setUsername(s.username ?? '')
        setStatus(s.has_password && getToken() ? 'authenticated' : 'anonymous')
      },
      (e: unknown) => {
        // 页面刷新 / HMR 取消的请求不是故障
        if ((e as Error)?.name === 'AbortError') return
        if (alive) setStatus((prev) => (prev === 'authenticated' ? prev : 'offline'))
      },
    )
    return () => {
      alive = false
    }
  }, [])

  // 任意请求返回 401（token 过期 / 被踢）时立刻回到未登录态
  useEffect(() => {
    const onUnauthorized = () => {
      setStatus('anonymous')
    }
    window.addEventListener('vigilrec:unauthorized', onUnauthorized)
    return () => {
      window.removeEventListener('vigilrec:unauthorized', onUnauthorized)
    }
  }, [])

  const value = useMemo<AuthContextValue>(
    () => ({
      status,
      username,
      needsSetup,
      refresh,
      async login(u, p) {
        await api.authLogin(u, p)
        setUsername(u)
        setNeedsSetup(false)
        setStatus('authenticated')
      },
      async setup(u, p) {
        await api.authSetup(u, p)
        await api.authLogin(u, p)
        setUsername(u)
        setNeedsSetup(false)
        setStatus('authenticated')
      },
      async logout() {
        try {
          await api.authLogout()
        } catch {
          // 后端不可达也要清掉本地 token，否则页面会卡在「已登录但全 401」
          setToken(null)
        }
        setStatus('anonymous')
      },
    }),
    [status, username, needsSetup, refresh],
  )

  return <AuthCtx.Provider value={value}>{children}</AuthCtx.Provider>
}

export function useAuth() {
  const ctx = useContext(AuthCtx)
  if (!ctx) throw new Error('useAuth must be used within AuthProvider')
  return ctx
}
