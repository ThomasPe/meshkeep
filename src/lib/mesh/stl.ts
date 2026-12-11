// Minimal STL parser (binary + ASCII). Used inside a Web Worker; no DOM access.
import type { ParsedMesh } from './types';

const HEADER_BYTES = 84;
const TRIANGLE_BYTES = 50;
/** Only the head is inspected for text; one triangle's floats already carry control bytes. */
const TEXT_HEAD_BYTES = 512;

/**
 * Picks the format without trusting the header text. A file whose size matches the header's
 * triangle count is binary, even when the header begins with "solid". A text file must begin
 * with "solid"; binary data with a size mismatch is read up to its last complete triangle.
 */
export function parseStl(buffer: ArrayBuffer): ParsedMesh {
  const exact = exactBinaryTriangleCount(buffer);
  if (exact !== null) return parseBinary(buffer, exact);

  if (isText(buffer)) {
    if (!startsWithSolid(buffer)) throw new Error('Not an STL file: the text does not start with "solid"');
    return parseAscii(new TextDecoder().decode(buffer));
  }

  const complete = completeBinaryTriangles(buffer);
  if (complete === 0) throw new Error('Not an STL file: the binary data ends before the first triangle');
  return parseBinary(buffer, complete);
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
 */
export function parseStlProgressive(buffer: ArrayBuffer, onChunk: (c: MeshChunk, total: number) => void, chunkTriangles = 100_000): number {
  let n = exactBinaryTriangleCount(buffer);

  if (n === null && isText(buffer)) {
    if (!startsWithSolid(buffer)) throw new Error('Not an STL file: the text does not start with "solid"');
    const whole = parseAscii(new TextDecoder().decode(buffer));
    onChunk({ offset: 0, triangles: whole.triangles, positions: whole.positions, normals: whole.normals }, whole.triangles);
    return whole.triangles;
  }

  if (n === null) {
    n = completeBinaryTriangles(buffer);
    if (n === 0) throw new Error('Not an STL file: the binary data ends before the first triangle');
  }

  for (let start = 0; start < n || (n === 0 && start === 0); start += chunkTriangles) {
    const count = Math.min(chunkTriangles, n - start);
    const part = parseBinaryRange(buffer, start, count);
    onChunk({ offset: start, triangles: count, positions: part.positions, normals: part.normals }, n);
    if (n === 0) break;
  }
  return n;
}

/** Triangle count when the byte length matches the header exactly; null when it does not. */
function exactBinaryTriangleCount(buffer: ArrayBuffer): number | null {
  if (buffer.byteLength < HEADER_BYTES) return null;
  const n = new DataView(buffer).getUint32(80, true);
  return HEADER_BYTES + n * TRIANGLE_BYTES === buffer.byteLength ? n : null;
}

/** Complete triangle records present in binary data whose length does not match the header. */
function completeBinaryTriangles(buffer: ArrayBuffer): number {
  if (buffer.byteLength < HEADER_BYTES + TRIANGLE_BYTES) return 0;
  const declared = new DataView(buffer).getUint32(80, true);
  const present = Math.floor((buffer.byteLength - HEADER_BYTES) / TRIANGLE_BYTES);
  return Math.min(declared, present);
}

/** Whether the head contains no control bytes other than tab and line breaks. */
function isText(buffer: ArrayBuffer): boolean {
  const head = new Uint8Array(buffer, 0, Math.min(buffer.byteLength, TEXT_HEAD_BYTES));
  for (const byte of head) {
    if (byte < 9 || (byte > 13 && byte < 32)) return false;
  }
  return true;
}

function startsWithSolid(buffer: ArrayBuffer): boolean {
  const head = new TextDecoder().decode(buffer.slice(0, Math.min(buffer.byteLength, TEXT_HEAD_BYTES)));
  return /^\s*solid\b/i.test(head);
}

function parseBinary(buffer: ArrayBuffer, n: number): ParsedMesh {
  return parseBinaryRange(buffer, 0, n);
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
  if (pos.length === 0) throw new Error('ASCII STL has no facets');
  return { positions: new Float32Array(pos), normals: new Float32Array(nrm), triangles: pos.length / 9 };
}
