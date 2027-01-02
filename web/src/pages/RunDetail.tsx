// Detail view for a single SOP run. The Runs page is the list; this page is
// the run: live overlay via the shared useRunOverlay hook, approve/deny
// gates, the run-tinted canvas, and per-step captured calls.
// Route: /runs/:sop/:runId.
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Link, useParams } from 'react-router-dom';
import { ArrowLeft, Check, Loader2, Square, X } from 'lucide-react';
import {
  cancelSop,
  decideSop,
  getRunOverlay,
  getSop,
  getSopGraph,
  isTerminalRunStatus,
  overlayStateByStep,
  runStatusBadge,
  type Sop,
  type SopGraph,
} from '@/lib/sops';
import { useRunOverlay } from '@/hooks/useRunOverlay';
import { t } from '@/lib/i18n';
import { PageContainer, Badge, Card, PageHeader } from '@/components/ui';
import SopStepList from '@/components/SopStepList';
import RunLogsPanel from '@/components/RunLogsPanel';
import SopCanvas from './SopCanvas';

function noop() {}

export default function RunDetail() {
  const { sop = '', runId = '' } = useParams();
  const [graph, setGraph] = useState<SopGraph | null>(null);
  const [viewSop, setViewSop] = useState<Sop | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [deciding, setDeciding] = useState(false);
  const [decideError, setDecideError] = useState<string | null>(null);
  const [cancelling, setCancelling] = useState(false);
  const [cancelError, setCancelError] = useState<string | null>(null);
  const activeRun = useRef<symbol | null>(null);
  const { overlay, error: overlayError, setOverlay } = useRunOverlay(sop, runId);

  useLayoutEffect(() => {
    // Each visit gets a fresh token, including when returning to a run.
    activeRun.current = Symbol();
    setDeciding(false);
    setDecideError(null);
    setCancelling(false);
    setCancelError(null);
    return () => {
      activeRun.current = null;
    };
  }, [sop, runId]);

  useEffect(() => {
    if (
      overlay &&
      (overlay.status === 'cancel_requested' || isTerminalRunStatus(overlay.status))
    ) {
      setCancelError(null);
    }
  }, [overlay]);

  useLayoutEffect(() => {
    setGraph(null);
    setViewSop(null);
    setLoadError(null);
    if (!sop) return;
    let active = true;
    Promise.all([getSopGraph(sop), getSop(sop)])
      .then(([g, full]) => {
        if (!active) return;
        setGraph(g);
        setViewSop(full);
        setLoadError(null);
      })
      .catch((e: unknown) => {
        if (active) setLoadError(e instanceof Error ? e.message : String(e));
      });
    return () => {
      active = false;
    };
  }, [sop]);

  const runStateByStep = useMemo(() => overlayStateByStep(overlay), [overlay]);

  const handleDecide = useCallback(
    async (approve: boolean) => {
      const run = activeRun.current;
      if (!sop || !runId || !run) return;
      setDeciding(true);
      setDecideError(null);
      try {
        const nextOverlay = await decideSop(sop, runId, approve ? 'approve' : { deny: {} });
        if (activeRun.current === run) setOverlay(nextOverlay);
      } catch (e: unknown) {
        if (activeRun.current === run) {
          setDecideError(e instanceof Error ? e.message : String(e));
        }
      } finally {
        if (activeRun.current === run) setDeciding(false);
      }
    },
    [sop, runId, setOverlay],
  );

  // Operator Stop: safe cancel, not mid-step interruption. The engine lets the
  // step already in flight finish and stops the run at the next step
  // boundary. The refreshed overlay shows the truthful `cancel_requested`
  // intermediate state while that work drains.
  const handleCancel = useCallback(async () => {
    const run = activeRun.current;
    if (!sop || !runId || !run) return;
    setCancelling(true);
    setCancelError(null);
    try {
      const result = await cancelSop(sop, runId);
      if (activeRun.current !== run) return;
      setOverlay((current) => {
        if (isTerminalRunStatus(current.status)) return current;
        return { ...current, status: result.status, waiting: false, paused: false };
      });
      try {
        const nextOverlay = await getRunOverlay(sop, runId);
        if (activeRun.current === run) setOverlay(nextOverlay);
      } catch (e: unknown) {
        if (activeRun.current !== run) return;
        console.error('run overlay refresh failed after accepted cancellation', e);
        setCancelError(t('sops.stop_refresh_error'));
      }
    } catch (e: unknown) {
      if (activeRun.current !== run) return;
      // Keep the backend error details in the console.
      console.error('cancelSop failed', e);
      setCancelError(t('sops.stop_error'));
    } finally {
      if (activeRun.current === run) setCancelling(false);
    }
  }, [sop, runId, setOverlay]);

  const gated = overlay ? overlay.waiting || overlay.paused : false;
  const stopping = overlay?.status === 'cancel_requested';
  const stoppable = overlay
    ? !isTerminalRunStatus(overlay.status) && !stopping
    : false;
  const error = loadError ?? overlayError;

  return (
    <PageContainer className="space-y-6 animate-fade-in">
      <PageHeader
        title={sop}
        description={runId}
        actions={
          <Link
            to="/runs"
            className="inline-flex items-center gap-1 rounded border border-pc-border px-2 py-1 text-sm text-pc-text hover:bg-pc-elevated"
          >
            <ArrowLeft className="h-4 w-4" aria-hidden /> {t('run_detail.back')}
          </Link>
        }
      />

      {error ? (
        <Card>
          <div className="text-status-error">{error}</div>
        </Card>
      ) : null}

      {overlay ? (
        <Card className="flex flex-wrap items-center gap-3 p-3">
          <Badge tone={runStatusBadge(overlay.status)}>
            {t(`sops.run_status.${overlay.status}`)}
          </Badge>
          <span className="tabular-nums text-sm text-pc-text-secondary">
            {t('run_detail.progress')} {overlay.current_step}/{overlay.total_steps}
          </span>
          <Link
            to={`/sops/${encodeURIComponent(sop)}`}
            className="text-sm text-pc-accent hover:underline"
          >
            {t('run_detail.open_sop')}
          </Link>
          {gated || stoppable || stopping ? (
            <div className="ml-auto flex items-center gap-2">
              {gated ? (
                <>
                  <span className="text-sm text-status-warning">
                    {t('run_detail.gate_pending')}
                  </span>
                  <button
                    type="button"
                    disabled={deciding}
                    onClick={() => handleDecide(true)}
                    className="inline-flex items-center gap-1 rounded bg-pc-accent px-3 py-1.5 text-sm font-medium text-[#0b1220] hover:opacity-90 disabled:opacity-40"
                  >
                    {deciding ? (
                      <Loader2 className="h-4 w-4 animate-spin" aria-hidden />
                    ) : (
                      <Check className="h-4 w-4" aria-hidden />
                    )}
                    {t('sops.approve')}
                  </button>
                  <button
                    type="button"
                    disabled={deciding}
                    onClick={() => handleDecide(false)}
                    className="inline-flex items-center gap-1 rounded border border-pc-border px-3 py-1.5 text-sm text-status-error hover:bg-pc-elevated disabled:opacity-40"
                  >
                    <X className="h-4 w-4" aria-hidden />
                    {t('sops.deny')}
                  </button>
                </>
              ) : null}
              {stoppable || stopping ? (
                <button
                  type="button"
                  disabled={cancelling || stopping}
                  onClick={handleCancel}
                  className="inline-flex items-center gap-1 rounded border border-status-error/25 bg-status-error/10 px-3 py-1.5 text-sm text-status-error hover:bg-status-error/15 disabled:opacity-40"
                >
                  {cancelling || stopping ? (
                    <Loader2 className="h-4 w-4 animate-spin" aria-hidden />
                  ) : (
                    <Square className="h-4 w-4" aria-hidden fill="currentColor" />
                  )}
                  {stopping ? t('sops.stopping') : t('sops.stop')}
                </button>
              ) : null}
            </div>
          ) : null}
          {decideError ? (
            <span className="w-full text-xs text-status-error">{decideError}</span>
          ) : null}
          {cancelError ? (
            <span className="w-full text-xs text-status-error">{cancelError}</span>
          ) : null}
        </Card>
      ) : !error ? (
        <div className="flex items-center justify-center py-16">
          <Loader2 className="h-5 w-5 animate-spin text-pc-text-muted" aria-hidden />
        </div>
      ) : null}

      {graph && viewSop ? (
        <SopCanvas
          draft={viewSop}
          graph={graph}
          selectedStep={null}
          runStateByStep={runStateByStep}
          readOnly
          onSelectStep={noop}
          onSelectTrigger={noop}
          onAddStep={noop}
          onConnect={noop}
          onDisconnect={noop}
          onConnectData={noop}
          onDisconnectData={noop}
        />
      ) : null}

      {graph && overlay ? <SopStepList graph={graph} overlay={overlay} showPins={false} /> : null}

      {runId ? (
        <RunLogsPanel
          runId={runId}
          active={overlay ? !isTerminalRunStatus(overlay.status) : false}
        />
      ) : null}
    </PageContainer>
  );
}
