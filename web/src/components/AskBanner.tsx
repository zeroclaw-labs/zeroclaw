import { useEffect, useRef, useState } from 'react';
import { MessageCircleQuestion, Send, X } from 'lucide-react';
import type { PendingAsk, AskReply } from '@/lib/askResponse.logic';
import { isAcceptableAskAnswer } from '@/lib/askResponse.logic';
import { Button } from '@/components/ui';
import { t } from '@/lib/i18n';

interface AskBannerProps {
  pending: PendingAsk;
  onRespond: (reply: AskReply) => void;
}

export default function AskBanner({ pending, onRespond }: AskBannerProps) {
  const [now, setNow] = useState(() => Date.now());
  const [draft, setDraft] = useState('');
  // Enter confirms an IME candidate. The same guard as the main chat input
  // keeps that keystroke from sending a half-composed reply.
  const isComposingRef = useRef(false);

  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, []);

  useEffect(() => {
    setDraft('');
  }, [pending.requestId]);

  const elapsedMs = now - pending.receivedAt;
  const remainingSec = Math.max(0, Math.ceil(pending.timeoutSecs - elapsedMs / 1000));
  const freeForm = pending.choices.length === 0;
  const canSend = isAcceptableAskAnswer(pending.choices, draft);

  const submitDraft = () => {
    if (!canSend) return;
    onRespond({ answer: draft });
  };

  return (
    <div
      role="alertdialog"
      aria-live="assertive"
      aria-labelledby="ask-banner-title"
      aria-describedby="ask-banner-question"
      className="border-b border-pc-accent/20 bg-pc-accent/[0.08] px-4 py-3 animate-fade-in"
    >
      <div className="max-w-4xl mx-auto flex flex-col gap-2">
        <div className="flex items-start gap-3">
          <MessageCircleQuestion className="h-5 w-5 shrink-0 mt-0.5 text-pc-accent" />
          <div className="flex-1 min-w-0">
            <div className="flex items-center justify-between gap-2 flex-wrap">
              <p
                id="ask-banner-title"
                className="text-sm font-semibold text-pc-text"
              >
                {t('agent.ask_title')}
              </p>
              <span
                className="text-xs font-mono text-pc-text-muted"
                aria-hidden="true"
              >
                {t('agent.ask_timeout_in')}: {remainingSec}s
              </span>
            </div>
            <pre
              id="ask-banner-question"
              className="text-sm mt-1 whitespace-pre-wrap break-words leading-relaxed text-pc-text"
            >
              {pending.question}
            </pre>
          </div>
        </div>

        {freeForm ? (
          <div className="flex items-end gap-2">
            <textarea
              rows={2}
              value={draft}
              onChange={(event) => setDraft(event.target.value)}
              onCompositionStart={() => { isComposingRef.current = true; }}
              onCompositionEnd={() => { isComposingRef.current = false; }}
              onKeyDown={(event) => {
                if (
                  event.key === 'Enter'
                  && !event.shiftKey
                  && !event.nativeEvent.isComposing
                  && !isComposingRef.current
                ) {
                  event.preventDefault();
                  submitDraft();
                }
              }}
              placeholder={t('agent.ask_placeholder')}
              aria-label={t('agent.ask_placeholder')}
              className="flex-1 px-3 py-2 text-sm resize-none rounded-[var(--radius-md)] border border-pc-border bg-pc-input text-pc-text placeholder:text-pc-text-muted focus:outline-none focus:border-pc-accent focus:ring-2 focus:ring-pc-accent/30"
            />
            <Button
              size="sm"
              variant="primary"
              onClick={submitDraft}
              disabled={!canSend}
            >
              <Send className="h-3.5 w-3.5" />
              {t('agent.ask_send')}
            </Button>
          </div>
        ) : (
          <div className="flex items-center gap-2 justify-end flex-wrap">
            {pending.choices.map((choice) => (
              <Button
                key={choice}
                size="sm"
                variant="primary"
                onClick={() => onRespond({ answer: choice })}
              >
                {choice}
              </Button>
            ))}
          </div>
        )}

        <div className="flex items-center gap-2 justify-end">
          <Button
            size="sm"
            variant="ghost"
            onClick={() => onRespond({ dismissed: true })}
          >
            <X className="h-3.5 w-3.5" />
            {t('agent.ask_dismiss')}
          </Button>
        </div>
      </div>
    </div>
  );
}
