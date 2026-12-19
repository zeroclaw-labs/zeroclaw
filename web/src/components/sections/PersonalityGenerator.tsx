import { useState } from 'react';
import { generatePersonalityDraft, getAgentOptions } from '@/lib/api';
import { t } from '@/lib/i18n';

interface Preview {
  identity: string;
  soul: string;
}

interface Props {
  agent: string;
  prepare: () => Promise<void>;
  disabled: boolean;
  onStage: (value: Preview) => boolean;
}

const field = 'input-electric w-full px-3 py-2 mt-1 text-sm';

export default function PersonalityGenerator({ agent, prepare, disabled, onStage }: Props) {
  const [providers, setProviders] = useState<string[]>();
  const [provider, setProvider] = useState('');
  const [name, setName] = useState(agent);
  const [brief, setBrief] = useState('');
  const [preview, setPreview] = useState<Preview>();
  const [edited, setEdited] = useState(false);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState(false);

  async function discover() {
    try {
      const { model_providers } = await getAgentOptions();
      setProviders(model_providers);
      setProvider((current) => model_providers.includes(current) ? current : model_providers[0] ?? '');
    } catch {
      setProviders([]);
      setProvider('');
    }
  }

  async function generate() {
    if (edited && !window.confirm(t('personality.replace_preview'))) return;
    setPending(true);
    setError(false);
    try {
      await prepare();
      const draft = await generatePersonalityDraft(provider, name.trim(), brief.trim());
      setPreview({ identity: draft.name, soul: draft.personality + '\n\n' + draft.instructions });
      setEdited(false);
    } catch {
      setError(true);
    } finally {
      setPending(false);
    }
  }

  return (
    <details className="rounded-xl border border-pc-border p-3 text-sm"
      onToggle={(event) => { if (event.currentTarget.open) void discover(); }}>
      <summary className="cursor-pointer font-semibold">{t('personality.generate')}</summary>
      <fieldset disabled={pending} className="mt-3 grid gap-3 min-w-0">
        <p className="text-pc-text-muted">{t('personality.privacy')}</p>
        <div className="grid gap-3 md:grid-cols-2">
          <label>{t('personality.name')}
            <input className={field} maxLength={100} value={name} onChange={(e) => setName(e.target.value)} />
          </label>
          <label>{t('personality.provider')}
            <select className={field} value={provider} onChange={(e) => setProvider(e.target.value)}>
              {providers?.map((ref) => <option key={ref}>{ref}</option>)}
            </select>
          </label>
        </div>
        {providers?.length === 0 && <p role="alert">{t('personality.unavailable')}</p>}
        <label>{t('personality.brief')}
          <textarea className={field} maxLength={4000} value={brief} onChange={(e) => setBrief(e.target.value)} />
        </label>
        <button type="button" className="btn-secondary justify-self-start px-3 py-2"
          disabled={!name.trim() || !brief.trim() || !provider || disabled} onClick={() => void generate()}>
          {t(pending ? 'personality.generating' : preview ? 'personality.again' : 'personality.generate')}
        </button>
        {error && <p role="alert">{t('personality.generate_error')}</p>}
        {preview && (
          <>
            <p role="status">{t('personality.stage_help')}</p>
            <label>IDENTITY.md
              <textarea className={field} value={preview.identity}
                onChange={(e) => { setEdited(true); setPreview({ ...preview, identity: e.target.value }); }} />
            </label>
            <label>SOUL.md
              <textarea rows={5} className={field} value={preview.soul}
                onChange={(e) => { setEdited(true); setPreview({ ...preview, soul: e.target.value }); }} />
            </label>
            <div className="flex flex-wrap gap-2">
              <button type="button" className="btn-electric px-3 py-2"
                disabled={disabled || !preview.identity.trim() || !preview.soul.trim()}
                onClick={() => { if (onStage(preview)) { setEdited(false); setPreview(undefined); } }}>
                {t('personality.stage')}
              </button>
              <button type="button" className="btn-secondary px-3 py-2"
                onClick={() => { setPreview(undefined); setEdited(false); }}>
                {t('personality.discard')}
              </button>
            </div>
          </>
        )}
      </fieldset>
    </details>
  );
}
