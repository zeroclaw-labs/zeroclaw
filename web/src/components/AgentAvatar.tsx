import { useEffect, useState } from 'react';
import { Bot } from 'lucide-react';
import { getProp, readAgentWorkspaceFile } from '@/lib/api';
import { useOidcSession } from '@/hooks/useNavAccess';
import { navAccessFor } from '@/lib/navAccess';

const MAX_AVATAR_BYTES = 256 * 1024;

export function avatarMime(bytes: string) {
  return bytes.startsWith('\x89PNG\r\n\x1a\n') ? 'png'
    : bytes.startsWith('\xff\xd8\xff') ? 'jpeg'
    : bytes.startsWith('RIFF') && bytes.slice(8, 12) === 'WEBP' ? 'webp' : null;
}

// The configured path is never a browser URL. Only render raster bytes from
// the operator's authenticated, workspace-confined file reader.
async function readAvatar(alias: string, path: unknown): Promise<string | null> {
  if (typeof path !== 'string' || !/\.(png|jpe?g|webp)$/i.test(path) ||
      /[:\\\0]/.test(path) || path.split('/').some(p => !p || p === '.' || p === '..')) return null;
  const file = await readAgentWorkspaceFile(alias, path);
  if (file.encoding !== 'base64' || file.size > MAX_AVATAR_BYTES || !file.content) return null;
  if (file.content.length > Math.ceil(MAX_AVATAR_BYTES / 3) * 4) return null;
  const bytes = atob(file.content);
  if (bytes.length !== file.size) return null;
  const mime = avatarMime(bytes);
  return mime ? `data:image/${mime};base64,${file.content}` : null;
}

// Load once per chat pane, not once per message. Agent summaries already
// carry the path; null means unset, undefined means look up the property.
export function useAgentAvatar(alias: string, path?: string | null) {
  const session = useOidcSession();
  const [loaded, setLoaded] = useState<{
    alias: string; path?: string | null; session: typeof session; src: string;
  } | null>(null);
  const operator = navAccessFor(session).operatorPages;
  useEffect(() => {
    setLoaded(null);
    if (!operator || !alias || path === null) return;
    let stale = false;
    async function load() {
      const value = path === undefined ? (await getProp(`agents.${alias}.avatar`)).value : path;
      if (stale) return;
      const src = await readAvatar(alias, value);
      if (!stale) setLoaded(src ? { alias, path, session, src } : null);
    }
    // Missing images and older servers without this field keep the robot.
    void load().catch(() => { if (!stale) setLoaded(null); });
    return () => { stale = true; };
  }, [alias, operator, path, session]);
  return operator && loaded?.alias === alias && loaded.path === path && loaded.session === session
    ? loaded.src : null;
}

export function AvatarIcon({ src, className, imageClassName }: {
  src: string | null; className: string; imageClassName?: string;
}) {
  const [failed, setFailed] = useState<string | null>(null);
  return src && src !== failed ? (
    <img alt="" className={`rounded-full object-cover ${imageClassName ?? className}`}
      src={src} onError={() => setFailed(src)} />
  ) : <Bot className={className} aria-hidden />;
}

export default function AgentAvatar({ alias, path, className, imageClassName }: {
  alias: string; path?: string | null; className: string; imageClassName?: string;
}) {
  const src = useAgentAvatar(alias, path);
  return <AvatarIcon src={src} className={className} imageClassName={imageClassName} />;
}
