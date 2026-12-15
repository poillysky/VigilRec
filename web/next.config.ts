import path from 'node:path';
import { fileURLToPath } from 'node:url';
import type { NextConfig } from 'next';

const webDir = path.dirname(fileURLToPath(import.meta.url));
const API_PROXY =
  process.env.API_INTERNAL_BASE?.replace(/\/$/, '') || 'http://127.0.0.1:18080';

/**
 * 静态导出：产物 `web/out` 由 `crates/httpd` 的 rust-embed 内嵌进单二进制，
 * 运行时零 Node 依赖。
 *
 * `output: 'export'` 不支持 rewrites，所以只有 `next build`（production）才开
 * 导出；`next dev` 保持普通模式，靠 rewrites 把 `/api` 代理到 18080。
 * 导出后 API 与页面同源，本来就不需要代理。
 */
const isProd = process.env.NODE_ENV === 'production';

const nextConfig: NextConfig = {
  ...(isProd ? { output: 'export' as const, trailingSlash: true } : {}),
  // root 锁在本包，避免监听上层目录
  turbopack: {
    root: webDir,
    resolveAlias: {
      tailwindcss: path.join(webDir, 'node_modules/tailwindcss'),
      'tw-animate-css': path.join(webDir, 'node_modules/tw-animate-css'),
      shadcn: path.join(webDir, 'node_modules/shadcn'),
      'app-ui.css': path.join(webDir, 'src/app/app-ui.css'),
    },
  },
  devIndicators: false,
  /**
   * 关掉 Next 的响应压缩。
   *
   * dev 下 `/api/*` 走 rewrites 代理，Next 的 compress 会给 SSE 打上
   * `Content-Encoding: gzip`；压缩器按块攒缓冲，`text/event-stream` 这种
   * 长期不结束的流就永远不 flush——浏览器侧 `fetch` 已 `open`，但
   * `reader.read()` 一个字节都收不到，页面表现为「连上了但不刷新」。
   *
   * 生产不需要：静态导出后页面由 `crates/httpd` 直出，`/api` 与页面同源、
   * 不经 Next，后端也没有压缩中间件。
   */
  compress: false,
  images: { unoptimized: true },
  /**
   * 关掉 React StrictMode 的双挂载。
   *
   * dev 下 StrictMode 会「挂载 → 立即清理 → 再挂载」，effect 里的 SSE 建连
   * 刚发出就被 abort，控制台刷 `net::ERR_ABORTED`，Next 把它当成错误弹全屏浮层，
   * 浮层是全屏 shadow DOM，会拦掉整页点击（表现为「底部导航点不动」）。
   *
   * 生产构建本来就不跑 StrictMode，这里关掉只影响 dev 的重复渲染检查。
   */
  reactStrictMode: false,
  experimental: {
    // 资源上传/下载可达数 GB，放宽代理超时
    proxyTimeout: 3_600_000,
  },
  ...(isProd
    ? {}
    : {
        async rewrites() {
          return [{ source: '/api/:path*', destination: `${API_PROXY}/api/:path*` }];
        },
      }),
};

export default nextConfig;
