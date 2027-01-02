import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { SUPPORTED_LOCALES, t, tLocale } from '@/lib/i18n';
import { apiFetch } from '@/lib/api';
import { Button, Select } from '@/components/ui';
import { playVoice, releaseVoice, voicePlaybackBusy, useGlobalVoiceTimeout, saveGlobalVoiceTimeout, localRecognitionStatus, recognitionConstructor, saveVoicePreferences, useBrowserVoices, useOidcVoiceSession, useUsableOidcVoiceSession, useVoicePreferences, type VoicePreferences } from '@/lib/browserVoice';

interface PairedDevice { id: string; name: string | null; device_type: string | null }
interface DeviceInventory { devices: PairedDevice[]; current_device_id: string | null }

export default function BrowserVoiceSettings() {
  const session = useOidcVoiceSession();
  const usable = useUsableOidcVoiceSession();
  return <VoiceSettings key={`${session?.principal_id ?? 'paired'}:${session?.admin ?? false}:${!!usable}`} oidc={!!session} admin={!!session?.admin} usable={!session || !!usable} />;
}

function VoiceSettings({ oidc, admin, usable }: { oidc: boolean; admin: boolean; usable: boolean }) {
  const globalTimeout = useGlobalVoiceTimeout();
  const [timeoutDraft, setTimeoutDraft] = useState('');
  const [globalSaving, setGlobalSaving] = useState(false);
  const [globalError, setGlobalError] = useState('');
  useEffect(() => { if (globalTimeout.seconds !== null) setTimeoutDraft(String(globalTimeout.seconds)); }, [globalTimeout.seconds]);
  const saveTimeout = async () => {
    const seconds = Number(timeoutDraft);
    if (!timeoutDraft.trim() || !Number.isInteger(seconds) || seconds < 0 || seconds > 300) { setGlobalError(t('voice.silence_invalid')); return; }
    setGlobalSaving(true);
    try { await saveGlobalVoiceTimeout(seconds); setGlobalError(''); }
    catch { setGlobalError(t('voice.storage_error')); }
    finally { setGlobalSaving(false); }
  };
  const [inventory, setInventory] = useState<DeviceInventory>({ devices: [], current_device_id: null });
  const [selectedDeviceId, setSelectedDeviceId] = useState<string>();
  const [inventoryLoading, setInventoryLoading] = useState(true);
  const [inventoryError, setInventoryError] = useState('');
  const { preferences: saved, ready, error: loadError, deviceId: loadedDeviceId } = useVoicePreferences(selectedDeviceId);
  const accountLocal = oidc && !selectedDeviceId;
  const currentDevice = accountLocal || !oidc && !!selectedDeviceId && selectedDeviceId === loadedDeviceId && loadedDeviceId === inventory.current_device_id;
  useEffect(() => {
    if (oidc && !admin) return;
    let active = true;
    let pending: AbortController | undefined;
    const load = async () => {
      pending?.abort();
      const controller = new AbortController(); pending = controller;
      setInventoryLoading(true);
      try {
        const result = await apiFetch<DeviceInventory>('/api/devices', { cache: 'no-store', signal: controller.signal });
        if (!Array.isArray(result.devices)) throw new Error('Invalid device inventory');
        if (!active || controller.signal.aborted) return;
        setInventory(result);
        setSelectedDeviceId(previous => oidc && !previous ? undefined : result.devices.some(device => device.id === previous) ? previous
          : oidc ? undefined : result.current_device_id ?? result.devices[0]?.id);
        setInventoryError('');
      } catch {
        if (active && !controller.signal.aborted) setInventoryError(t('voice.devices_error'));
      } finally {
        if (active && !controller.signal.aborted) setInventoryLoading(false);
      }
    };
    void load();
    const focused = () => { void load(); };
    window.addEventListener('focus', focused);
    return () => { active = false; pending?.abort(); window.removeEventListener('focus', focused); };
  }, [oidc, admin]);
  const [draft, setDraft] = useState<VoicePreferences | null>(null);
  const prefs = draft ?? saved;
  const [rateDraft, setRateDraft] = useState<number | null>(null);
  useEffect(() => setRateDraft(null), [selectedDeviceId, prefs.rate]);
  const commitRate = (rate: number) => {
    if (rate !== prefs.rate && !saving) void update({ rate });
  };
  const [saving, setSaving] = useState(false);
  const voices = useBrowserVoices();
  const [localStatus, setLocalStatus] = useState<'checking' | Awaited<ReturnType<typeof localRecognitionStatus>>>('checking');
  const [error, setError] = useState('');
  const [installing, setInstalling] = useState(false);
  const sample = useRef<SpeechSynthesisUtterance | null>(null);
  useLayoutEffect(() => () => {
    if (sample.current) {
      sample.current.onend = null; sample.current.onerror = null;
      releaseVoice(sample.current, true);
      sample.current = null;
    }
  }, []);
  useEffect(() => {
    let active = true;
    if (!currentDevice) { setLocalStatus('unavailable'); return; }
    setLocalStatus('checking');
    void localRecognitionStatus(prefs.language).then(status => { if (active) setLocalStatus(status); });
    return () => { active = false; };
  }, [prefs.language, currentDevice]);
  const update = async (patch: Partial<typeof prefs>) => {
    setDraft({ ...prefs, ...patch }); setSaving(true);
    // Send only the change. The gateway keeps every other saved field, so this
    // screen's copy cannot revert a setting changed elsewhere since it loaded.
    try { await saveVoicePreferences(patch, selectedDeviceId); setError(''); }
    catch { setError(t('voice.storage_error')); }
    finally { setDraft(null); setSaving(false); }
  };
  const install = async () => {
    setInstalling(true);
    setError('');
    try {
      const ok = await recognitionConstructor()?.install?.({ langs: [prefs.language], processLocally: true });
      if (!ok) setError(t('voice.install_error'));
      setLocalStatus(await localRecognitionStatus(prefs.language));
    } catch { setError(t('voice.install_error')); }
    finally { setInstalling(false); }
  };
  return (
    <div className="text-pc-text">
      <p className="mt-3 max-w-2xl text-sm text-pc-text-muted">{t('voice.help_intro')}</p>
      <fieldset className="mt-5 min-w-0 max-w-2xl rounded-xl border border-pc-border px-4 pb-4 pt-3 text-sm sm:px-5 sm:pb-5" disabled={!usable || globalTimeout.seconds === null || globalSaving}>
        <legend className="px-2 font-medium">{t('voice.global_settings')}</legend>
        <div className="flex flex-col gap-4">
          <label className="flex flex-col items-start gap-2">
            <span>{t('voice.silence_seconds')}</span>
            <input aria-label={t('voice.silence_seconds')} className="w-full max-w-40 rounded-lg border border-pc-border bg-pc-base px-3 py-2 text-sm focus-visible:outline-2 focus-visible:outline-pc-accent disabled:opacity-50" type="number" min="0" max="300" step="1" value={timeoutDraft} onChange={e => setTimeoutDraft(e.target.value)} />
          </label>
          <p className="leading-relaxed text-pc-text-muted">{t('voice.silence_help')}</p>
          <div className="flex justify-start">
            <Button size="sm" onClick={() => void saveTimeout()}>{t('voice.save_global')}</Button>
          </div>
        </div>
      </fieldset>
      {(globalTimeout.error || globalError) && <p role="alert">{globalError || t('voice.global_load_error')}</p>}
      {(!oidc || admin) && <label className="grid gap-1 mt-3 max-w-2xl text-sm">{t('voice.device')}
        <select aria-label={t('voice.device')} size={Math.min(5, Math.max(2, inventory.devices.length))}
          className="border border-pc-border rounded p-2 bg-pc-base w-full"
          value={selectedDeviceId ?? ''} disabled={!usable || saving || inventoryLoading || !inventory.devices.length}
          onChange={event => { setDraft(null); setError(''); setSelectedDeviceId(event.target.value || undefined); }}>
          {oidc && <option value="">{t('voice.account_browser')}</option>}
          {!oidc && !inventory.devices.length && <option value="">{t(inventoryLoading ? 'voice.loading' : 'voice.no_devices')}</option>}
          {inventory.devices.map(device => <option key={device.id} value={device.id}>
            {device.name || device.device_type || t('voice.unnamed_device')} · {device.id.slice(0, 8)}{device.id === inventory.current_device_id ? ` · ${t('voice.current_device')}` : ''}
          </option>)}
        </select>
      </label>}
      {inventoryError && <p role="alert">{inventoryError}</p>}
      <details className="mt-3 max-w-2xl rounded-lg border border-pc-border p-3 text-sm">
        <summary className="cursor-pointer font-medium">{t('voice.help_title')}</summary>
        <ol className="list-decimal pl-5 mt-3 space-y-3">
          <li>{t(accountLocal ? 'voice.oidc_setup' : 'voice.help_setup')}</li>
          <li>{t('voice.help_microphone')}</li>
          <li>{t('voice.help_once')}</li>
          <li>{t('voice.help_continuous')}</li>
          <li>{t('voice.help_default')}</li>
        </ol>
        <p className="mt-3">{t('voice.help_privacy')}</p>
        <p className="mt-3">{t('voice.help_limits')}</p>
        <p className="mt-3 text-pc-text-muted">{t(accountLocal ? 'voice.oidc_note' : 'voice.help_identity')}</p>
      </details>
      <fieldset disabled={!ready || saving || (!accountLocal && (inventoryLoading || !selectedDeviceId))} className="grid min-w-0 grid-cols-1 gap-3 max-w-2xl mt-3 text-sm">
        {!accountLocal && <p className="text-pc-text-muted">{t('voice.device_note')}</p>}
        <label><input type="checkbox" checked={prefs.dictation} onChange={e => update({ dictation: e.target.checked })} /> {t('voice.dictation')}</label>
        <div className="grid min-w-0 grid-cols-1 gap-1">
          <label htmlFor="browser-voice-language">{t('voice.language')}</label>
          <Select id="browser-voice-language" aria-label={t('voice.language')}
            value={prefs.language} onChange={language => void update({ language })}
            options={Array.from(new Set([prefs.language, 'en-US', 'en-GB', 'pt-BR', 'pt-PT', 'es-ES', 'fr-FR', 'de-DE']))
              .map(language => ({ value: language, label: language }))}
          />
        </div>
        <div className="grid min-w-0 grid-cols-1 gap-1">
          <label htmlFor="browser-voice-recognition">{t('voice.recognition')}</label>
          <Select id="browser-voice-recognition" aria-label={t('voice.recognition')}
            value={prefs.recognition} onChange={value => update({ recognition: value === 'browser' ? 'browser' : 'local' })}
            options={[
              { value: 'local', label: t('voice.local') },
              { value: 'browser', label: t('voice.browser') },
            ]}
          />
        </div>
        {currentDevice && <p role="status">{t('voice.local_status')} {t(`voice.status_${localStatus}`)}</p>}
        {currentDevice && <p>{recognitionConstructor() && window.isSecureContext ? t('voice.browser_available') : t('voice.unsupported')}</p>}
        {prefs.recognition === 'browser' && <p className="text-status-warning">{t('voice.remote_warning')}</p>}
        {currentDevice && (localStatus === 'downloadable' || localStatus === 'downloading') && <Button size="sm" disabled={installing || localStatus === 'downloading'} onClick={() => void install()}>{t('voice.install')}</Button>}
        <label><input type="checkbox" checked={prefs.reading} onChange={e => update({ reading: e.target.checked })} /> {t('voice.reading')}</label>
        <div className="grid min-w-0 grid-cols-1 gap-1">
          {currentDevice ? <>
            <label htmlFor="browser-voice-narrator">{t('voice.voice')}</label>
            <Select id="browser-voice-narrator" aria-label={t('voice.voice')}
              value={prefs.voice} onChange={voice => update({ voice })}
              options={[
                { value: '', label: t('voice.select_voice') },
                ...voices.map(v => ({
                  value: v.voiceURI,
                  label: `${v.name} · ${v.lang} · ${t(v.localService ? 'voice.local' : 'voice.online')}`,
                })),
              ]}
            />
          </> : <>
            <span>{t('voice.voice')}</span>
            <span className="rounded border border-pc-border p-2 break-words">{prefs.voice || t('voice.select_voice')}</span>
          </>}
        </div>
        {currentDevice && !voices.length && <p>{t('voice.no_voices')}</p>}
        {!currentDevice && <p>{t('voice.remote_device_resources')}</p>}
        <label>{t('voice.rate')} {rateDraft ?? prefs.rate}×
          <input className="block w-full" type="range" min="0.5" max="2" step="0.1" value={rateDraft ?? prefs.rate}
            onChange={e => setRateDraft(e.currentTarget.valueAsNumber)}
            onPointerUp={e => commitRate(e.currentTarget.valueAsNumber)}
            onKeyUp={e => commitRate(e.currentTarget.valueAsNumber)}
            onBlur={e => commitRate(e.currentTarget.valueAsNumber)} />
        </label>
        {currentDevice && <Button size="sm" disabled={!prefs.voice || !voices.some(v => v.voiceURI === prefs.voice)} onClick={() => {
          const voice = voices.find(v => v.voiceURI === prefs.voice);
          if (!voice) return;
          if (voicePlaybackBusy()) { setError(t('voice.playback_busy')); return; }
          setError('');
          const language = voice.lang || prefs.language;
          const primary = language.split('-')[0]?.toLowerCase();
          const locale = SUPPORTED_LOCALES.find(entry => entry.code === primary)?.code;
          // An unsupported narrator language can still announce its own name.
          const utterance = new SpeechSynthesisUtterance(
            locale ? tLocale('voice.sample_text', locale) : voice.name,
          );
          utterance.voice = voice;
          utterance.lang = language; utterance.rate = prefs.rate;
          utterance.onend = () => { if (sample.current !== utterance) return; sample.current = null; releaseVoice(utterance); };
          utterance.onerror = () => { if (sample.current !== utterance) return; sample.current = null; releaseVoice(utterance); setError(t('voice.speech_error')); };
          if (playVoice(utterance)) sample.current = utterance;
        }}>{t('voice.sample')}</Button>}
        <label><input type="checkbox" checked={prefs.automatic} onChange={e => update({ automatic: e.target.checked })} /> {t('voice.automatic')}</label>
        <p className="text-pc-text-muted">{t('voice.gesture')}</p>
        {error && <p role="alert" className="text-status-error">{error}</p>}
      </fieldset>
      {loadError && <p role="alert">{t(selectedDeviceId ? 'voice.device_load_error' : 'voice.pair_required')}</p>}
    </div>
  );
}
