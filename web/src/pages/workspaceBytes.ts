import type { AgentWorkspaceFileRead } from '../lib/api';

// Use only the bytes already returned by the authenticated workspace read.
// This mirrors AGENT_WORKSPACE_READ_CAP; require the complete payload.
const MAX_BYTES = 4 * 1024 * 1024;

export function workspaceBytes(file: AgentWorkspaceFileRead): Uint8Array<ArrayBuffer> | null {
  if (!Number.isSafeInteger(file.size) || file.size < 0 || file.size > MAX_BYTES ||
      typeof file.content !== 'string') return null;

  let bytes: Uint8Array<ArrayBuffer>;
  if (file.encoding === 'utf8' && file.is_text === true) {
    if (file.content.length > file.size || /[\uD800-\uDFFF]/u.test(file.content)) return null;
    bytes = new TextEncoder().encode(file.content);
  } else if (file.encoding === 'base64' && file.is_text === false) {
    if (file.content.length !== Math.ceil(file.size / 3) * 4) return null;
    try {
      const raw = atob(file.content);
      if (btoa(raw) !== file.content) return null;
      bytes = new Uint8Array(raw.length);
      for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
    } catch {
      return null;
    }
  } else {
    return null;
  }
  if (bytes.length !== file.size) return null;
  return bytes;
}
