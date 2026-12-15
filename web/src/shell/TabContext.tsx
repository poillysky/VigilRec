'use client';

import {
  createContext,
  useContext,
  useCallback,
  useRef,
  useState,
  useEffect,
  useSyncExternalStore,
  type ReactNode,
} from 'react';
import { unlockPinnedPage, pinDocumentScroll } from '@/lib/iosKeyboard';
import {
  initNavDepth,
  NAV_EVENT,
  makeHref,
  navPush,
  navReplace,
  currentUrl,
  tabFromHash,
  DEFAULT_TAB,
} from './nav/urlNav';

/** 主 Tab：监控列表 / 文件管理 / 日志通知 / 系统设置 */
export const TAB_ROUTES = ['/monitor', '/files', '/logs', '/settings'] as const;
export type TabRoute = (typeof TAB_ROUTES)[number];

function readTabFromLocation(): TabRoute | null {
  if (typeof window === 'undefined') return null;
  // 静态导出只有 index.html：Tab 一律走 hash，pathname 恒为 '/'
  return tabFromHash();
}

interface TabContextValue {
  activeTab: TabRoute;
  /** 当前 Tab 索引（指示条 / 轨道位移） */
  scrollProgress: number;
  scrollToTab: (tab: TabRoute) => void;
  /** 再次点击当前 Tab：子页应回到 Hub */
  tabReselect: number;
}

function subscribeTabLocation(onChange: () => void) {
  window.addEventListener('hashchange', onChange);
  window.addEventListener('popstate', onChange);
  window.addEventListener(NAV_EVENT, onChange);
  return () => {
    window.removeEventListener('hashchange', onChange);
    window.removeEventListener('popstate', onChange);
    window.removeEventListener(NAV_EVENT, onChange);
  };
}

const TabCtx = createContext<TabContextValue | null>(null);

/** 主壳内使用：VigilRec 的页面恒在 TabProvider 里，拿不到就是结构写错了。 */
export function useTabNavigation(): TabContextValue {
  const ctx = useContext(TabCtx);
  if (!ctx) throw new Error('useTabNavigation 必须在 TabProvider 内使用');
  return ctx;
}

export function TabProvider({ children }: { children: ReactNode }) {
  /** 水合前的服务端快照固定为 null，水合后自动换成真实 hash/path */
  const locatedTab = useSyncExternalStore(
    subscribeTabLocation,
    readTabFromLocation,
    () => null,
  );
  const [tabReselect, setTabReselect] = useState(0);
  /** 地址栏即 Tab 真相：返回 / 前进跨 Tab 时自动跟随 */
  const activeTab = locatedTab ?? DEFAULT_TAB;
  const scrollProgress = TAB_ROUTES.indexOf(activeTab);
  const activeTabRef = useRef<TabRoute>(activeTab);

  useEffect(() => {
    activeTabRef.current = activeTab;
  }, [activeTab]);

  useEffect(() => {
    initNavDepth();
  }, []);

  const prepareTabSwitch = useCallback(() => {
    const root = document.documentElement;
    const active = document.activeElement;
    if (active instanceof HTMLElement) {
      try {
        active.blur();
      } catch {
        /* ignore */
      }
    }
    root.dataset.keyboard = '0';
    root.style.setProperty('--keyboard-inset', '0px');
    root.style.setProperty('--form-keyboard-inset', '0px');
    root.style.setProperty('--form-lift', '0px');
    delete root.dataset.formKeyboard;
    delete root.dataset.pageLock;
    delete root.dataset.scrollLock;
    try {
      unlockPinnedPage();
      pinDocumentScroll();
    } catch {
      /* ignore */
    }
  }, []);

  const scrollToTab = useCallback(
    (tab: TabRoute) => {
      const index = TAB_ROUTES.indexOf(tab);
      if (index === -1) return;

      prepareTabSwitch();

      // 点 Tab 一律回到该栏目的主页面（根 hash），不恢复上次停在的二级页
      const rootHref = makeHref(tab);

      if (tab === activeTabRef.current) {
        setTabReselect((n) => n + 1);
        if (currentUrl() !== rootHref) navReplace(rootHref);
        return;
      }

      // 压一层历史：系统返回可以回到上一个浏览页面；
      // navPush 会触发 NAV_EVENT，activeTab 随地址栏更新。
      navPush(rootHref);
    },
    [prepareTabSwitch],
  );

  return (
    <TabCtx.Provider
      value={{
        activeTab,
        scrollProgress,
        scrollToTab,
        tabReselect,
      }}
    >
      {children}
    </TabCtx.Provider>
  );
}
