import type { ToolSpec, CliTool, OptionDomain } from '../types/api';

/** A flattened, group-tagged catalog entry. */
export interface CatalogEntry {
  name: string;
  description: string;
  group: 'agent' | 'cli';
  /** JSON Schema for the tool's args (agent tools only; CLI tools omit it). */
  parameters?: unknown;
  /** Declared structured-output schema, when the tool declares one. */
  output?: unknown;
  /** Parameter name -> runtime option domain, for domain-typed params. */
  param_domains?: Record<string, OptionDomain>;
}

export type CatalogSource = 'agent' | 'cli';

export interface CatalogLoadWarning {
  source: CatalogSource;
  message: string;
}

export interface ToolCatalogLoadResult {
  entries: CatalogEntry[];
  warnings: CatalogLoadWarning[];
}

function reasonMessage(reason: unknown): string {
  return reason instanceof Error ? reason.message : String(reason);
}

function cliDescription(tool: CliTool): string {
  // CliTool has no `description`; synthesize a short one from category/path
  // so the row still says something useful.
  const parts = [tool.category, tool.version ? `v${tool.version}` : null, tool.path]
    .filter(Boolean)
    .join(' · ');
  return parts || tool.path;
}

export function settleToolCatalogResult(
  toolsResult: PromiseSettledResult<ToolSpec[]>,
  cliToolsResult: PromiseSettledResult<CliTool[]>,
): ToolCatalogLoadResult {
  if (toolsResult.status === 'rejected' && cliToolsResult.status === 'rejected') {
    throw new Error(`${reasonMessage(toolsResult.reason)}; ${reasonMessage(cliToolsResult.reason)}`);
  }

  const warnings: CatalogLoadWarning[] = [];
  if (toolsResult.status === 'rejected') {
    warnings.push({ source: 'agent', message: reasonMessage(toolsResult.reason) });
  }
  if (cliToolsResult.status === 'rejected') {
    warnings.push({ source: 'cli', message: reasonMessage(cliToolsResult.reason) });
  }

  const tools = toolsResult.status === 'fulfilled' ? toolsResult.value : [];
  const cliTools = cliToolsResult.status === 'fulfilled' ? cliToolsResult.value : [];
  const agentEntries: CatalogEntry[] = tools.map((tnt: ToolSpec) => ({
    name: tnt.name,
    description: tnt.description,
    group: 'agent' as const,
    parameters: tnt.parameters,
    output: tnt.output,
    param_domains: tnt.param_domains,
  }));
  const cli: CatalogEntry[] = cliTools.map((c: CliTool) => ({
    name: c.name,
    description: cliDescription(c),
    group: 'cli' as const,
  }));
  return { entries: [...agentEntries, ...cli], warnings };
}

export interface ToolCatalogFetcher {
  fetchTools: (agent?: string) => Promise<ToolSpec[]>;
  fetchCliTools: () => Promise<CliTool[]>;
}

export interface ToolCatalogStoreOptions {
  /** Called during `invalidate()` before notifying subscribers (e.g. drop in-flight API GETs). */
  onInvalidate?: () => void;
  /** Max retries when the gateway briefly returns 503 while starting up after a reload. */
  startupRetryAttempts?: number;
  /** Delay in milliseconds between 503 startup retries. */
  startupRetryDelayMs?: number;
}

export interface ToolCatalogStore {
  peek: (agent?: string) => CatalogEntry[] | null;
  loadResult: (agent?: string) => Promise<ToolCatalogLoadResult>;
  load: (agent?: string) => Promise<CatalogEntry[]>;
  invalidate: () => void;
  subscribe: (listener: () => void) => () => void;
}

function isGatewayStartingError(reason: unknown): boolean {
  if (typeof reason === 'object' && reason !== null && 'status' in reason) {
    if ((reason as { status?: unknown }).status === 503) return true;
  }
  return reasonMessage(reason).toLowerCase().includes('gateway is starting');
}

function hasGatewayStartingFailure(
  toolsResult: PromiseSettledResult<ToolSpec[]>,
  cliToolsResult: PromiseSettledResult<CliTool[]>,
): boolean {
  return (
    (toolsResult.status === 'rejected' && isGatewayStartingError(toolsResult.reason)) ||
    (cliToolsResult.status === 'rejected' && isGatewayStartingError(cliToolsResult.reason))
  );
}

/**
 * Per-agent in-memory catalog cache with epoch-guarded invalidation.
 *
 * `invalidate()` clears cached and in-flight entries, bumps the cache epoch so
 * any pre-reload request that finishes later cannot repopulate stale entries,
 * runs `onInvalidate` to drop coalesced API requests, and notifies mounted
 * consumers to re-fetch.
 */
export function createToolCatalogStore(
  fetcher: ToolCatalogFetcher,
  options: ToolCatalogStoreOptions = {},
): ToolCatalogStore {
  const catalogCache = new Map<string, CatalogEntry[]>();
  const catalogInflight = new Map<string, Promise<ToolCatalogLoadResult>>();
  const invalidationListeners = new Set<() => void>();
  const startupRetryAttempts = options.startupRetryAttempts ?? 5;
  const startupRetryDelayMs = options.startupRetryDelayMs ?? 1000;
  let cacheEpoch = 0;

  const peek = (agent?: string): CatalogEntry[] | null => {
    return catalogCache.get(agent ?? '') ?? null;
  };

  const fetchWithStartupRetry = async (
    agent: string | undefined,
    requestEpoch: number,
  ): Promise<ToolCatalogLoadResult> => {
    for (let attempt = 0; ; attempt += 1) {
      const [toolsResult, cliToolsResult] = await Promise.allSettled([
        fetcher.fetchTools(agent),
        fetcher.fetchCliTools(),
      ]);
      if (
        attempt < startupRetryAttempts &&
        cacheEpoch === requestEpoch &&
        hasGatewayStartingFailure(toolsResult, cliToolsResult)
      ) {
        if (startupRetryDelayMs > 0) {
          await new Promise((resolve) => setTimeout(resolve, startupRetryDelayMs));
        }
        if (cacheEpoch !== requestEpoch) {
          return settleToolCatalogResult(toolsResult, cliToolsResult);
        }
        continue;
      }
      return settleToolCatalogResult(toolsResult, cliToolsResult);
    }
  };

  const loadResult = (agent?: string): Promise<ToolCatalogLoadResult> => {
    const key = agent ?? '';
    const cached = catalogCache.get(key);
    if (cached) return Promise.resolve({ entries: cached, warnings: [] });
    const inflight = catalogInflight.get(key);
    if (inflight) return inflight;
    const requestEpoch = cacheEpoch;
    const promise = fetchWithStartupRetry(agent, requestEpoch)
      .then((result) => {
        if (result.warnings.length === 0 && cacheEpoch === requestEpoch) {
          catalogCache.set(key, result.entries);
        }
        return result;
      })
      .finally(() => {
        if (catalogInflight.get(key) === promise) {
          catalogInflight.delete(key);
        }
      });
    catalogInflight.set(key, promise);
    return promise;
  };

  const load = (agent?: string): Promise<CatalogEntry[]> => {
    return loadResult(agent).then((result) => result.entries);
  };

  const invalidate = (): void => {
    cacheEpoch += 1;
    catalogCache.clear();
    catalogInflight.clear();
    options.onInvalidate?.();
    for (const listener of invalidationListeners) {
      listener();
    }
  };

  const subscribe = (listener: () => void): (() => void) => {
    invalidationListeners.add(listener);
    return () => {
      invalidationListeners.delete(listener);
    };
  };

  return { peek, loadResult, load, invalidate, subscribe };
}
