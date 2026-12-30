import { useLayoutEffect, useRef, type ReactNode } from 'react';
import { RelayNotice } from '@/components/auth/RelayNotice';

/**
 * The dashboard's column beside the rail. It is exactly the window's height
 * and only the content inside `<main>` scrolls, not the whole page. The relay
 * notice is its first row: it takes part of that height and stays on screen.
 * Above the column it would make the page taller than the window, and any
 * scroll, such as chat jumping to its latest message, would carry it away.
 */
export function MainColumn({ viaRelay, children, chat }: { viaRelay: boolean; children: ReactNode; chat?: boolean }) {
  const column = useRef<HTMLDivElement>(null);

  // Some mobile keyboards resize only the visual viewport, not dvh. Follow
  // that smaller rectangle for chat, never changing the user's pinch zoom.
  useLayoutEffect(() => {
    const viewport = window.visualViewport;
    const el = column.current;
    if (!chat || !viewport || !el) return;
    let lastHeight: number | undefined;
    let lastPane: HTMLElement | null = null;
    let lastPaneHeight = 0;
    const clearStyles = () => {
      for (const prop of ['max-height', 'top', 'position', 'inset-inline']) {
        el.style.removeProperty(prop);
      }
    };
    const fit = () => {
      const { height, offsetTop, scale } = viewport;
      const full = window.innerHeight;
      // Ignore impossible readings during rotation, fold transitions and zoom.
      // innerHeight is integral, but the visual viewport can be fractional.
      const maxTop = full - height;
      if (scale !== 1 || !Number.isFinite(full) || full <= 0 || !Number.isFinite(height + offsetTop)
        || height <= 0 || offsetTop < 0 || offsetTop > maxTop + 1) {
        clearStyles();
        return;
      }
      if (maxTop <= 1 && offsetTop <= 1) {
        clearStyles();
        return full;
      }
      // offsetTop is relative to the layout viewport, not the document. Match
      // that origin even if focusing the editor also scrolled the document.
      el.style.position = 'fixed';
      el.style.insetInline = '0';
      el.style.top = `${Math.min(offsetTop, maxTop)}px`;
      el.style.maxHeight = `${height}px`;
      return height;
    };
    // Reveal the focused field within its pane only. The pane may overflow
    // even when the keyboard resizes *both* viewports (no inline max-height).
    const revealComposer = (force: boolean) => {
      const field = document.activeElement;
      if (viewport.scale !== 1 || field?.tagName !== 'TEXTAREA' || !el.contains(field)) return;
      const pane = field.closest<HTMLElement>('[data-chat-pane]');
      if (!pane) return;
      // A width-only resize can stack two chats at the same viewport height.
      const height = pane.clientHeight;
      const shrank = pane === lastPane && height < lastPaneHeight;
      lastPane = pane;
      lastPaneHeight = height;
      if ((!force && !shrank) || height <= 0 || pane.scrollHeight <= height) return;
      const bottom = pane.getBoundingClientRect().bottom;
      const fieldRect = field.getBoundingClientRect();
      // Keep the status row too if the space permits; prioritize the actual
      // field and Send/Stop over that row in a short stacked split pane.
      const composer = pane.querySelector('[data-chat-status]')?.parentElement;
      const end = composer?.getBoundingClientRect().bottom ?? fieldRect.bottom;
      const target = end - fieldRect.top <= pane.clientHeight ? end : fieldRect.bottom;
      if (target > bottom) pane.scrollTop += Math.ceil(target - bottom);
    };
    const measure = () => {
      const height = fit();
      if (height === undefined) {
        // Unfitting the column can clear the pane scroll. Reveal again on
        // the first valid measurement, even a scroll at the old height.
        lastHeight = undefined;
        return;
      }
      // Never undo a manual scroll or re-scroll on an unchanged settle reading.
      revealComposer(lastHeight === undefined || height < lastHeight);
      lastHeight = height;
    };
    // The final visual viewport can settle without a second resize event.
    let settle: number | undefined;
    const update = () => {
      measure();
      window.clearTimeout(settle);
      settle = window.setTimeout(measure, 180);
    };
    const listeners = new AbortController();
    const { signal } = listeners;
    viewport.addEventListener('resize', update, { signal });
    viewport.addEventListener('scroll', measure, { signal });
    window.addEventListener('scroll', measure, { signal });
    window.addEventListener('resize', update, { signal });
    window.addEventListener('orientationchange', update, { signal });
    window.addEventListener('pageshow', update, { signal });
    document.addEventListener('visibilitychange', update, { signal });
    document.addEventListener('focusin', () => revealComposer(true), { signal });
    update();
    return () => {
      listeners.abort();
      window.clearTimeout(settle);
      clearStyles();
    };
  }, [chat]);
  return (
    <div ref={column} className="flex flex-col flex-1 min-w-0 h-full md:ml-14 ml-0">
      {viaRelay && <RelayNotice bar />}
      {children}
    </div>
  );
}
