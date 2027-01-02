import { getCost, getMapKeys, getMemory, getSessions, listProps, patchConfig } from './api';

export interface AgentSummary {
  alias: string;
  avatar?: string;
  enabled: boolean;
  modelProvider: string;
  channels: string[];
  riskProfile: string;
  runtimeProfile: string;
  /** Memory backend kind from `[agents.<alias>.memory].backend`. Empty
   * string when unset (the agent inherits the install-wide backend). */
  memoryBackend: string;
  /** Install-wide `[memory].backend` dotted reference, used when this agent
   * has no per-agent override. Empty when the lookup failed, so callers show
   * the value as unknown instead of guessing `sqlite`. */
  defaultMemoryBackend: string;
  skillBundles: string[];
  knowledgeBundles: string[];
  mcpBundles: string[];
  /** Cron alias list from `[agents.<alias>].cron_jobs`. */
  cronJobs: string[];
  /** Peer-group aliases this agent appears in (reverse-resolved by
   * walking `[peer_groups.<alias>].agents`). */
  peerGroups: string[];
  sessionCount: number;
  lastActivity: string | null;
  monthCostUsd: number | null;
  /** Persisted memory rows attributed to this agent via `agent_alias`. */
  memoryCount: number;
}

export interface AgentPickerSummary {
  alias: string;
  enabled: boolean;
}

export type MemoryBackendSelectorState =
  | 'override'
  | 'unknown'
  | 'inert'
  | 'inherit';

export type MemoryBackendDisplay =
  | {
      state: 'override';
      selector: string;
      owns: true;
      effective: string;
      label: string;
    }
  | {
      state: 'inert';
      selector: string;
      owns: false;
      effective: string;
      label: string;
    }
  | {
      state: 'inherit';
      selector: string | null;
      owns: false;
      effective: string;
      label: string;
    }
  | {
      state: 'unknown';
      selector: string | null;
      owns: false;
      effective: null;
      label: string;
    };

// `lucid` was removed, but the daemon still reports an install-wide `lucid`
// (set after load, by an environment override or `config set`) by name, since
// the factory refuses it rather than falling back to Markdown.
const MEMORY_BACKEND_KINDS = new Set([
  'hindsight',
  'sqlite',
  'postgres',
  'qdrant',
  'lucid',
  'markdown',
  'none',
]);

// Backends that are selectable per agent but leave the install-wide
// `[memory].backend` in place. `sqlite` is omitted: it is also the default,
// so an explicit sqlite selector cannot be told apart from an unset one.
const INERT_MEMORY_BACKEND_KINDS = new Set(['postgres', 'qdrant']);

/** The backend kind of a dotted `[memory].backend` reference, or null when
 * the reference is empty (the lookup failed). Mirrors the daemon, which
 * resolves an unrecognised install-wide kind to `markdown`. */
function installWideKind(reference: string): string | null {
  const kind = reference.split('.')[0]?.trim().toLowerCase();
  if (!kind) return null;
  return MEMORY_BACKEND_KINDS.has(kind) ? kind : 'markdown';
}

/**
 * Resolve the memory backend the dashboard should show for an agent.
 *
 * Mirrors `configured_memory_backend` in `zeroclaw-memory`: only `markdown`
 * and `none` override the install-wide `[memory].backend`. An empty
 * install-wide value means the lookup failed, not that the daemon has no
 * backend, so the label only says the agent inherits.
 *
 * The selector state is inferred from the value: config serialization
 * materializes the default `sqlite`, so `populated` cannot tell an explicit
 * `sqlite` from an unset one. Any other non-override selector is inert.
 */
export function memoryBackendDisplay(
  perAgentBackend: string,
  installWideBackend: string,
  inheritedMarker: string,
): MemoryBackendDisplay {
  const selector = perAgentBackend.trim().toLowerCase();
  if (selector === 'markdown' || selector === 'none') {
    return {
      state: 'override',
      selector,
      owns: true,
      effective: selector,
      label: selector,
    };
  }
  const kind = installWideKind(installWideBackend);
  if (!kind) {
    return {
      state: 'unknown',
      selector: selector || null,
      owns: false,
      effective: null,
      label: inheritedMarker,
    };
  }
  if (INERT_MEMORY_BACKEND_KINDS.has(selector)) {
    return {
      state: 'inert',
      selector,
      owns: false,
      effective: kind,
      label: `${kind} (${inheritedMarker})`,
    };
  }
  return {
    state: 'inherit',
    selector: selector || null,
    owns: false,
    effective: kind,
    label: `${kind} (${inheritedMarker})`,
  };
}

function entryValue(entry: { populated?: boolean; value?: unknown }): unknown {
  if (!entry.populated) return undefined;
  return entry.value;
}

// `listProps` returns array values as a JSON-encoded string (the macro's
// display_value), not a parsed array. Decode here so callers can `Array.isArray`.
function entryAsStringArray(entry: { populated?: boolean; value?: unknown } | undefined): string[] {
  if (!entry || !entry.populated) return [];
  const raw = entry.value;
  if (Array.isArray(raw)) return raw.map((v) => String(v));
  if (typeof raw !== 'string' || raw.length === 0) return [];
  try {
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed)) return parsed.map((v) => String(v));
  } catch {
    // fall through to comma/newline split for hand-typed display formats
  }
  return raw
    .replace(/^\[|\]$/g, '')
    .split(/[,\n]/)
    .map((s) => s.trim().replace(/^"|"$/g, ''))
    .filter((s) => s.length > 0);
}

/**
 * Load summaries for every configured agent. One round-trip to fetch the
 * alias list, one per alias for its fields. Suitable for dashboards and
 * pickers; not suitable for the highest-traffic page in the app.
 */
export async function loadAgentSummaries(): Promise<AgentSummary[]> {
  const { keys } = await getMapKeys('agents');
  if (keys.length === 0) return [];

  // Keep the dashboard month aligned with UTC cost reporting in the gateway.
  const now = new Date();
  const year = now.getUTCFullYear();
  const month = now.getUTCMonth();
  const monthStart = new Date(Date.UTC(year, month, 1));
  const nextMonthStart = new Date(Date.UTC(year, month + 1, 1));

  // Fetch sessions, cost, and memories in parallel with configuration lookups.
  // A partial outage should not blank the agents page.
  const sessionsPromise = getSessions().catch(() => []);
  const costPromise = getCost(monthStart, nextMonthStart).catch(() => null);
  const costConfigPromise = listProps('cost').then(({ entries }) => entries).catch(() => []);
  const memoriesPromise = getMemory().catch(() => []);
  const defaultMemoryBackendPromise = listProps('memory')
    .then(({ entries }) => {
      const entry = entries.find((e) => e.path === 'memory.backend');
      const raw = entryValue(entry ?? { populated: false });
      // A missing entry means the config default (`sqlite`). A failed lookup
      // returns empty below, so the drawer does not report a backend it
      // could not confirm.
      return typeof raw === 'string' && raw.trim() ? raw : 'sqlite';
    })
    .catch(() => '');

  // Reverse-build agent → peer_groups in parallel with the per-agent walks.
  // listProps('peer_groups.<alias>.agents') is the field that names members.
  const peerGroupsPromise = getMapKeys('peer_groups')
    .then(async ({ keys: pgKeys }) => {
      const memberships: Record<string, string[]> = {};
      await Promise.all(
        pgKeys.map(async (pg) => {
          const { entries } = await listProps(`peer_groups.${pg}`);
          const agentsEntry = entries.find(
            (e) => e.path === `peer_groups.${pg}.agents`,
          );
          for (const a of entryAsStringArray(agentsEntry)) {
            (memberships[a] ||= []).push(pg);
          }
        }),
      );
      return memberships;
    })
    .catch(() => ({}) as Record<string, string[]>);

  const summaries = await Promise.all(
    keys.map(async (alias): Promise<AgentSummary> => {
      const { entries } = await listProps(`agents.${alias}`);
      // Configurable-macro paths are kebab-case (snake field names
      // converted via snake_to_kebab in zeroclaw-macros).
      const lookup = (suffixKebab: string) =>
        entries.find((e) => e.path === `agents.${alias}.${suffixKebab}`);
      const stringField = (suffixKebab: string): string => {
        const raw = entryValue(lookup(suffixKebab) ?? { populated: false });
        return typeof raw === 'string' ? raw : '';
      };
      return {
        alias,
        enabled: entryValue(lookup('enabled') ?? { populated: false }) === 'true',
        modelProvider: stringField('model_provider'),
        avatar: stringField('avatar') || undefined,
        channels: entryAsStringArray(lookup('channels')),
        riskProfile: stringField('risk_profile'),
        runtimeProfile: stringField('runtime_profile'),
        memoryBackend: stringField('memory.backend'),
        defaultMemoryBackend: '',
        skillBundles: entryAsStringArray(lookup('skill_bundles')),
        knowledgeBundles: entryAsStringArray(lookup('knowledge_bundles')),
        mcpBundles: entryAsStringArray(lookup('mcp_bundles')),
        cronJobs: entryAsStringArray(lookup('cron_jobs')),
        peerGroups: [],
        sessionCount: 0,
        lastActivity: null,
        monthCostUsd: null,
        memoryCount: 0,
      };
    }),
  );

  const [sessions, cost, costConfig, peerGroups, memories, defaultMemoryBackend] =
    await Promise.all([
      sessionsPromise,
      costPromise,
      costConfigPromise,
      peerGroupsPromise,
      memoriesPromise,
      defaultMemoryBackendPromise,
    ]);
  const costEnabled = costConfig.find((entry) => entry.path === 'cost.enabled')?.value;
  const trackPerAgent = costConfig.find((entry) => entry.path === 'cost.track_per_agent')?.value;
  const tracksAgentCost = costEnabled === 'true' && trackPerAgent === 'true';
  const memoriesByAgent = memories.reduce<Record<string, number>>((acc, m) => {
    if (m.agent_alias) {
      acc[m.agent_alias] = (acc[m.agent_alias] ?? 0) + 1;
    }
    return acc;
  }, {});
  for (const summary of summaries) {
    const owned = sessions.filter((s) => s.agent_alias === summary.alias);
    summary.sessionCount = owned.length;
    summary.lastActivity = owned.reduce<string | null>((acc, s) => {
      if (!acc) return s.last_activity;
      return s.last_activity > acc ? s.last_activity : acc;
    }, null);

    if (cost && costEnabled !== 'false' && trackPerAgent !== 'false') {
      const agentCost = cost.by_agent?.[summary.alias];
      summary.monthCostUsd = agentCost?.cost_usd ?? (tracksAgentCost ? 0 : null);
    }
    summary.peerGroups = peerGroups[summary.alias] ?? [];
    summary.memoryCount = memoriesByAgent[summary.alias] ?? 0;
    summary.defaultMemoryBackend = defaultMemoryBackend;
  }

  return summaries;
}

/**
 * Load the minimum agent data needed for route-level agent pickers. Keep this
 * separate from loadAgentSummaries(), which intentionally gathers dashboard
 * sessions, cost, memory, and peer-group data.
 */
export async function loadAgentPickerSummaries(): Promise<AgentPickerSummary[]> {
  const { keys } = await getMapKeys('agents');
  if (keys.length === 0) return [];

  return Promise.all(
    keys.map(async (alias): Promise<AgentPickerSummary> => {
      const { entries } = await listProps(`agents.${alias}`);
      const enabled = entries.find((entry) => entry.path === `agents.${alias}.enabled`);
      return {
        alias,
        enabled: entryValue(enabled ?? { populated: false }) === 'true',
      };
    }),
  );
}

/** Flip the `enabled` flag for one agent via a JSON-Patch replace. */
export function toggleAgentEnabled(alias: string, next: boolean): Promise<unknown> {
  return patchConfig([
    {
      op: 'replace',
      path: `/agents/${alias}/enabled`,
      value: next,
    },
  ]);
}
