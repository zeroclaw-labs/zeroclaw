// Operator Console — ComboBox primitive.
//
// A free-text input with a DISCOVERABLE dropdown of known options. It exists
// because the native `<input list>` / `<datalist>` combo renders no persistent
// affordance (no caret, no obvious "open the list" control) and is unreliable
// on mobile, so users editing e.g. a provider's `model` field never realised a
// list of known models was available. This always shows a caret that opens a
// filtered, keyboard-navigable listbox. Typing filters the list and is accepted
// verbatim (free text), so values not in the list still work.

import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { Check, ChevronsUpDown } from "lucide-react";
import { t } from "@/lib/i18n";

export interface ComboBoxProps {
  /** Current value. Free text is allowed — not restricted to `options`. */
  value: string;
  /** Fired on each keystroke AND on option select. */
  onChange: (value: string) => void;
  /** Known options to suggest in the dropdown. */
  options: string[];
  id?: string;
  placeholder?: string;
  /** Shown in the dropdown when the typed text matches no option. */
  emptyText?: string;
  /** Extra classes for the root wrapper. */
  className?: string;
  /**
   * Open the list as soon as the input is focused/clicked (not just via the
   * caret). Makes the field behave like a click-anywhere dropdown — handy when
   * the options ARE the expected input (e.g. an alias picker) rather than rare
   * suggestions over mostly-free text.
   */
  openOnFocus?: boolean;
  "aria-label"?: string;
}

export function ComboBox({
  value,
  onChange,
  options,
  id,
  placeholder,
  emptyText = t("combobox.no_matches"),
  className = "",
  openOnFocus = false,
  "aria-label": ariaLabel,
}: ComboBoxProps) {
  const [open, setOpen] = useState(false);
  // Only arrow navigation opts into replacing free text on Enter.
  const [highlighted, setHighlighted] = useState<string | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLUListElement>(null);
  const reactId = useId();
  const listboxId = `${id ?? reactId}-listbox`;

  // Options are identified by their value for React keys and navigation.
  const choices = useMemo(() => [...new Set(options)], [options]);

  // Filter by the current value (case-insensitive substring). When the value
  // exactly equals an option (i.e. just selected), show the full list so the
  // user can still browse / replace it.
  const filtered = useMemo(() => {
    const q = value.trim().toLowerCase();
    if (!q || choices.includes(value)) return choices;
    return choices.filter((o) => o.toLowerCase().includes(q));
  }, [value, choices]);
  // An exact match expands the list again. Keep the highlight on the
  // matching value instead of reusing an index from the filtered list.
  const active = filtered.indexOf(highlighted ?? value);

  const close = useCallback(() => {
    setOpen(false);
    setHighlighted(null);
  }, []);

  // A parent can replace the draft without firing an input event.
  useEffect(() => {
    setHighlighted(null);
  }, [value]);

  // Close on outside click.
  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        close();
      }
    };
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open, close]);

  useEffect(() => {
    if (!open || active < 0) return;
    listRef.current
      ?.querySelector<HTMLElement>(`[data-cb-index="${active}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [active, open]);

  const select = (opt: string) => {
    onChange(opt);
    inputRef.current?.focus();
    // Returning focus can synchronously trigger openOnFocus; close last.
    close();
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    // WebKit may clear isComposing before the final IME keydown.
    if (e.nativeEvent.keyCode === 229) return;
    if (e.nativeEvent.isComposing) {
      // Chromium can submit a one-field form with the unfinished draft.
      // Block that default without selecting an option or closing the list.
      if (e.key === "Enter" && e.nativeEvent.keyCode === 13) e.preventDefault();
      return;
    }
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      setOpen(true);
      // Reopening an exact match keeps it selected. For free text the
      // first arrow moves to the first or last matching suggestion.
      if (!open && active >= 0) return;
      const next = e.key === "ArrowDown"
        ? filtered[active + 1] ?? filtered[0]
        : filtered[active - 1] ?? filtered[filtered.length - 1];
      setHighlighted(next ?? null);
    } else if (e.key === "Enter") {
      // Even when closed, Enter must not implicitly submit a one-field form.
      e.preventDefault();
      if (open && highlighted !== null && active >= 0) select(highlighted);
      else close();
    } else if (e.key === "Tab") {
      // Let the browser move focus to the next control.
      close();
    } else if (e.key === "Escape" && open) {
      e.preventDefault();
      close();
    }
  };

  return (
    <div
      ref={rootRef}
      className={`relative ${className}`}
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget)) close();
      }}
    >
      <div className="relative">
        <input
          ref={inputRef}
          id={id}
          role="combobox"
          aria-expanded={open}
          aria-controls={listboxId}
          aria-activedescendant={open && active >= 0 ? `${listboxId}-${active}` : undefined}
          aria-autocomplete="list"
          aria-label={ariaLabel}
          autoComplete="off"
          spellCheck={false}
          value={value}
          placeholder={placeholder}
          onChange={(e) => {
            setHighlighted(null);
            onChange(e.target.value);
            setOpen(true);
          }}
          onKeyDown={onKeyDown}
          onFocus={openOnFocus ? () => setOpen(true) : undefined}
          // Re-open if the user clicks an already-focused input after closing it.
          onClick={openOnFocus ? () => setOpen(true) : undefined}
          className="input-electric w-full px-3 py-2 pr-9 text-sm"
        />
        <button
          type="button"
          tabIndex={-1}
          aria-label={open ? t("combobox.close_list") : t("combobox.open_list")}
          // Keep or return focus to the input, then apply the requested toggle
          // so openOnFocus cannot override it.
          onMouseDown={(e) => {
            e.preventDefault();
            inputRef.current?.focus();
            if (open) close();
            else setOpen(true);
          }}
          className="absolute right-1 top-1/2 -translate-y-1/2 p-1.5 text-pc-text-muted hover:text-pc-text"
        >
          <ChevronsUpDown className="h-4 w-4" />
        </button>
      </div>
      {open && (
        <ul
          ref={listRef}
          id={listboxId}
          role="listbox"
          tabIndex={-1}
          // Options, padding and the empty row must all keep focus on the input.
          onMouseDown={(e) => {
            if (e.button === 0) e.preventDefault();
          }}
          className="absolute z-30 mt-1 max-h-60 w-full overflow-y-auto rounded-[var(--radius-md)] border border-pc-border bg-pc-surface p-1 shadow-[var(--pc-shadow-md)]"
        >
          {filtered.length === 0 ? (
            <li className="px-3 py-2 text-xs text-pc-text-muted">{emptyText}</li>
          ) : (
            filtered.map((opt, i) => {
              const sel = opt === value;
              const act = i === active;
              return (
                <li key={opt}>
                  <button
                    type="button"
                    role="option"
                    id={`${listboxId}-${i}`}
                    tabIndex={-1}
                    aria-selected={sel}
                    data-cb-index={i}
                    onClick={() => select(opt)}
                    className={[
                      "flex w-full items-center gap-2 rounded-[var(--radius-sm)] px-2.5 py-1.5 text-left text-sm transition-colors",
                      act
                        ? "bg-pc-accent/10 text-pc-text"
                        : "text-pc-text-secondary hover:bg-pc-elevated/60",
                    ].join(" ")}
                  >
                    <Check
                      className={`h-3.5 w-3.5 shrink-0 ${sel ? "text-pc-accent" : "opacity-0"}`}
                    />
                    <span className="truncate">{opt}</span>
                  </button>
                </li>
              );
            })
          )}
        </ul>
      )}
    </div>
  );
}
