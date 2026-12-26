import assert from 'node:assert/strict';
import test from 'node:test';
import { crc32 } from 'node:zlib';
import { rasterSource, workspaceRaster } from './workspaceRaster.ts';
import { workspaceBytes } from './workspaceBytes.ts';

const hex = (s: string) => Buffer.from(s.replace(/ /g, ''), 'hex');
const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgNC4HAADkAKwvz/QAAAAAAElFTkSuQmCC', 'base64');
const gif = Buffer.from('R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==', 'base64');
// The following are header fixtures, not decodable images. Browser decoding
// is a separate step, with an onError fallback to the ordinary text or binary view.
const jpeg = hex('ffd8 ffe1000641424344 ffc2000b080040006001011100 ffda0008010100003f00 01 ffd9');
const bmp = hex('424d 3a000000 00000000 36000000 28000000 01000000 ffffffff 01001800 ' + '00'.repeat(28));
const webp = hex('52494646 18000000 57454250 56503820 0c000000 3008009d012a600040003e91');
const vp8l = hex('52494646 12000000 57454250 5650384c 05000000 2f5fc00f00 00');
const jxl = hex('ff0a0ff1930900138802fc0db59f20');
const tiff = hex('49492a00 08000000 0200 000103000100000060000000 010104000100000040000000 00000000');
const ico = Buffer.concat([hex('000001000100 0101000001002000 45000000 16000000'), png]);
function box(type: string, ...payload: Buffer[]) {
  const b = Buffer.concat([Buffer.alloc(4), Buffer.from(type), ...payload]);
  b.writeUInt32BE(b.length);
  return b;
}
const extent = box('ispe', hex('00000000 00000060 00000040'));
function still(brand: string, ...props: Buffer[]) {
  return Buffer.concat([box('ftyp', Buffer.from(brand), Buffer.alloc(4)),
    box('meta', Buffer.alloc(4), box('iprp', box('ipco', ...props))), box('mdat', hex('01'))]);
}

test('fixed raster MIME types come from the returned bytes, including non-zero byte offsets', () => {
  for (const [bytes, mime] of [[png, 'png'], [jpeg, 'jpeg'], [gif, 'gif'], [bmp, 'bmp'],
    [webp, 'webp'], [vp8l, 'webp'], [ico, 'x-icon'], [tiff, 'tiff'], [jxl, 'jxl'],
    [still('avif', extent), 'avif'], [still('heic', extent), 'heic'], [still('mif1', extent), 'heif']] as const) {
    const slice = Buffer.concat([hex('ffaa'), bytes, hex('aaff')]).subarray(2, -2);
    assert.equal(workspaceRaster(slice), 'image/' + mime, mime);
    for (let n = 0; n < Math.min(slice.length, 12); n++) assert.equal(workspaceRaster(slice.subarray(0, n)), null);
  }
});

test('a BMP returned as UTF-8 is re-encoded without changing its bytes', () => {
  const bytes = Buffer.from(bmp);
  bytes.writeInt32LE(1, 22); // bottom-up, single black pixel; every byte is ASCII
  const file = { encoding: 'utf8' as const, is_text: true, path: 'file.txt', size: bytes.length, content: bytes.toString() };
  const decoded = workspaceBytes(file);
  assert.ok(decoded);
  assert.equal(rasterSource(file, decoded), 'data:image/bmp;base64,' + bytes.toString('base64'));
});

test('SVG, HTML, unknown binaries and encoded length mismatches never create an image', () => {
  for (const bytes of [Buffer.from('<svg><image href="x"/></svg>'), Buffer.from('<html>hello</html>'), Buffer.alloc(200)]) {
    const file = { path: 'image.jpg', encoding: 'base64' as const, content: bytes.toString('base64'), size: bytes.length, is_text: false };
    const decoded = workspaceBytes(file);
    assert.ok(decoded);
    assert.equal(rasterSource(file, decoded), null);
    assert.equal(workspaceBytes({ ...file, size: bytes.length + 1 }), null);
  }
});

test('truncation, invalid offsets and malformed container boundaries fail closed', () => {
  const badOffset = Buffer.from(tiff);
  badOffset.writeUInt32LE(0xfffffff0, 4);
  for (const bytes of [png, gif, jpeg, webp, vp8l, ico, tiff, bmp, still('avif', extent)]) {
    for (let n = 0; n < bytes.length; n++) assert.equal(workspaceRaster(bytes.subarray(0, n)), null);
  }
  for (const bytes of [badOffset, still('avif', box('free', extent)), still('avis', extent),
    Buffer.concat([still('avif', extent), box('moov')]), hex('ffd8 ffe1 0000 000000000000 ffd9')]) {
    assert.equal(workspaceRaster(bytes), null);
  }
});

test('oversized images and conflicting dimensions never reach the browser decoder', () => {
  const large = Buffer.from(png);
  large.writeUInt32BE(4097, 16); large.writeUInt32BE(4096, 20);
  large.writeUInt32BE(crc32(large.subarray(12, 29)), 29);
  const jpg = Buffer.from(jpeg); jpg.writeUInt16BE(8193, 15);
  const icon = Buffer.from(ico); icon.writeUInt32BE(30000, 22 + 16);
  const dib = Buffer.from(bmp); dib.writeInt32LE(-8193, 22);
  const tif = Buffer.from(tiff); tif.writeUInt32LE(8193, 30);
  const many = still('heic', extent, box('ispe', hex('00000000 00000060 00002001')));
  const gifFrame = Buffer.from(gif); gifFrame.writeUInt16LE(2, 24);
  const big = Buffer.from(vp8l); big.writeUInt32LE(0x0fffffff, 21);
  for (const b of [large, jpg, icon, dib, tif, many, gifFrame, big]) assert.equal(workspaceRaster(b), null);
});

test('GIF counts frame descriptors, bounds each rectangle and limits aggregate canvas pixels', () => {
  function animation(n: number, width: number) {
    const header = Buffer.from(gif.subarray(0, 19));
    header.writeUInt16LE(width, 6); header.writeUInt16LE(width, 8);
    return Buffer.concat([header, ...Array<Buffer>(n).fill(gif.subarray(19, -1)), hex('3b')]);
  }
  assert.equal(workspaceRaster(animation(2, 4096)), 'image/gif');
  assert.equal(workspaceRaster(animation(3, 4096)), null);
  assert.equal(workspaceRaster(animation(129, 1)), null);
});

test('animated PNG requires matching bounded frame count and rectangles', () => {
  function chunk(type: string, payload: Buffer) {
    const bytes = box(type, payload, Buffer.alloc(4));
    bytes.writeUInt32BE(payload.length);
    bytes.writeUInt32BE(crc32(bytes.subarray(4, -4)), bytes.length - 4);
    return bytes;
  }
  function animation(count: number, width: number) {
    const ac = Buffer.alloc(8); ac.writeUInt32BE(count);
    const fc = Buffer.alloc(26); fc.writeUInt32BE(width, 4); fc.writeUInt32BE(1, 8);
    return Buffer.concat([png.subarray(0, 33), chunk('acTL', ac), chunk('fcTL', fc), png.subarray(33)]);
  }
  assert.equal(workspaceRaster(animation(1, 1)), 'image/png');
  assert.equal(workspaceRaster(animation(2, 1)), null);
  assert.equal(workspaceRaster(animation(1, 2)), null);
  assert.equal(workspaceRaster(animation(1000, 1)), null);
});

test('animated WebP checks the frame payload against the rectangle and canvas', () => {
  const frame = hex('414e4d46 1e000000 000000000000 5f0000 3f0000 c8000002');
  const bytes = Buffer.concat([hex('52494646 00000000 57454250 56503858 0a000000 02000000 5f0000 3f0000 414e494d 06000000 000000000000'), frame, vp8l.subarray(12)]);
  bytes.writeUInt32LE(bytes.length - 8, 4);
  assert.equal(workspaceRaster(bytes), 'image/webp');
  bytes[24] = 90;
  assert.equal(workspaceRaster(bytes), null);
  bytes[24] = 95; bytes[bytes.length - 5] = 90;
  assert.equal(workspaceRaster(bytes), null);
});

test('reject PNG payload corruption even if the browser reports successful decoding', () => {
  const bad = Buffer.from(png);
  bad.fill(0, 41, 53);
  assert.equal(workspaceRaster(bad), null);
});

test('a 256-byte ftyp box is not an icon and all HEIF dimensions share the aggregate limit', () => {
  const prefix = box('ftyp', Buffer.from('avif'), Buffer.alloc(244));
  const avif = Buffer.concat([prefix, still('avif', extent).subarray(16)]);
  assert.equal(workspaceRaster(avif), 'image/avif');
  assert.equal(workspaceRaster(avif.subarray(0, -9)), null);
  const max = box('ispe', hex('00000000 00001000 00001000'));
  assert.equal(workspaceRaster(still('heic', max, max)), 'image/heic');
  assert.equal(workspaceRaster(still('heic', max, max, extent)), null);
});

test('JPEG XL single codestream containers only; skip extra animation and preview metadata', () => {
  const signature = hex('0000000c 4a584c20 0d0a870a');
  const wrapped = Buffer.concat([signature, box('jxlc', jxl)]);
  assert.equal(workspaceRaster(wrapped), 'image/jxl');
  assert.equal(workspaceRaster(Buffer.concat([signature, box('jxlp', jxl)])), null);
  assert.equal(workspaceRaster(Buffer.concat([wrapped, box('free')])), null);
  const extra = Buffer.from(jxl); extra[3] = 0x05;
  assert.equal(workspaceRaster(extra), null);
  assert.equal(workspaceRaster(hex('ff0a feffffff 0f000000 00000000')), null);
});

test('check ICO DIB payload dimensions, not just the directory entry', () => {
  const icon = Buffer.concat([hex('000001000100 0101000001002000 30000000 16000000'),
    hex('28000000 01000000 02000000 01002000' + '00'.repeat(32))]);
  assert.equal(workspaceRaster(icon), 'image/x-icon');
  icon.writeInt32LE(1024, 26);
  assert.equal(workspaceRaster(icon), null);
});

test('big-endian TIFF is supported; multiple pages, subimages, tiles and duplicate widths are not', () => {
  const big = hex('4d4d002a 00000008 0002 010000030000000100600000 010100040000000100000040 00000000');
  assert.equal(workspaceRaster(big), 'image/tiff');
  for (const id of [256, 322, 330]) {
    const invalid = Buffer.from(big); invalid.writeUInt16BE(id, 22);
    assert.equal(workspaceRaster(invalid), null);
  }
  big.writeUInt32BE(8, 34);
  assert.equal(workspaceRaster(big), null);
});

test('raw JPEG XL is not an ISO container when bytes 4 through 7 spell ftyp', () => {
  const raw = Buffer.from(jxl);
  raw.write('ftyp', 4, 'ascii');
  assert.equal(workspaceRaster(raw), 'image/jxl');
});

test('ICO entries sharing one payload still count toward the aggregate size', () => {
  const entry = Buffer.from(ico.subarray(6, 22));
  entry.writeUInt32LE(38, 12);
  const header = hex('00000100 0200');
  assert.equal(workspaceRaster(Buffer.concat([header, entry, entry, png])), null);
  const second = Buffer.from(entry);
  second.writeUInt32LE(38 + png.length, 12);
  assert.equal(workspaceRaster(Buffer.concat([header, entry, second, png, png])), 'image/x-icon');
});

test('HEIF without non-empty media data is not previewed', () => {
  const bytes = still('heic', extent);
  assert.equal(workspaceRaster(Buffer.concat([bytes.subarray(0, -9), box('mdat')])), null);
});

test('only complete canonical workspace reads can become preview sources', () => {
  const file = { path: 'chart.dat', encoding: 'base64' as const, content: png.toString('base64'), size: png.length, is_text: false };
  const data = workspaceBytes(file);
  assert.ok(data);
  assert.equal(rasterSource(file, data), `data:image/png;base64,${file.content}`);
  for (const bad of [{ ...file, size: -1 }, { ...file, size: 4 * 1024 * 1024 + 1 },
    { ...file, is_text: true }, { ...file, size: 1, content: 'YR==' }, { ...file, content: '!'.repeat(file.content.length) }]) {
    assert.equal(workspaceBytes(bad), null);
  }
});
