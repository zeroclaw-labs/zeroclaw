import { useEffect, useRef, useState } from 'react';
import { Bot } from 'lucide-react';
import { getPersonalityFile, PersonalityConflictError, putPersonalityFile, type PersonalityFile } from '@/lib/api';
import { t } from '@/lib/i18n';
import { fields } from './agentWorkspace.logic';

interface Props {
  alias: string;
  editing: boolean;
  edit: (open: boolean) => void;
}

export default function AgentProfile({ alias, editing, edit }: Props) {
  const [files, setFiles] = useState<PersonalityFile[]>([]);
  const [error, setError] = useState('');
  const [attempt, retry] = useState(0);
  const dialog = useRef<HTMLDialogElement>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let current = true;
    setError('');
    Promise.all(fields.map(([name]) => getPersonalityFile(name, alias)))
      .then(result => { if (current) setFiles(result); })
      .catch(err => { if (current) setError(String(err)); });
    return () => { current = false; };
  }, [alias, attempt]);

  useEffect(() => {
    if (editing) dialog.current?.showModal();
    else dialog.current?.close();
  }, [editing]);

  function close() {
    edit(false);
    if (error) retry(n => n + 1);
  }

  async function save(form: FormData) {
    const saved: string[] = [];
    setBusy(true);
    setError('');
    try {
      for (const [name] of fields) {
        const file = files.find(f => f.filename === name);
        const value = form.get(name);
        if (!file || file.truncated || typeof value !== 'string' || value === file.content.replace(/\r\n/g, '\n')) continue;
        // The native PUT treats a null revision as unconditional. Recheck
        // absent files before creation so an observed change is never ignored.
        if (file.mtime_ms === null) {
          const latest = await getPersonalityFile(name, alias);
          if (latest.exists !== file.exists || latest.content !== file.content) throw new Error(t('agentWorkspace.conflict'));
        }
        const result = await putPersonalityFile(name, value, file.mtime_ms, alias);
        saved.push(name);
        setFiles(prev => prev.map(f => f.filename === name
          ? { ...f, exists: true, content: value, mtime_ms: result.mtime_ms } : f));
      }
      edit(false);
    } catch (err) {
      const message = err instanceof PersonalityConflictError ? t('agentWorkspace.conflict') : String(err);
      setError([message, saved.length && t('agentWorkspace.partial') + ' ' + saved.join(', ')].filter(Boolean).join(' '));
    } finally {
      setBusy(false);
    }
  }

  return <>
    <aside className="hidden w-64 shrink-0 overflow-auto border-s border-pc-border bg-pc-surface p-5 lg:block">
      <h2 className="font-semibold">{t('agentWorkspace.profile')}</h2>
      <Bot className="mx-auto mt-6 text-pc-accent" size={44} />
      <h3 className="mb-6 mt-2 text-center text-lg font-bold">{alias}</h3>
      {files.map((file, index) => (
        <section key={file.filename} className="border-t border-pc-border py-4">
          <h4 className="font-semibold">{t(fields[index]![1])}</h4>
          <p className="mt-2 line-clamp-6 whitespace-pre-wrap break-words text-xs leading-5 text-pc-text-secondary">{file.content || t('personality.empty')}</p>
        </section>
      ))}
      {!editing && error && <p role="alert">{error}</p>}
      <button className="w-full rounded-lg border border-pc-border py-2" onClick={() => edit(true)}>{t('agentWorkspace.edit')}</button>
    </aside>
    <dialog ref={dialog} aria-labelledby="profile-title" onCancel={e => busy ? e.preventDefault() : close()}
      className="m-auto w-[min(34rem,92vw)] rounded-xl border border-pc-border bg-pc-surface p-5 text-pc-text backdrop:bg-black/60">
      {editing && <form onSubmit={e => { e.preventDefault(); void save(new FormData(e.currentTarget)); }}>
        <h2 id="profile-title" className="text-lg font-semibold">{t('agentWorkspace.edit')} · {alias}</h2>
        {files.map((file, index) => (
          <label key={file.filename} className="mt-4 block">
            {t(fields[index]![1])} <small className="text-pc-text-muted">{file.filename}</small>
            <textarea name={file.filename} readOnly={file.truncated || busy} defaultValue={file.content} rows={4}
              className="mt-1 block w-full rounded-lg border border-pc-border bg-pc-base p-2" />
            {file.truncated && t('agentWorkspace.truncated')}
          </label>
        ))}
        {error && <p role="alert" className="my-2 text-status-error">{error}</p>}
        <div className="mt-4 flex justify-end gap-3">
          <button type="button" disabled={busy} onClick={close}>{t('common.cancel')}</button>
          <button disabled={busy || !files.length} className="rounded-lg bg-pc-accent px-4 py-2 text-pc-base disabled:opacity-50">{t('common.save')}</button>
        </div>
      </form>}
    </dialog>
  </>;
}
