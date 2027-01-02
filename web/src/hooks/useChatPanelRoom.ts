import { useLayoutEffect, useRef } from 'react';

/** Size a chat header popover to the visible room in its own pane. */
export function useChatPanelRoom<T extends HTMLElement>(open: boolean) {
  const panelRef = useRef<T>(null);
  // A fraction of the viewport alone can extend past a wrapped header or
  // the bottom of a split pane. Keep the whole report reachable by scrolling.
  useLayoutEffect(() => {
    const panel = panelRef.current;
    if (!open || !panel?.isConnected) return;
    const pane = panel.closest('[role="tabpanel"]');
    const fit = () => {
      const viewport = window.visualViewport;
      const bottom = viewport ? viewport.offsetTop + viewport.height : window.innerHeight;
      const limit = Math.min(bottom, pane?.getBoundingClientRect().bottom ?? bottom);
      const room = Math.floor(limit - panel.getBoundingClientRect().top - 6);
      if (room > 0) panel.style.setProperty('--chat-panel-room', `${room}px`);
      else panel.style.removeProperty('--chat-panel-room');
    };
    fit();
    const observer = new ResizeObserver(fit);
    if (pane) observer.observe(pane);
    if (panel.parentElement) observer.observe(panel.parentElement);
    if (panel.offsetParent && panel.offsetParent !== panel.parentElement) observer.observe(panel.offsetParent);
    window.addEventListener('resize', fit);
    window.visualViewport?.addEventListener('resize', fit);
    window.visualViewport?.addEventListener('scroll', fit);
    return () => {
      observer.disconnect();
      window.removeEventListener('resize', fit);
      window.visualViewport?.removeEventListener('resize', fit);
      window.visualViewport?.removeEventListener('scroll', fit);
    };
  }, [open]);
  return panelRef;
}
