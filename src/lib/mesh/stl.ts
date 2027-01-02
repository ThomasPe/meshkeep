// Minimal STL parser (binary + ASCII). Used inside a Web Worker; no DOM access.
import { ALIVE_EVERY, MeshError, type Alive, type ParsedMesh } from './types';

const HEADER_BYTES = 84;
const TRIANGLE_BYTES = 50;
/** Only the head is inspected for text; one triangle's floats already carry control bytes. */
const TEXT_HEAD_BYTES = 512;
/** How far a first facet is looked for when the head holds a control character. */
const TEXT_SEARCH_BYTES = 64 * 1024;
/** A coordinate beyond this belongs to no model; bytes that are not triangles mostly read as such floats. */
const MAX_COORDINATE = 1e12;
/** How many records, spread over the data, are looked at before damaged binary data is believed. */
const PLAUSIBILITY_SAMPLES = 1024;
/** A header that announces more than this is not believed: the count was never written, or is noise. */
const MAX_BELIEVED_BYTES = 4 * 1024 ** 3;

/** A facet as it is written, not the two words alone: the header of a binary file may say "facet normal" as well. */
const FACET = /\bfacet\s+normal(?:\s+\S+){3}\s+outer\s+loop\b/i;
/** A text that is an STL by its first words, however early it ends. */
const STL_START = /^\s*(?:solid|facet\s+normal)\b/i;

/**
 * Picks the format without trusting the header text. A file whose size matches the header's
 * triangle count is binary, even when the header begins with "solid". Text is read for its
 * facets, with or without a "solid" line. Binary data with a size mismatch is read up to its
 * last complete triangle, if what it holds reads as triangles at all. A file without a
 * triangle is an error in either format; one that ends early says so (`missing`, `truncated`).
 */
export function parseStl(buffer: ArrayBuffer, alive?: Alive): ParsedMesh {
  const plan = planStl(buffer, alive);
  if (plan.kind === 'text') return plan.mesh;
  const mesh = parseBinaryRange(buffer, 0, plan.triangles);
  return { ...mesh, ...(plan.missing > 0 ? { missing: plan.missing } : {}), ...(plan.truncated ? { truncated: true as const } : {}) };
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
 * `missing` tells the callback how many triangles the file announces but does not hold,
 * `truncated` that it ends early by an amount nobody can tell.
 */
export function parseStlProgressive(buffer: ArrayBuffer, onChunk: (c: MeshChunk, total: number, missing: number, truncated: boolean) => void, chunkTriangles = 100_000, alive?: Alive): number {
  const plan = planStl(buffer, alive);
  if (plan.kind === 'text') {
    const whole = plan.mesh;
    onChunk({ offset: 0, triangles: whole.triangles, positions: whole.positions, normals: whole.normals }, whole.triangles, 0, !!whole.truncated);
    return whole.triangles;
  }

  const n = plan.triangles;
  for (let start = 0; start < n; start += chunkTriangles) {
    const count = Math.min(chunkTriangles, n - start);
    const part = parseBinaryRange(buffer, start, count);
    onChunk({ offset: start, triangles: count, positions: part.positions, normals: part.normals }, n, plan.missing, plan.truncated);
  }
  return n;
}

type BinaryPlan = { triangles: number; missing: number; truncated: boolean };
type StlPlan = { kind: 'text'; mesh: ParsedMesh } | ({ kind: 'binary' } & BinaryPlan);

/** Decides how a file is read, and refuses what holds no triangle, before any of them is read. */
function planStl(buffer: ArrayBuffer, alive?: Alive): StlPlan {
  if (buffer.byteLength === 0) throw new MeshError('file_empty', 'The file is empty (0 bytes)');
  const exact = exactBinaryTriangleCount(buffer);
  if (exact === 0) throw new MeshError('stl_empty', 'Binary STL has no triangles');
  if (exact !== null) return { kind: 'binary', triangles: exact, missing: 0, truncated: false };

  const encoding = textEncoding(buffer);
  if (encoding !== null) return { kind: 'text', mesh: parseText(buffer, encoding, alive) };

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
function damagedBinaryTriangles(buffer: ArrayBuffer): BinaryPlan {
  const headed = buffer.byteLength >= HEADER_BYTES;
  const present = headed ? Math.floor((buffer.byteLength - HEADER_BYTES) / TRIANGLE_BYTES) : 0;
  const declared = headed ? new DataView(buffer).getUint32(80, true) : null;
  if (present === 0) {
    // a header that announces nothing, and a few stray bytes behind it
    if (declared === 0) throw new MeshError('stl_empty', 'Binary STL has no triangles');
    throw new MeshError('stl_cut_short', 'Not an STL file: the binary data ends before the first triangle');
  }
  // A count of zero in front of records is a count that was never written: the records are
  // what the file holds. Any other count is believed as far as the data goes.
  const triangles = !declared ? present : Math.min(declared, present);
  if (!looksLikeTriangles(buffer, triangles)) throw new MeshError('stl_not_stl', 'Not an STL file: the binary data does not hold triangles');
  const absent = Math.max(0, (declared ?? 0) - present);
  // a count beyond any model is no measure of what is missing, only a sign that something is
  const believed = HEADER_BYTES + (declared ?? 0) * TRIANGLE_BYTES <= MAX_BELIEVED_BYTES;
  return { triangles, missing: believed ? absent : 0, truncated: absent > 0 && !believed };
}

/**
 * Whether records spread over the data hold finite coordinates of a believable size, and at
 * least one of them a triangle with an extent: a file of zeros (a download that reserved its
 * space and never got its bytes) passes every bound and is no model. Only the vertices are
 * looked at: exporters leave the normal unset often enough.
 */
function looksLikeTriangles(buffer: ArrayBuffer, n: number): boolean {
  const view = new DataView(buffer);
  const stride = Math.max(1, Math.floor(n / PLAUSIBILITY_SAMPLES));
  const coordinate = (i: number, f: number) => view.getFloat32(HEADER_BYTES + i * TRIANGLE_BYTES + 12 + f * 4, true);
  const hasExtent = (i: number) => {
    for (let f = 3; f < 9; f++) if (coordinate(i, f) !== coordinate(i, f % 3)) return true;
    return false;
  };
  let extent = false;
  for (let i = 0; i < n; i += stride) {
    // written so that NaN fails as well
    for (let f = 0; f < 9; f++) if (!(Math.abs(coordinate(i, f)) <= MAX_COORDINATE)) return false;
    extent ||= hasExtent(i);
  }
  // the sample can hit nothing but collapsed triangles of a good file: all of them are looked
  // at before it is refused
  for (let i = 0; !extent && i < n; i++) extent = hasExtent(i);
  return extent;
}

/**
 * The encoding of a file whose head reads as text (no control characters other than tab and
 * line breaks), null for binary data. UTF-16 is known by its byte order mark; looked at byte
 * by byte, every other character of it is a zero and the file would pass for binary. A
 * control character does not make binary data of a file that goes on to a facet: a name
 * padded with zeros is the usual one, and it can be longer than the head.
 */
function textEncoding(buffer: ArrayBuffer): string | null {
  const head = new Uint8Array(buffer, 0, Math.min(buffer.byteLength, TEXT_HEAD_BYTES));
  const encoding = head[0] === 0xff && head[1] === 0xfe ? 'utf-16le' : head[0] === 0xfe && head[1] === 0xff ? 'utf-16be' : 'utf-8';
  const text = new TextDecoder(encoding).decode(head);
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code < 9 || (code > 13 && code < 32)) return holdsFacet(buffer, encoding) ? encoding : null;
  }
  return encoding;
}

function holdsFacet(buffer: ArrayBuffer, encoding: string): boolean {
  const start = new Uint8Array(buffer, 0, Math.min(buffer.byteLength, TEXT_SEARCH_BYTES));
  return FACET.test(new TextDecoder(encoding).decode(start));
}

/**
 * The facets of a text file. The "solid" line is not asked for: files without one are around,
 * and it only decides how a text without facets, or without its end, is taken.
 */
function parseText(buffer: ArrayBuffer, encoding: string, alive?: Alive): ParsedMesh {
  const text = new TextDecoder(encoding).decode(buffer);
  const { mesh, end } = parseAscii(text, alive);
  const solid = /^\s*solid\b/i.test(text);
  if (mesh.triangles === 0) {
    if (!STL_START.test(text)) throw new MeshError('stl_not_stl', 'Not an STL file: the text holds no facets');
    if (/\bendsolid\b/i.test(text)) throw new MeshError('stl_empty', 'ASCII STL has no facets');
    throw new MeshError('stl_cut_short', 'ASCII STL ends before its first facet is complete');
  }
  return endsEarly(text.slice(end), solid) ? { ...mesh, truncated: true } : mesh;
}

/**
 * Whether the text behind the last complete facet shows that the file was cut: the facet is
 * not closed, or a file that opened with "solid" never says "endsolid". A file without a
 * "solid" line owes no "endsolid"; there only a facet that was begun and not finished tells.
 * With several solids in a file, what follows the last "endsolid" counts: the end of one does
 * not finish the next.
 */
function endsEarly(rest: string, solid: boolean): boolean {
  const closed = /^\s*endloop\s+endfacet\b/i.exec(rest);
  if (!closed) return true;
  const tail = rest.slice(closed[0].length);
  const ends = [...tail.matchAll(/\bendsolid\b[^\r\n]*/gi)];
  const last = ends.at(-1);
  if (last) return /^\s*(?:solid|facet|outer|vertex)\b/im.test(tail.slice(last.index + last[0].length));
  return solid || /\b(facet|outer|vertex)\b/i.test(tail);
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

/**
 * The complete facets of a text, and where the last of them ends. Keywords in any case:
 * exporters that shout are around. A last number with nothing behind it may be half a number,
 * so its facet is not complete. A facet whose corners are no numbers cannot be drawn and would
 * take the frame of the whole model with it; it is left out.
 */
function parseAscii(text: string, alive?: Alive): { mesh: ParsedMesh; end: number } {
  const pos: number[] = [];
  const nrm: number[] = [];
  const re = /facet\s+normal\s+(\S+)\s+(\S+)\s+(\S+)[\s\S]*?vertex\s+(\S+)\s+(\S+)\s+(\S+)\s+vertex\s+(\S+)\s+(\S+)\s+(\S+)\s+vertex\s+(\S+)\s+(\S+)\s+(\S+)(?=\s)/gi;
  let m: RegExpExecArray | null;
  let end = 0;
  while ((m = re.exec(text))) {
    const v = m.slice(1).map(Number);
    end = re.lastIndex;
    if (!v.slice(3).every(Number.isFinite)) continue;
    for (let i = 0; i < 3; i++) { pos.push(v[3 + i * 3]!, v[4 + i * 3]!, v[5 + i * 3]!); nrm.push(v[0]!, v[1]!, v[2]!); }
    if (pos.length % (9 * ALIVE_EVERY) === 0) alive?.();
  }
  return { mesh: { positions: new Float32Array(pos), normals: new Float32Array(nrm), triangles: pos.length / 9 }, end };
}
