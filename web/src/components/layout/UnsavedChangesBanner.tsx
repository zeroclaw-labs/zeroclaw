// Top-of-page banner shown whenever the cross-section ConfigDraftStore
// has pending edits. Lists the affected top-level section keys, offers
// Save-all / Discard-all. Retained save warnings remain visible after drafts clear.
//
// Section help and labels come from the gateway's section info; the
// banner falls back to a humanized key if the section hasn't been
// fetched yet.

import { useEffect, useRef, useState } from 'react';
import { Save, X } from 'lucide-react';
import { Button } from '@/components/ui';
import { t } from '@/lib/i18n';
import { ApiError, getSections, type ValidationWarning } from '@/lib/api';
import { subscribeConfigWarningAuthority, subscribeConfigWarnings } from '@/lib/configWarningEvents';
import ConfigSaveWarnings from '@/components/ConfigSaveWarnings';
import { useConfigWarningTarget } from '@/hooks/useConfigWarningTarget';
import {
  invalidNumberDraftMessage,
  invalidNumberDraftPath,
  useConfigDirtyCount,
  useConfigDirtySections,
  useConfigDraft,
} from '../../lib/draftStore';

function humanize(key: string): string {
  if (!key) return '';
  const spaced = key.replace(/[-_.]/g, ' ');
  return spaced.charAt(0).toUpperCase() + spaced.slice(1);
}

export default function UnsavedChangesBanner() {
  const dirtyCount = useConfigDirtyCount();
  const dirtySections = useConfigDirtySections();
  const { drafts, saveAll, discardAll } = useConfigDraft();
  const invalidPath = invalidNumberDraftPath(drafts);

  const [labels, setLabels] = useState<Record<string, string>>({});
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [warnings, setWarnings] = useState<ValidationWarning[]>([]);
  const warningTarget = useConfigWarningTarget(setWarnings);
  const [otherWarnings, setOtherWarnings] = useState<ValidationWarning[]>([]);
  const previousEligibleDirtyCount = useRef(dirtyCount);

  useEffect(() => subscribeConfigWarnings((incoming, announce) => {
    // A local writer replaces the previous notice on its own surface.
    setOtherWarnings(announce ? incoming : []);
    setWarnings([]);
  }), []);

  useEffect(() => {
    const clear = () => { setWarnings([]); setOtherWarnings([]); };
    return subscribeConfigWarningAuthority(clear);
  }, []);

  useEffect(() => {
    // An invalid draft cannot start a new edit cycle. Keep the previous
    // count so correcting that draft can clear the earlier notice.
    if (invalidPath !== undefined) return;
    if (previousEligibleDirtyCount.current === 0 && dirtyCount > 0) {
      setWarnings([]);
    }
    previousEligibleDirtyCount.current = dirtyCount;
  }, [dirtyCount, invalidPath]);

  // Load section labels once so "channels" renders as "Channels", etc.
  useEffect(() => {
    let cancelled = false;
    getSections()
      .then((r) => {
        if (cancelled) return;
        const map: Record<string, string> = {};
        for (const s of r.sections) {
          map[s.key] = s.label;
          // Dotted keys (`providers.models`) — also key the parent so a
          // dirty path under `providers.models.anthropic.x` maps to the
          // dotted label.
          const first = s.key.split('.')[0];
          if (first && !map[first]) map[first] = s.label;
        }
        setLabels(map);
      })
      .catch(() => {
        // Best-effort; humanized fallback is fine.
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const visibleWarnings = [...warnings];
  for (const warning of otherWarnings) {
    if (!visibleWarnings.some((item) => item.code === warning.code && item.path === warning.path && item.message === warning.message)) {
      visibleWarnings.push(warning);
    }
  }
  const dismissWarnings = () => { setWarnings([]); setOtherWarnings([]); };

  if (dirtyCount === 0 && visibleWarnings.length === 0) return null;

  if (dirtyCount === 0) {
    return (
      <div className="border-b border-status-warning/25 bg-status-warning/[0.08] px-4 py-2">
        <ConfigSaveWarnings warnings={visibleWarnings} onDismiss={dismissWarnings} />
      </div>
    );
  }

  const labelFor = (key: string) => labels[key] ?? humanize(key);
  const sectionList = dirtySections.map(labelFor).join(', ');

  const onSave = async () => {
    setSaving(true);
    setError(null);
    try {
      await saveAll(warningTarget);
    } catch (e) {
      if (e instanceof ApiError) {
        const env = e.envelope as { code?: string; message?: string; path?: string };
        const label = env.path ? ` (${env.path})` : '';
        setError(`[${env.code ?? 'error'}] ${env.message ?? 'save failed'}${label}`);
      } else {
        setError(e instanceof Error ? e.message : String(e));
      }
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="border-b border-status-warning/25 bg-status-warning/[0.08] px-4 py-2 flex flex-col gap-2">
      <div className="flex items-center justify-between gap-3 flex-wrap">
        <div className="text-sm text-pc-text">
          <span className="font-semibold text-status-warning">
            {dirtyCount} {dirtyCount === 1 ? t('unsaved_banner.unsaved_change') : t('unsaved_banner.unsaved_changes')}
          </span>
          {sectionList && (
            <span className="text-pc-text-secondary"> {t('unsaved_banner.in_sections_prefix')}{sectionList}</span>
          )}
        </div>
        <div className="flex items-center gap-2">
          <Button
            size="sm"
            variant="ghost"
            onClick={() => {
              discardAll();
              setError(null);
              setWarnings([]);
            }}
            disabled={saving}
          >
            <X className="h-3.5 w-3.5" />
            {t('unsaved_banner.discard_all')}
          </Button>
          <Button
            size="sm"
            variant="primary"
            onClick={() => void onSave()}
            disabled={saving || invalidPath !== undefined}
          >
            <Save className="h-3.5 w-3.5" />
            {saving ? t('unsaved_banner.saving') : t('unsaved_banner.save_all')}
          </Button>
        </div>
      </div>
      {error && (
        <p className="text-xs text-status-error">
          {error}
        </p>
      )}
      {invalidPath !== undefined && (
        <p className="text-xs text-status-error" role="alert">
          {invalidNumberDraftMessage(invalidPath)}
        </p>
      )}
      <ConfigSaveWarnings warnings={visibleWarnings} onDismiss={dismissWarnings} />
    </div>
  );
}
