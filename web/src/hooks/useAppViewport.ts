'use client';

import { useEffect, useLayoutEffect } from 'react';
import {
  clearFormKeyboardInset,
  ensureFormFieldAboveKeyboard,
  isPinnedFormTyping,
  lockPinnedPage,
  PINNED_FOCUS_SEL,
  pinDocumentScroll,
  pinMainLayout,
  pinUnderlyingScrollers,
  shouldSkipViewportFight,
  unlockPinnedPage,
} from '@/lib/iosKeyboard';
import { isStandalone, shouldUseNativeShell } from '@/lib/standalone';
import { useIOSFocusGuard } from '@/hooks/useIOSFocusGuard';

const KEYBOARD_THRESHOLD = 80;
const STABILITY_MS = 120;

/**
 * 壳高固定：键盘只用 --keyboard-inset，不收缩 --app-height。
 * Push 表单不消费 inset（避免垫底上顶）；主页钉住，禁止跟键盘一起被顶走。
 */
export function useAppViewport() {
  useIOSFocusGuard(true);

  useLayoutEffect(() => {
    const applyMode = () => {
      const native = shouldUseNativeShell();
      const alone = isStandalone();
      document.documentElement.dataset.shell = native ? 'native' : 'browser';
      document.documentElement.dataset.standalone = alone ? '1' : '0';
      document.body.classList.toggle('is-native-shell', native);
      document.body.classList.toggle('is-standalone', alone);
    };
    applyMode();
    window.addEventListener('resize', applyMode);
    const mq = window.matchMedia('(display-mode: standalone)');
    mq.addEventListener?.('change', applyMode);
    return () => {
      window.removeEventListener('resize', applyMode);
      mq.removeEventListener?.('change', applyMode);
    };
  }, []);

  useEffect(() => {
    const root = document.documentElement;
    let layoutH = window.innerHeight;
    let stabilityTimer: number | null = null;
    let pendingInset = 0;

    const measureGap = () => {
      const vv = window.visualViewport;
      if (!vv) return 0;
      const ref = Math.max(layoutH, window.innerHeight);
      return Math.max(0, ref - vv.height);
    };

    const commitKeyboard = (open: boolean, inset: number) => {
      root.dataset.keyboard = open ? '1' : '0';
      root.style.setProperty('--keyboard-inset', `${open ? inset : 0}px`);
      if (!open) {
        clearFormKeyboardInset();
      }
    };

    const applyLayoutHeight = () => {
      // 键盘打开时禁止改矮壳高
      if (root.dataset.keyboard === '1') return;

      layoutH = window.innerHeight || layoutH;

      /**
       * 一律用实测高度，**standalone 也不再写 100vh**。
       *
       * iOS 26 的 PWA 里 `100vh` 比可视区高（底部工具条/Home 条区域被算进去），
       * 壳按 100vh 撑开就会把底部导航栏推出屏幕下边缘——RexHub 正是写死 100vh，
       * 所以它在真机上同样「掉」。
       *
       * `visualViewport.height` 是当前真正可见的高度；取不到时退回 innerHeight。
       */
      const vv = window.visualViewport;
      const h = Math.round(vv?.height || layoutH);
      root.style.setProperty('--app-height', `${h}px`);
    };

    const applyVisualHeight = () => {
      const vv = window.visualViewport;
      const vh = vv?.height || window.innerHeight;
      root.style.setProperty('--vv-height', `${Math.round(vh)}px`);
      if (vv) {
        root.style.setProperty(
          '--vv-offset-top',
          `${Math.round(vv.offsetTop)}px`,
        );
      }
    };

    const onViewportSignal = () => {
      applyVisualHeight();
      const gap = measureGap();
      const pinnedFormTyping = isPinnedFormTyping();

      // 钉页表单输入：vv 随联想栏微抖，勿反复开关键盘 / 锁页；仍垫高并抬输入
      if (pinnedFormTyping && gap > 24) {
        if (root.dataset.keyboard !== '1') {
          root.dataset.keyboard = '1';
          root.style.setProperty('--keyboard-inset', '0px');
          lockPinnedPage();
        }
        ensureFormFieldAboveKeyboard(gap);
        pinDocumentScroll();
        return;
      }

      const skipViewportFight = shouldSkipViewportFight();

      if (gap <= KEYBOARD_THRESHOLD) {
        if (stabilityTimer) {
          window.clearTimeout(stabilityTimer);
          stabilityTimer = null;
        }
        commitKeyboard(false, 0);
        clearFormKeyboardInset();
        const stillPinned = Boolean(
          document.activeElement &&
            (document.activeElement as HTMLElement).closest?.(PINNED_FOCUS_SEL),
        );
        if (!stillPinned) unlockPinnedPage();
        if (!isStandalone()) applyLayoutHeight();
        // 键盘已收起但输入框仍聚焦（iOS 点 Done 不 blur）：也要把键盘态/锁页收干净
        if (pinnedFormTyping) ensureFormFieldAboveKeyboard(gap);
        return;
      }

      pendingInset = Math.min(gap, layoutH * 0.55);
      ensureFormFieldAboveKeyboard(gap);

      // 首次判定键盘打开：只写 flag；壳 inset 等稳定后再提交（钉页表单不消费壳 inset）
      if (root.dataset.keyboard !== '1') {
        root.dataset.keyboard = '1';
        root.style.setProperty(
          '--keyboard-inset',
          skipViewportFight ? '0px' : `${pendingInset}px`,
        );
      }
      lockPinnedPage();
      if (skipViewportFight) {
        pinDocumentScroll();
      } else {
        pinMainLayout();
      }
      if (stabilityTimer) window.clearTimeout(stabilityTimer);
      stabilityTimer = window.setTimeout(() => {
        stabilityTimer = null;
        const stillSkipInset = shouldSkipViewportFight();
        commitKeyboard(true, stillSkipInset ? 0 : pendingInset);
        ensureFormFieldAboveKeyboard(measureGap());
        pinDocumentScroll();
        pinUnderlyingScrollers();
        if (!stillSkipInset) pinMainLayout();
      }, STABILITY_MS);
    };

    const healViewport = () => {
      if (!isStandalone()) return;
      const el = document.querySelector('.app-shell') as HTMLElement | null;
      if (!el) return;
      // 只做强制 reflow 触发重排，壳高仍走实测值：写 100vh 会把底栏推出屏幕
      const prev = el.style.display;
      el.style.display = 'none';
      void el.offsetHeight;
      el.style.display = prev || '';
      layoutH = window.innerHeight || layoutH;
      applyVisualHeight();
      applyLayoutHeight();
    };

    const isEditableFocused = () => {
      const a = document.activeElement;
      if (!(a instanceof HTMLElement)) return false;
      const tag = a.tagName;
      return (
        tag === 'INPUT' ||
        tag === 'TEXTAREA' ||
        tag === 'SELECT' ||
        a.isContentEditable
      );
    };

    applyLayoutHeight();
    applyVisualHeight();
    commitKeyboard(false, 0);

    const boot = [100, 500, 1000, 2000].map((ms) =>
      window.setTimeout(() => {
        applyLayoutHeight();
        applyVisualHeight();
      }, ms),
    );

    /**
     * 回前台 / bfcache 恢复：iOS PWA 从后台回来时 visualViewport 可能回到
     * 未扣状态栏的旧值，壳高会瞬间变大把底栏推出屏幕，必须重测。
     */
    const resyncHeight = () => {
      if (root.dataset.keyboard === '1') return;
      layoutH = window.innerHeight || layoutH;
      applyLayoutHeight();
      applyVisualHeight();
    };
    const onPageShow = () => resyncHeight();
    const onVisibility = () => {
      if (document.visibilityState === 'visible') resyncHeight();
    };

    const onWinResize = () => {
      applyLayoutHeight();
      onViewportSignal();
    };

    const onViewportScroll = () => {
      applyVisualHeight();
      if (root.dataset.keyboard !== '1') return;
      const gap = measureGap();
      if (isPinnedFormTyping()) {
        ensureFormFieldAboveKeyboard(gap);
        pinDocumentScroll();
        return;
      }
      ensureFormFieldAboveKeyboard(gap);
      if (shouldSkipViewportFight()) {
        pinDocumentScroll();
        return;
      }
      pinDocumentScroll();
      pinUnderlyingScrollers();
      pinMainLayout();
    };
    const transientTimers: number[] = [];
    const onOrientationChange = () => {
      if (stabilityTimer) window.clearTimeout(stabilityTimer);
      commitKeyboard(false, 0);
      transientTimers.push(
        window.setTimeout(() => {
          layoutH = window.innerHeight;
          applyLayoutHeight();
          applyVisualHeight();
          healViewport();
        }, 200),
      );
    };
    const onFocusOut = () => {
      transientTimers.push(
        window.setTimeout(() => {
          if (isEditableFocused()) return;
          commitKeyboard(false, 0);
          pinDocumentScroll();
          applyLayoutHeight();
          applyVisualHeight();
          healViewport();
        }, 120),
      );
      transientTimers.push(window.setTimeout(healViewport, 400));
    };

    window.addEventListener('resize', onWinResize);
    window.visualViewport?.addEventListener('resize', onViewportSignal);
    window.visualViewport?.addEventListener('scroll', onViewportScroll);
    window.addEventListener('orientationchange', onOrientationChange);
    window.addEventListener('pageshow', onPageShow);
    document.addEventListener('visibilitychange', onVisibility);
    document.addEventListener('focusout', onFocusOut);

    return () => {
      boot.forEach((id) => window.clearTimeout(id));
      transientTimers.forEach((id) => window.clearTimeout(id));
      if (stabilityTimer) window.clearTimeout(stabilityTimer);
      window.removeEventListener('resize', onWinResize);
      window.visualViewport?.removeEventListener('resize', onViewportSignal);
      window.visualViewport?.removeEventListener('scroll', onViewportScroll);
      window.removeEventListener('orientationchange', onOrientationChange);
      window.removeEventListener('pageshow', onPageShow);
      document.removeEventListener('visibilitychange', onVisibility);
      document.removeEventListener('focusout', onFocusOut);
    };
  }, []);
}
