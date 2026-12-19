export function visibleRoster(agents: {alias: string; enabled: boolean}[]) {
  return [...new Set(agents.filter(a => a.enabled).map(a => a.alias))];
}

// A socket-only conversation ends with the socket. Never look up its previous
// transcript or draft, even when the same principal returns.
export async function workspaceScope(
  session: {provider: string; principal_id: string; features: {core_sessions?: boolean; operator_pages: boolean}} | null,
  token: string | null,
): Promise<string | null> {
  if (session) {
    if (session.features.core_sessions || !session.features.operator_pages) return null;
    return JSON.stringify([session.provider, session.principal_id]);
  }
  if (!token) return 'open';
  if (!globalThis.crypto?.subtle) return null;
  const hash = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(token));
  return Array.from(new Uint8Array(hash), b => b.toString(16).padStart(2, '0')).join('');
}

/** Keep the simplified pointer independent of the operator's current tab. */
export function conversation(scope: string | null, alias: string, mint: () => string) {
  if (scope === null) return mint();
  const key = 'zeroclaw.workspace.' + JSON.stringify([scope, alias]);
  try {
    const previous = localStorage.getItem(key);
    if (previous) return previous;
    const next = mint();
    localStorage.setItem(key, next);
    return next;
  } catch {
    return mint();
  }
}

export const fields = [
  ['IDENTITY.md', 'agentWorkspace.identity'],
  ['SOUL.md', 'agentWorkspace.soul'],
  ['AGENTS.md', 'agentWorkspace.instructions'],
] as const;
