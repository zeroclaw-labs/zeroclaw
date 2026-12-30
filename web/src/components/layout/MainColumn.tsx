import { useLayoutEffect, useRef, type ReactNode } from 'react';
import { RelayNotice } from '@/components/auth/RelayNotice';

/**
 * The dashboard's column beside the rail. It is exactly the window's height
 * and scrolling stays within `<main>`, so the page itself never does. The relay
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
    const reset = () => {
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
      if (scale !== 1 || !Number.isFinite(full) || !Number.isFinite(height + offsetTop)
        || height <= 0 || offsetTop < 0 || offsetTop > maxTop + 1) {
        reset();
        return;
      }
      if (height >= full) {
        reset();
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
    const revealComposer = () => {
      const field = document.activeElement;
      if (viewport.scale !== 1 || field?.tagName !== 'TEXTAREA' || !el.contains(field)) return;
      const pane = field.closest<HTMLElement>('[data-chat-pane]');
      if (!pane || pane.scrollHeight <= pane.clientHeight) return;
      const hidden = field.getBoundingClientRect().bottom - pane.getBoundingClientRect().bottom;
      if (hidden > 0) pane.scrollTop += hidden;
    };
    let lastHeight = window.innerHeight;
    const measure = () => {
      const height = fit();
      if (height === undefined) return;
      // Never undo a manual scroll or re-scroll on an unchanged settle reading.
      if (height < lastHeight) revealComposer();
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
    viewport.addEventListener('scroll', fit, { signal });
    window.addEventListener('scroll', fit, { signal });
    window.addEventListener('resize', update, { signal });
    window.addEventListener('orientationchange', update, { signal });
    window.addEventListener('pageshow', update, { signal });
    document.addEventListener('visibilitychange', update, { signal });
    document.addEventListener('focusin', revealComposer, { signal });
    update();
    return () => {
      listeners.abort();
      window.clearTimeout(settle);
      reset();
    };
  }, [chat]);
  return (
    <div ref={column} className="flex flex-col flex-1 min-w-0 h-full md:ml-14 ml-0">
      {viaRelay && <RelayNotice bar />}
      {children}
    </div>
  );
}
