// Minimal Wavefront OBJ parser: vertices, optional vertex normals, faces (triangles and
// polygons, fan-triangulated). Materials, textures and groups are ignored on purpose.
// Everything per vertex and per triangle lives in typed arrays, as in the 3MF parser (#66).
import { Buf } from './buf';
import { ALIVE_EVERY, computeFlatNormals, MeshError, type Alive, type ParsedMesh } from './types';

/** "No such vertex or normal" in the corner list. */
const NONE = -1;

/**
 * An index as the file writes it, as a position in the list. Positive ones count from the
 * start of the file and may point ahead; negative ones count back from the last entry read
 * so far, so they mean something only at the line they stand on.
 */
function position(index: number, soFar: number): number {
  const at = index < 0 ? soFar + index : index - 1;
  return at >= 0 && at <= 0x7fffffff ? at : NONE;
}

export function parseObj(buffer: ArrayBuffer, alive?: Alive): ParsedMesh {
  const text = new TextDecoder().decode(buffer);
  const v = new Buf(new Float32Array(3 * 1024));
  const vn = new Buf(new Float32Array(3 * 1024));
  /** Per triangle corner: the vertex and its normal. */
  const corners = new Buf(new Int32Array(6 * 1024));
  const face: number[] = []; // vertex, normal, vertex, normal, ... of the line being read
  let hasNormals = false;
  let start = 0;
  let lines = 0;
  const len = text.length;
  while (start < len) {
    if (++lines % ALIVE_EVERY === 0) alive?.();
    let end = text.indexOf('\n', start);
    if (end === -1) end = len;
    const line = text.slice(start, end).trim();
    start = end + 1;
    if (line.length < 3 || line[0] === '#') continue;
    const c0 = line.charCodeAt(0), c1 = line.charCodeAt(1), c2 = line.charCodeAt(2);
    if (c0 === 118 /* v */ && c1 === 32) {
      const p = line.slice(2).trim().split(/\s+/);
      v.push(+p[0]!); v.push(+p[1]!); v.push(+p[2]!);
    } else if (c0 === 118 && c1 === 110 /* n */ && c2 === 32) {
      const p = line.slice(3).trim().split(/\s+/);
      vn.push(+p[0]!); vn.push(+p[1]!); vn.push(+p[2]!);
    } else if (c0 === 102 /* f */ && c1 === 32) {
      face.length = 0;
      for (const part of line.slice(2).trim().split(/\s+/)) {
        const seg = part.split('/');
        const vi = parseInt(seg[0]!, 10);
        if (Number.isNaN(vi)) continue;
        const ni = seg[2] ? parseInt(seg[2], 10) : 0;
        if (ni) hasNormals = true;
        face.push(position(vi, v.n / 3), ni ? position(ni, vn.n / 3) : NONE);
      }
      for (let t = 2; t + 3 < face.length; t += 2) {
        for (const c of [0, t, t + 2]) { corners.push(face[c]!); corners.push(face[c + 1]!); }
      }
    }
  }
  const tri = corners.n / 6;
  if (tri === 0) throw new MeshError('obj_empty', 'OBJ contains no faces');
  const positions = new Float32Array(tri * 9);
  const normals = hasNormals ? new Float32Array(tri * 9) : null;
  const vs = v.view(), ns = vn.view(), cs = corners.view();
  // what the file refers to but does not hold stays at zero
  const copy = (from: Float32Array, at: number, to: Float32Array, k: number) => {
    if (at === NONE) return;
    for (let i = 0; i < 3; i++) to[k + i] = from[at * 3 + i] ?? 0;
  };
  for (let c = 0, k = 0; c < cs.length; c += 2, k += 3) {
    copy(vs, cs[c]!, positions, k);
    if (normals) copy(ns, cs[c + 1]!, normals, k);
    if (c % (6 * ALIVE_EVERY) === 0) alive?.();
  }
  return { positions, normals: normals ?? computeFlatNormals(positions), triangles: tri };
}
