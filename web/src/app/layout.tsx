import type { Metadata, Viewport } from 'next';
import { Providers } from './providers';
import { ShellBoot } from '@/components/layout/ShellBoot';
import { THEME_COLOR, THEME_KEY } from '@/lib/theme';
import './globals.css';

export const metadata: Metadata = {
  title: 'VigilRec',
  description: '直播录制监控与文件管理',
  manifest: '/manifest.json',
  icons: {
    icon: [
      { url: '/favicon.svg', type: 'image/svg+xml' },
      { url: '/icon-192.png', sizes: '192x192', type: 'image/png' },
      { url: '/icon-512.png', sizes: '512x512', type: 'image/png' },
    ],
    apple: [{ url: '/apple-touch-icon.png', sizes: '180x180', type: 'image/png' }],
  },
  appleWebApp: {
    capable: true,
    // default：由系统绘制状态栏底色，内容从状态栏下方开始
    statusBarStyle: 'default',
    title: 'VigilRec',
  },
  formatDetection: { telephone: false },
};

export const viewport: Viewport = {
  width: 'device-width',
  initialScale: 1,
  maximumScale: 1,
  userScalable: false,
  viewportFit: 'cover',
  // 键盘覆盖内容，不挤缩布局视口（Chrome / Android；iOS 常忽略但仍声明）
  interactiveWidget: 'overlays-content',
  // 单值：默认浅色，避免系统深色时状态栏先按 media 变黑再被脚本改回来
  themeColor: THEME_COLOR.light,
};

// 首帧同步落类，避免先渲染错误主题再跳变（颜色与 lib/theme.ts 共用同一份常量）
// 默认浅色：只有显式选了 dark，或显式选 system 且系统是深色，才落 .dark
const THEME_SCRIPT = `(function(){try{var t=localStorage.getItem('${THEME_KEY}');var d=t==='dark'||(t==='system'&&matchMedia('(prefers-color-scheme:dark)').matches);var c=d?'${THEME_COLOR.dark}':'${THEME_COLOR.light}';var h=document.documentElement;h.classList.toggle('dark',d);h.classList.toggle('theme-dark',d);h.style.colorScheme=d?'dark':'light';h.style.backgroundColor=c;document.querySelectorAll('meta[name="theme-color"]').forEach(function(m){m.setAttribute('content',c)})}catch(e){}})()`;

export default function RootLayout({
  children,
}: Readonly<{
  children: React.ReactNode;
}>) {
  return (
    <html lang="zh-CN" suppressHydrationWarning>
      <head>
        <ShellBoot />
        {/* Apply theme synchronously to prevent flash of wrong theme */}
        <script dangerouslySetInnerHTML={{ __html: THEME_SCRIPT }} />
        <link rel="apple-touch-icon" sizes="180x180" href="/apple-touch-icon.png" />
      </head>
      <body className="font-sans antialiased">
        <Providers>{children}</Providers>
      </body>
    </html>
  );
}
