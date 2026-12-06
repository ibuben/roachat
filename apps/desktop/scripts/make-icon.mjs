// Generates icons/icon.png (256x256) and icons/icon.ico (PNG-embedded) without dependencies.
// Usage: node scripts/make-icon.mjs <output dir>
import { deflateSync } from "node:zlib";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const S = 256;
const px = Buffer.alloc(S * S * 4);

function roundedRect(x, y, x0, y0, x1, y1, r) {
  const cx = Math.min(Math.max(x, x0 + r), x1 - r);
  const cy = Math.min(Math.max(y, y0 + r), y1 - r);
  return (x - cx) ** 2 + (y - cy) ** 2 <= r * r && x >= x0 && x <= x1 && y >= y0 && y <= y1;
}
function inTriangle(x, y, [ax, ay], [bx, by], [cx, cy]) {
  const s = (p1x, p1y, p2x, p2y, p3x, p3y) => (p1x - p3x) * (p2y - p3y) - (p2x - p3x) * (p1y - p3y);
  const d1 = s(x, y, ax, ay, bx, by), d2 = s(x, y, bx, by, cx, cy), d3 = s(x, y, cx, cy, ax, ay);
  const neg = d1 < 0 || d2 < 0 || d3 < 0, pos = d1 > 0 || d2 > 0 || d3 > 0;
  return !(neg && pos);
}

for (let y = 0; y < S; y++) {
  for (let x = 0; x < S; x++) {
    const i = (y * S + x) * 4;
    // supersample 4x4 for anti-aliasing
    let bg = 0, fg = 0, dot = 0;
    for (let sy = 0; sy < 4; sy++) for (let sx = 0; sx < 4; sx++) {
      const fx = x + (sx + 0.5) / 4, fy = y + (sy + 0.5) / 4;
      if (roundedRect(fx, fy, 8, 8, 248, 248, 56)) bg++;
      const bubble = roundedRect(fx, fy, 56, 64, 200, 164, 36) || inTriangle(fx, fy, [84, 150], [124, 160], [70, 200]);
      if (bubble) fg++;
      for (const dx of [96, 128, 160]) if ((fx - dx) ** 2 + (fy - 114) ** 2 <= 11 ** 2) dot++;
    }
    const a = bg / 16;
    // diagonal gradient teal -> indigo
    const t = (x + y) / (2 * S);
    let r = 20 + t * 60, g = 160 - t * 90, b = 150 + t * 90;
    const f = fg / 16, d = dot / 16;
    r = r * (1 - f) + 255 * f; g = g * (1 - f) + 255 * f; b = b * (1 - f) + 255 * f;
    const dr = 20 + t * 60, dg = 160 - t * 90, db = 150 + t * 90;
    r = r * (1 - d) + dr * d; g = g * (1 - d) + dg * d; b = b * (1 - d) + db * d;
    px[i] = r; px[i + 1] = g; px[i + 2] = b; px[i + 3] = Math.round(a * 255);
  }
}

function crc32(buf) {
  let c, crc = 0xffffffff;
  for (let n = 0; n < buf.length; n++) {
    c = (crc ^ buf[n]) & 0xff;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    crc = (crc >>> 8) ^ c;
  }
  return (crc ^ 0xffffffff) >>> 0;
}
function chunk(type, data) {
  const len = Buffer.alloc(4); len.writeUInt32BE(data.length);
  const td = Buffer.concat([Buffer.from(type), data]);
  const crc = Buffer.alloc(4); crc.writeUInt32BE(crc32(td));
  return Buffer.concat([len, td, crc]);
}
const raw = Buffer.alloc(S * (S * 4 + 1));
for (let y = 0; y < S; y++) { raw[y * (S * 4 + 1)] = 0; px.copy(raw, y * (S * 4 + 1) + 1, y * S * 4, (y + 1) * S * 4); }
const ihdr = Buffer.alloc(13);
ihdr.writeUInt32BE(S, 0); ihdr.writeUInt32BE(S, 4); ihdr[8] = 8; ihdr[9] = 6; ihdr[10] = 0; ihdr[11] = 0; ihdr[12] = 0;
const png = Buffer.concat([
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
  chunk("IHDR", ihdr), chunk("IDAT", deflateSync(raw, { level: 9 })), chunk("IEND", Buffer.alloc(0)),
]);

const ico = Buffer.alloc(6 + 16);
ico.writeUInt16LE(0, 0); ico.writeUInt16LE(1, 2); ico.writeUInt16LE(1, 4);
ico[6] = 0; ico[7] = 0; ico[8] = 0; ico[9] = 0;            // 256x256, no palette
ico.writeUInt16LE(1, 10); ico.writeUInt16LE(32, 12);
ico.writeUInt32LE(png.length, 14); ico.writeUInt32LE(22, 18);

const out = process.argv[2] ?? "icons";
mkdirSync(out, { recursive: true });
writeFileSync(join(out, "icon.png"), png);
writeFileSync(join(out, "icon.ico"), Buffer.concat([ico, png]));
console.log("icons written to", out);
