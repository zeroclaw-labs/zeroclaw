import type { ConversationCostSummary } from '@/lib/api';
import { conversationCostAmount } from '@/lib/conversationCost';
import { t } from '@/lib/i18n';

// Whole keys, one per reason the gateway reports, so each stays a checked reference.
const REASON_KEYS: Record<ConversationCostSummary['reasons'][number], string> = {
  missing_usage: 'agent.cost_reason_missing_usage',
  missing_prices: 'agent.cost_reason_missing_prices',
  unverified_history: 'agent.cost_reason_unverified_history',
  tracking_disabled: 'agent.cost_reason_tracking_disabled',
  tracking_unavailable: 'agent.cost_reason_tracking_unavailable',
  no_recorded_usage: 'agent.cost_reason_no_recorded_usage',
  ledger_integrity: 'agent.cost_reason_ledger_integrity',
  persistence_uncertain: 'agent.cost_reason_persistence_uncertain',
};

export function ConversationCost({ summary }: { summary: ConversationCostSummary | null }) {
  const amount = summary?.estimated_cost_usd;
  const available = summary?.status !== 'unavailable' && amount != null && Number.isFinite(amount) && amount >= 0;
  const label = available
    ? `${t('agent.cost_estimate')} ${conversationCostAmount(amount)}${summary?.status === 'partial' ? ` · ${t('agent.cost_incomplete')}` : ''}`
    : t('agent.cost_unavailable');
  const detail = [t('agent.cost_detail'), ...(summary?.reasons ?? []).map((reason) => t(REASON_KEYS[reason] ?? reason))].join(' ');
  return <span className="text-[10px] whitespace-nowrap" style={{ color: 'var(--pc-text-faint)' }} title={detail} aria-label={`${label}. ${detail}`}>{label}</span>;
}
