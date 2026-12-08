// What the mesh worker says while it parses one model file, and the two ends of it: the
// worker turns a file into messages (`streamModel`), a caller that wants the whole mesh puts
// them back together (`collectMesh`). Both live here, without a worker around them, so a
// test can run one against the other: the thumbnail fallback on the main thread once waited
// for a reply this protocol never sends, and every model failed there (#123).
import { parseModel } from '@/lib/mesh';
import { parseStlProgressive } from '@/lib/mesh/stl';
import type { ParsedMesh } from '@/lib/mesh/types';

/**
 * `ready` once when the worker script runs, then per file
 * `begin` -> `chunk`* -> `done`, or `error`.
 */
export type MeshWorkerMessage =
  | { type: 'ready' }
  | { type: 'begin'; triangles: number }
  | { type: 'chunk'; offset: number; triangles: number; positions: Float32Array; normals: Float32Array; colors?: Float32Array }
  | { type: 'done'; triangles: number; parseMs: number }
  | { type: 'error'; error: string };

/** Parses one file and reports it through `post`. Binary STL comes in slices, so a viewer can
 * draw while the rest is read (VIEW-1); other formats arrive as one slice. Never throws. */
export function streamModel(buffer: ArrayBuffer, ext: string, post: (m: MeshWorkerMessage, transfer: Transferable[]) => void): void {
  const t0 = performance.now();
  try {
    let triangles = 0;
    if (ext.toLowerCase() === 'stl') {
      let begun = false;
      triangles = parseStlProgressive(buffer, (c, total) => {
        if (!begun) { post({ type: 'begin', triangles: total }, []); begun = true; }
        post({ type: 'chunk', offset: c.offset, triangles: c.triangles, positions: c.positions, normals: c.normals }, [c.positions.buffer, c.normals.buffer]);
      });
    } else {
      const m = parseModel(buffer, ext);
      triangles = m.triangles;
      post({ type: 'begin', triangles }, []);
      post({ type: 'chunk', offset: 0, triangles, positions: m.positions, normals: m.normals, colors: m.colors }, [m.positions.buffer, m.normals.buffer, ...(m.colors ? [m.colors.buffer] : [])]);
    }
    post({ type: 'done', triangles, parseMs: performance.now() - t0 }, []);
  } catch (err) {
    post({ type: 'error', error: err instanceof Error ? err.message : String(err) }, []);
  }
}

/**
 * Collects the messages of one file into a mesh. Feed it every message: it answers `null`
 * until `done`, then the mesh; an `error` message is thrown.
 */
export function collectMesh(): (m: MeshWorkerMessage) => ParsedMesh | null {
  let positions: Float32Array | null = null;
  let normals: Float32Array | null = null;
  let colors: Float32Array | null = null;
  let total = 0;
  return (m) => {
    switch (m.type) {
      case 'ready':
        return null;
      case 'begin':
        total = m.triangles;
        positions = new Float32Array(total * 9);
        normals = new Float32Array(total * 9);
        colors = null;
        return null;
      case 'chunk':
        if (!positions || !normals) throw new Error('mesh worker sent a slice before it said how many triangles follow');
        positions.set(m.positions, m.offset * 9);
        normals.set(m.normals, m.offset * 9);
        if (m.colors) {
          // slices without colours of their own stay white, as in the viewer
          colors ??= new Float32Array(total * 9).fill(1);
          colors.set(m.colors, m.offset * 9);
        }
        return null;
      case 'done':
        if (!positions || !normals) throw new Error('mesh worker finished without a mesh');
        return { positions, normals, triangles: total, ...(colors ? { colors } : {}) };
      case 'error':
        throw new Error(m.error);
    }
  };
}
