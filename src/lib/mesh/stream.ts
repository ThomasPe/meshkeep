// What the mesh worker says while it parses one model file, and the two ends of it: the
// worker turns a file into messages (`streamModel`), a caller that wants the whole mesh puts
// them back together (`collectMesh`). Both live here, without a worker around them, so a
// test can run one against the other: the thumbnail fallback on the main thread once waited
// for a reply this protocol never sends, and every model failed there (#123).
import { parseModel } from '@/lib/mesh';
import { parseStlProgressive } from '@/lib/mesh/stl';
import { MeshError, type MeshErrorCode, type ParsedMesh } from '@/lib/mesh/types';

/**
 * `ready` once when the worker script runs, then per file
 * `begin` -> `chunk`* -> `done`, or `error`. `missing` counts the triangles a file cut short
 * announces but does not hold, `truncated` says it ends early by an amount nobody can tell;
 * `code` names an error the window has words for.
 */
export type MeshWorkerMessage =
  | { type: 'ready' }
  | { type: 'begin'; triangles: number }
  | { type: 'chunk'; offset: number; triangles: number; positions: Float32Array; normals: Float32Array; colors?: Float32Array }
  | { type: 'done'; triangles: number; parseMs: number; missing?: number; truncated?: true }
  | { type: 'error'; error: string; code?: MeshErrorCode };

/** Parses one file and reports it through `post`. Binary STL comes in slices, so a viewer can
 * draw while the rest is read (VIEW-1); other formats arrive as one slice. Never throws. */
export function streamModel(buffer: ArrayBuffer, ext: string, post: (m: MeshWorkerMessage, transfer: Transferable[]) => void): void {
  const t0 = performance.now();
  try {
    let triangles = 0;
    let missing = 0;
    let truncated = false;
    if (ext.toLowerCase() === 'stl') {
      let begun = false;
      triangles = parseStlProgressive(buffer, (c, total, absent, early) => {
        missing = absent;
        truncated = early;
        if (!begun) { post({ type: 'begin', triangles: total }, []); begun = true; }
        post({ type: 'chunk', offset: c.offset, triangles: c.triangles, positions: c.positions, normals: c.normals }, [c.positions.buffer, c.normals.buffer]);
      });
    } else {
      const m = parseModel(buffer, ext);
      triangles = m.triangles;
      missing = m.missing ?? 0;
      truncated = !!m.truncated;
      post({ type: 'begin', triangles }, []);
      post({ type: 'chunk', offset: 0, triangles, positions: m.positions, normals: m.normals, colors: m.colors }, [m.positions.buffer, m.normals.buffer, ...(m.colors ? [m.colors.buffer] : [])]);
    }
    post({ type: 'done', triangles, parseMs: performance.now() - t0, ...(missing > 0 ? { missing } : {}), ...(truncated ? { truncated: true as const } : {}) }, []);
  } catch (err) {
    post({ type: 'error', error: err instanceof Error ? err.message : String(err), ...(err instanceof MeshError ? { code: err.code } : {}) }, []);
  }
}

/** How long the worker script may take to say `ready`, and how long it may stay silent after. */
export const WORKER_BOOT_MS = 4_000;
export const WORKER_SILENCE_MS = 30_000;

/**
 * The whole mesh of one file, parsed in a mesh worker (`spawn` makes it). A worker that never
 * boots, fails or stops answering is given up on and the file is parsed here instead, as the
 * viewer does: the promise always settles. Thumbnails are rendered one at a time, so one
 * that waited forever held up every picture after it until the app was restarted.
 *
 * The buffer is copied to the worker, not handed over: the fallback may still need it.
 */
export function parseViaWorker(spawn: () => Worker, buffer: ArrayBuffer, ext: string): Promise<ParsedMesh> {
  return new Promise((res, rej) => {
    let worker: Worker | null = null;
    let watchdog: ReturnType<typeof setTimeout> | undefined;
    let settled = false;
    let booted = false;
    const end = () => { settled = true; clearTimeout(watchdog); worker?.terminate(); worker = null; };
    const fail = (err: unknown) => { end(); rej(err instanceof Error ? err : new Error(String(err))); };
    const here = () => {
      if (settled) return;
      end();
      try { res(parseModel(buffer, ext)); } catch (err) { rej(err instanceof Error ? err : new Error(String(err))); }
    };
    const arm = () => { clearTimeout(watchdog); watchdog = setTimeout(here, booted ? WORKER_SILENCE_MS : WORKER_BOOT_MS); };
    const collect = collectMesh();
    try { worker = spawn(); } catch { here(); return; }
    worker.onmessage = (e: MessageEvent<MeshWorkerMessage>) => {
      if (settled) return;
      booted = true;
      try {
        const mesh = collect(e.data);
        if (mesh) { end(); res(mesh); } else arm();
      } catch (err) { fail(err); }
    };
    worker.onerror = () => here();
    worker.postMessage({ buffer, ext });
    arm();
  });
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
        return { positions, normals, triangles: total, ...(colors ? { colors } : {}), ...(m.missing ? { missing: m.missing } : {}), ...(m.truncated ? { truncated: true as const } : {}) };
      case 'error':
        throw m.code ? new MeshError(m.code, m.error) : new Error(m.error);
    }
  };
}
