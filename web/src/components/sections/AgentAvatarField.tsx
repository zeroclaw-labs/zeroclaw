import { useEffect, useRef, useState } from 'react';
import { uploadChatImage } from '../../lib/api';
import { t } from '@/lib/i18n';
import { useNavAccess } from '@/hooks/useNavAccess';
import { avatarMime } from '../../lib/avatar';

// Save only a small, static raster. Do not upload the original photograph or
// its metadata, and never add a chat attachment marker to the draft.
async function thumbnail(file: File): Promise<Blob> {
  if (file.size > 8 * 1024 * 1024) throw new Error('size');
  const header = new Uint8Array(await file.slice(0, 12).arrayBuffer());
  if (!avatarMime(String.fromCharCode(...header))) throw new Error('format');
  const image = await createImageBitmap(file);
  try {
    const canvas = document.createElement('canvas');
    canvas.width = canvas.height = 128;
    const ctx = canvas.getContext('2d');
    if (!ctx) throw new Error('canvas');
    const side = Math.min(image.width, image.height);
    ctx.drawImage(image, (image.width - side) / 2, (image.height - side) / 2, side, side, 0, 0, 128, 128);
    return await new Promise<Blob>((resolve, reject) => {
      canvas.toBlob(blob => blob ? resolve(blob) : reject(new Error('encode')), 'image/png');
    });
  } finally {
    image.close();
  }
}

export default function AgentAvatarField({ id, value, onChange }: {
  id: string; value: string; onChange: (value: string) => void;
}) {
  const operator = useNavAccess().operatorPages;
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const pending = useRef<File | null>(null);
  useEffect(() => {
    setBusy(false);
    setFailed(false);
    return () => { pending.current = null; };
  }, [id, value, operator]);

  async function upload(file: File) {
    pending.current = file;
    setBusy(true);
    setFailed(false);
    try {
      const png = await thumbnail(file);
      if (pending.current !== file) return;
      const alias = id.split('.')[1];
      if (!alias) throw new Error('alias');
      const { path } = await uploadChatImage(alias, png);
      const relative = /(?:^|[/\\])webui_uploads[/\\](webui_[0-9a-f]{32}\.png)$/.exec(path);
      if (!relative) throw new Error('path');
      if (pending.current === file) onChange(`webui_uploads/${relative[1]}`);
    } catch {
      if (pending.current === file) setFailed(true);
    } finally {
      if (pending.current === file) setBusy(false);
    }
  }

  return (
    <div className="space-y-2">
      <input type="text" id={id} value={value} disabled={busy} onChange={e => onChange(e.target.value)}
        className="input-electric w-full px-3 py-2 text-sm" placeholder="avatar.png" />
      {operator && <label className="block text-xs text-pc-text-secondary">
        {t('agent.avatar_upload')}
        <input className="block mt-1 w-full file:me-2 file:cursor-pointer file:text-pc-accent" type="file"
          disabled={busy} accept="image/png,image/jpeg,image/webp" onChange={e => {
            const file = e.target.files?.[0];
            e.target.value = '';
            if (file) void upload(file);
          }} />
      </label>}
      {busy && <p role="status" className="text-xs">{t('common.loading')}</p>}
      {failed && <p role="alert" className="text-xs text-status-error">{t('agent.avatar_failed')}</p>}
    </div>
  );
}
