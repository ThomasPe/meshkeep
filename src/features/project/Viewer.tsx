import { Camera, RefreshCw, RotateCcw } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import * as THREE from 'three';
import { OrbitControls } from 'three/examples/jsm/controls/OrbitControls.js';
import { Button } from '@/components/ui/button';
import { getBackend } from '@/lib/backend';
import { diag } from '@/lib/diag';
import { FileThumb } from '@/features/project/FileThumb';
import { useChooseThumbnail } from '@/features/project/useChooseThumbnail';
import { isAppError, type FileEntry, type Project } from '@/lib/types';
import { PREVIEWABLE } from '@/lib/mesh';
import { streamModel, WORKER_BOOT_MS, WORKER_SILENCE_MS, workerLost } from '@/lib/mesh/stream';
import { MeshError, srgbToLinear } from '@/lib/mesh/types';
import type { FileThumbListing } from '@/lib/thumbs/useFileThumb';
import { cn } from '@/lib/utils';
import MeshWorker from '@/workers/mesh-worker?worker';
import type { MeshWorkerMessage } from '@/lib/mesh/stream';

interface Props {
  project: Project;
  files: FileEntry[];
  offline: boolean;
  /** The model the page wants on screen; `null` (or a file that is gone) shows the first one. */
  selected: string | null;
  onSelect: (rel: string) => void;
  listing: FileThumbListing;
}

/** Three.js viewport for one model file, with the project's models as a strip of previews
 * under it. Loads bytes through the backend, parses in a worker, renders on demand. */
export function Viewer({ project, files, offline, selected, onSelect, listing }: Props) {
  const { t, i18n } = useTranslation();
  const projectId = project.id;
  const choose = useChooseThumbnail(project);
  const models = files.filter((f) => f.kind === 'model');
  // #53: the choice belongs to the page and is kept per project there, so a project that is
  // opened from the cache never shows the model of the one before it
  const current = selected && models.some((m) => m.rel_path === selected) ? selected : models[0]?.rel_path ?? '';
  const currentFile = models.find((m) => m.rel_path === current);
  const stripRef = useRef<HTMLDivElement>(null);
  const focusChosen = useRef(false);
  // keeps the chosen file in sight; the strip is scrolled by hand so the page never jumps
  useEffect(() => {
    const strip = stripRef.current;
    const el = strip?.querySelector<HTMLElement>('[aria-selected="true"]');
    if (!strip || !el) return;
    const left = el.offsetLeft, right = left + el.offsetWidth;
    if (left < strip.scrollLeft) strip.scrollLeft = left - 8;
    else if (right > strip.scrollLeft + strip.clientWidth) strip.scrollLeft = right - strip.clientWidth + 8;
    if (focusChosen.current) { focusChosen.current = false; el.focus({ preventScroll: true }); }
  }, [current, models.length]);
  // the mouse wheel moves a strip that does not fit, like in a picture gallery; at either end
  // (and whenever everything fits) the page scrolls as usual
  const overflowing = models.length > 1;
  useEffect(() => {
    const strip = stripRef.current;
    if (!strip) return;
    const onWheel = (e: WheelEvent) => {
      if (e.deltaX !== 0 || e.deltaY === 0 || e.ctrlKey) return;
      const before = strip.scrollLeft;
      strip.scrollLeft += e.deltaY;
      if (strip.scrollLeft !== before) e.preventDefault();
    };
    strip.addEventListener('wheel', onWheel, { passive: false });
    return () => strip.removeEventListener('wheel', onWheel);
  }, [overflowing]);
  const onStripKey = (e: React.KeyboardEvent<HTMLDivElement>) => {
    const i = models.findIndex((m) => m.rel_path === current);
    const to = e.key === 'ArrowRight' || e.key === 'ArrowDown' ? i + 1 : e.key === 'ArrowLeft' || e.key === 'ArrowUp' ? i - 1 : e.key === 'Home' ? 0 : e.key === 'End' ? models.length - 1 : null;
    if (to === null) return;
    e.preventDefault();
    const next = models[Math.max(0, Math.min(models.length - 1, to))];
    if (next && next.rel_path !== current) { focusChosen.current = true; onSelect(next.rel_path); }
  };
  const [status, setStatus] = useState<{ kind: 'idle' | 'loading' | 'ready' | 'error' | 'unsupported'; text?: string; triangles?: number; missing?: number; truncated?: boolean; percent?: number; detail?: string }>({ kind: 'idle' });
  const [attempt, setAttempt] = useState(0);
  const [slow, setSlow] = useState(false);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const sceneRef = useRef<{ renderer: THREE.WebGLRenderer; scene: THREE.Scene; camera: THREE.PerspectiveCamera; controls: OrbitControls; mesh: THREE.Mesh | null; frame: () => void; setGrid: (size: number) => void; capture: () => Promise<ArrayBuffer>; home: { target: THREE.Vector3; position: THREE.Vector3 }; dispose: () => void } | null>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    let renderer: THREE.WebGLRenderer;
    try {
      renderer = new THREE.WebGLRenderer({ canvas, antialias: true, alpha: true, powerPreference: 'high-performance' });
    } catch {
      setStatus({ kind: 'error', text: t('project.webglUnavailable') });
      return;
    }
    renderer.setPixelRatio(Math.min(devicePixelRatio, 2));
    renderer.setClearColor(0x000000, 0);
    const scene = new THREE.Scene();
    const camera = new THREE.PerspectiveCamera(40, 1, 0.1, 10000);
    camera.up.set(0, 0, 1);
    camera.position.set(120, -140, 100);
    const controls = new OrbitControls(camera, canvas);
    controls.enableDamping = true;
    scene.add(new THREE.HemisphereLight(0xffffff, 0x334155, 1.1));
    const key = new THREE.DirectionalLight(0xffffff, 1.4); key.position.set(100, 80, 160); scene.add(key);
    const fill = new THREE.DirectionalLight(0xffffff, 0.4); fill.position.set(-120, 40, -60); scene.add(fill);
    // the build plate: resized to the model and always directly under it
    let grid: THREE.GridHelper | null = null;
    const setGrid = (size: number) => {
      if (grid) { scene.remove(grid); grid.geometry.dispose(); (grid.material as THREE.Material).dispose(); }
      const step = size >= 1000 ? 50 : size >= 300 ? 20 : size >= 100 ? 10 : size >= 20 ? 5 : 1;
      grid = new THREE.GridHelper(size, Math.max(2, Math.round(size / step)), 0x9ca3af, 0xd1d5db);
      grid.rotation.x = Math.PI / 2; (grid.material as THREE.Material).transparent = true; (grid.material as THREE.Material).opacity = 0.35;
      scene.add(grid);
    };
    setGrid(400);
    let raf = 0;
    const frame = () => {
      const w = canvas.clientWidth, h = canvas.clientHeight;
      if (canvas.width !== w * renderer.getPixelRatio() || canvas.height !== h * renderer.getPixelRatio()) { renderer.setSize(w, h, false); camera.aspect = w / h; camera.updateProjectionMatrix(); }
      controls.update();
      renderer.render(scene, camera);
      // orientation readback for tests and debugging (no React re-render)
      canvas.dataset.triangles = String((sceneRef.current?.mesh?.geometry.drawRange.count ?? 0) / 3);
      canvas.dataset.azimuth = controls.getAzimuthalAngle().toFixed(3);
      canvas.dataset.distance = camera.position.distanceTo(controls.target).toFixed(1);
    };
    // Render on demand: while damping settles, keep animating; otherwise one frame per change.
    // `kick` only ever schedules a frame. Rendering synchronously from it recursed: frame ->
    // controls.update() -> 'change' -> kick -> frame ... until the stack overflowed, whenever a
    // model finished loading while the loop was idle (the camera had just been re-framed).
    let active = 0;
    const kick = () => { active = 30; if (!raf) raf = requestAnimationFrame(loop); };
    const loop = () => {
      // `raf` stays set while frame() runs, so a 'change' dispatched from controls.update()
      // cannot schedule a second loop
      try { frame(); } catch (err) { active = 0; raf = 0; diag('error', 'viewer', `render failed: ${err instanceof Error ? err.stack ?? err.message : String(err)}`); return; }
      if (active-- > 0) raf = requestAnimationFrame(loop); else raf = 0;
    };
    controls.addEventListener('change', kick);
    const ro = new ResizeObserver(kick); ro.observe(canvas);
    kick();
    // VIEW-4: the current view as a square PNG. The plate is hidden and the canvas rendered
    // at a square aspect (same vertical framing as on screen, sides cropped), read back in the
    // same task so no preserveDrawingBuffer is needed, then everything is put back.
    const capture = async (): Promise<ArrayBuffer> => {
      const size = 768;
      const w = canvas.clientWidth, h = canvas.clientHeight;
      const ratio = renderer.getPixelRatio();
      if (grid) grid.visible = false;
      renderer.setPixelRatio(1);
      renderer.setSize(size, size, false);
      camera.aspect = 1; camera.updateProjectionMatrix();
      renderer.render(scene, camera);
      const blob = await new Promise<Blob>((res, rej) => canvas.toBlob((b) => (b ? res(b) : rej(new Error('toBlob returned null'))), 'image/png'));
      if (grid) grid.visible = true;
      renderer.setPixelRatio(ratio);
      renderer.setSize(w, h, false);
      camera.aspect = w / h; camera.updateProjectionMatrix();
      kick();
      return blob.arrayBuffer();
    };
    const state = { renderer, scene, camera, controls, mesh: null as THREE.Mesh | null, frame: kick, setGrid, capture, home: { target: new THREE.Vector3(), position: new THREE.Vector3(120, -140, 100) }, dispose: () => {} };
    // Rapid project switches mount a new viewer each time; without forcing the context
    // loss the browser keeps the old WebGL contexts until GC and hits its limit (#53).
    state.dispose = () => {
      ro.disconnect(); cancelAnimationFrame(raf); raf = 0; controls.dispose();
      if (state.mesh) { scene.remove(state.mesh); state.mesh.geometry.dispose(); (state.mesh.material as THREE.Material).dispose(); state.mesh = null; }
      renderer.dispose(); renderer.forceContextLoss();
    };
    sceneRef.current = state;
    return () => { state.dispose(); sceneRef.current = null; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const shownProject = useRef(projectId);
  useEffect(() => {
    const s = sceneRef.current;
    if (!s) return;
    // Takes the model off the screen. Whatever will not be drawn must not leave the model
    // before it standing there under the new file's name (#126): a file without a parser, an
    // offline root, a failed load, another project. Within one project the old model stays
    // until the first triangles of the next arrive, which is what `begin` replaces.
    const clear = () => {
      if (!s.mesh) return;
      s.scene.remove(s.mesh); s.mesh.geometry.dispose(); (s.mesh.material as THREE.Material).dispose(); s.mesh = null;
      s.frame();
    };
    if (shownProject.current !== projectId) { shownProject.current = projectId; clear(); }
    const file = current ? models.find((m) => m.rel_path === current) : undefined;
    if (!file) {
      // nothing to show (no models, or the file is gone)
      clear();
      setStatus({ kind: 'idle' });
      return;
    }
    const ext = file.name.split('.').pop()?.toLowerCase() ?? '';
    if (!PREVIEWABLE.has(ext)) { clear(); setStatus({ kind: 'unsupported', text: t('project.unsupported', { ext: ext.toUpperCase() }) }); return; }
    if (offline) { clear(); setStatus({ kind: 'error', text: t('errors.root_offline') }); return; }
    let cancelled = false;
    let worker: Worker | null = null;
    const t0 = performance.now();
    const log = (level: 'info' | 'warn' | 'error', msg: string) => diag(level, 'viewer', `${file.name}: ${msg} (+${Math.round(performance.now() - t0)} ms)`);
    setSlow(false);
    const slowTimer = setTimeout(() => setSlow(true), 5000);
    setStatus({ kind: 'loading', text: t('project.loading', { name: file.name }) });
    log('info', `load start, ${file.size} bytes`);
    // Centres the model on the plate (x/y) with its lowest point on z = 0, sizes the plate to
    // it and frames the camera. `count` limits the scan to the triangles streamed so far.
    const frameTo = (geom: THREE.BufferGeometry, count?: number) => {
      const arr = geom.getAttribute('position').array as Float32Array;
      const n = Math.min(arr.length, (count ?? Infinity) * 9);
      if (n < 9) return;
      let minX = Infinity, minY = Infinity, minZ = Infinity, maxX = -Infinity, maxY = -Infinity, maxZ = -Infinity;
      for (let i = 0; i < n; i += 3) {
        const x = arr[i]!, y = arr[i + 1]!, z = arr[i + 2]!;
        if (x < minX) minX = x; if (x > maxX) maxX = x; if (y < minY) minY = y; if (y > maxY) maxY = y; if (z < minZ) minZ = z; if (z > maxZ) maxZ = z;
      }
      if (!Number.isFinite(minX + maxX + minY + maxY + minZ + maxZ)) return;
      const sx = maxX - minX, sy = maxY - minY, sz = maxZ - minZ;
      const radius = Math.max(0.5 * Math.hypot(sx, sy, sz), 0.001);
      if (s.mesh) s.mesh.position.set(-(minX + maxX) / 2, -(minY + maxY) / 2, -minZ);
      const footprint = Math.max(sx, sy, 10);
      s.setGrid(Math.ceil((footprint * 1.6) / 10) * 10);
      s.home.target.set(0, 0, sz / 2);
      s.home.position.set(radius * 1.6, -radius * 1.9, sz / 2 + radius * 1.3);
      s.controls.target.copy(s.home.target);
      s.camera.position.copy(s.home.position);
      s.camera.near = Math.max(radius / 100, 0.01); s.camera.far = radius * 50; s.camera.updateProjectionMatrix();
    };
    (async () => {
      const b = await getBackend();
      const buf = await b.readProjectFile(projectId, file.rel_path);
      if (cancelled) return;
      log('info', `read ${buf.byteLength} bytes`);
      setStatus({ kind: 'loading', text: t('project.parsing', { name: file.name }) });
      // VIEW-1: the worker streams slices; geometry is pre-sized from 'begin' and the draw
      // range grows per slice, so big files appear progressively instead of after a freeze.
      // A watchdog catches a worker that says nothing, so the viewer never stays on "reading"
      // forever. One that never started (blocked script) leaves the main thread to parse; one
      // that started and died over the file is an error with a retry. A large file is neither:
      // the worker says `alive` while it parses.
      let missing = 0;
      let truncated = false;
      await new Promise<void>((res, rej) => {
        let geom: THREE.BufferGeometry | null = null;
        let pos: THREE.BufferAttribute | null = null;
        let nrm: THREE.BufferAttribute | null = null;
        let col: THREE.BufferAttribute | null = null;
        let total = 0, done = 0, framed = false;
        let watchdog: ReturnType<typeof setTimeout> | null = null;
        let settled = false;
        let booted = false;
        const handle = (m: MeshWorkerMessage) => {
          if (cancelled || settled) return;
          try { apply(m); } catch (err) {
            settled = true;
            if (watchdog) clearTimeout(watchdog);
            worker?.terminate(); worker = null;
            log('error', `${m.type} failed: ${err instanceof Error ? err.stack ?? err.message : String(err)}`);
            rej(err instanceof Error ? err : new Error(String(err)));
          }
        };
        const apply = (m: MeshWorkerMessage) => {
          if (m.type === 'ready') { booted = true; log('info', 'worker ready'); return; }
          if (m.type === 'alive') return;
          if (m.type === 'begin') {
            log('info', `begin, ${m.triangles} triangles`);
            total = m.triangles;
            if (s.mesh) { s.scene.remove(s.mesh); s.mesh.geometry.dispose(); (s.mesh.material as THREE.Material).dispose(); s.mesh = null; }
            geom = new THREE.BufferGeometry();
            pos = new THREE.BufferAttribute(new Float32Array(total * 9), 3);
            nrm = new THREE.BufferAttribute(new Float32Array(total * 9), 3);
            pos.setUsage(THREE.DynamicDrawUsage); nrm.setUsage(THREE.DynamicDrawUsage);
            geom.setAttribute('position', pos); geom.setAttribute('normal', nrm);
            geom.setDrawRange(0, 0);
            const mesh = new THREE.Mesh(geom, new THREE.MeshStandardMaterial({ color: 0x0f8b8d, roughness: 0.55, metalness: 0.05, side: THREE.DoubleSide }));
            s.scene.add(mesh);
            s.mesh = mesh;
          } else if (m.type === 'chunk' && geom && pos && nrm) {
            (pos.array as Float32Array).set(m.positions, m.offset * 9);
            (nrm.array as Float32Array).set(m.normals, m.offset * 9);
            pos.addUpdateRange(m.offset * 9, m.triangles * 9); nrm.addUpdateRange(m.offset * 9, m.triangles * 9);
            pos.needsUpdate = true; nrm.needsUpdate = true;
            if (m.colors && s.mesh) {
              // the file carries colours: switch the material to per-vertex colour on first sight
              if (!col) {
                col = new THREE.BufferAttribute(new Float32Array(total * 9).fill(1), 3);
                col.setUsage(THREE.DynamicDrawUsage);
                geom.setAttribute('color', col);
                const mat = s.mesh.material as THREE.MeshStandardMaterial;
                mat.vertexColors = true; mat.color.set(0xffffff); mat.needsUpdate = true;
              }
              (col.array as Float32Array).set(srgbToLinear(m.colors), m.offset * 9);
              col.addUpdateRange(m.offset * 9, m.triangles * 9);
              col.needsUpdate = true;
            }
            done = m.offset + m.triangles;
            geom.setDrawRange(0, done * 3);
            if (!framed) { frameTo(geom, done); framed = true; }
            s.frame();
            if (total > 0) setStatus({ kind: 'loading', text: t('project.loadingProgress', { name: file.name, percent: Math.round((done / total) * 100) }), percent: done / total });
          } else if (m.type === 'done') {
            settled = true;
            if (watchdog) clearTimeout(watchdog);
            worker?.terminate(); worker = null;
            if (geom) frameTo(geom);
            s.frame();
            log('info', `done, ${m.triangles} triangles, parse ${Math.round(m.parseMs)} ms`);
            missing = m.missing ?? 0;
            truncated = !!m.truncated;
            if (missing > 0) log('warn', `the file is cut short: ${missing} of ${m.triangles + missing} triangles are missing`);
            else if (truncated) log('warn', 'the file ends early; how much is missing cannot be told');
            res();
          } else if (m.type === 'error') {
            settled = true;
            if (watchdog) clearTimeout(watchdog);
            worker?.terminate(); worker = null;
            log('error', `parse failed: ${m.error}`);
            rej(m.code ? new MeshError(m.code, m.error) : new Error(m.error));
          }
        };
        const mainThread = (reason: string) => {
          worker?.terminate(); worker = null;
          log('warn', `mesh worker unavailable (${reason}); parsing on the main thread`);
          setStatus((st) => ({ ...st, detail: t('project.workerFallback') }));
          // what the worker would have said, said here: colours, a file cut short and the
          // code of a refusal arrive the same way on both paths
          streamModel(buf, ext, handle);
        };
        const gone = (why: string) => {
          if (settled || cancelled) return;
          if (!booted) { mainThread(why); return; }
          settled = true;
          if (watchdog) clearTimeout(watchdog);
          worker?.terminate(); worker = null;
          rej(workerLost(why));
        };
        const arm = () => {
          if (watchdog) clearTimeout(watchdog);
          const wait = booted ? WORKER_SILENCE_MS : WORKER_BOOT_MS;
          watchdog = setTimeout(() => gone(`no answer within ${wait / 1000} s`), wait);
        };
        let w: Worker;
        try { w = new MeshWorker(); } catch (err) { mainThread(err instanceof Error ? err.message : String(err)); return; }
        worker = w;
        w.onmessage = (e: MessageEvent<MeshWorkerMessage>) => { handle(e.data); arm(); };
        w.onerror = (e) => { log('error', `worker error: ${e.message}`); gone(e.message || 'worker error'); };
        // the buffer is copied, not transferred: the main-thread fallback may still need it
        w.postMessage({ buffer: buf, ext });
        arm();
      });
      if (cancelled) return;
      clearTimeout(slowTimer); setSlow(false);
      setStatus({ kind: 'ready', triangles: s.mesh ? (s.mesh.geometry.drawRange.count / 3) : 0, missing, truncated });
    })().catch((e) => {
      const msg = isAppError(e) ? e.message : e instanceof Error ? e.message : String(e);
      log('error', `failed: ${msg}`);
      // a file that is no model is said in the user's language, and so is what the backend
      // has a code for; anything else is framed, as everywhere. The English reason is in the log.
      const text = e instanceof MeshError ? t(`project.meshError.${e.code}`)
        : isAppError(e) && i18n.exists(`errors.${e.code}`) ? t(`errors.${e.code}`, { message: msg })
        : t('errors.generic', { message: msg });
      if (!cancelled) { clearTimeout(slowTimer); setSlow(false); clear(); setStatus({ kind: 'error', text }); }
    });
    return () => { cancelled = true; clearTimeout(slowTimer); worker?.terminate(); };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [current, projectId, offline, attempt]);

  const reset = () => { const s = sceneRef.current; if (!s?.mesh) return; s.controls.target.copy(s.home.target); s.camera.position.copy(s.home.position); s.frame(); };
  const [capturing, setCapturing] = useState(false);
  const captureAsThumbnail = async () => {
    const s = sceneRef.current;
    if (!s?.mesh || capturing) return;
    setCapturing(true);
    try { await choose.useView(await s.capture()); } finally { setCapturing(false); }
  };

  return (
    <div className="grid min-w-0 content-start gap-3">
    {/* with several models the strip below stays in the window, so the viewport gives up its height */}
    <div className={cn('relative overflow-hidden rounded-2xl bg-background shadow-[inset_0_0_0_1px_var(--border)]', models.length > 1 ? 'h-[clamp(320px,calc(100vh-440px),1000px)]' : 'h-[clamp(440px,calc(100vh-330px),1000px)]')} data-testid="viewer">
      <canvas ref={canvasRef} className="block size-full touch-none" data-file={current || undefined} />
      {models.length === 0 && <div className="absolute inset-0 grid place-items-center text-sm font-semibold text-muted-foreground">{t('project.noModels')}</div>}
      {status.kind !== 'ready' && status.kind !== 'idle' && models.length > 0 && (
        <div className={status.kind === 'loading' && status.percent !== undefined ? 'pointer-events-none absolute inset-x-6 top-3 grid gap-1 text-xs font-semibold text-muted-foreground' : 'pointer-events-none absolute inset-x-6 top-1/2 -translate-y-1/2 text-center text-sm font-semibold text-muted-foreground'} data-testid="viewer-status" data-progress={status.percent !== undefined ? Math.round(status.percent * 100) : undefined}>
          <span className="truncate">{status.text}</span>
          {status.percent !== undefined && <span className="h-1 w-full overflow-hidden rounded-full bg-secondary"><span className="block h-full bg-primary transition-[width]" style={{ width: `${Math.round(status.percent * 100)}%` }} /></span>}
          {status.detail && <span className="text-xs font-medium text-warning">{status.detail}</span>}
          {(slow || status.kind === 'error') && <span className="pointer-events-auto mt-1 inline-flex justify-center"><Button size="sm" variant="outline" onClick={() => setAttempt((a) => a + 1)} data-testid="viewer-retry"><RefreshCw />{t('project.retry')}</Button></span>}
        </div>
      )}
      <div className="absolute left-3 right-3 bottom-3 flex items-center gap-3 text-xs font-semibold text-muted-foreground">
        {currentFile && <span className="max-w-[min(260px,60%)] truncate rounded-full bg-card px-3 py-1 shadow-card" title={currentFile.rel_path} data-testid="viewer-file">{currentFile.name}</span>}
        {status.kind === 'ready' && <span data-testid="viewer-triangles">{t('project.triangles', { count: status.triangles ?? 0 })}</span>}
        {status.kind === 'ready' && (!!status.missing || status.truncated) && <span className="truncate text-warning" title={t(status.missing ? 'project.incompleteHint' : 'project.truncatedHint')} data-testid="viewer-incomplete">{status.missing ? t('project.incomplete', { count: status.missing }) : t('project.truncated')}</span>}
        <span className="ml-auto hidden sm:inline">{t('project.viewerHint')}</span>
        <Button size="icon-sm" variant="outline" onClick={() => void captureAsThumbnail()} disabled={status.kind !== 'ready' || offline || capturing} title={t('project.setViewThumbnail')} aria-label={t('project.setViewThumbnail')} data-testid="viewer-set-thumbnail"><Camera /></Button>
        <Button size="icon-sm" variant="outline" onClick={reset} title={t('project.resetView')} aria-label={t('project.resetView')}><RotateCcw /></Button>
      </div>
    </div>
    {/* VIEW-8: the models of the project as a strip of previews; arrow keys walk through it */}
    {models.length > 1 && (
      <div ref={stripRef} role="listbox" aria-orientation="horizontal" aria-label={t('project.modelStrip')} onKeyDown={onStripKey} className="relative flex gap-1.5 overflow-x-auto pb-2 [scrollbar-width:thin]" data-testid="viewer-models">
        {models.map((m) => {
          const chosen = m.rel_path === current;
          return (
            <button key={m.rel_path} type="button" role="option" aria-selected={chosen} tabIndex={chosen ? 0 : -1} title={m.rel_path} onClick={() => onSelect(m.rel_path)} data-testid="viewer-model" data-file={m.rel_path}
              className={cn('grid w-[92px] shrink-0 gap-1 rounded-xl p-1 text-left outline-none ring-ring transition-colors hover:bg-secondary focus-visible:ring-2', chosen && 'bg-secondary')}>
              <FileThumb projectId={projectId} file={m} listing={listing} offline={offline} className={cn('aspect-square w-full overflow-hidden rounded-lg', chosen ? 'shadow-[inset_0_0_0_2px_var(--primary)]' : 'shadow-[inset_0_0_0_1px_var(--border)]')} />
              <span className={cn('truncate px-0.5 text-[11px] font-semibold', chosen ? 'text-foreground' : 'text-muted-foreground')}>{m.name}</span>
            </button>
          );
        })}
      </div>
    )}
    </div>
  );
}
