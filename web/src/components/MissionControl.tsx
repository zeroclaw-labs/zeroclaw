import { Bot, Maximize2, Minimize2 } from 'lucide-react';
import { t } from '@/lib/i18n';

export function missionGrid(count: number) {
  const desktop = count > 2 ? 'md:grid-cols-2 md:grid-rows-2' : count === 2 ? 'md:grid-cols-2 md:grid-rows-1' : '';
  return `grid flex-1 min-h-0 grid-cols-1 gap-2 p-2 overflow-y-auto ${desktop} ${count > 1 ? 'max-md:auto-rows-[85%]' : 'grid-rows-1'}`;
}

export function missionPane(index: number, count: number, focused: boolean) {
  return `flex flex-col min-w-0 min-h-0 overflow-hidden rounded-xl border bg-pc-surface ${focused ? 'border-pc-accent ring-1 ring-pc-accent' : 'border-pc-border'} ${count === 3 && index === 0 ? 'md:row-span-2' : ''}`;
}

interface PickerProps {
  agents: string[];
  selected: string[];
  onChange: (aliases: string[]) => void;
}

export function MissionPicker({ agents, selected, onChange }: PickerProps) {
  return (
    <div role="group" aria-label={t('workspace.mission')} className="flex items-center gap-2 overflow-x-auto px-2 py-1 text-xs">
      <span className="whitespace-nowrap text-pc-text-secondary">{t('workspace.mission')} · {selected.length}/4</span>
      {agents.map((alias) => {
        const order = selected.indexOf(alias);
        return (
          <button
            key={alias}
            type="button"
            aria-pressed={order >= 0}
            disabled={order >= 0 ? selected.length === 1 : selected.length >= 4}
            className="rounded-lg border border-pc-border px-3 py-2 whitespace-nowrap aria-pressed:bg-pc-accent/10 aria-pressed:text-pc-accent disabled:opacity-60"
            onClick={() => onChange(order >= 0 ? selected.filter((a) => a !== alias) : [...selected, alias])}
          >
            {order >= 0 && `${order + 1} · `}{alias}
          </button>
        );
      })}
    </div>
  );
}

export function MissionHeader({ alias, expanded, toggle }: {
  alias: string; expanded: boolean; toggle: () => void;
}) {
  const Icon = expanded ? Minimize2 : Maximize2;
  return (
    <div className="flex items-center gap-2 px-3 py-1 text-sm font-medium">
      <Bot size={16} className="text-pc-accent" aria-hidden />
      <span className="flex-1 truncate">{alias}</span>
      <button type="button" className="p-2" aria-label={`${t(expanded ? 'workspace.restore_grid' : 'workspace.expand')} · ${alias}`} onClick={toggle}>
        <Icon size={16} />
      </button>
    </div>
  );
}
