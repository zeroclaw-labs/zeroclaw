import type { AgentWorkspaceFileRead } from '../lib/api';

// A conservative header preflight for the browser's <img> decoder, not a
// validator or a MIME type for navigation. No SVG, file names or remote URLs.
// The workspace cap limits encoded bytes only. Bound animation work using
// full canvases, even when a frame updates just a small rectangle.
const MAX_BLOCKS = 8192;

function fits(w: number, h: number, frames = 1): boolean {
  return w > 0 && h > 0 && w <= 8192 && h <= 8192 && w * h <= 16_777_216 &&
    frames > 0 && frames <= 128 && w * h * frames <= 33_554_432;
}

function tag(v: DataView, at: number, length = 4): string {
  let s = '';
  for (let i = 0; i < length; i++) s += String.fromCharCode(v.getUint8(at + i));
  return s;
}

// Some browsers report successful decode for corrupt IDAT payloads. Verify
// each PNG chunk's CRC over its type and data before offering the preview.
const pngCrc = Uint32Array.from({ length: 256 }, (_, byte) => {
  let c = byte;
  for (let bit = 0; bit < 8; bit++) c = (c >>> 1) ^ ((c & 1) ? 0xedb88320 : 0);
  return c;
});

function checksumMatches(v: DataView, start: number, end: number): boolean {
  let crc = 0xffffffff;
  for (let i = start; i < end; i++) crc = (crc >>> 8) ^ pngCrc[(crc ^ v.getUint8(i)) & 255]!;
  return (~crc >>> 0) === v.getUint32(end);
}

function png(v: DataView, iconWidth?: number, iconHeight?: number): boolean {
  if (tag(v, 0, 16) !== '\x89PNG\r\n\x1a\n\0\0\0\rIHDR' ||
      tag(v, v.byteLength - 12, 12) !== '\0\0\0\0IEND\xae\x42\x60\x82') return false;
  const w = v.getUint32(16), h = v.getUint32(20);
  if (iconWidth !== undefined && (w !== iconWidth || h !== iconHeight)) return false;
  if (!fits(w, h) || !checksumMatches(v, 12, 29)) return false;
  let declared = 0, frames = 0, blocks = 0, data = false;
  for (let i = 33; i + 12 <= v.byteLength;) {
    const size = v.getUint32(i), type = tag(v, i + 4);
    if (++blocks > MAX_BLOCKS || type === 'IHDR' || i + 12 + size > v.byteLength) return false;
    if (!checksumMatches(v, i + 4, i + 8 + size)) return false;
    if (type === 'acTL') {
      if (iconWidth !== undefined || declared || data || size !== 8) return false;
      declared = v.getUint32(i + 8);
      if (!fits(w, h, declared)) return false;
    } else if (type === 'fcTL') {
      if (size !== 26 || ++frames > declared) return false;
      const fw = v.getUint32(i + 12), fh = v.getUint32(i + 16);
      if (!fw || !fh || fw + v.getUint32(i + 20) > w || fh + v.getUint32(i + 24) > h) return false;
    } else if (type === 'IDAT' && size) data = true;
    else if (type === 'IEND') return data && frames === declared && i + 12 === v.byteLength;
    i += 12 + size;
  }
  return false;
}

function jpeg(v: DataView): boolean {
  if (v.getUint16(v.byteLength - 2) !== 0xffd9) return false;
  let frame = false, blocks = 0;
  for (let i = 2; i < v.byteLength;) {
    if (++blocks > MAX_BLOCKS || v.getUint8(i++) !== 0xff) return false;
    while (v.getUint8(i) === 0xff) i++;
    const marker = v.getUint8(i++), size = v.getUint16(i);
    if (size < 2 || i + size > v.byteLength - 2) return false;
    if (marker === 0xda) return frame && size >= 6;
    if (marker >= 0xc0 && marker <= 0xc2) {
      if (frame || size < 8 || !fits(v.getUint16(i + 5), v.getUint16(i + 3))) return false;
      frame = true;
    } else if (!(marker >= 0xe0 && marker <= 0xef) && ![0xc4, 0xdb, 0xdd, 0xfe].includes(marker)) {
      return false;
    }
    i += size;
  }
  return false;
}

function gif(v: DataView): boolean {
  const w = v.getUint16(6, true), h = v.getUint16(8, true);
  if (!fits(w, h)) return false;
  const palette = (flags: number) => (flags & 128) ? 3 * (2 << (flags & 7)) : 0;
  let i = 13 + palette(v.getUint8(10)), frames = 0, blocks = 0;
  while (i < v.byteLength) {
    if (++blocks > 65536) return false;
    const block = v.getUint8(i++);
    if (block === 0x3b) return i === v.byteLength && frames > 0;
    if (block === 0x21) i++; // extension label
    else if (block === 0x2c) {
      const fw = v.getUint16(i + 4, true), fh = v.getUint16(i + 6, true);
      if (!fw || !fh || fw + v.getUint16(i, true) > w || fh + v.getUint16(i + 2, true) > h ||
          !fits(w, h, ++frames)) return false;
      i += 10 + palette(v.getUint8(i + 8)); // descriptor, palette, LZW code size
    } else return false;
    // Only block boundaries count. A comma inside compressed data is not a frame.
    while (v.getUint8(i)) {
      if (++blocks > 65536) return false;
      i += 1 + v.getUint8(i);
    }
    i++;
  }
  return false;
}

function webp(v: DataView): boolean {
  if (v.getUint32(4, true) + 8 !== v.byteLength) return false;
  const le24 = (p: number) => v.getUint16(p, true) + 65536 * v.getUint8(p + 2);
  let w = 0, h = 0, frames = 0, blocks = 0, animated = false;
  // For VP8X check the actual VP8/VP8L headers as well as the canvas.
  function chunks(i: number, end: number, fw = 0, fh = 0): boolean {
    let image = false;
    while (i < end) {
      const type = tag(v, i), size = v.getUint32(i + 4, true), p = i + 8;
      if (++blocks > MAX_BLOCKS || p + size + (size % 2) > end) return false;
      if (type === 'VP8X') {
        if (i !== 12 || size !== 10) return false;
        animated = !!(v.getUint8(p) & 2);
        w = 1 + le24(p + 4); h = 1 + le24(p + 7);
        if (!fits(w, h)) return false;
      } else if (type === 'ANMF') {
        if (fw || !animated || size < 16 || !fits(w, h, ++frames)) return false;
        const width = 1 + le24(p + 6), height = 1 + le24(p + 9);
        if (2 * le24(p) + width > w || 2 * le24(p + 3) + height > h ||
            !chunks(p + 16, p + size, width, height)) return false;
      } else if (type === 'VP8 ' || type === 'VP8L') {
        if (image || (animated && !fw)) return false;
        const lossless = type === 'VP8L';
        if (lossless) {
          if (size < 5 || v.getUint8(p) !== 0x2f) return false;
        } else if (size < 10 || tag(v, p + 3, 3) !== '\x9d\x01\x2a') return false;
        const width = lossless ? 1 + (v.getUint16(p + 1, true) & 0x3fff) : v.getUint16(p + 6, true) & 0x3fff;
        const height = lossless ? 1 + ((v.getUint32(p + 1, true) >>> 14) & 0x3fff) : v.getUint16(p + 8, true) & 0x3fff;
        const expectedWidth = fw || w, expectedHeight = fh || h;
        if (!fits(width, height) || (expectedWidth && (width !== expectedWidth || height !== expectedHeight))) return false;
        image = true;
      }
      i = p + size + (size % 2);
    }
    return image || (!fw && frames > 0);
  }
  return chunks(12, v.byteLength);
}

function icon(v: DataView): boolean {
  const count = v.getUint16(4, true);
  if (!count || count > 32) return false;
  let total = 6 + 16 * count;
  for (let i = 6; i < 6 + 16 * count; i += 16) {
    const w = v.getUint8(i) || 256, h = v.getUint8(i + 1) || 256;
    const size = v.getUint32(i + 8, true), p = v.getUint32(i + 12, true);
    total += size;
    if (p < 6 + 16 * count || size < 40 || p + size > v.byteLength || total > v.byteLength) return false;
    if (v.getUint32(p, true) === 40) {
      if (v.getInt32(p + 4, true) !== w || v.getInt32(p + 8, true) !== 2 * h ||
          v.getUint32(p + 16, true) !== 0) return false;
    } else if (!png(new DataView(v.buffer, v.byteOffset + p, size), w, h)) return false;
  }
  return true;
}

// Only single-page, non-tiled classic TIFFs with inline sizes.
function tiff(v: DataView, le: boolean): boolean {
  const p = v.getUint32(4, le), count = v.getUint16(p, le);
  if (p < 8 || count > 512 || v.getUint32(p + 2 + 12 * count, le) !== 0) return false;
  let w: number | undefined, h: number | undefined;
  for (let i = p + 2; i < p + 2 + 12 * count; i += 12) {
    const id = v.getUint16(i, le);
    if (id === 330 || (id >= 322 && id <= 325)) return false;
    if (id !== 256 && id !== 257) continue;
    const kind = v.getUint16(i + 2, le);
    if ((kind !== 3 && kind !== 4) || v.getUint32(i + 4, le) !== 1) return false;
    const value = kind === 3 ? v.getUint16(i + 8, le) : v.getUint32(i + 8, le);
    if (id === 256 && w === undefined) w = value;
    else if (id === 257 && h === undefined) h = value;
    else return false;
  }
  return fits(w ?? 0, h ?? 0);
}

// Walk real ISO BMFF boxes, not arbitrary 'ispe' strings in compressed data.
// Reject sequences and cap the total of the declared image properties.
function heif(v: DataView): string | null {
  const end = v.getUint32(0);
  if (end < 16 || end > v.byteLength || end % 4 || end > 1024) return null;
  let mime: string | null = null;
  for (let i = 8; i < end; i += 4) {
    if (i === 12) continue;
    const brand = tag(v, i);
    if (['avis', 'msf1', 'hevc', 'hevx'].includes(brand)) return null;
    if (brand === 'avif') mime = 'image/avif';
    else if (brand === 'heic' || brand === 'heix') mime ??= 'image/heic';
  }
  if (!mime && tag(v, 8) === 'mif1') mime = 'image/heif';
  if (!mime) return null;
  let pixels = 0, count = 0, media = false;
  const path = ['meta', 'iprp', 'ipco'];
  function boxes(i: number, limit: number, depth: number): boolean {
    while (i < limit) {
      const size = v.getUint32(i), type = tag(v, i + 4);
      if (++count > 2048 || size < 8 || i + size > limit || type === 'moov') return false;
      if (type === path[depth]) {
        const children = i + (depth === 0 ? 12 : 8);
        if (children >= i + size || !boxes(children, i + size, depth + 1)) return false;
      } else if (depth === path.length && type === 'ispe') {
        if (size !== 20) return false;
        const w = v.getUint32(i + 12), h = v.getUint32(i + 16);
        if (!fits(w, h)) return false;
        pixels += w * h;
      } else if (depth === 0 && type === 'mdat' && size > 8) media = true;
      i += size;
    }
    return true;
  }
  return boxes(end, v.byteLength, 0) && media && pixels > 0 && pixels <= 33_554_432 ? mime : null;
}

// JPEG XL SizeHeader: the first bits encode height and either a ratio or
// explicit width. Restrict to stills without extra preview/animation fields.
function jxl(v: DataView): boolean {
  if (v.getUint16(0) !== 0xff0a || v.byteLength < 8) return false;
  let bit = 16;
  function read(n: number): number {
    let value = 0;
    for (let i = 0; i < n; i++, bit++) value += ((v.getUint8(bit >> 3) >> (bit & 7)) & 1) * 2 ** i;
    return value;
  }
  const small = read(1);
  const size = () => small ? 8 * (1 + read(5)) : 1 + read([9, 13, 18, 30][read(2)]!);
  const h = size(), ratio = read(3);
  const w = ratio ? Math.floor(h * [0, 1, 1.2, 4 / 3, 1.5, 16 / 9, 1.25, 2][ratio]!) : size();
  const allDefault = read(1);
  const extraFields = !allDefault && read(1);
  return fits(w, h) && !extraFields;
}

// DataView throws on short reads, including for offsets from a truncated header.
export function workspaceRaster(bytes: Uint8Array): string | null {
  if (bytes.length < 12) return null;
  const v = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  try {
    if (v.getUint32(0) === 0x89504e47) return png(v) ? 'image/png' : null;
    if (v.getUint16(0) === 0xffd8) return jpeg(v) ? 'image/jpeg' : null;
    if (/^GIF8[79]a$/.test(tag(v, 0, 6))) return gif(v) ? 'image/gif' : null;
    if (tag(v, 0) === 'RIFF' && tag(v, 8) === 'WEBP') return webp(v) ? 'image/webp' : null;
    if (tag(v, 0, 2) === 'BM' && v.getUint32(2, true) === v.byteLength &&
        [40, 108, 124].includes(v.getUint32(14, true)) && [0, 3].includes(v.getUint32(30, true))) {
      const w = v.getInt32(18, true), h = Math.abs(v.getInt32(22, true));
      const depth = v.getUint16(28, true), offset = v.getUint32(10, true);
      if (!fits(w, h) || ![1, 4, 8, 16, 24, 32].includes(depth) || v.getUint16(26, true) !== 1 ||
          offset < 14 + v.getUint32(14, true) || offset + 4 * Math.ceil(w * depth / 32) * h > v.byteLength) return null;
      return 'image/bmp';
    }
    // Raw JPEG XL has no box header; these bytes can coincidentally spell ftyp.
    if (v.getUint16(0) === 0xff0a) return jxl(v) ? 'image/jxl' : null;
    if (tag(v, 4) === 'ftyp') return heif(v);
    if (v.getUint32(0) === 0x00000100) return icon(v) ? 'image/x-icon' : null;
    if (v.getUint32(0) === 0x49492a00 || v.getUint32(0) === 0x4d4d002a) return tiff(v, v.getUint8(0) === 0x49) ? 'image/tiff' : null;
    if (tag(v, 0, 12) === '\0\0\0\x0cJXL \r\n\x87\n') {
      for (let i = 12, n = 0; i < v.byteLength && n < MAX_BLOCKS; n++) {
        const size = v.getUint32(i), type = tag(v, i + 4);
        if (size < 8 || i + size > v.byteLength || type === 'jxlp') return null;
        if (type === 'jxlc' && i + size !== v.byteLength) return null;
        if (type === 'jxlc') {
          return jxl(new DataView(v.buffer, v.byteOffset + i + 8, size - 8)) ? 'image/jxl' : null;
        }
        i += size;
      }
    }
  } catch (error) {
    if (!(error instanceof RangeError)) throw error;
  }
  return null;
}

// A small raster can itself be valid UTF-8. Re-encode only such images;
// ordinary binary reads already contain canonical base64 from the gateway.
export function rasterSource(file: AgentWorkspaceFileRead, bytes: Uint8Array): string | null {
  const mime = workspaceRaster(bytes);
  if (!mime) return null;
  let base64 = file.content;
  if (file.is_text) {
    let raw = '';
    for (let i = 0; i < bytes.length; i += 8192) raw += String.fromCharCode(...bytes.subarray(i, i + 8192));
    base64 = btoa(raw);
  }
  return 'data:' + mime + ';base64,' + base64;
}
