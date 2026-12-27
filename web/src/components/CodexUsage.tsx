import { useId } from 'react';
import {
  type CodexUsageState,
  formatPercent,
  type CodexUsageOk,
  type CodexUsageWindow,
} from '@/lib/codexUsage.logic';
import { t } from '@/lib/i18n';

function localTime(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return t('agent.codex_usage_unknown');
  return date.toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
}

function WindowRow({ label, window }: { label: string; window: CodexUsageWindow }) {
  const used = window.used_percent === null
    ? t('agent.codex_usage_unknown')
    : t('agent.codex_usage_used').replace('{percent}', formatPercent(window.used_percent));
  const reset = t('agent.codex_usage_resets').replace(
    '{time}',
    window.resets_at ? localTime(window.resets_at) : t('agent.codex_usage_unknown'),
  );
  return (
    <div className="grid grid-cols-[1fr_auto] gap-x-2 gap-y-0.5">
      <dt className="text-pc-text-secondary">{label}</dt>
      <dd className="contents">
        <span className="font-medium tabular-nums text-pc-text">{used}</span>
        <span className="col-span-2 text-pc-text-secondary">{reset}</span>
      </dd>
    </div>
  );
}

function Windows({ usage }: { usage: CodexUsageOk }) {
  return (
    <>
      <p className="break-all text-pc-text-secondary">
        {t('agent.codex_usage_route').replace('{route}', () => usage.route)}
      </p>
      <dl className="flex flex-col gap-2">
        {usage.five_hour && <WindowRow label={t('agent.codex_usage_five_hour')} window={usage.five_hour} />}
        {usage.weekly && <WindowRow label={t('agent.codex_usage_weekly')} window={usage.weekly} />}
      </dl>
      <p className="text-pc-text-secondary">
        {t('agent.codex_usage_checked').replace('{time}', localTime(usage.checked_at))}
      </p>
    </>
  );
}

export default function CodexUsage({ state, busy }: {
  state: CodexUsageState;
  busy: boolean;
}) {
  const headingId = useId();

  const loading = state.kind === 'loading';
  const usage = state.kind === 'ok' ? state.usage : null;

  return (
    <div role="group" aria-labelledby={headingId} className="flex flex-col gap-2 border-t border-pc-border pt-2">
      <h2 id={headingId} className="text-sm font-semibold text-pc-text">
        {t('agent.codex_usage_heading')}
      </h2>
      <div role="status" aria-live="polite" className="flex flex-col gap-2">
        {!busy && state.kind === 'idle' && (
          <p className="text-pc-text-secondary">{t('agent.codex_usage_idle')}</p>
        )}
        {loading && <p className="text-pc-text-secondary">{t('agent.codex_usage_checking')}</p>}
        {busy && <p className="text-pc-text-secondary">{t('agent.codex_usage_busy')}</p>}
        {state.kind === 'problem' && (
          <p className="text-status-error">{t(`agent.codex_usage_p_${state.problem}`)}</p>
        )}
        {usage && <Windows usage={usage} />}
      </div>
    </div>
  );
}
