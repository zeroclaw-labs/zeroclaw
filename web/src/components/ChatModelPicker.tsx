import { useEffect, useId, useRef, useState } from 'react';
import { Check, ChevronDown, Pin } from 'lucide-react';
import { useAgent } from '@/contexts/AgentContext';
import { useChatPanelRoom } from '@/hooks/useChatPanelRoom';
import Button from '@/components/ui/Button';
import { t } from '@/lib/i18n';

const action = 'w-full rounded-[var(--radius-md)] px-3 py-2 text-start text-xs font-medium hover:bg-[var(--pc-hover)] disabled:opacity-50 focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)]';

export function ChatModelPicker({ agentAlias }: { agentAlias: string }) {
  const {
    activeRoute, agentDefault, availableModels, chooseConversationModel, connected,
    conversationModel, currentModel, modelLoading, modelSelectionReady, refreshModels,
    routeReady, switchModel, typing,
  } = useAgent();
  const [open, setOpen] = useState(false);
  const [candidate, setCandidate] = useState<string | null>(null);
  const [confirmation, setConfirmation] = useState<{ from: string; to: string; guarded: boolean } | null>(null);
  const [notice, setNotice] = useState('');
  const root = useRef<HTMLDivElement>(null);
  const button = useRef<HTMLButtonElement>(null);
  const cancel = useRef<HTMLButtonElement>(null);
  const panel = useId();
  const panelRef = useChatPanelRoom<HTMLDivElement>(open);
  const selected = candidate ?? currentModel;
  const primary = activeRoute.primaryProviderRef;
  const pending = Boolean(typing && primary && currentModel && primary !== currentModel);
  const displayed = typing && primary ? primary : currentModel;
  const canSave = Boolean(selected && agentDefault && selected !== agentDefault
    && availableModels.includes(selected) && !modelLoading && (modelSelectionReady || !typing));

  useEffect(() => {
    if (!open) return;
    function outside(event: MouseEvent) {
      if (root.current && !root.current.contains(event.target as Node)) setOpen(false);
    }
    function escape(event: KeyboardEvent) {
      if (event.key !== 'Escape' || event.defaultPrevented || event.isComposing) return;
      setOpen(false);
      const active = document.activeElement;
      if (!active || active === document.body || root.current?.contains(active)) button.current?.focus();
    }
    document.addEventListener('mousedown', outside);
    document.addEventListener('keydown', escape);
    return () => {
      document.removeEventListener('mousedown', outside);
      document.removeEventListener('keydown', escape);
    };
  }, [open]);

  useEffect(() => {
    if (confirmation) cancel.current?.focus();
  }, [confirmation]);

  useEffect(() => {
    if (!connected) {
      setOpen(false);
      setNotice('');
    }
  }, [connected]);

  useEffect(() => {
    if (!notice || open) return;
    // Saving disables the trigger until the request settles. Return focus
    // after React has enabled it, unless the user already moved elsewhere.
    if (!document.activeElement || document.activeElement === document.body) button.current?.focus();
    const timer = setTimeout(() => setNotice(''), 4_000);
    return () => clearTimeout(timer);
  }, [notice, open]);

  function choose(provider: string | null) {
    if (!chooseConversationModel(provider)) return;
    setNotice(provider ? t('agent.model_pinned').replace('{model}', () => provider) : t('agent.model_restored'));
    setOpen(false);
    button.current?.focus();
  }

  async function save() {
    if (!confirmation || modelLoading) return;
    try {
      await switchModel(confirmation.to, confirmation.guarded ? confirmation.from : undefined);
      setNotice(t('agent.model_saved').replace('{model}', () => confirmation.to));
      setOpen(false);
      button.current?.focus();
    } catch {
      // The context retains the current selection and reports the save error.
      setConfirmation(null);
    }
  }

  return (
    <div className={'min-w-0 @xl/chat-header:relative' + (pending ? ' basis-full @xl/chat-header:basis-auto' : '')} ref={root}>
      <button
        ref={button}
        data-model-picker=""
        type="button"
        onClick={() => {
          setConfirmation(null);
          setCandidate(null);
          setNotice('');
          if (!open) refreshModels();
          setOpen(!open);
        }}
        aria-expanded={open}
        aria-controls={open ? panel : undefined}
        disabled={modelLoading || (!modelSelectionReady && typing) || (!currentModel && !availableModels.length)}
        className={'flex items-center gap-1.5 px-2.5 h-7 max-w-full rounded-[var(--radius-md)] text-xs font-medium border border-pc-border bg-pc-elevated text-pc-text-secondary hover:bg-[var(--pc-hover)] disabled:opacity-50 focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)]'
          + (pending ? ' w-full @xl/chat-header:w-auto' : '')}
      >
        {conversationModel && <Pin className="size-3 shrink-0 text-pc-accent" aria-label={t('agent.model_this_chat')} />}
        <span className="max-w-[180px] truncate">{displayed ?? t('agent.select_model')}</span>
        {pending && <span className="ms-auto max-w-[150px] truncate text-pc-accent" role="status">
          {t('agent.model_next').replace('{model}', () => currentModel ?? '')}
        </span>}
        <ChevronDown className="size-3 shrink-0" />
      </button>
      {notice && !open && (
        <span role="status" className="pointer-events-none absolute end-0 top-full z-50 mt-1.5 w-max max-w-[min(20rem,100cqw)] wrap-anywhere rounded-[var(--radius-md)] border border-pc-border bg-pc-elevated px-3 py-2 text-xs text-pc-text shadow-[var(--pc-shadow-md)]">
          {notice}
        </span>
      )}
      {open && (
        <div ref={panelRef} id={panel} role="group" aria-label={t('agent.select_model')} className="absolute end-0 mt-1.5 w-[320px] max-w-[100cqw] max-h-[min(70dvh,26rem,var(--chat-panel-room,70dvh))] overflow-y-auto overscroll-contain rounded-[var(--radius-md)] border border-pc-border bg-pc-elevated shadow-[var(--pc-shadow-md)] z-50 text-xs text-pc-text">
          {confirmation ? (
            <div className="space-y-3 p-3">
              <p className="font-semibold wrap-anywhere">
                {t('agent.model_confirm').replace('{agent}', () => agentAlias)}
              </p>
              <p className="wrap-anywhere text-pc-accent">{confirmation.from} → {confirmation.to}</p>
              <p className="text-pc-text-secondary">{t('agent.model_confirm_detail')}</p>
              {confirmation.from !== agentDefault && <p role="alert">{t('agent.model_save_stale')}</p>}
              <div className="flex justify-end gap-2">
                <button ref={cancel} type="button" disabled={modelLoading} className="px-3 py-2" onClick={() => setConfirmation(null)}>
                  {t('common.cancel')}
                </button>
                <Button size="sm" variant="primary"
                  disabled={!canSave || confirmation.from !== agentDefault || !connected || confirmation.guarded !== modelSelectionReady}
                  onClick={save}>{modelLoading ? t('agent.model_switching') : t('common.save')}</Button>
              </div>
            </div>
          ) : (
            <>
              <div className="space-y-1 border-b border-pc-border p-3 text-pc-text-secondary wrap-anywhere">
                <p className="font-semibold text-pc-text">{t('agent.select_model')}</p>
                {typing && primary && <p>{t('agent.model_current_reply')} · {activeRoute.primaryModel ?? primary}</p>}
                {activeRoute.lastServingModel && <p>{t('agent.model_last_reply')} · {activeRoute.lastServingModel}</p>}
                {conversationModel && <p>{t('agent.model_this_chat')} · {conversationModel}</p>}
                {agentDefault && <p>{t('agent.model_default')} · {agentDefault}</p>}
              </div>
              <div className="max-h-40 overflow-y-auto p-1">
                {availableModels.map((model) => (
                  <button key={model} type="button" aria-pressed={selected === model}
                    onClick={() => setCandidate(model)}
                    className={action + ' flex items-center justify-between gap-2 aria-pressed:bg-pc-accent/10 aria-pressed:text-pc-accent'}>
                    <span className="wrap-anywhere">{model}</span>
                    {selected === model && <Check aria-hidden className="size-3.5 shrink-0" />}
                  </button>
                ))}
              </div>
              <div className="border-t border-pc-border p-1">
                {modelSelectionReady && (
                  <p className="px-3 py-1 text-pc-text-secondary">{t('agent.model_context_notice')}</p>
                )}
                {modelSelectionReady ? (
                  <button type="button" className={action + ' text-pc-accent'}
                    disabled={!selected || selected === conversationModel || !availableModels.includes(selected)}
                    onClick={() => choose(selected)}>{t('agent.model_use_here')}</button>
                ) : <p className="px-3 py-2 text-pc-text-secondary">{t('agent.model_selection_unsupported')}</p>}
                {conversationModel && <button type="button" className={action}
                  onClick={() => choose(null)}>{t('agent.model_restore')}</button>}
                <button type="button" className={action}
                  disabled={!canSave || !connected || !routeReady}
                  onClick={() => selected && agentDefault && setConfirmation({ from: agentDefault, to: selected, guarded: modelSelectionReady })}>
                  {t('agent.model_set_default')}
                </button>
              </div>
            </>
          )}
        </div>
      )}
    </div>
  );
}
