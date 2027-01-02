// Shared tool-catalog loader. `ToolPicker` and `ToolPermissionGrid` both need
// the same flattened, group-tagged list of agent + CLI tools; this is the one
// place that fetches and caches it so the two components (and anything else
// that needs the catalog) stay in sync instead of hitting the network twice.

import { getTools, getCliTools, invalidateInFlightToolRequests } from "@/lib/api";
import {
  createToolCatalogStore,
  type CatalogEntry,
  type ToolCatalogLoadResult,
} from "./toolCatalog.logic";

export type { CatalogEntry, CatalogLoadWarning, ToolCatalogLoadResult } from "./toolCatalog.logic";

// Process-wide cache so re-mounting a consumer (e.g. reopening the Cron
// modal, or switching config sections) doesn't re-hit the network. Keyed by
// agent alias (`''` = the gateway's default-agent listing): the agent-tools
// half is `getTools(agent)`, so a catalog bound to a specific agent (e.g. a
// channel's owning agent) caches that agent's real scoped catalog separately
// from the default. Invalidated whenever the daemon reloads in place.
const store = createToolCatalogStore(
  {
    fetchTools: getTools,
    fetchCliTools: getCliTools,
  },
  {
    onInvalidate: invalidateInFlightToolRequests,
  },
);

/** Synchronous cache peek — `null` when nothing has been fetched yet for
 *  this agent. Lets a consumer seed its initial state without waiting on
 *  the `loadToolCatalog` promise when a previous mount already warmed it. */
export function peekToolCatalog(agent?: string): CatalogEntry[] | null {
  return store.peek(agent);
}

export function loadToolCatalogResult(agent?: string): Promise<ToolCatalogLoadResult> {
  return store.loadResult(agent);
}

export function loadToolCatalog(agent?: string): Promise<CatalogEntry[]> {
  return store.load(agent);
}

/** Clear all cached per-agent catalogs and notify mounted consumers to re-fetch. */
export function invalidateToolCatalogCache(): void {
  store.invalidate();
}

/** Subscribe to catalog invalidation events (returns an unsubscribe callback). */
export function subscribeToolCatalogInvalidation(listener: () => void): () => void {
  return store.subscribe(listener);
}
