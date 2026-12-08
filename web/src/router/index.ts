// 四个主页面（对齐 girlscam 的心智模型）：监控列表 → 文件管理 → 实时日志 → 系统设置。
// 顺序即用户操作路径：先加房间看录制 → 再翻成品 → 出问题看日志 → 最后调设置。
// `/login` 是鉴权页：后端启用 `auth_enabled` 后，未认证访问主页面会被守卫拦到这里。

import { createRouter, createWebHashHistory } from 'vue-router'
import { api, getToken } from '../api/client'

const routes = [
  { path: '/', redirect: '/monitor' },
  {
    path: '/login',
    name: 'login',
    component: () => import('../views/LoginView.vue'),
    meta: { title: '登录', public: true },
  },
  {
    path: '/monitor',
    name: 'monitor',
    component: () => import('../views/MonitorView.vue'),
    meta: { title: '监控列表' },
  },
  {
    path: '/files',
    name: 'files',
    component: () => import('../views/FilesView.vue'),
    meta: { title: '文件管理' },
  },
  {
    path: '/logs',
    name: 'logs',
    component: () => import('../views/LogsView.vue'),
    meta: { title: '日志与通知' },
  },
  {
    path: '/settings',
    name: 'settings',
    component: () => import('../views/SettingsView.vue'),
    meta: { title: '系统设置' },
  },
]

const router = createRouter({
  // hash 模式：内嵌进单二进制后由同一端口提供静态资源，history 模式会让
  // 刷新二级页时 404（除非后端再补一条 fallback 路由，没必要）。
  history: createWebHashHistory(),
  routes,
})

/** 鉴权状态只查一次：后端没开鉴权就永远不拦，开了才按 token 拦。 */
let authEnabled: boolean | null = null

router.beforeEach(async (to) => {
  // 缓存一次 `has_password`；登录/登出后可调用 `resetAuthCache()` 让它重查。
  if (authEnabled === null) {
    try {
      const s = await api.authStatus()
      // 只要设过密码（= 用户主动开了登录保护）就拦；全新未设密码则放行（开箱即用）。
      authEnabled = s.has_password
    } catch {
      // 查不到状态（网络问题）就先放行，别把用户锁死在登录页。
      authEnabled = false
    }
  }

  // 未开鉴权：任何页面都可进，登录页自动回首页。
  if (!authEnabled) {
    if (to.name === 'login') return { path: '/monitor' }
    return true
  }

  // 已开鉴权：登录页始终可进；其它页面要求有 token，否则带去 /login 并记下来源。
  if (to.name === 'login') return true
  if (!getToken()) {
    return { path: '/login', query: { redirect: to.fullPath } }
  }
  return true
})

/** 登出或启用/更换密码后调用，让守卫重新拉取鉴权状态。 */
export function resetAuthCache(): void {
  authEnabled = null
}

export default router
