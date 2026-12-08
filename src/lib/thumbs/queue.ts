// Background thumbnail pipeline (VIEW-3). The engine decides *what* needs a preview
// (`thumbQueue`), this module decides *how*: embedded 3MF previews are extracted by the
// engine, images are cover-fitted, models are parsed and rendered in a worker (or on the
// main thread where workers have no WebGL). Results are written back through
// `storeThumbnail`; failures are recorded so the same file is not retried until it changes.
import { create } from 'zustand';
import { getBackend } from '@/lib/backend';
import { extOf } from '@/lib/mesh';
import { collectMesh, type MeshWorkerMessage } from '@/lib/mesh/stream';
import { forgetThumbnail } from '@/lib/thumbs/useThumbnail';
import type { ThumbJob } from '@/lib/types';
import ThumbWorker from '@/workers/thumb-worker?worker';
import MeshWorker from '@/workers/mesh-worker?worker';
import type { ThumbWorkerResponse } from '@/workers/thumb-worker';

/** Where "use this view as preview" saves its picture inside a project (engine `VIEW_PREVIEW_REL`). */
export const VIEW_PREVIEW_REL = '.meshkeep/preview.png';
/** The cover picture downloaded from the model page (engine `PAGE_COVER_STEM`). */
export const isPageCover = (rel: string | null | undefined) => !!rel && /^\.meshkeep\/cover\.(jpg|png|webp)$/.test(rel);

export interface ThumbState {
  running: boolean;
  pending: number;
  done: number;
  failed: number;
  /** Rendering is impossible in this environment (no WebGL anywhere); images still work. */
  unavailable: string | null;
  /** Keys produced in this session, so cards update before the list refetches. */
  fresh: Record<string, string>;
  /** How many pictures were stored per project in this session. A project keeps its key when
   * its source file changes, so the count is what tells a card to read the picture again. */
  rev: Record<string, number>;
}
export const useThumbs = create<ThumbState>(() => ({ running: false, pending: 0, done: 0, failed: 0, unavailable: null, fresh: {}, rev: {} }));

type Mode = 'worker' | 'main' | 'none';
let mode: Mode | null = null;
let worker: Worker | null = null;
let nextId = 1;
const waiting = new Map<number, { res: (png: ArrayBuffer) => void; rej: (e: Error) => void }>();
let mainRenderer: import('@/lib/thumbs/render').ThumbRenderer | null = null;
let mainCanvas: HTMLCanvasElement | null = null;
let loopRunning = false;
let rerun = false;
let onStored: ((projectId: string, key: string) => void) | null = null;

function ensureWorker(): Worker {
  if (!worker) {
    worker = new ThumbWorker();
    worker.onmessage = (e: MessageEvent<ThumbWorkerResponse>) => {
      const m = e.data;
      if (m.type !== 'done') return;
      const w = waiting.get(m.id);
      if (!w) return;
      waiting.delete(m.id);
      if (m.ok) w.res(m.png); else w.rej(Object.assign(new Error(m.error), { fatal: m.fatal }));
    };
    worker.onerror = (e) => { for (const w of waiting.values()) w.rej(new Error(e.message)); waiting.clear(); };
  }
  return worker;
}

/** Decides once where rendering happens: worker (OffscreenCanvas + WebGL), main thread, or nowhere. */
async function detectMode(): Promise<Mode> {
  if (mode) return mode;
  if (typeof OffscreenCanvas !== 'undefined' && typeof Worker !== 'undefined') {
    const w = ensureWorker();
    const ok = await new Promise<boolean>((res) => {
      const t = setTimeout(() => res(false), 8000);
      const on = (e: MessageEvent<ThumbWorkerResponse>) => { if (e.data.type === 'probe') { clearTimeout(t); w.removeEventListener('message', on); res(e.data.ok); } };
      w.addEventListener('message', on);
      w.postMessage({ type: 'probe' });
    });
    if (ok) return (mode = 'worker');
  }
  try {
    const { ThumbRenderer, THUMB_SIZE } = await import('@/lib/thumbs/render');
    mainCanvas = document.createElement('canvas');
    mainCanvas.width = THUMB_SIZE; mainCanvas.height = THUMB_SIZE;
    mainRenderer = new ThumbRenderer(mainCanvas);
    return (mode = 'main');
  } catch (e) {
    useThumbs.setState({ unavailable: e instanceof Error ? e.message : String(e) });
    return (mode = 'none');
  }
}

/** The whole mesh of one file, parsed in the mesh worker. The worker speaks in slices
 * (`ready`, `begin`, `chunk`..., `done`), which `collectMesh` puts together (#123). */
function parseInWorker(buffer: ArrayBuffer, ext: string): Promise<import('@/lib/mesh').ParsedMesh> {
  return new Promise((res, rej) => {
    const w = new MeshWorker();
    const collect = collectMesh();
    w.onmessage = (e: MessageEvent<MeshWorkerMessage>) => {
      try {
        const mesh = collect(e.data);
        if (mesh) { w.terminate(); res(mesh); }
      } catch (err) {
        w.terminate();
        rej(err instanceof Error ? err : new Error(String(err)));
      }
    };
    w.onerror = (e) => { w.terminate(); rej(e.error ?? new Error(e.message)); };
    w.postMessage({ buffer, ext }, [buffer]);
  });
}

/** One rendering at a time, whoever asks (the project queue or a file tile): a model is
 * held in memory several times over while it is parsed and drawn. */
let lane: Promise<unknown> = Promise.resolve();
export function exclusive<T>(job: () => Promise<T>): Promise<T> {
  const run = lane.then(job, job);
  lane = run.catch(() => undefined);
  return run;
}

/** True when the error means "no rendering in this environment", not "this file is broken". */
export const renderingGone = (e: unknown) => !!(e as { fatal?: boolean } | null)?.fatal || mode === 'none';

export async function renderModel(buffer: ArrayBuffer, ext: string): Promise<ArrayBuffer> {
  const m = await detectMode();
  if (m === 'worker') {
    const id = nextId++;
    return new Promise((res, rej) => { waiting.set(id, { res, rej }); ensureWorker().postMessage({ type: 'render', id, buffer, ext }, [buffer]); });
  }
  if (m === 'main' && mainRenderer) {
    const parsed = await parseInWorker(buffer, ext);
    return mainRenderer.render(parsed);
  }
  throw new Error(useThumbs.getState().unavailable ?? 'rendering unavailable');
}

async function renderImage(buffer: ArrayBuffer): Promise<ArrayBuffer> {
  const m = await detectMode();
  if (m === 'worker') {
    const id = nextId++;
    return new Promise((res, rej) => { waiting.set(id, { res, rej }); ensureWorker().postMessage({ type: 'image', id, buffer }, [buffer]); });
  }
  const { imageToThumb } = await import('@/lib/thumbs/render');
  mainCanvas ??= document.createElement('canvas');
  return imageToThumb(buffer, mainCanvas);
}

/** Renders one job and stores the picture. `false` when the engine turned the result away. */
async function runJob(job: ThumbJob): Promise<boolean> {
  const b = await getBackend();
  let source = job.source;
  if (source === 'embedded') {
    try {
      const key = await b.storeEmbeddedThumbnail(job.project_id);
      stored(job.project_id, key);
      return true;
    } catch {
      source = 'render'; // broken/missing preview entry: render the geometry instead
    }
  }
  if (source === 'render' && useThumbs.getState().unavailable) throw Object.assign(new Error(useThumbs.getState().unavailable!), { fatal: true });
  const bytes = await b.readProjectFile(job.project_id, job.rel_path);
  const png = source === 'image' ? await renderImage(bytes) : await renderModel(bytes, extOf(job.rel_path));
  // The job says which state of the file the picture is of. Changed since (overwritten while
  // this ran, and a rescan saw it): the engine stores nothing and hands the project out
  // again, with the file as it is now (#124).
  const key = await b.storeThumbnail(job, png);
  if (key === null) return false;
  stored(job.project_id, key);
  return true;
}

function stored(projectId: string, key: string) {
  // The key names the project and its source file, not the picture: after the file changed,
  // the new picture is stored under the key the old one is cached under (#124).
  forgetThumbnail(key);
  useThumbs.setState((s) => ({ fresh: { ...s.fresh, [projectId]: key }, rev: { ...s.rev, [projectId]: (s.rev[projectId] ?? 0) + 1 } }));
  onStored?.(projectId, key);
}

async function refreshStats() {
  try {
    const b = await getBackend();
    const s = await b.thumbStats();
    useThumbs.setState({ pending: s.pending, done: s.done, failed: s.failed });
  } catch { /* ignore */ }
}

/** Drains the engine's queue. Safe to call often: a run in progress is told to loop again. */
export async function kickThumbQueue(): Promise<void> {
  if (loopRunning) { rerun = true; return; }
  loopRunning = true;
  useThumbs.setState({ running: true });
  try {
    const b = await getBackend();
    for (;;) {
      rerun = false;
      await refreshStats();
      let jobs = await b.thumbQueue(24);
      // Without WebGL anywhere, model jobs are not failures of the file: leave them pending
      // (they render once a GPU/driver is back) and only process images and embedded previews.
      if (useThumbs.getState().unavailable) jobs = jobs.filter((j) => j.source !== 'render');
      if (jobs.length === 0) { if (!rerun) break; continue; }
      let progressed = false;
      for (const job of jobs) {
        try {
          if (await exclusive(() => runJob(job))) progressed = true;
        } catch (e) {
          const msg = e instanceof Error ? e.message : String(e);
          const fatal = (e as { fatal?: boolean }).fatal || mode === 'none';
          if (fatal) { useThumbs.setState({ unavailable: msg }); if (job.source !== 'image') continue; }
          // not recorded for a file that changed meanwhile (half a copy fails, the whole file may not)
          try { if (await b.thumbnailFailed(job, msg)) progressed = true; } catch { /* project may be gone */ }
        }
      }
      await refreshStats();
      // nothing moved: do not spin on the same jobs. A result that was turned away moved
      // nothing either; the rescan that outdated it has asked for another round (`rerun`).
      if (!progressed && !rerun) break;
    }
  } finally {
    loopRunning = false;
    useThumbs.setState({ running: false });
  }
}

/** Called once from the app shell: wires the "a thumbnail landed" callback and starts draining. */
export function startThumbnails(cb: (projectId: string, key: string) => void) {
  onStored = cb;
  void kickThumbQueue();
}
