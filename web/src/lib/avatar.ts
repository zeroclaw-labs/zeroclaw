export function avatarMime(bytes: string) {
  return bytes.startsWith('\x89PNG\r\n\x1a\n') ? 'png'
    : bytes.startsWith('\xff\xd8\xff') ? 'jpeg'
    : bytes.startsWith('RIFF') && bytes.slice(8, 12) === 'WEBP' ? 'webp' : null;
}
