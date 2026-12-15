'use client';

import { useEffect } from 'react';
import { initTheme } from '@/lib/theme';
import { AuthProvider } from '@/providers/AuthProvider';
import { AppViewport } from '@/components/layout/AppViewport';
import { OverlayProvider } from '@/components/overlay/OverlayContext';

export function Providers({ children }: { children: React.ReactNode }) {
  // 主题：#theme-dark 类名全站生效，跟随系统时随系统切换
  useEffect(() => initTheme(), []);

  return (
    <>
      <AppViewport />
      <AuthProvider>
        <OverlayProvider>{children}</OverlayProvider>
      </AuthProvider>
    </>
  );
}
