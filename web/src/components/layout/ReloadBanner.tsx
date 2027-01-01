import { useId, useState } from 'react';
import { useLocation } from 'react-router-dom';
import { AlertTriangle, ChevronDown, X } from 'lucide-react';
import { getDrift, getReloadStatus, type DriftEntry } from '@/lib/api';
import ReloadDaemonButton from '@/components/sections/ReloadDaemonButton';
import { useReloadAvailable } from '@/lib/reloadAvailability';
import { usePolling } from '@/hooks/usePolling';
import { t } from '@/lib/i18n';

const POLL_INTERVAL_MS = 5_000;

interface BannerState {
  pendingReload: boolean;
  drifted: DriftEntry[];
}

/**
 * Layout-level banner. Polls the gateway for two distinct reload triggers:
 *
 * - `pending_reload`: config writes have landed in this session, subsystems
 *   may need a reload to apply (channels rebind, providers swap keys, etc.).
 * - `drifted`: on-disk config diverges from the running daemon's loaded
 *   state, typically because an external editor touched the file.
 *
 * Hidden when both signals are clear. Shows the same `ReloadDaemonButton`
 * the Config page already uses — when reload completes, both signals clear
 * (the server-side flag resets and the daemon re-reads disk).
 */
export default function ReloadBanner() {
  const [state, setState] = useState<BannerState | null>(null);
  const [pollKey, setPollKey] = useState(0);
  const [expanded, setExpanded] = useState(false);
  const detailsId = useId();
  // Signature of the banner content the user last dismissed. The banner
  // re-appears when the underlying signal changes (new drift paths, or
  // pending flips back on) because the recomputed signature won't match.
  const [dismissedSig, setDismissedSig] = useState<string | null>(null);
  const location = useLocation();
  // Whether the in-UI reload action can actually succeed from this origin.
  // When false (remote host, pairing off) we drop the dead button and reword
  // the notice to point the operator at a daemon restart / a loopback session.
  const reloadAvailable = useReloadAvailable();

  // Poll only while the tab is visible (no background churn); re-arm on reload.
  usePolling(
    async (isStale) => {
      try {
        const [{ pending_reload }, { drifted }] = await Promise.all([
          getReloadStatus(),
          getDrift(),
        ]);
        if (!isStale()) {
          setState({ pendingReload: pending_reload, drifted });
          if (!pending_reload && !drifted.length) {
            setDismissedSig(null);
            setExpanded(false);
          }
        }
      } catch {
        // Network blip or auth lapse: keep the prior state.
      }
    },
    POLL_INTERVAL_MS,
    [pollKey],
  );

  if (!state || (!state.pendingReload && state.drifted.length === 0)) {
    return null;
  }

  const { pendingReload, drifted } = state;
  const driftedCount = drifted.length;
  const isQuickstart = location.pathname.startsWith('/quickstart');
  if (isQuickstart && pendingReload && driftedCount === 0) {
    return (
      <div className="px-4 py-3 border-b border-status-info/20 bg-status-info/[0.06] flex items-start gap-3">
        <AlertTriangle className="h-4 w-4 flex-shrink-0 mt-0.5 text-status-info" />
        <p className="text-sm font-medium text-pc-text">
          {t('reload_banner.quickstart_saved')}
        </p>
      </div>
    );
  }

  // Content signature for the warning banner. Dismissal is keyed to this so
  // a fresh change (different pending/drift state) surfaces the banner again.
  const sig = `${pendingReload ? 1 : 0}|${drifted
    .map((d) => d.path)
    .sort()
    .join(',')}`;
  if (dismissedSig === sig) {
    return null;
  }

  const summary = pendingReload && driftedCount > 0
    ? t('reload_banner.pending_and_drift')
    : pendingReload
      ? t('reload_banner.pending_only')
      : driftedCount === 1
        ? t('reload_banner.drift_one')
        : t('reload_banner.drift_many').replace('{count}', String(driftedCount));

  return (
    <div className="reload-banner shrink-0 border-b border-status-warning/25 bg-status-warning/[0.06]">
      <AlertTriangle aria-hidden="true" className="h-4 w-4 text-status-warning" />
      <button
        type="button"
        aria-expanded={expanded}
        aria-controls={detailsId}
        onClick={() => setExpanded((open) => !open)}
        className="reload-toggle items-center justify-between gap-2 text-start text-sm font-medium text-pc-text rounded-[var(--radius-sm)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)] focus-visible:ring-offset-2 focus-visible:ring-offset-pc-base"
      >
        <span className="min-w-0">{t('reload_banner.changed')}</span>
        <ChevronDown aria-hidden="true" className={`h-4 w-4 shrink-0 ${expanded ? 'rotate-180' : ''}`} />
      </button>
      <div id={detailsId} className="reload-details min-w-0">
        <div className="min-w-0 flex-1">
          <p className="text-sm font-medium text-pc-text">{summary}</p>
          {driftedCount > 0 && (
            <ul className="text-xs mt-1 flex flex-col gap-0.5 text-pc-text-muted">
              {drifted.slice(0, 4).map((d) => (
                <li key={d.path} className="font-mono break-all">
                  {d.path}
                  {d.secret && (
                    <span className="text-pc-text-faint">
                      {' '}
                      {t('reload_banner.secret_label')}
                    </span>
                  )}
                </li>
              ))}
              {driftedCount > 4 && (
                <li className="text-pc-text-faint">
                  {t('reload_banner.and_more_prefix')}
                  {driftedCount - 4}
                  {t('reload_banner.and_more_suffix')}
                </li>
              )}
            </ul>
          )}
          {!reloadAvailable && (
            <p className="text-xs mt-1 text-pc-text-muted">
              {t('reload_banner.remote_note_prefix')}{' '}
              <code className="font-mono">zeroclaw service restart</code>
              {t('reload_banner.remote_note_suffix')}
            </p>
          )}
        </div>
        {reloadAvailable && (
          <ReloadDaemonButton
            onOpen={() => setExpanded(true)}
            onReloaded={() => setPollKey((k) => k + 1)}
          />
        )}
      </div>
      <button
        type="button"
        onClick={() => { setExpanded(false); setDismissedSig(sig); }}
        aria-label={t('reload_banner.dismiss')}
        title={t('reload_banner.dismiss')}
        className="reload-dismiss flex items-center justify-center p-1 rounded-[var(--radius-sm)] text-pc-text-muted transition-colors hover:bg-[var(--pc-hover)] hover:text-pc-text focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)] focus-visible:ring-offset-2 focus-visible:ring-offset-pc-base"
      >
        <X className="h-4 w-4" />
      </button>
    </div>
  );
}
