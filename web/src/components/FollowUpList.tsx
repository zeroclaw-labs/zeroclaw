import { useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { ArrowUp, ArrowDown, Pencil, Trash2, X } from 'lucide-react';
import { plainFollowUp, type FollowUp, type QueueChange, type QueueView } from '@/contexts/followUps';
import { t } from '@/lib/i18n';

function QueueDialog({ title, onClose, children }: {
  title: string;
  onClose: () => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const element = ref.current;
    if (!element) return;
    element.showModal();
    return () => element.close();
  }, []);
  return (
    <dialog ref={ref} aria-label={title} onCancel={onClose}
      className="m-auto max-h-[85dvh] w-96 max-w-[95vw] overflow-y-auto overscroll-contain rounded-xl border border-pc-border bg-pc-elevated p-3 text-pc-text backdrop:bg-black/50 [&_button]:min-h-11 [&_button]:min-w-11 [&_button]:disabled:opacity-50">
      <div className="flex items-center justify-between">
        <h2 className="text-sm font-semibold">{title}</h2>
        <button type="button" onClick={onClose} aria-label={t('common.close')}><X /></button>
      </div>
      {children}
    </dialog>
  );
}

export default function FollowUpList({ queue, change, canResume }: {
  queue: QueueView;
  change: (action: QueueChange) => boolean;
  canResume: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [editing, setEditing] = useState<FollowUp>();
  const list = useRef<HTMLOListElement>(null);
  const moved = useRef<HTMLButtonElement | null>(null);
  const returnTo = useRef<number | null>(null);
  const editor = useRef<HTMLTextAreaElement>(null);
  useLayoutEffect(() => {
    if (!open) return;
    if (editing) editor.current?.focus();
    else if (moved.current) {
      moved.current.focus();
      moved.current = null;
    } else if (returnTo.current !== null) {
      list.current?.querySelector<HTMLButtonElement>(`[data-queue-edit="${returnTo.current}"]`)?.focus();
      returnTo.current = null;
    }
  }, [open, editing?.id, queue.items]);
  // A keyed DOM move may detach the focused button. At the ends of the
  // list that button becomes disabled, so use the same item's Edit instead.
  const move = (button: HTMLButtonElement, item: FollowUp, index: number, type: 'up' | 'down') => {
    const atEnd = type === 'up' ? index === 1 : index === queue.items.length - 2;
    if (atEnd) returnTo.current = item.id;
    else moved.current = button;
    if (!change({ type, id: item.id })) {
      moved.current = null;
      returnTo.current = null;
    }
  };
  const label = t(queue.paused ? 'agent.queue_paused' : 'agent.queue_count').replace('{n}', String(queue.items.length));
  const close = () => { returnTo.current = null; setOpen(false); setEditing(undefined); };
  return (
    <div className="flex shrink-0 items-center me-auto gap-1 text-sm">
      <button type="button" className="min-h-11 px-2 text-pc-accent" aria-haspopup="dialog" onClick={() => {
        change({type:'pause'});
        setOpen(true);
      }}>{label}</button>
      <button type="button" className="min-h-11 px-2 disabled:opacity-50" disabled={queue.paused && !canResume}
        onClick={() => change({ type: queue.paused ? 'resume' : 'pause' })}>
        {t(queue.paused ? 'agent.queue_resume' : 'agent.queue_pause')}
      </button>
      {open && <QueueDialog title={label} onClose={close}>
        <p className="p-2 text-sm">{t('agent.queue_notice')}</p>
        <ol ref={list}>{queue.items.map((item, index) => (
          <li className="border-t border-pc-border p-2" key={item.id}>
            {editing?.id === item.id ? <>
              <textarea ref={editor} aria-label={`${t('agent.edit')} ${index + 1}`} rows={3} className="w-full p-2 bg-pc-input text-base"
                value={editing.text} onChange={e => setEditing({...item, text: e.target.value})} />
              {!plainFollowUp(editing.text) && (
                <p role="status" className="text-sm text-pc-text-muted">{t('agent.queue_plain')}</p>
              )}
              <div className="flex flex-wrap gap-2">
                <button type="button" disabled={!plainFollowUp(editing.text)} onClick={() => {
                  if (change({ type: 'edit', ...editing })) setEditing(undefined);
                }}>{t('common.save')}</button>
                <button type="button" onClick={() => setEditing(undefined)}>{t('common.cancel')}</button>
              </div>
            </> : <>
              <p className="whitespace-pre-wrap [overflow-wrap:anywhere]">{index+1}. {item.text}</p>
              <div className="flex flex-wrap gap-2">
                <button type="button" disabled={!!editing} aria-label={`${t('agent.edit')} ${index + 1}`} data-queue-edit={item.id} onClick={() => { returnTo.current = item.id; setEditing(item); }}><Pencil /></button>
                <button type="button" disabled={!!editing || index === 0} aria-label={`${t('agent.queue_up')} ${index + 1}`} onClick={event => move(event.currentTarget, item, index, 'up')}><ArrowUp /></button>
                <button type="button" disabled={!!editing || index === queue.items.length-1} aria-label={`${t('agent.queue_down')} ${index + 1}`} onClick={event => move(event.currentTarget, item, index, 'down')}><ArrowDown /></button>
                <button type="button" disabled={!!editing} aria-label={`${t('common.delete')} ${index + 1}`} onClick={() => {
                  returnTo.current = (queue.items[index + 1] ?? queue.items[index - 1])?.id ?? null;
                  change({ type: 'remove', id: item.id });
                }}><Trash2 /></button>
              </div>
            </>}
          </li>
        ))}</ol>
        <button type="button" disabled={!!editing || !canResume} onClick={() => {
          // Return to the chat so a refused resume can show its connection notice.
          change({ type: 'resume' });
          close();
        }}>{t('agent.queue_resume')}</button>
      </QueueDialog>}
    </div>
  );
}
