// "+ Add" dialog for the Config master-detail navigator.
//
// Reuses the existing add-alias flow (`selectSectionItem`) and the shared
// `SectionPicker` so no authoring logic is duplicated:
//
//   one_tier_alias_map (e.g. agents, skill_bundles)
//     → just ask for an alias name, then selectSectionItem(section, alias).
//   typed_family_map (e.g. providers, channels)
//     → pick a TYPE via SectionPicker, then ask for an alias, then
//       selectSectionItem(section, type, alias).
//
// On success it calls onCreated(url) with the new entity's form URL so the
// parent can navigate (the existing dispatch then renders the right
// editor). Agent names use the gateway's validator. Other sections retain
// the same local validation as the wizard.

import { useEffect, useRef, useState } from "react";
import { ArrowLeft, X } from "lucide-react";
import {
  ApiError,
  getMapKeys,
  selectSectionItem,
  type SectionInfo,
} from "../../lib/api";
import SectionPicker from "./SectionPicker";
import { Button } from "@/components/ui";
import { t } from "@/lib/i18n";

function suggestAlias(aliases: string[]): string {
  const used = new Set(aliases);
  if (!used.has("default")) return "default";
  for (let i = 2; i < 100; i += 1) {
    const candidate = `default_${i}`;
    if (!used.has(candidate)) return candidate;
  }
  return "default_100";
}

function validateAlias(alias: string): string | null {
  if (/^(?!_)(?!.*__)(?!.*_$)[a-z0-9_]{1,63}$/.test(alias)) return null;
  return t("add_entity.alias_invalid");
}

interface AddEntityDialogProps {
  section: SectionInfo;
  onClose: () => void;
  /** Called with the new entity's form URL once created. */
  onCreated: (url: string) => void;
}

export default function AddEntityDialog({
  section,
  onClose,
  onCreated,
}: AddEntityDialogProps) {
  const isAgent = section.key === "agents";
  const isTyped = section.shape === "typed_family_map";
  // For typed sections, step 1 is choosing a type. One-tier sections skip
  // straight to the alias step.
  const [type, setType] = useState<string | null>(isTyped ? null : "");
  const [alias, setAlias] = useState("");
  const [existing, setExisting] = useState<string[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  const onAliasStep = type !== null;

  // Load existing aliases (for the placeholder suggestion + dup avoidance)
  // once a type is chosen (typed) or immediately (one-tier).
  useEffect(() => {
    if (!onAliasStep) return;
    const mapPath = isTyped ? `${section.key}.${type}` : section.key;
    let cancelled = false;
    getMapKeys(mapPath)
      .then((r) => {
        if (!cancelled) setExisting(r.keys);
      })
      .catch(() => {
        if (!cancelled) setExisting([]);
      });
    inputRef.current?.focus();
    return () => {
      cancelled = true;
    };
  }, [onAliasStep, isTyped, section.key, type]);

  // Esc closes.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  const submit = async () => {
    const name = (isAgent ? alias : alias.trim()) || suggestAlias(existing);
    const validationError = isAgent ? null : validateAlias(name);
    if (validationError) {
      setError(validationError);
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      if (isTyped) {
        await selectSectionItem(section.key, type as string, name);
        onCreated(
          `/config/${encodeURIComponent(section.key)}/${encodeURIComponent(type as string)}/${encodeURIComponent(name)}`,
        );
      } else {
        await selectSectionItem(section.key, name);
        onCreated(
          `/config/${encodeURIComponent(section.key)}/${encodeURIComponent(name)}`,
        );
      }
    } catch (e) {
      setError(
        e instanceof ApiError
          ? e.envelope.message
          : e instanceof Error
            ? e.message
            : String(e),
      );
      setSubmitting(false);
    }
  };

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4"
      onClick={onClose}
    >
      <div
        className="w-full max-w-lg rounded-[var(--radius-lg)] border border-pc-border bg-pc-surface p-5 shadow-xl flex flex-col gap-4 max-h-[85vh] overflow-y-auto"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between gap-3">
          <h2 className="text-base font-semibold text-pc-text">
            {t("add_entity.add_to_prefix")}
            {section.label}
          </h2>
          <button
            type="button"
            onClick={onClose}
            aria-label={t("common.close")}
            className="btn-icon flex-shrink-0"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {error && (
          <div className="rounded-[var(--radius-md)] border border-status-error/25 bg-status-error/10 p-3 text-sm text-status-error">
            {error}
          </div>
        )}

        {!onAliasStep ? (
          // Step 1 (typed sections): choose the type via the shared picker.
          <SectionPicker
            sectionKey={section.key}
            help={section.help}
            onPick={(item) => {
              setType(item.key);
              setAlias("");
              setError(null);
            }}
          />
        ) : (
          // Step 2 (or only step for one-tier): name the alias.
          <div className="flex flex-col gap-3">
            {isTyped && (
              <button
                type="button"
                onClick={() => {
                  setType(null);
                  setError(null);
                }}
                className="self-start flex items-center gap-1 text-xs text-pc-text-muted hover:text-pc-text"
              >
                <ArrowLeft className="h-3.5 w-3.5" />
                {t("add_entity.choose_different_type")} ({type})
              </button>
            )}
            <p className="text-xs text-pc-text-secondary leading-relaxed">
              {t(isAgent ? "config.agent_alias_help" : "add_entity.alias_help")}
            </p>
            <div className="flex items-center gap-2">
              <input
                ref={inputRef}
                type="text"
                className="input-electric flex-1 px-3 py-2 text-sm"
                placeholder={suggestAlias(existing)}
                value={alias}
                onChange={(e) => {
                  setAlias(e.target.value);
                  setError(null);
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void submit();
                }}
              />
              <Button
                variant="primary"
                size="sm"
                onClick={() => void submit()}
                disabled={submitting}
                className="flex-shrink-0"
              >
                {submitting ? t("add_entity.adding") : t("add_entity.add")}
              </Button>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
