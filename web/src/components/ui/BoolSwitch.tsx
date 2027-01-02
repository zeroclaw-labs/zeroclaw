import { t } from '@/lib/i18n';

export interface BoolSwitchProps {
  id?: string;
  /** Stable accessible name of the setting, independent of its state. */
  label: string;
  value: boolean;
  onChange: (next: boolean) => void;
  disabled?: boolean;
}

/**
 * Standard boolean control: green/gray track, thumb and explicit state text.
 * The caller owns persistence, permission state and any pending mutation.
 */
export function BoolSwitch({id, label, value, onChange, disabled = false}: BoolSwitchProps) {
  return (
    <button
      type="button"
      id={id}
      role="switch"
      aria-label={label}
      aria-checked={value}
      disabled={disabled}
      onClick={() => { if (!disabled) onChange(!value); }}
      className="inline-flex shrink-0 items-center gap-2 rounded-full px-1 py-1 select-none whitespace-nowrap cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)] focus-visible:ring-offset-2 focus-visible:ring-offset-pc-base"
      style={{
        background: value ? 'var(--color-status-success-alpha-08)' : 'var(--pc-bg-elevated)',
        border: '1px solid',
        borderColor: value ? 'var(--color-status-success-alpha-20)' : 'var(--pc-border)',
      }}
    >
      <span
        aria-hidden="true"
        className="relative inline-block h-4 w-7 shrink-0 rounded-full transition-colors"
        style={{background: value ? 'var(--color-status-success)' : 'var(--pc-border)'}}
      >
        <span
          className="absolute top-0.5 h-3 w-3 rounded-full bg-white transition-all"
          style={{left: value ? 'calc(100% - 14px)' : '2px'}}
        />
      </span>
      <span
        aria-hidden="true"
        className="text-xs font-medium pr-2"
        style={{color: value ? 'var(--color-status-success)' : 'var(--pc-text-muted)'}}
      >
        {t(value ? 'common.switch_on' : 'common.switch_off')}
      </span>
    </button>
  );
}
