// Minimal STL parser (binary + ASCII). Used inside a Web Worker; no DOM access.
import { MeshError, type ParsedMesh } from './types';

const HEADER_BYTES = 84;
const TRIANGLE_BYTES = 50;
/** Only the head is inspected for text; one triangle's floats already carry control bytes. */
const TEXT_HEAD_BYTES = 512;
/** A coordinate beyond this belongs to no model; bytes that are not triangles mostly read as such floats. */
const MAX_COORDINATE = 1e12;
/** How many records, spread over the data, are looked at before damaged binary data is believed. */
const PLAUSIBILITY_SAMPLES = 1024;

/**
 * Picks the format without trusting the header text. A file whose size matches the header's
 * triangle count is binary, even when the header begins with "solid". Text is read for its
 * facets, with or without a "solid" line. Binary data with a size mismatch is read up to its
 * last complete triangle, if what it holds reads as triangles at all. A file without a
 * triangle is an error in either format.
 */
export function parseStl(buffer: ArrayBuffer): ParsedMesh {
  const plan = planStl(buffer);
  if (plan.kind === 'text') return plan.mesh;
  const mesh = parseBinaryRange(buffer, 0, plan.triangles);
  return plan.missing > 0 ? { ...mesh, missing: plan.missing } : mesh;
}

/** A slice of triangles `[offset, offset + triangles)` of a mesh being parsed. */
export interface MeshChunk {
  offset: number;
  triangles: number;
  positions: Float32Array;
  normals: Float32Array;
}

/**
 * VIEW-1: parses a binary STL in slices so a viewer can draw the first triangles while the
 * rest is still being read. Returns the triangle count; ASCII files come as one chunk.
 * `missing` tells the callback how many triangles the file announces but does not hold.
 */
export function parseStlProgressive(buffer: ArrayBuffer, onChunk: (c: MeshChunk, total: number, missing: number) => void, chunkTriangles = 100_000): number {
  const plan = planStl(buffer);
  if (plan.kind === 'text') {
    const whole = plan.mesh;
    onChunk({ offset: 0, triangles: whole.triangles, positions: whole.positions, normals: whole.normals }, whole.triangles, 0);
    return whole.triangles;
  }

  const n = plan.triangles;
  for (let start = 0; start < n; start += chunkTriangles) {
    const count = Math.min(chunkTriangles, n - start);
    const part = parseBinaryRange(buffer, start, count);
    onChunk({ offset: start, triangles: count, positions: part.positions, normals: part.normals }, n, plan.missing);
  }
  return n;
}

type StlPlan = { kind: 'text'; mesh: ParsedMesh } | { kind: 'binary'; triangles: number; missing: number };

/** Decides how a file is read, and refuses what holds no triangle, before any of them is read. */
function planStl(buffer: ArrayBuffer): StlPlan {
  const exact = exactBinaryTriangleCount(buffer);
  if (exact === 0) throw new MeshError('stl_empty', 'Binary STL has no triangles');
  if (exact !== null) return { kind: 'binary', triangles: exact, missing: 0 };

  const encoding = textEncoding(buffer);
  if (encoding !== null) return { kind: 'text', mesh: parseText(buffer, encoding) };

  return { kind: 'binary', ...damagedBinaryTriangles(buffer) };
}

/** Triangle count when the byte length matches the header exactly; null when it does not. */
function exactBinaryTriangleCount(buffer: ArrayBuffer): number | null {
  if (buffer.byteLength < HEADER_BYTES) return null;
  const n = new DataView(buffer).getUint32(80, true);
  return HEADER_BYTES + n * TRIANGLE_BYTES === buffer.byteLength ? n : null;
}

/**
 * The triangle records to read from binary data whose length does not match the header, and
 * how many the header announces beyond them. Throws when there is none, and when the records
 * do not read as triangles: an archive or a picture with the wrong extension has a size
 * mismatch too, and would be drawn as noise.
 */
function damagedBinaryTriangles(buffer: ArrayBuffer): { triangles: number; missing: number } {
  const present = buffer.byteLength < HEADER_BYTES ? 0 : Math.floor((buffer.byteLength - HEADER_BYTES) / TRIANGLE_BYTES);
  if (present === 0) throw new MeshError('stl_empty', 'Not an STL file: the binary data ends before the first triangle');
  const declared = new DataView(buffer).getUint32(80, true);
  // A count of zero in front of records is a count that was never written: the records are
  // what the file holds. Any other count is believed as far as the data goes.
  const triangles = declared === 0 ? present : Math.min(declared, present);
  if (!looksLikeTriangles(buffer, triangles)) throw new MeshError('stl_not_stl', 'Not an STL file: the binary data does not hold triangles');
  return { triangles, missing: Math.max(0, declared - present) };
}

/**
 * Whether records spread over the data hold finite coordinates of a believable size. Only the
 * vertices are looked at: exporters leave the normal unset often enough.
 */
function looksLikeTriangles(buffer: ArrayBuffer, n: number): boolean {
  const view = new DataView(buffer);
  const stride = Math.max(1, Math.floor(n / PLAUSIBILITY_SAMPLES));
  for (let i = 0; i < n; i += stride) {
    const record = HEADER_BYTES + i * TRIANGLE_BYTES;
    for (let f = 3; f < 12; f++) {
      // written so that NaN fails as well
      if (!(Math.abs(view.getFloat32(record + f * 4, true)) <= MAX_COORDINATE)) return false;
    }
  }
  return true;
}

/**
 * The encoding of a file whose head reads as text (no control characters other than tab and
 * line breaks), null for binary data. UTF-16 is known by its byte order mark; looked at byte
 * by byte, every other character of it is a zero and the file would pass for binary. A
 * control character does not make binary data of a head that holds a facet: a name padded
 * with zeros is the usual one.
 */
function textEncoding(buffer: ArrayBuffer): string | null {
  const head = new Uint8Array(buffer, 0, Math.min(buffer.byteLength, TEXT_HEAD_BYTES));
  const encoding = head[0] === 0xff && head[1] === 0xfe ? 'utf-16le' : head[0] === 0xfe && head[1] === 0xff ? 'utf-16be' : 'utf-8';
  const text = new TextDecoder(encoding).decode(head);
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code < 9 || (code > 13 && code < 32)) return /facet\s+normal\s/.test(text) ? encoding : null;
  }
  return encoding;
}

/**
 * The facets of a text file. The "solid" line is not asked for: files without one are around,
 * and it only decides how the error for a text without facets is worded.
 */
function parseText(buffer: ArrayBuffer, encoding: string): ParsedMesh {
  const text = new TextDecoder(encoding).decode(buffer);
  const mesh = parseAscii(text);
  if (mesh.triangles > 0) return mesh;
  if (/^\s*solid\b/i.test(text)) throw new MeshError('stl_empty', 'ASCII STL has no facets');
  throw new MeshError('stl_not_stl', 'Not an STL file: the text holds no facets');
}

function parseBinaryRange(buffer: ArrayBuffer, start: number, n: number): ParsedMesh {
  const view = new DataView(buffer);
  const positions = new Float32Array(n * 9);
  const normals = new Float32Array(n * 9);
  let off = HEADER_BYTES + start * TRIANGLE_BYTES;
  for (let i = 0; i < n; i++) {
    const nx = view.getFloat32(off, true), ny = view.getFloat32(off + 4, true), nz = view.getFloat32(off + 8, true);
    off += 12;
    for (let v = 0; v < 3; v++) {
      const k = i * 9 + v * 3;
      positions[k] = view.getFloat32(off, true); positions[k + 1] = view.getFloat32(off + 4, true); positions[k + 2] = view.getFloat32(off + 8, true);
      normals[k] = nx; normals[k + 1] = ny; normals[k + 2] = nz;
      off += 12;
    }
    off += 2;
  }
  return { positions, normals, triangles: n };
}

function parseAscii(text: string): ParsedMesh {
  const pos: number[] = [];
  const nrm: number[] = [];
  const re = /facet\s+normal\s+(\S+)\s+(\S+)\s+(\S+)[\s\S]*?vertex\s+(\S+)\s+(\S+)\s+(\S+)\s+vertex\s+(\S+)\s+(\S+)\s+(\S+)\s+vertex\s+(\S+)\s+(\S+)\s+(\S+)/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(text))) {
    const v = m.slice(1).map(Number);
    for (let i = 0; i < 3; i++) { pos.push(v[3 + i * 3]!, v[4 + i * 3]!, v[5 + i * 3]!); nrm.push(v[0]!, v[1]!, v[2]!); }
  }
  return { positions: new Float32Array(pos), normals: new Float32Array(nrm), triangles: pos.length / 9 };
}
