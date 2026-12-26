// "Reload daemon" button. Tears down + re-instantiates every daemon
// subsystem in place — same PID. Used when config changes need the daemon
// to re-consume them (channels listener rebind, MCP server respawn, etc.).
//
// UX:
//  1. Click — modal opens explaining what reload does.
//  2. Confirm — POST /admin/reload.
//  3. Poll /health every 500ms with timeout 30s. Briefly the daemon is
//     unreachable (gateway listener drops + rebinds); button shows
//     "Reloading..." then "Waiting for daemon..." then "Daemon back ✓".
//  4. After /health responds, the parent's `onReloaded` runs (typically
//     reloads page state).
//
// The modal copy is explicit because `Reload` can mean many things
// elsewhere in software — clarify that nothing is destroyed, the PID
// stays, and connections will briefly drop.

import { useId, useLayoutEffect, useRef, useState } from 'react';
import { Loader2, RotateCw, X } from 'lucide-react';
import { ApiError, reloadDaemon } from '../../lib/api';
import { useReloadAvailable } from '../../lib/reloadAvailability';
import { t } from '@/lib/i18n';

interface ReloadDaemonButtonProps {
  /** Keep the trigger visible across responsive layout changes while confirming. */
  onOpen?: () => void;
  /** Called when /health answers post-reload (parent typically reloads its data). */
  onReloaded?: () => void;
  /** Override the default 30s health-poll timeout. */
  timeoutMs?: number;
}

type State =
  | { kind: 'idle' }
  | { kind: 'confirming' }
  | { kind: 'reloading' }       // POST /admin/reload sent
  | { kind: 'waiting'; since: number }  // polling /health
  | { kind: 'back' }            // /health answered after reload
  | { kind: 'error'; message: string };

export default function ReloadDaemonButton({ onOpen, onReloaded, timeoutMs = 30_000 }: ReloadDaemonButtonProps) {
  const [state, setState] = useState<State>({ kind: 'idle' });
  const reloadAvailable = useReloadAvailable();
  const triggerRef = useRef<HTMLButtonElement>(null);
  const dialogRef = useRef<HTMLDialogElement>(null);
  const titleId = useId();
  const confirming = state.kind === 'confirming' && reloadAvailable;

  // The native top layer escapes scrolling banners and stacking contexts.
  useLayoutEffect(() => {
    const dialog = dialogRef.current;
    if (!confirming || !dialog) return;
    dialog.showModal();
    return () => dialog.close();
  }, [confirming]);

  // The gateway rejects /admin/reload from a remote host unless remote admin
  // and pairing are enabled. When our proxy for that says it can't succeed,
  // hide the whole control rather than offer a button that only errors.
  if (!reloadAvailable) {
    return null;
  }

  function cancelReload() {
    dialogRef.current?.close();
    setState({ kind: 'idle' });
    triggerRef.current?.focus();
  }

  const triggerReload = async () => {
    setState({ kind: 'reloading' });
    try {
      await reloadDaemon();
    } catch (e) {
      const msg =
        e instanceof ApiError
          ? `[${e.envelope.code}] ${e.envelope.message}`
          : e instanceof Error
            ? e.message
            : String(e);
      setState({ kind: 'error', message: `${t('reload_btn.request_failed_prefix')}${msg}` });
      return;
    }

    // The daemon is signalled. Wait briefly for it to actually drop the
    // listener, then poll /health until it answers.
    setState({ kind: 'waiting', since: Date.now() });
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 500));
      try {
        const r = await fetch('/health', { cache: 'no-store' });
        if (r.ok) {
          setState({ kind: 'back' });
          // Hold the success state briefly so the user sees the green
          // confirmation, then return to idle and refresh parent data.
          setTimeout(() => {
            setState({ kind: 'idle' });
            onReloaded?.();
          }, 1500);
          return;
        }
      } catch {
        // Expected during the brief window where the listener isn't bound yet.
      }
    }
    setState({
      kind: 'error',
      message: `${t('reload_btn.timeout_prefix')}${(timeoutMs / 1000).toFixed(0)}${t('reload_btn.timeout_suffix')}`,
    });
  };

  const isBusy =
    state.kind === 'reloading' ||
    state.kind === 'waiting' ||
    state.kind === 'back';

  return (
    <>
      <button
        type="button"
        ref={triggerRef}
        onClick={() => {
          onOpen?.();
          setState({ kind: 'confirming' });
        }}
        disabled={isBusy}
        className="btn-secondary flex items-center gap-2 text-sm px-3 py-2 min-h-11"
        aria-haspopup="dialog"
        title={t('reload_btn.button_title')}
      >
        {state.kind === 'reloading' || state.kind === 'waiting' ? (
          <Loader2 className="h-4 w-4 animate-spin" />
        ) : (
          <RotateCw className="h-4 w-4" />
        )}
        {state.kind === 'reloading'
          ? t('reload_btn.reloading')
          : state.kind === 'waiting'
            ? t('reload_btn.waiting')
            : state.kind === 'back'
              ? t('reload_btn.back')
              : t('reload_btn.reload_daemon')}
      </button>

      {state.kind === 'error' && (
        <div
          role="alert"
          className="min-w-0 wrap-anywhere rounded-xl border p-3 text-sm mt-2"
          style={{
            background: 'rgba(239, 68, 68, 0.08)',
            borderColor: 'rgba(239, 68, 68, 0.2)',
            color: '#f87171',
          }}
        >
          {state.message}
          <button
            type="button"
            onClick={() => setState({ kind: 'idle' })}
            className="ml-3 underline"
          >
            {t('reload_btn.dismiss')}
          </button>
        </div>
      )}

      {confirming && (
        <dialog
          ref={dialogRef}
          aria-labelledby={titleId}
          onCancel={cancelReload}
          onClose={(event) => {
            // Ignore a queued close if a subsequent effect already reopened it.
            if (event.currentTarget === dialogRef.current && !event.currentTarget.open) {
              setState((previous) => previous.kind === 'confirming' ? { kind: 'idle' } : previous);
            }
          }}
          className="reload-confirmation surface-panel m-auto w-full max-w-md text-pc-text animate-fade-in-scale"
        >
          <div className="flex shrink-0 items-center justify-between gap-2">
            <h3
              id={titleId}
              className="text-lg font-semibold flex items-center gap-2"
              style={{ color: 'var(--pc-text-primary)' }}
            >
              <RotateCw className="h-5 w-5" style={{ color: 'var(--pc-accent)' }} />
              {t('reload_btn.modal_title')}
            </h3>
            <button
              type="button"
              onClick={cancelReload}
              aria-label={t('common.close')}
              className="btn-icon shrink-0"
            >
              <X className="h-5 w-5" />
            </button>
          </div>

          <div tabIndex={0} className="reload-confirmation-body space-y-3 text-sm" style={{ color: 'var(--pc-text-secondary)' }}>
            <p>
              {t('reload_btn.body_intro')}
            </p>
            <ul className="list-disc pl-5 space-y-1">
              <li>{t('reload_btn.effect_gateway')}</li>
              <li>{t('reload_btn.effect_channels')}</li>
              <li>{t('reload_btn.effect_mcp')}</li>
              <li>{t('reload_btn.effect_providers')}</li>
            </ul>
            <p style={{ color: 'var(--pc-text-muted)' }}>
              {t('reload_btn.body_when')}
            </p>
            <p>
              {t('reload_btn.body_inflight')}
            </p>
          </div>

          <div className="flex shrink-0 flex-wrap justify-end gap-3">
            <button
              type="button"
              onClick={cancelReload}
              className="btn-secondary px-4 py-2 text-sm font-medium"
            >
              {t('common.cancel')}
            </button>
            <button
              type="button"
              onClick={() => void triggerReload()}
              className="btn-electric px-4 py-2 text-sm font-medium"
            >
              {t('reload_btn.reload')}
            </button>
          </div>
        </dialog>
      )}
    </>
  );
}
