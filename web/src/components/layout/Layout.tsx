import { useState, useEffect } from 'react';
import { Navigate, Outlet, useLocation } from 'react-router-dom';
import Sidebar from '@/components/layout/Sidebar';
import Header from '@/components/layout/Header';
import ReloadBanner from '@/components/layout/ReloadBanner';
import UnsavedChangesBanner from '@/components/layout/UnsavedChangesBanner';
import { MainColumn } from '@/components/layout/MainColumn';
import CommandPalette, { useCommandPalette } from '@/components/CommandPalette';
import { NotAvailable } from '@/components/auth/NotAvailable';
import { ErrorBoundary } from '@/App';
import { useAuth } from '@/hooks/useAuth';
import { t, type TranslationKey } from '@/lib/i18n';
import { homePathFor, navAccessFor, pathAccess } from '@/lib/navAccess';

// First-path-segment → i18n title key, so the browser tab/history/bookmark
// reflects the current page instead of a constant "ZeroClaw".
const TITLE_KEYS: Record<string, TranslationKey> = {
  agents: 'nav.agents',
  config: 'nav.config',
  setup: 'nav.config',
  tools: 'nav.tools',
  skills: 'nav.skills',
  integrations: 'nav.integrations',
  cron: 'nav.cron',
  logs: 'nav.logs',
  doctor: 'nav.doctor',
  pairing: 'nav.pairing',
  canvas: 'nav.canvas',
  'acp-console': 'nav.acp',
  quickstart: 'nav.quickstart',
  memory: 'nav.memory',
};

export default function Layout() {
  const { pathname } = useLocation();
  const { open: paletteOpen, openPalette, closePalette } = useCommandPalette();
  const [sidebarOpen, setSidebarOpen] = useState(false);
  // A signed-in account without the operator dashboard lands on chat or
  // config, and a deep link to another page says it isn't available. An
  // account with neither sees that at `/` too.
  const { session, viaRelay } = useAuth();
  const access = navAccessFor(session);
  const routeAccess = pathAccess(pathname, access);
  const home = homePathFor(access);
  // Only the transcript scrolls in chat. The workspace explorer still needs page scrolling.
  const isChat = routeAccess === 'allowed' && /^\/agent\/[^/]+(?:\/new)?\/*$/i.test(pathname);

  // Close the mobile drawer on route change.
  useEffect(() => {
    setSidebarOpen(false);
  }, [pathname]);

  // Per-route browser tab title.
  useEffect(() => {
    const seg = pathname.split('/').filter(Boolean);
    const first = seg[0];
    let name: string | null;
    if (!first) {
      name = t('nav.dashboard');
    } else if (first === 'agent' && seg[1]) {
      name = `${decodeURIComponent(seg[1])} · ${t('nav.group.chat')}`;
    } else {
      const key = TITLE_KEYS[first];
      name = key ? t(key) : null;
    }
    document.title = name ? `${name} — ZeroClaw` : 'ZeroClaw';
  }, [pathname]);

  return (
    <div className="relative h-full overflow-hidden bg-pc-base text-pc-text">
      {/* Slim icon rail (desktop) + drawer (mobile), bounded by this shell. */}
      <Sidebar open={sidebarOpen} onClose={() => setSidebarOpen(false)} />

      {/* Main area — offset by the 56px rail on desktop, full-width on
          mobile. The rail is always slim, so the offset is constant. */}
      <MainColumn viaRelay={viaRelay}>
        <Header
          onMenuToggle={() => setSidebarOpen((v) => !v)}
          onOpenPalette={openPalette}
        />
        <ReloadBanner />
        <UnsavedChangesBanner />

        {/* Page content — ErrorBoundary keyed by the first path segment
            so the boundary resets when the user navigates between pages
            (e.g. /agent → /config), but stays mounted across param-only
            changes within a page (e.g. /config/providers → /config/browser).
            Keying on the full pathname remounted the entire route tree
            on every section click and reset scroll/state. */}
        <main className={`flex-1 min-h-0 ${isChat ? 'overflow-hidden' : 'overflow-y-auto'}`}>
          <ErrorBoundary key={pathname.split('/')[1] ?? ''}>
            {pathname === '/' && !access.operatorPages && home ? (
              <Navigate to={home} replace />
            ) : routeAccess === 'allowed' ? (
              <Outlet />
            ) : (
              <NotAvailable access={routeAccess} />
            )}
          </ErrorBoundary>
        </main>
      </MainColumn>

      {/* Command palette — mounted once for the whole app. Toggled globally
          via ⌘K / Ctrl+K and from the Header search trigger. */}
      <CommandPalette open={paletteOpen} onClose={closePalette} />
    </div>
  );
}
