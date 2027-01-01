// Chat Markdown supplies URL-encoded destinations. Only plain relative paths
// belong in Files, never a URL, a dashboard route, or a parent traversal.
export function workspaceFilePath(destination: string): string | null {
  if (/[?#]/.test(destination)) return null;
  let path: string;
  try {
    path = decodeURIComponent(destination).replace(/^(?:\.\/)+/, '');
  } catch {
    return null;
  }
  // Exclude schemes and drive prefixes, but allow timestamps in nested names.
  if (/^[^/]*:/.test(path) || /[\\\x00-\x1f\x7f]/.test(path)) return null;
  if (path.split('/').some((part) => !part || part === '.' || part === '..')) return null;
  return path;
}

// Keep the file name out of the dashboard navigation request. The viewer
// reads it via the same authenticated, agent-scoped API as a manual click.
export const FILE_FRAGMENT = '#file=';

export function workspaceFileFromHash(hash: string): string | null {
  if (!hash.startsWith(FILE_FRAGMENT)) return null;
  // BrowserRouter can retain the gateway's callback suffix after auth has
  // removed it with replaceState. A literal '#' in a file name is encoded.
  const destination = hash.slice(FILE_FRAGMENT.length).replace(
    /#zeroclaw-signed-in=[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/, '',
  );
  return workspaceFilePath(destination);
}
