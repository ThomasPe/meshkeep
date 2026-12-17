// In-memory backend for browser mode (vite dev / Playwright UI tests). Same contract as
// the Tauri commands, including error codes, so UI tests exercise real flows.
import type { Backend, Unlisten } from './index';
import { generate3mf, generateObj, generateStl } from '@/lib/mesh/generate';
import { showcaseLanguage, showcaseProjects, showcaseStl } from './showcase';
import type { AppError, Collection, FacetCount, FileEntry, FileKind, FileThumb, ThumbLocation, FolderNode, ImportItem, ImportProgress, InboxFile, LibraryChanged, LibraryRoot, ListQuery, Project, ProjectSummary, ScanProgress, SidecarStamp, SmartCollection, TagCount, ThumbJob, UpdateMetadata, HashProgress, AiProviderKind, AiSettings, AiSettingsView, MetadataSuggestion, Hints, CreatorSuggestion, EnrichProgress, McpAuditEntry, McpSettings, ConventionDeviation, PackProgress, PackReport, ImportReport, StartupNotice } from '@/lib/types';

const kindOf = (name: string): FileKind => {
  const ext = name.split('.').pop()?.toLowerCase() ?? '';
  if (['stl', 'obj', '3mf', 'ply'].includes(ext)) return 'model';
  if (['png', 'jpg', 'jpeg', 'webp'].includes(ext)) return 'image';
  if (['pdf', 'txt', 'md', 'scad'].includes(ext)) return 'document';
  if (['zip', '7z', 'rar'].includes(ext)) return 'attachment';
  return 'other';
};
const f = (name: string, size: number, daysAgo = 10): FileEntry => ({ rel_path: name, name, kind: kindOf(name), size, modified: new Date(Date.now() - daysAgo * 864e5).toISOString(), slicer: name.endsWith('.3mf') && /plate|tower/.test(name) ? 'PrusaSlicer' : null, embedded_thumbnail: false });
const MB = 1024 * 1024;

type MockProject = Project & { has_sidecar: boolean; thumbKey?: string | null };
const err = (code: AppError['code'], message: string): AppError => ({ code, message });

function mk(root_id: string, rel_path: string, title: string, o: Partial<MockProject> & { files: FileEntry[]; daysAgo?: number }): MockProject {
  const files = o.files;
  const modified = new Date(Date.now() - (o.daysAgo ?? 7) * 864e5).toISOString();
  const has = o.has_sidecar ?? true;
  return {
    id: `${root_id}:${rel_path}`,
    root_id,
    rel_path,
    title,
    creator: o.creator ?? null,
    license: o.license ?? null,
    source_url: o.source_url ?? null,
    description: o.description ?? null,
    tags: o.tags ?? [],
    material: o.material ?? null,
    supports_required: o.supports_required ?? null,
    notes: o.notes ?? null,
    thumbnail: null,
    files,
    total_bytes: files.reduce((a, x) => a + x.size, 0),
    model_count: files.filter((x) => x.kind === 'model').length,
    modified,
    sidecar: has ? { state: 'ok' } : { state: 'missing' },
    sidecar_stamp: has ? { mtime_unix_nanos: String(Date.now() * 1e6), size: 200 } : null,
    warnings: o.warnings ?? [],
    offline: o.offline ?? false,
    has_sidecar: has,
    favorite: o.favorite ?? false,
    added: new Date(Date.now() - ((o.daysAgo ?? 7) + 30) * 864e5).toISOString(),
    thumb: null,
    slicer: files.find((x) => x.slicer)?.slicer ?? null,
    packed: o.packed ?? null,
  };
}

/** Mirrors the engine's thumbnail source choice (thumbs.rs). */
function thumbSourceOf(p: MockProject): ThumbJob | null {
  const job = (file: FileEntry, source: ThumbJob['source']): ThumbJob => ({ project_id: p.id, rel_path: file.rel_path, source, size: file.size, modified: file.modified });
  const chosen = p.thumbnail ? p.files.find((x) => x.rel_path === p.thumbnail && x.kind === 'image') : null;
  if (chosen) return job(chosen, 'image');
  const renderable = p.files.filter((x) => x.kind === 'model' && /\.(stl|obj|3mf)$/i.test(x.name)).sort((a, b) => b.size - a.size)[0];
  if (renderable) return job(renderable, 'render');
  const img = p.files.find((x) => x.kind === 'image');
  return img ? job(img, 'image') : null;
}

/** As the engine: a result counts only for the file state its job was handed out for (#124). */
function jobIsCurrent(p: MockProject, job: ThumbJob): boolean {
  const now = thumbSourceOf(p);
  return !!now && now.rel_path === job.rel_path && now.size === job.size && now.modified === job.modified;
}

async function generateImage(seed: number, width = 256, height = 192): Promise<ArrayBuffer> {
  const c = document.createElement('canvas');
  c.width = width; c.height = height;
  const ctx = c.getContext('2d')!;
  const g = ctx.createLinearGradient(0, 0, width, height);
  g.addColorStop(0, `hsl(${(seed * 47) % 360} 60% 70%)`);
  g.addColorStop(1, `hsl(${(seed * 47 + 90) % 360} 60% 40%)`);
  ctx.fillStyle = g; ctx.fillRect(0, 0, width, height);
  const blob = await new Promise<Blob>((res) => c.toBlob((b) => res(b!), 'image/png'));
  return blob.arrayBuffer();
}

const BAD_NAME = /[\\/:*?"<>|]/;

export function createMockBackend(): Backend {
  const roots: LibraryRoot[] = [
    { id: 'r1', path: 'D:\\3D Models', mode: 'watch', poll_interval_secs: 900, added_at: '2026-01-10T10:00:00Z', last_scan_at: new Date(Date.now() - 120_000).toISOString(), status: 'online', last_scan: { projects: 72, files: 131, ignored: 12, warnings: ['Projects/Robotics/Arm v4: nested project.yaml ignored: parts/project.yaml'], warning_count: 1, millis: 340, trigger: 'startup' }, last_error: null },
    { id: 'r2', path: '\\\\nas\\models', mode: 'poll', poll_interval_secs: 900, added_at: '2026-02-01T10:00:00Z', last_scan_at: new Date(Date.now() - 3 * 864e5).toISOString(), status: 'offline', last_scan: { projects: 1, files: 3, ignored: 0, warnings: [], warning_count: 0, millis: 1200, trigger: 'poll' }, last_error: 'folder not reachable: \\\\nas\\models' },
  ];
  // `?empty=1`: a first start with no library and no projects (welcome screen, #51)
  const firstStart = new URLSearchParams(location.search).get('empty') === '1';
  if (firstStart) roots.length = 0;
  const projects: MockProject[] = firstStart ? [] : [
    mk('r1', 'Projects/Gridfinity/Baseplates', 'Gridfinity Baseplates', { creator: 'Zach Freedman', license: 'CC-BY-NC-SA-4.0', source_url: 'https://thangs.com/designer/ZackFreedman', tags: ['gridfinity', 'organizer'], material: 'PLA', supports_required: false, description: 'Parametric baseplates for the Gridfinity storage system.', files: [f('Baseplate_2x2.stl', 6.1 * MB), f('Baseplate_3x3.stl', 13.4 * MB), f('Baseplate_4x4.stl', 23.9 * MB), f('plate.3mf', 4 * MB), f('photo_desk.png', 0.7 * MB), f('README.md', 2048), f('original_download.zip', 41 * MB)], daysAgo: 3 }),
    mk('r1', 'Projects/Calibration/Benchy', 'Low-Poly Benchy', { creator: 'CreativeTools', license: 'CC-BY-4.0', tags: ['benchmark'], material: 'PLA', favorite: true, files: [f('benchy_lowpoly.stl', 3.1 * MB)], daysAgo: 9 }),
    mk('r1', 'Projects/Robotics/Arm v4', 'Robotic Arm v4', { creator: 'ExampleCreator', license: 'GPL-3.0', source_url: 'https://www.printables.com/model/123456', tags: ['robotics', 'functional'], material: 'PETG', supports_required: true, description: '6-axis desktop arm.', files: [f('base.stl', 18 * MB), f('shoulder.stl', 22 * MB), f('upper_arm.stl', 31 * MB), f('forearm.stl', 27 * MB), f('wrist.3mf', 9 * MB), f('BOM.pdf', 1.2 * MB), f('assembly.jpg', 3.4 * MB), f('firmware.zip', 84 * MB)], daysAgo: 1 }),
    mk('r1', 'Projects/Decor/Vase', 'Decorative Vase', { creator: 'Lena Hofer', tags: ['vase', 'decor'], has_sidecar: false, files: [f('vase_twist.stl', 9.8 * MB)], daysAgo: 20 }),
    mk('r1', 'Projects/Desk/Phone Stand', 'Phone Stand', { creator: 'PrintTools', license: 'CC0-1.0', tags: ['desk', 'functional'], material: 'PLA', favorite: true, files: [f('stand_body.obj', 4.1 * MB), f('stand_foot.stl', 1.4 * MB)], daysAgo: 30 }),
    mk('r2', 'Props/Helmets/MK2', 'Cosplay Helmet', { creator: 'Props Workshop', license: 'Personal use', tags: ['cosplay', 'props'], material: 'PLA', supports_required: true, offline: true, files: [f('helmet_part1.stl', 72 * MB), f('helmet_part2.stl', 70 * MB), f('visor.stl', 18 * MB)], daysAgo: 60 }),
    mk('r1', 'Projects/Desk/Cable Clips', 'Cable Clips', { creator: 'Maker Mia', tags: ['cable', 'organizer'], material: 'TPU', has_sidecar: false, files: [f('clip_6mm.stl', 0.4 * MB), f('clip_8mm.stl', 0.4 * MB), f('clip_10mm.stl', 0.4 * MB)], daysAgo: 0 }),
    mk('r1', 'Projects/Tabletop/Dice Tower', 'Dice Tower', { creator: 'TableTop Forge', license: 'CC-BY-NC-SA-4.0', tags: ['tabletop', 'gaming'], material: 'PLA', files: [f('tower.3mf', 31 * MB)], daysAgo: 45 }),
    mk('r1', 'Projects/Gridfinity/Rugged Box', 'Gridfinity Rugged Box', { creator: 'Pred', license: 'CC-BY-NC-SA-4.0', tags: ['gridfinity', 'storage'], material: 'PETG', files: [f('box_body.stl', 44 * MB), f('box_lid.stl', 31 * MB), f('latch_x2.stl', 3 * MB)], daysAgo: 2 }),
    mk('r1', 'Projects/Mechanical/Planetary Gearbox', 'Planetary Gearbox', { creator: 'GearWorks', license: 'MIT', tags: ['mechanical', 'functional'], material: 'PETG', notes: '0.15 mm, 4 perimeters', files: [f('ring.stl', 9 * MB), f('sun.stl', 3 * MB), f('planet_x3.stl', 6 * MB), f('carrier.stl', 9 * MB), f('Planetary_Gearbox_Complete_Assembly_v3_final_export_for_printing.stl', 12 * MB)], daysAgo: 80 }),
    mk('r1', 'Projects/Decor/Planter', 'Self-watering Planter', { creator: 'Lena Hofer', tags: ['decor', 'garden'], has_sidecar: false, files: [f('planter_outer.stl', 9 * MB), f('planter_inner.stl', 5 * MB)], daysAgo: 100 }),
    mk('r1', 'Projects/Gridfinity/Bins', 'Gridfinity Bins 1×1 to 2×3', { creator: 'Zach Freedman', license: 'CC-BY-NC-SA-4.0', tags: ['gridfinity', 'organizer'], material: 'PLA', files: [f('bin_1x1.stl', 3 * MB), f('bin_1x2.stl', 5 * MB), f('bin_2x2.stl', 9 * MB), f('bin_2x3.stl', 14 * MB)], daysAgo: 120 }),
  ];
  // a few more to make virtualization matter
  // duplicates for LIB-8: an exact copy of the vase and a bundle that re-uses the benchy
  // creator hints (META-7): three downloads whose file names carry the designer, one with a shortcut
  projects.push(mk('r1', 'Projects/Dragons/Baby Rose', 'Baby Rose', { tags: ['dragon'], has_sidecar: false, files: [f('Cinderwing3D Baby Rose -23.stl', 43.4 * MB)], daysAgo: 300 }));
  projects.push(mk('r1', 'Projects/Dragons/Cinder Snake', 'Cinder Snake', { tags: ['dragon'], has_sidecar: false, files: [f('Cinderwing3D Cinder Snake.stl', 10.7 * MB)], daysAgo: 300 }));
  projects.push(mk('r1', 'Projects/Dragons/Baby Jellyfish', 'Baby Jellyfish', { tags: ['dragon'], has_sidecar: false, files: [f('Cinderwing3D Baby Jellyfish.stl', 38.3 * MB), f('Baby Jellyfish.url', 200)], daysAgo: 300 }));
  projects.push(mk('r1', 'Projects/Misc/Twisted vase backup', 'Twisted vase backup', { tags: ['vase'], has_sidecar: false, source_url: 'https://www.thingiverse.com/thing:5212158', files: [f('vase_twist.stl', 9.8 * MB)], daysAgo: 2 }));
  projects.push(mk('r1', 'Projects/Calibration/Benchy Pack', 'Benchy Pack', { creator: 'CreativeTools', tags: ['benchmark'], files: [f('benchy_lowpoly.stl', 3.1 * MB), f('benchy_hull.stl', 2.5 * MB)], daysAgo: 4 }));
  for (let i = 1; i <= 60; i++) {
    projects.push(mk('r1', `Projects/Misc/Part ${String(i).padStart(2, '0')}`, `Misc Part ${i}`, { creator: i % 3 ? 'Various' : null, tags: i % 2 ? ['misc'] : ['misc', 'spare'], has_sidecar: i % 4 !== 0, files: [f(`part_${i}.stl`, (i % 7 + 1) * MB)], daysAgo: 130 + i }));
  }
  if (firstStart) projects.length = 0;
  // `?showcase=en|de`: the sample library of the Store and website screenshots (showcase.ts)
  const showcase = showcaseLanguage(new URLSearchParams(location.search).get('showcase'));
  if (showcase) {
    projects.length = 0;
    for (const s of showcaseProjects(showcase)) {
      projects.push(mk(s.root, s.path, s.title, { creator: s.creator, license: s.license, source_url: s.source, tags: s.tags, material: s.material, supports_required: s.supports, description: s.description, favorite: s.favorite, offline: s.offline, daysAgo: s.daysAgo, files: s.files.map((x) => f(x.name, x.bytes, s.daysAgo)) }));
    }
  }
  let ignore = ['.git', '__MACOSX', '.DS_Store', 'Thumbs.db', '*.gcode'];
  let containers = ['files', 'stl', 'stls', 'models', '3d'];
  let thumbLocation: ThumbLocation = 'app_data';
  // AI assistance: endpoint and model in "settings", the key only as a flag (never readable back).
  // `?ai=unauthorized|rate_limited|invalid|unavailable` makes every call fail that way, like MESHKEEP_AI_MOCK.
  const network = { fetch_model_pages: false };
  const mcp: McpSettings = { enabled: false, port: 7340, token: '', allow_writes: false, allow_deletes: false, import_dirs: [], allow_ai: false };
  const conventions = new Map<string, string>();
  const ownPacks = new Set<string>(); // projects packed here (their archives keep the project's layout)
  const STARTER_CONVENTIONS = `# Library conventions for this folder (Meshkeep reads this file, agents receive it).\nversion: 1\nlayout:\n  pattern: "{creator}/{title}"\n  shared_folder: Misc\n  shared_threshold: 2\n  unknown_creator: Misc\ntitles:\n  strip: [thingiverse_id, date_suffix]\nmetadata:\n  tags: { language: en, case: lower, separator: "-" }\n  license_default: Personal use\n  licenses: [CC0-1.0, CC-BY-4.0, CC-BY-NC-SA-4.0, Personal use]\nnotes: |\n  Link the original model as the source, not a later remake.\n`;
  let mcpRequests = 0;
  // what agents changed (#103): a short canned history, newest first; none on a first start
  // and none in the showcase library, whose projects are others
  const ago = (minutes: number) => new Date(Date.now() - minutes * 60_000).toISOString();
  const mcpAudit: McpAuditEntry[] = firstStart || showcase ? [] : [
    { at: ago(20), tool: 'update_metadata', projects: [{ id: 'r1:Projects/Decor/Vase', title: 'Decorative Vase' }], project_count: 1, args: { project_id: 'r1:Projects/Decor/Vase', license: 'CC-BY-4.0', add_tags: ['spiral'] }, failed: 0 },
    { at: ago(130), tool: 'batch_update', projects: [{ id: 'r1:Projects/Desk/Cable Clips', title: 'Cable Clips' }, { id: 'r1:Projects/Decor/Planter', title: 'Self-watering Planter' }], project_count: 2, args: { project_ids: ['r1:Projects/Desk/Cable Clips', 'r1:Projects/Decor/Planter', 'r1:Projects/Gone'], add_tags: ['checked'] }, failed: 1 },
    { at: ago(60 * 26), tool: 'delete_project', projects: [{ id: 'r1:Projects/Calibration/Benchy copy', title: 'Low-Poly Benchy (copy)' }], project_count: 1, args: { project_id: 'r1:Projects/Calibration/Benchy copy' }, failed: 0 },
  ];
  const mintToken = () => 'mk_' + Array.from({ length: 48 }, () => 'abcdef0123456789'[Math.floor(Math.random() * 16)]).join('');
  const AI_DEFAULTS: Record<AiProviderKind, { baseUrl: string; model: string }> = {
    anthropic: { baseUrl: 'https://api.anthropic.com', model: 'claude-haiku-5-5' },
    openai: { baseUrl: 'https://api.openai.com', model: 'gpt-6-luna' },
    gemini: { baseUrl: 'https://generativelanguage.googleapis.com', model: 'gemini-3.5-flash-lite' },
  };
  const aiSettings: AiSettings = { provider: 'anthropic', base_url: null, model: AI_DEFAULTS.anthropic.model };
  const aiKeys = new Set<AiProviderKind>(); // one key per provider, as in the credential store
  const aiView = (): AiSettingsView => ({ ...aiSettings, hasKey: aiKeys.has(aiSettings.provider), defaultBaseUrl: AI_DEFAULTS[aiSettings.provider].baseUrl });
  const aiFailure = new URLSearchParams(location.search).get('ai');
  const aiCache = new Map<string, MetadataSuggestion>();
  const aiCall = async () => {
    await delay(250);
    if (!aiKeys.has(aiSettings.provider)) throw err('ai_disabled', 'AI assistance is not set up: no API key');
    if (aiFailure === 'unauthorized') throw err('ai_unauthorized', 'the AI provider rejected the API key: mock');
    if (aiFailure === 'rate_limited') throw err('ai_rate_limited', 'the AI provider is rate-limiting requests: mock');
    if (aiFailure === 'invalid') throw err('ai_invalid_response', 'the AI answer could not be used: mock');
    if (aiFailure === 'unavailable') throw err('ai_unavailable', 'the AI provider could not be reached: mock');
  };
  const facet = (values: Array<string | null | undefined>): FacetCount[] => {
    const m = new Map<string, number>();
    for (const v of values) if (v) m.set(v, (m.get(v) ?? 0) + 1);
    return [...m.entries()].map(([value, count]) => ({ value, count })).sort((a, b) => b.count - a.count || a.value.localeCompare(b.value));
  };
  const thumbs = new Map<string, ArrayBuffer>(); // key -> png
  const failed = new Set<string>();
  const fileThumbs = new Map<string, { key: string | null; failed: boolean }>(); // project id + '\n' + rel path
  const fileThumbId = (projectId: string, rel: string) => `${projectId}\n${rel}`;
  const dropFileThumbs = (projectId: string) => { for (const [id, t] of fileThumbs) if (id.startsWith(`${projectId}\n`)) { if (t.key) thumbs.delete(t.key); fileThumbs.delete(id); } };
  const captures = new Map<string, ArrayBuffer>(); // project id -> view capture (.meshkeep/preview.png)
  const dismissedHints = new Map<string, string[]>();
  const pageCache = new Set<string>();
  const pageHints = new Map<string, { creator: string | null; license: string | null }>();
  const listeners = { enrich: new Set<(p: EnrichProgress) => void>(), dup: new Set<(p: HashProgress) => void>(), scan: new Set<(p: ScanProgress) => void>(), lib: new Set<(e: LibraryChanged) => void>(), proj: new Set<(e: { projectId: string }) => void>(), imp: new Set<(p: ImportProgress) => void>(), pack: new Set<(p: PackProgress) => void>(), coll: new Set<() => void>(), inbox: new Set<(e: { rootId: string }) => void>() };
  const collections: Collection[] = showcase
    ? [{ id: 'c_desk', name: showcase === 'de' ? 'Schreibtisch' : 'Desk setup', projects: projects.filter((p) => /Phone Stand|Cable Clips|Handyständer|Kabelclips/.test(p.title)).map((p) => p.id) }, { id: 'c_gifts', name: showcase === 'de' ? 'Geschenkideen' : 'Gift ideas', projects: projects.filter((p) => /Vase|Planter|Pflanztopf|Lamp|Lampe/.test(p.title)).map((p) => p.id) }]
    : [{ id: 'c_desk', name: 'Desk setup', projects: ['r1:Projects/Desk/Phone Stand', 'r1:Projects/Desk/Cable Clips'] }];
  const smart: SmartCollection[] = showcase
    ? [{ id: 's_functional', name: showcase === 'de' ? 'Funktionsteile' : 'Functional parts', query: { tags: [showcase === 'de' ? 'funktional' : 'functional'], sort: 'title' } }]
    : [{ id: 's_grid', name: 'Gridfinity PLA', query: { tags: ['gridfinity'], sort: 'title' } }];
  const inbox = new Map<string, InboxFile[]>([['r1', [{ name: 'quick_download.stl', kind: 'model', size: 2.2 * MB, modified: new Date(Date.now() - 864e5).toISOString() }, { name: 'reference.jpg', kind: 'image', size: 0.4 * MB, modified: new Date(Date.now() - 2 * 864e5).toISOString() }]]]);
  const collChanged = () => listeners.coll.forEach((cb) => cb());
  const applyQuery = (list: MockProject[], q: ListQuery) => {
    if (q.root_id) list = list.filter((p) => p.root_id === q.root_id);
    if (q.path_prefix) list = list.filter((p) => p.rel_path === q.path_prefix || p.rel_path.startsWith(q.path_prefix + '/'));
    if (q.favorites) list = list.filter((p) => p.favorite);
    if (q.creator) list = list.filter((p) => (p.creator ?? '').toLowerCase() === q.creator!.toLowerCase());
    if (q.license) list = list.filter((p) => (p.license ?? '').toLowerCase() === q.license!.toLowerCase());
    if (q.material) list = list.filter((p) => (p.material ?? '').toLowerCase() === q.material!.toLowerCase());
    if (q.file_type) list = list.filter((p) => p.files.some((x) => x.kind === 'model' && x.name.split('.').pop()?.toLowerCase() === q.file_type!.toLowerCase()));
    for (const t of q.tags ?? []) list = list.filter((p) => p.tags.includes(t.toLowerCase()));
    if (q.text?.trim()) {
      const terms = q.text.toLowerCase().split(/\s+/).filter(Boolean);
      list = list.filter((p) => { const hay = [p.title, p.creator ?? '', p.description ?? '', ...p.tags, ...p.files.map((x) => x.name)].join(' ').toLowerCase(); return terms.every((t) => hay.split(/[^a-z0-9äöüß]+/i).some((w) => w.startsWith(t))); });
    }
    const sort = q.sort ?? 'modified';
    list.sort((a, b) => sort === 'title' ? a.title.localeCompare(b.title) : sort === 'creator' ? (a.creator ?? '~').localeCompare(b.creator ?? '~') : sort === 'size' ? b.total_bytes - a.total_bytes : sort === 'added' ? b.added.localeCompare(a.added) : b.modified.localeCompare(a.modified));
    if (q.limit) list = list.slice(q.offset ?? 0, (q.offset ?? 0) + q.limit);
    return list;
  };
  const sub = <T>(set: Set<(x: T) => void>, cb: (x: T) => void): Promise<Unlisten> => { set.add(cb); return Promise.resolve(() => set.delete(cb)); };
  const summary = (p: MockProject): ProjectSummary => ({ id: p.id, root_id: p.root_id, rel_path: p.rel_path, title: p.title, creator: p.creator, tags: p.tags, thumbnail: p.thumbnail, file_count: p.files.length, model_count: p.model_count, total_bytes: p.total_bytes, modified: p.modified, has_sidecar: p.has_sidecar, offline: p.offline, favorite: p.favorite, added: p.added, thumb: p.thumb, slicer: p.slicer, packed: p.packed });
  const delay = (ms = 30) => new Promise((r) => setTimeout(r, ms));
  const find = (id: string) => { const p = projects.find((x) => x.id === id); if (!p) throw err('not_found', `project not found: ${id}`); return p; };

  // Tests play what happens outside the window:
  // window.__mockExternalEdit(id, patch): another program writes project.yaml (new values, a new
  // stamp) and the watcher tells the window;
  // window.__mockHoldOffline(rootId): a scan found the root's folder empty, kept its projects
  // and set it offline, as the engine does for a mount point without its share;
  // window.__mockChangeSource(id): the file a project's preview is made from was overwritten
  // (larger, newer) and a rescan saw it, so the preview is stale;
  // window.__mockAddFile(id, name, size): a file appeared in the project's folder.
  const hooks = window as unknown as { __mockExternalEdit?: (id: string, patch: Partial<MockProject>) => void; __mockHoldOffline?: (rootId: string) => void; __mockChangeSource?: (id: string) => void; __mockAddFile?: (id: string, name: string, size: number) => void };
  hooks.__mockAddFile = (id, name, size) => {
    const p = find(id);
    p.files.push(f(name, size, 0));
    p.model_count = p.files.filter((x) => x.kind === 'model').length;
    p.total_bytes = p.files.reduce((a, x) => a + x.size, 0);
    listeners.proj.forEach((cb) => cb({ projectId: id }));
  };
  hooks.__mockChangeSource = (id) => {
    const p = find(id);
    const file = p.files.find((x) => x.rel_path === thumbSourceOf(p)?.rel_path);
    if (!file) return;
    file.size = file.size * 3 + 4096;
    file.modified = new Date().toISOString();
    p.total_bytes = p.files.reduce((a, x) => a + x.size, 0);
    p.thumb = null;
    failed.delete(id);
    listeners.lib.forEach((cb) => cb({ rootId: p.root_id, report: null, reason: 'watch' }));
  };
  hooks.__mockExternalEdit = (id, patch) => {
    const p = find(id);
    Object.assign(p, patch);
    p.sidecar_stamp = { mtime_unix_nanos: String(Date.now() * 1e6 + 7), size: 777 };
    listeners.proj.forEach((cb) => cb({ projectId: id }));
  };
  hooks.__mockHoldOffline = (rootId) => {
    const r = roots.find((x) => x.id === rootId);
    if (!r) return;
    r.status = 'offline';
    r.last_error = `folder is empty: ${r.path} (a share that is not connected?); rescan it if the projects are gone`;
    r.last_error_kind = 'empty';
    for (const p of projects) if (p.root_id === rootId) p.offline = true;
    listeners.lib.forEach((cb) => cb({ rootId, report: null, reason: 'watch' }));
  };

  return {
    kind: 'mock',
    async appInfo() { return { version: '0.1.0-mock', dataDir: 'in-memory', testMode: false, e2eBuild: false, updater: true, store: false, channel: 'stable', os: 'browser', arch: 'n/a', webview: navigator.userAgent.split(') ').pop() ?? '', osVersion: 'Browser', startupNotices: (window as unknown as { __mockStartupNotices?: StartupNotice[] }).__mockStartupNotices ?? [] }; },
    async getRoots() { await delay(); return roots.map((r) => ({ ...r })); },
    async addRoot(path, mode = 'watch') {
      if (roots.some((r) => r.path === path)) throw err('root_exists', `root already registered: ${path}`);
      const r: LibraryRoot = { id: 'r' + (roots.length + 1), path, mode, poll_interval_secs: 900, added_at: new Date().toISOString(), last_scan_at: null, status: 'online', last_scan: null, last_error: null };
      roots.push(r);
      return r;
    },
    async removeRoot(id) {
      const i = roots.findIndex((r) => r.id === id);
      if (i < 0) throw err('not_found', id);
      const [r] = roots.splice(i, 1);
      for (let k = projects.length - 1; k >= 0; k--) if (projects[k]!.root_id === id) projects.splice(k, 1);
      listeners.lib.forEach((cb) => cb({ rootId: id, report: null, reason: 'root_removed' }));
      return r!;
    },
    async setRootMode(id, mode, pollIntervalSecs) { const r = roots.find((x) => x.id === id); if (!r) throw err('not_found', id); r.mode = mode; if (pollIntervalSecs) r.poll_interval_secs = pollIntervalSecs; return { ...r }; },
    async scanRoot(id) {
      const r = roots.find((x) => x.id === id);
      if (!r) throw err('not_found', id);
      // Like the engine: a root that is offline is read all the same, and only one whose folder
      // is out of reach fails. One that is held offline over an empty folder (its projects
      // kept) is scanned, which is the user saying that the projects are gone.
      if (r.status === 'offline') {
        if (r.last_error_kind !== 'empty') throw err('root_offline', `root is offline: ${r.path}`);
        for (let k = projects.length - 1; k >= 0; k--) if (projects[k]!.root_id === id) projects.splice(k, 1);
        r.status = 'online';
        r.last_error = null;
        r.last_error_kind = null;
      }
      const n = projects.filter((p) => p.root_id === id).length;
      for (let i = 1; i <= 5; i++) { await delay(60); listeners.scan.forEach((cb) => cb({ root_id: id, projects_found: Math.round((n * i) / 5) })); }
      r.last_scan_at = new Date().toISOString();
      const report = { root_id: id, projects: n, files: projects.filter((p) => p.root_id === id).reduce((a, p) => a + p.files.length, 0), ignored: 12, warnings: [], millis: 340 };
      listeners.lib.forEach((cb) => cb({ rootId: id, report, reason: 'scan' }));
      return report;
    },
    async listProjects(q: ListQuery) {
      await delay(15);
      let list = projects.slice();
      if (q.collection_id) {
        const c = collections.find((x) => x.id === q.collection_id);
        if (!c) throw err('not_found', `collection ${q.collection_id}`);
        list = list.filter((p) => c.projects.includes(p.id));
        if ((q.sort ?? 'collection') === 'collection') { list.sort((a, b) => c.projects.indexOf(a.id) - c.projects.indexOf(b.id)); return list.map(summary); }
      }
      return applyQuery(list, q).map(summary);
    },
    // the mock has no index that could be behind the file
    async reloadProject(id) { await delay(10); return { ...find(id) }; },
    async getProject(id) {
      await delay(10);
      const p = { ...find(id) };
      // tests move a project folder behind the app's back: window.__mockMoved = new Set([projectId]).
      // Like the real app, the index still answers, and the root is then read again.
      const moved = (window as unknown as { __mockMoved?: Set<string> }).__mockMoved;
      if (moved?.delete(id)) {
        void (async () => {
          await delay(80);
          const left = projects.filter((x) => x.root_id === p.root_id && x.id !== id);
          listeners.scan.forEach((cb) => cb({ root_id: p.root_id, projects_found: left.length }));
          await delay(120);
          const at = projects.findIndex((x) => x.id === id);
          if (at >= 0) projects.splice(at, 1);
          const report = { root_id: p.root_id, projects: left.length, files: left.reduce((a, x) => a + x.files.length, 0), ignored: 12, warnings: [], millis: 200 };
          listeners.lib.forEach((cb) => cb({ rootId: p.root_id, report, reason: 'resync' }));
        })();
      }
      return p;
    },
    async tagCounts(rootId) {
      const m = new Map<string, number>();
      for (const p of projects) if (!rootId || p.root_id === rootId) for (const t of p.tags) m.set(t, (m.get(t) ?? 0) + 1);
      return [...m.entries()].map(([tag, count]): TagCount => ({ tag, count })).sort((a, b) => b.count - a.count || a.tag.localeCompare(b.tag));
    },
    async facets(rootId) {
      const l = projects.filter((p) => !rootId || p.root_id === rootId);
      return {
        creators: facet(l.map((p) => p.creator)),
        licenses: facet(l.map((p) => p.license)),
        materials: facet(l.map((p) => p.material)),
        file_types: facet(l.map((p) => [...new Set(p.files.filter((x) => x.kind === 'model').map((x) => x.name.split('.').pop()!.toLowerCase()))]).flat()),
      };
    },
    async batchUpdateMetadata(ids, u) {
      await delay(100);
      const report = { updated: 0, failed: [] as Array<{ project_id: string; message: string }> };
      const add = (u.add_tags ?? []).map((t) => t.trim().toLowerCase()).filter(Boolean);
      const remove = (u.remove_tags ?? []).map((t) => t.trim().toLowerCase()).filter(Boolean);
      for (const id of ids) {
        const p = projects.find((x) => x.id === id);
        if (!p) { report.failed.push({ project_id: id, message: `project not found: ${id}` }); continue; }
        if (p.offline) { report.failed.push({ project_id: id, message: 'root is offline' }); continue; }
        if (u.creator !== undefined) p.creator = u.creator.trim() || null;
        if (u.license !== undefined) p.license = u.license.trim() || null;
        p.tags = [...new Set([...p.tags, ...add])].filter((t) => !remove.includes(t)).sort();
        p.has_sidecar = true; p.sidecar = { state: 'ok' }; p.modified = new Date().toISOString();
        report.updated++;
        listeners.proj.forEach((cb) => cb({ projectId: id }));
      }
      return report;
    },
    async getThumbLocation() { return thumbLocation; },
    async setThumbLocation(l) { thumbLocation = l; return l; },
    async notify(title, body) {
      const w = window as unknown as { __mockNotifications?: Array<{ title: string; body: string }> };
      (w.__mockNotifications ??= []).push({ title, body });
      return true;
    },
    async folderTree(rootId) {
      type N = { count: number; isProject: boolean; children: Map<string, N> };
      const root: N = { count: 0, isProject: false, children: new Map() };
      for (const p of projects.filter((x) => x.root_id === rootId)) {
        let cur = root; cur.count++;
        for (const seg of p.rel_path.split('/').filter(Boolean)) { if (!cur.children.has(seg)) cur.children.set(seg, { count: 0, isProject: false, children: new Map() }); cur = cur.children.get(seg)!; cur.count++; }
        cur.isProject = true;
      }
      // byte order like the engine's BTreeMap; the display order is made in `useFolderTree`
      const build = (prefix: string, n: N): FolderNode[] => [...n.children.entries()].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)).map(([name, c]) => { const rel = prefix ? `${prefix}/${name}` : name; return { name, rel_path: rel, project_count: c.count, is_project: c.isProject, children: build(rel, c) }; });
      return build('', root);
    },
    // hints: a ".url" file stands for a Printables shortcut, file names for their shared prefix
    async projectHints(projectId) {
      const p = find(projectId);
      const h: Hints = { creator: [], license: [], source_url: [] };
      if (p.files.some((x) => x.name.endsWith('.url'))) {
        h.source_url.push({ value: 'https://www.printables.com/@Cinderwing3D_1104478/models', source: 'shortcut', confidence: 90 });
        h.creator.push({ value: 'Cinderwing3D', source: 'source_url', confidence: 80 });
        h.license.push({ value: 'CC-BY-NC-SA-4.0', source: 'readme', confidence: 65 });
      }
      const stems = p.files.filter((x) => x.kind === 'model').map((x) => x.name.replace(/\.[^.]+$/, ''));
      const first = stems[0]?.split(' ')[0];
      if (first && first.length >= 3 && /[a-z]/i.test(first) && !/^part$/i.test(first) && !h.creator.some((c) => c.value.toLowerCase() === first.toLowerCase())) h.creator.push({ value: first, source: 'library', confidence: 58 });
      const page = pageHints.get(projectId);
      if (page?.creator) h.creator.unshift({ value: page.creator, source: 'model_page', confidence: 95 });
      if (page?.license) h.license.unshift({ value: page.license, source: 'model_page', confidence: 95 });
      const d = dismissedHints.get(projectId) ?? [];
      h.creator = h.creator.filter((c) => !d.includes(c.value.toLowerCase()));
      return h;
    },
    async creatorSuggestions() {
      await delay(60);
      const groups = new Map<string, CreatorSuggestion>();
      let without = 0, dismissed = 0;
      for (const p of projects) {
        if (p.creator || p.offline) continue;
        const h = await this.projectHints(p.id);
        const best = h.creator[0];
        if (!best) { if ((dismissedHints.get(p.id) ?? []).length) dismissed++; else without++; continue; }
        const g = groups.get(best.value.toLowerCase()) ?? groups.set(best.value.toLowerCase(), { creator: best.value, confidence: 0, projects: [] }).get(best.value.toLowerCase())!;
        g.confidence = Math.max(g.confidence, best.confidence);
        g.projects.push({ ...summary(p), source: best.source, confidence: best.confidence });
      }
      return { groups: [...groups.values()].sort((a, b) => b.projects.length - a.projects.length), without_hint: without, dismissed };
    },
    // model pages (stage 2): the jellyfish shortcut points at Printables, the vase has a Thingiverse link
    async fetchModelPage(projectId) {
      if (!network.fetch_model_pages) throw err('page_fetch_disabled', 'loading model pages is off in settings');
      const p = find(projectId);
      const url = p.source_url && /printables|thingiverse|makerworld|thangs|cults3d|myminifactory/.test(p.source_url) ? p.source_url : p.files.some((x) => x.name.endsWith('.url')) ? 'https://www.printables.com/@Cinderwing3D_1104478/models' : null;
      if (!url) throw err('page_fetch', 'the project has no link to a supported model site');
      await delay(120);
      // tests make a page unreachable: window.__mockPageFail = new Set([projectId])
      if ((window as unknown as { __mockPageFail?: Set<string> }).__mockPageFail?.has(projectId)) throw err('page_fetch', `${url}: HTTP 404`);
      const cached = pageCache.has(url);
      pageCache.add(url);
      const page = url.includes('printables')
        ? { title: 'Baby Jellyfish Dragon', creator: 'Cinderwing3D', license: 'CC-BY-NC-SA-4.0', description: 'An articulated print-in-place jellyfish dragon.', tags: ['dragon', 'articulated', 'print in place'], site: 'printables.com', image: 'https://media.printables.com/media/prints/1104478/images/1.jpg' as string | null }
        : { title: p.title, creator: 'zackfreedman', license: 'CC-BY-4.0', description: 'Modular bins for the Gridfinity system.', tags: ['gridfinity', 'storage'], site: 'thingiverse.com', image: null };
      const known = new Set(projects.flatMap((x) => x.tags));
      return { ...page, new_tags: page.tags.filter((t) => !known.has(t)), url, cached };
    },
    async fetchModelPages(ids) {
      if (!network.fetch_model_pages) throw err('page_fetch_disabled', 'loading model pages is off in settings');
      const report = { fetched: 0, cached: 0, no_link: 0, failed: [] as Array<{ project_id: string; message: string }> };
      for (const [i, id] of ids.entries()) {
        listeners.enrich.forEach((cb) => cb({ done: i, total: ids.length }));
        try { const s = await this.fetchModelPage(id); if (s.cached) report.cached++; else report.fetched++; pageHints.set(id, s); } catch (e) { if ((e as { code?: string }).code === 'page_fetch') report.no_link++; else report.failed.push({ project_id: id, message: (e as { message: string }).message }); }
      }
      listeners.enrich.forEach((cb) => cb({ done: ids.length, total: ids.length }));
      return report;
    },
    onEnrichProgress: (cb) => sub(listeners.enrich, cb),
    async dismissCreatorHint(projectId, value) { const l = dismissedHints.get(projectId) ?? []; l.push(value.toLowerCase()); dismissedHints.set(projectId, l); },
    async findDuplicates() {
      // "content" of a mock file is its name + size; progress ticks like the real hasher
      const byHash = new Map<string, Set<string>>();
      const per = new Map<string, Map<string, number>>();
      const models = new Map<string, number>();
      for (const p of projects) {
        if (p.offline) continue;
        for (const x of p.files) {
          if (x.kind !== 'model') continue;
          models.set(p.id, (models.get(p.id) ?? 0) + 1);
          const h = `${x.name}:${x.size}`;
          (byHash.get(h) ?? byHash.set(h, new Set()).get(h)!).add(p.id);
          (per.get(p.id) ?? per.set(p.id, new Map()).get(p.id)!).set(h, x.size);
        }
      }
      for (let i = 1; i <= 4; i++) { await delay(40); listeners.dup.forEach((cb) => cb({ done: i * 3, total: 12 })); }
      const parent = new Map<string, string>();
      const findRoot = (x: string): string => { const p = parent.get(x) ?? x; if (p === x) return x; const r = findRoot(p); parent.set(x, r); return r; };
      for (const ids of byHash.values()) if (ids.size > 1) { const [first, ...rest] = [...ids]; for (const o of rest) parent.set(findRoot(o), findRoot(first!)); }
      const comps = new Map<string, string[]>();
      for (const id of per.keys()) { const r = findRoot(id); (comps.get(r) ?? comps.set(r, []).get(r)!).push(id); }
      const groups = [];
      for (const ids of comps.values()) {
        if (ids.length < 2) continue;
        const shared = new Map<string, number>();
        for (const id of ids) for (const [h, size] of per.get(id)!) if (byHash.get(h)!.size > 1) shared.set(h, size);
        const first = per.get(ids[0]!)!;
        const identical = ids.every((id) => { const m = per.get(id)!; return m.size === first.size && [...m.keys()].every((k) => first.has(k)) && models.get(id) === m.size; });
        const fully = (id: string) => (models.get(id) ?? 0) === per.get(id)!.size;
        const members = ids.map((id) => ({ ...summary(find(id)), shared_files: [...per.get(id)!.keys()].filter((h) => shared.has(h)).length, model_files: models.get(id) ?? 0, covers: ids.filter((o) => o !== id && fully(o) && [...per.get(o)!.keys()].every((h) => per.get(id)!.has(h))) })).sort((a, b) => a.rel_path.localeCompare(b.rel_path));
        groups.push({ kind: identical ? 'identical' as const : 'overlap' as const, files: shared.size, bytes: [...shared.values()].reduce((a, b) => a + b, 0), members });
      }
      groups.sort((a, b) => Number(b.kind === 'identical') - Number(a.kind === 'identical') || b.bytes - a.bytes);
      return { groups, candidates: 12, hashed: 12 };
    },
    onDuplicateProgress: (cb) => sub(listeners.dup, cb),
    async libraryStats(rootId) { const l = projects.filter((p) => !rootId || p.root_id === rootId); return { projects: l.length, totalBytes: l.reduce((a, p) => a + p.total_bytes, 0), favorites: projects.filter((p) => p.favorite).length }; },
    // Browser mode has no disk: synthesize plausible bytes per extension so parsers, viewer and thumbnails run for real.
    async readProjectFile(projectId, relPath) {
      const p = find(projectId);
      const file = p.files.find((x) => x.rel_path === relPath);
      if (!file) throw err('not_found', relPath);
      const seed = [...relPath].reduce((a, c) => a + c.charCodeAt(0), 0);
      // `?sample=<url>` serves that file for the models of one project (visual checks with real
      // files); `?mesh=<triangles>` forces a mesh size (stress tests of the viewer and thumbnails)
      const params = new URLSearchParams(location.search);
      const sample = params.get('sample');
      if (sample && projectId.endsWith('Arm v4') && file.kind === 'model') return fetch(sample).then((r) => r.arrayBuffer());
      const forced = Number(params.get('mesh'));
      const tri = forced > 0 ? forced : Math.min(20000, Math.max(200, Math.round(file.size / 4096)));
      const ext = relPath.split('.').pop()?.toLowerCase();
      if (ext === 'stl' && showcase) { const model = showcaseStl(file.name); if (model) return model; }
      if (ext === 'stl') return generateStl(tri, seed);
      if (ext === 'obj') return generateObj(tri, seed);
      if (ext === '3mf') return generate3mf();
      if (relPath === '.meshkeep/preview.png' && captures.has(projectId)) return captures.get(projectId)!.slice(0);
      // an image of megabytes plays a phone photo: upright and larger than the lightbox, so
      // the image viewer has to scale it down (#65); the others stay small 4:3 pictures
      if (file.kind === 'image') return file.size > MB ? generateImage(seed, 1200, 1600) : generateImage(seed);
      throw err('mock', 'no file contents in browser mode');
    },
    // Browser mode: the Dice Tower's 3MF plays a MakerWorld download with two model pictures.
    async embeddedPictures(projectId) {
      const file = find(projectId).files.find((x) => x.rel_path === 'tower.3mf');
      if (!file) return [];
      return ['cover.webp', 'printed.webp'].map((name) => ({ file: file.rel_path, entry: `Auxiliaries/Model Pictures/${name}`, name, size: 80_000 }));
    },
    async readEmbeddedPicture(projectId, relPath, entry) {
      if (!find(projectId).files.some((x) => x.rel_path === relPath) || !entry.startsWith('Auxiliaries/Model Pictures/')) throw err('not_found', entry);
      return generateImage([...entry].reduce((a, c) => a + c.charCodeAt(0), 0));
    },
    async updateMetadata(projectId, u: UpdateMetadata) {
      await delay(120);
      const p = find(projectId);
      // tests read what a save carried: window.__mockUpdates
      const w = window as unknown as { __mockUpdates?: Array<{ id: string; update: UpdateMetadata }> };
      (w.__mockUpdates ??= []).push({ id: projectId, update: { ...u } });
      // tests make a save fail (a project.yaml that does not parse): window.__mockFailUpdate = true
      if ((window as unknown as { __mockFailUpdate?: boolean }).__mockFailUpdate) throw err('sidecar_invalid', 'project.yaml could not be parsed');
      // tests simulate an external editor: window.__mockTouchSidecar(id) bumps the stamp silently
      const touched = (window as unknown as { __mockTouched?: Set<string> }).__mockTouched;
      if (touched?.delete(projectId)) p.sidecar_stamp = { mtime_unix_nanos: String(Date.now() * 1e6 + 1), size: 999 };
      if (p.offline) throw err('root_offline', 'root is offline');
      const onDisk: SidecarStamp | null = p.sidecar_stamp;
      const same = (a: SidecarStamp | null | undefined, b: SidecarStamp | null) => (!a && !b) || (!!a && !!b && a.mtime_unix_nanos === b.mtime_unix_nanos && a.size === b.size);
      if (!u.force && !same(u.expected_stamp ?? null, onDisk)) throw err('sidecar_conflict', 'project.yaml changed on disk since it was read; reload before saving');
      if (u.title !== undefined) p.title = u.title.trim() || p.rel_path.split('/').pop()!;
      if (u.creator !== undefined) p.creator = u.creator.trim() || null;
      if (u.license !== undefined) p.license = u.license.trim() || null;
      if (u.source_url !== undefined) p.source_url = u.source_url.trim() || null;
      if (u.description !== undefined) p.description = u.description.trim() || null;
      if (u.tags) p.tags = [...new Set(u.tags.map((t) => t.trim().toLowerCase()).filter(Boolean))].sort();
      if (u.recommended_material !== undefined) p.material = u.recommended_material.trim() || null;
      if (u.supports_required !== undefined) p.supports_required = u.supports_required;
      if (u.notes !== undefined) p.notes = u.notes.trim() || null;
      p.has_sidecar = true; p.sidecar = { state: 'ok' }; p.sidecar_stamp = { mtime_unix_nanos: String(Date.now() * 1e6), size: 300 + Math.floor(Math.random() * 100) }; p.modified = new Date().toISOString();
      listeners.proj.forEach((cb) => cb({ projectId }));
      return { ...p };
    },
    async revealProject() {},
    async exportDiagnostics() {
      await delay(200);
      const w = window as unknown as { __mockDiagnostics?: number };
      w.__mockDiagnostics = (w.__mockDiagnostics ?? 0) + 1;
      return { path: 'E:\\More Models\\meshkeep-diagnostics-20261107-1530.zip', entries: ['environment.txt', 'logs/meshkeep.log', 'settings.json', 'roots.json', 'data-dir.txt'], bytes: 48213 };
    },
    async openLogDir() {},
    async logTail(lines) { return Array.from({ length: Math.min(lines, 5) }, (_, i) => `[2026-10-20][12:00:0${i}][INFO][meshkeep_engine::scan] mock log line ${i + 1} ~/3D Models`).join('\n'); },
    async openUrl(url) { const w = window as unknown as { __mockOpened?: string[] }; (w.__mockOpened ??= []).push(url); },
    async revealFolder(rootId, relPath) { const w = window as unknown as { __mockRevealed?: string[] }; (w.__mockRevealed ??= []).push(`${rootId}:${relPath}`); },
    async openProjectFile(projectId, relPath) {
      const w = window as unknown as { __mockOpenedFiles?: string[] }; (w.__mockOpenedFiles ??= []).push(`${projectId}/${relPath}`);
    },
    async setFavorite(projectId, favorite) { const p = find(projectId); p.favorite = favorite; listeners.proj.forEach((cb) => cb({ projectId })); return { ...p }; },
    async renameProject(projectId, newName) {
      await delay(80);
      const p = find(projectId);
      const name = newName.trim();
      if (!name || name === '.' || name === '..' || BAD_NAME.test(name) || /[. ]$/.test(name)) throw err('invalid_name', `invalid name: ${newName}`);
      const parent = p.rel_path.includes('/') ? p.rel_path.slice(0, p.rel_path.lastIndexOf('/') + 1) : '';
      const newRel = parent + name;
      if (newRel === p.rel_path) return { ...p };
      if (projects.some((x) => x.root_id === p.root_id && x.rel_path.toLowerCase() === newRel.toLowerCase() && x !== p)) throw err('already_exists', `a file or folder named ${name} already exists`);
      const oldId = p.id;
      p.rel_path = newRel; p.id = `${p.root_id}:${newRel}`;
      for (const c of collections) c.projects = c.projects.map((x) => (x === oldId ? p.id : x));
      if (!p.has_sidecar) p.title = name;
      listeners.lib.forEach((cb) => cb({ rootId: p.root_id, report: null, reason: 'rename', oldId, newId: p.id }));
      return { ...p };
    },
    async moveProjects(projectIds, rootId, destRel) {
      await delay(80);
      const dest = destRel.replace(/^\/+|\/+$/g, '');
      if (!roots.some((r) => r.id === rootId)) throw err('not_found', rootId);
      if (/^_inbox(\/|$)/i.test(dest) || dest.split('/').some((s) => s === '.cache' || s === '.meshkeep')) throw err('not_allowed', `${dest} is reserved`);
      if (dest.split('/').some((s) => s && (BAD_NAME.test(s) || s === '..'))) throw err('invalid_name', `invalid name: ${dest}`);
      if (projects.some((p) => p.root_id === rootId && (p.rel_path === dest || dest.startsWith(p.rel_path + '/')))) throw err('not_allowed', `${dest}: a project folder cannot contain other projects`);
      const moved = [], failed = [], oldIds: string[] = [];
      for (const id of projectIds) {
        const p = projects.find((x) => x.id === id);
        if (!p) { failed.push({ project_id: id, message: `project not found: ${id}` }); continue; }
        if (p.offline) { failed.push({ project_id: id, message: 'root is offline' }); continue; }
        const name = p.rel_path.split('/').pop()!;
        const parent = p.rel_path.includes('/') ? p.rel_path.slice(0, p.rel_path.lastIndexOf('/')) : '';
        if (p.root_id === rootId && parent === dest) { moved.push({ ...p }); continue; }
        const newRel = dest ? `${dest}/${name}` : name;
        if (projects.some((x) => x.root_id === rootId && x.rel_path.toLowerCase() === newRel.toLowerCase())) { failed.push({ project_id: id, message: `a file or folder named ${name} already exists` }); continue; }
        const oldId = p.id;
        p.root_id = rootId; p.rel_path = newRel; p.id = `${rootId}:${newRel}`;
        for (const c of collections) c.projects = c.projects.map((x) => (x === oldId ? p.id : x));
        oldIds.push(oldId); moved.push({ ...p });
      }
      if (oldIds.length) listeners.lib.forEach((cb) => cb({ rootId, report: null, reason: 'move', oldIds }));
      return { moved, failed };
    },
    async deleteProject(projectId) {
      await delay(80);
      const i = projects.findIndex((x) => x.id === projectId);
      if (i < 0) throw err('not_found', projectId);
      const [p] = projects.splice(i, 1);
      for (const c of collections) c.projects = c.projects.filter((x) => x !== projectId);
      listeners.lib.forEach((cb) => cb({ rootId: p!.root_id, report: null, reason: 'delete', oldId: projectId }));
    },
    async deleteFile(projectId, relPath) {
      await delay(60);
      const p = find(projectId);
      if (relPath.endsWith('project.yaml')) throw err('not_allowed', 'project.yaml is managed by the app');
      if (p.packed && (relPath === p.packed || relPath.startsWith(`${p.packed}/`))) throw err('not_allowed', `${relPath} is inside the packed archive; unpack the project first`);
      const i = p.files.findIndex((x) => x.rel_path === relPath);
      if (i < 0) throw err('not_found', relPath);
      p.files.splice(i, 1);
      const gone = fileThumbs.get(fileThumbId(projectId, relPath));
      if (gone?.key) thumbs.delete(gone.key);
      fileThumbs.delete(fileThumbId(projectId, relPath));
      p.model_count = p.files.filter((x) => x.kind === 'model').length;
      p.total_bytes = p.files.reduce((a, x) => a + x.size, 0);
      if (p.model_count === 0 && !p.has_sidecar) {
        projects.splice(projects.indexOf(p), 1);
        listeners.lib.forEach((cb) => cb({ rootId: p.root_id, report: null, reason: 'delete', oldId: projectId }));
        return null;
      }
      listeners.proj.forEach((cb) => cb({ projectId }));
      return { ...p };
    },
    async thumbQueue(limit = 50) {
      const jobs: ThumbJob[] = [];
      for (const p of projects) {
        if (p.offline || p.thumb || failed.has(p.id)) continue;
        const job = thumbSourceOf(p);
        if (job) jobs.push(job);
        if (jobs.length >= limit) break;
      }
      // tests change a file while its job is out: window.__mockAfterThumbQueue(jobs)
      (window as unknown as { __mockAfterThumbQueue?: (jobs: ThumbJob[]) => void }).__mockAfterThumbQueue?.(jobs.map((j) => ({ ...j })));
      return jobs;
    },
    async thumbStats() {
      const withSource = projects.filter((p) => !p.offline && thumbSourceOf(p));
      const done = withSource.filter((p) => p.thumb).length;
      const f = withSource.filter((p) => !p.thumb && failed.has(p.id)).length;
      return { pending: withSource.length - done - f, done, failed: f };
    },
    async storeThumbnail(job, png) {
      const projectId = job.project_id;
      const p = find(projectId);
      // tests read which results were turned away: window.__mockThumbDiscards
      if (!jobIsCurrent(p, job)) { const w = window as unknown as { __mockThumbDiscards?: string[] }; (w.__mockThumbDiscards ??= []).push(projectId); return null; }
      const key = `${projectId.replace(/[^a-z0-9]/gi, '_')}.png`;
      thumbs.set(key, png);
      p.thumb = key;
      failed.delete(projectId);
      return key;
    },
    async storeEmbeddedThumbnail(projectId) { throw err('not_allowed', `${projectId}: no embedded preview in browser mode`); },
    async thumbnailFailed(job) { if (!jobIsCurrent(find(job.project_id), job)) return false; failed.add(job.project_id); return true; },
    async readThumbnail(key) { const b = thumbs.get(key); if (!b) throw err('not_found', key); return b.slice(0); },
    // VIEW-8: one preview per model file; the project's own rendering stands in for its source file
    async fileThumbs(projectId) {
      const p = find(projectId);
      const own = p.thumb ? thumbSourceOf(p) : null;
      const out: FileThumb[] = [];
      for (const f of p.files) {
        if (f.kind !== 'model') continue;
        const t = fileThumbs.get(fileThumbId(projectId, f.rel_path));
        if (t?.key || t?.failed) out.push({ rel_path: f.rel_path, ...t });
        else if (own?.source === 'render' && own.rel_path === f.rel_path) out.push({ rel_path: f.rel_path, key: p.thumb, failed: false });
      }
      return out;
    },
    async storeFileThumbnail(projectId, relPath, png) {
      const p = find(projectId);
      if (!p.files.some((x) => x.rel_path === relPath && x.kind === 'model')) throw err('not_allowed', `${relPath} is not a model file of ${projectId}`);
      const key = `f_${`${projectId}/${relPath}`.replace(/[^a-z0-9]/gi, '_')}.png`;
      thumbs.set(key, png);
      fileThumbs.set(fileThumbId(projectId, relPath), { key, failed: false });
      const w = window as unknown as { __mockFileThumbs?: string[] }; (w.__mockFileThumbs ??= []).push(relPath);
      return key;
    },
    async storeEmbeddedFileThumbnail(_projectId, relPath) { throw err('not_allowed', `${relPath}: no embedded preview in browser mode`); },
    async fileThumbnailFailed(projectId, relPath) { fileThumbs.set(fileThumbId(projectId, relPath), { key: null, failed: true }); },
    async pickImportFiles() {
      if (showcase === 'de') return ['C:\\Downloads\\Kabelwanne Schreibtisch.zip', 'C:\\Downloads\\Stiftehalter Wabe.zip', 'C:\\Downloads\\ersatzknopf_m6.stl'];
      if (showcase) return ['C:\\Downloads\\Desk Cable Tray.zip', 'C:\\Downloads\\Honeycomb Pen Holder.zip', 'C:\\Downloads\\spare_knob_m6.stl'];
      return ['C:\\Downloads\\Cable Clip.zip', 'C:\\Downloads\\loose_hook.stl', 'C:\\Downloads\\notes.7z'];
    },
    async analyzeImport(paths) {
      await delay(80);
      return paths.map((source): ImportItem => {
        const base = source.split(/[\\/]/).pop() ?? source;
        const ext = base.split('.').pop()?.toLowerCase() ?? '';
        const name = base.replace(/\.[^.]+$/, '');
        // a zip download carries a readme with the designer, license and model page
        if (ext === 'zip') return { source, kind: 'archive', name, action: 'project', model_count: 2, file_count: 3, total_bytes: 4.2 * MB, strip_prefix: name, warnings: [], hints: { creator: 'PrintTools', license: 'CC-BY-4.0', source_url: 'https://www.printables.com/model/4242-cable-clip' } };
        if (!ext) return { source, kind: 'folder', name, action: 'project', model_count: 3, file_count: 5, total_bytes: 9 * MB, strip_prefix: null, warnings: [], hints: { creator: null, license: null, source_url: null } };
        const model = ['stl', 'obj', '3mf'].includes(ext);
        return { source, kind: 'file', name, action: 'inbox', model_count: model ? 1 : 0, file_count: 1, total_bytes: 1.1 * MB, strip_prefix: null, warnings: ext === '7z' ? ['.7z archives are not extracted yet; extract manually or keep it in the inbox'] : [], hints: { creator: null, license: null, source_url: null } };
      });
    },
    async executeImport(req) {
      const root = roots.find((r) => r.id === req.root_id);
      if (!root) throw err('not_found', req.root_id);
      const report: ImportReport = { root_id: req.root_id, projects: [], packed: [], inbox_files: 0, skipped: 0, errors: [], metadata_written: 0, pages_read: 0, warnings: [] };
      for (const it of req.items.filter((x) => x.action === 'project' || x.action === 'packed')) {
        if (!it.name.trim() || /[\\/:*?"<>|]/.test(it.name)) throw err('invalid_name', `invalid name: ${it.name}`);
        if (projects.some((p) => p.root_id === req.root_id && p.rel_path.toLowerCase() === it.name.trim().toLowerCase())) throw err('already_exists', `a file or folder named ${it.name} already exists`);
      }
      for (const [i, it] of req.items.entries()) {
        await delay(120);
        listeners.imp.forEach((cb) => cb({ index: i, total: req.items.length, name: it.name, phase: 'copy' }));
        if (it.action === 'skip') { report.skipped++; continue; }
        if (it.action === 'inbox') { const list = inbox.get(req.root_id) ?? []; list.unshift({ name: it.source.split(/[\\/]/).pop()!, kind: kindOf(it.source), size: 1.1 * MB, modified: new Date().toISOString() }); inbox.set(req.root_id, list); report.inbox_files++; continue; }
        if (it.action === 'packed') {
          // LIB-9: the zip itself becomes the project's content; its entries are listed below it
          if (!it.source.toLowerCase().endsWith('.zip')) { report.errors.push(`${it.name}: not allowed: only zip archives can stay packed`); continue; }
          const zip = it.source.split(/[\\/]/).pop()!;
          const wrap = zip.replace(/\.zip$/i, '');
          const inside = [f('part_a.stl', 2 * MB, 0), f('part_b.stl', 2.2 * MB, 0), f('README.md', 1024, 0)].map((x) => ({ ...x, rel_path: `${zip}/${wrap}/${x.rel_path}` }));
          const p = mk(req.root_id, it.name.trim(), it.name.trim(), { files: [f(zip, 2.6 * MB, 0), ...inside], daysAgo: 0, has_sidecar: true, packed: zip });
          p.total_bytes = 2.6 * MB;
          projects.unshift(p);
          report.projects.push(it.name.trim());
          (report.packed ??= []).push(it.name.trim());
          continue;
        }
        const files = [f('part_a.stl', 2 * MB, 0), f('part_b.stl', 2.2 * MB, 0), f('README.md', 1024, 0)];
        if (req.archive_policy === 'keep' && it.source.endsWith('.zip')) files.push(f(it.source.split(/[\\/]/).pop()!, 4.2 * MB, 0));
        projects.unshift(mk(req.root_id, it.name.trim(), it.name.trim(), { files, daysAgo: 0, has_sidecar: false }));
        report.projects.push(it.name.trim());
      }
      // metadata step: hints from the (mock) readme, then the model page when asked and allowed
      if (req.apply_hints || req.fetch_pages) {
        if (req.fetch_pages && !network.fetch_model_pages) report.warnings.push('model pages were not read: loading model pages is off in settings');
        for (const [i, rel] of report.projects.entries()) {
          listeners.imp.forEach((cb) => cb({ index: i, total: report.projects.length, name: rel, phase: 'metadata' }));
          const p = projects.find((x) => x.root_id === req.root_id && x.rel_path === rel)!;
          const zipped = req.items.find((x) => x.name.trim() === rel)?.source.endsWith('.zip');
          if (!zipped) continue;
          await delay(60);
          if (req.fetch_pages && network.fetch_model_pages) { p.title = 'Cable Clip Deluxe'; p.description = 'Snap-on cable clips.'; p.tags = ['cable', 'organizer']; report.pages_read++; }
          if (req.apply_hints) { p.creator = 'PrintTools'; p.license = 'CC-BY-4.0'; p.source_url = 'https://www.printables.com/model/4242-cable-clip'; }
          p.has_sidecar = true; p.sidecar = { state: 'ok' }; p.sidecar_stamp = { mtime_unix_nanos: String(Date.now() * 1e6), size: 240 };
          report.metadata_written++;
        }
      }
      listeners.lib.forEach((cb) => cb({ rootId: req.root_id, report: null, reason: 'import' }));
      return report;
    },
    async listInbox(rootId) { return (inbox.get(rootId) ?? []).slice(); },
    async promoteInbox(rootId, files, name) {
      await delay(80);
      if (!name.trim() || /[\\/:*?"<>|]/.test(name)) throw err('invalid_name', `invalid name: ${name}`);
      if (projects.some((p) => p.root_id === rootId && p.rel_path.toLowerCase() === name.trim().toLowerCase())) throw err('already_exists', `a file or folder named ${name} already exists`);
      const list = inbox.get(rootId) ?? [];
      const moved = list.filter((x) => files.includes(x.name));
      if (moved.length === 0) throw err('not_allowed', 'no files selected');
      inbox.set(rootId, list.filter((x) => !files.includes(x.name)));
      const p = mk(rootId, name.trim(), name.trim(), { files: moved.map((x) => f(x.name, x.size, 0)), daysAgo: 0, has_sidecar: false });
      projects.unshift(p);
      listeners.lib.forEach((cb) => cb({ rootId, report: null, reason: 'import', newId: p.id }));
      return { ...p };
    },
    async promoteInboxEach(rootId, items) {
      const created = [], failed = [];
      for (const it of items) {
        try { created.push(await this.promoteInbox(rootId, [it.file], it.name)); } catch (e) { failed.push({ file: it.file, message: (e as { message: string }).message }); }
      }
      return { created, failed };
    },
    async deleteInboxFile(rootId, name) { inbox.set(rootId, (inbox.get(rootId) ?? []).filter((x) => x.name !== name)); listeners.inbox.forEach((cb) => cb({ rootId })); },
    async getCollections() { return collections.map((c) => ({ ...c, projects: c.projects.slice() })); },
    async createCollection(name) { if (!name.trim()) throw err('invalid_name', 'collection name is empty'); const c = { id: 'c_' + Math.random().toString(36).slice(2, 8), name: name.trim(), projects: [] }; collections.push(c); collChanged(); return { ...c }; },
    async renameCollection(id, name) { const c = collections.find((x) => x.id === id); if (!c) throw err('not_found', id); if (!name.trim()) throw err('invalid_name', 'collection name is empty'); c.name = name.trim(); collChanged(); return { ...c }; },
    async deleteCollection(id) { const i = collections.findIndex((x) => x.id === id); if (i < 0) throw err('not_found', id); collections.splice(i, 1); collChanged(); },
    async addToCollection(id, ids) { const c = collections.find((x) => x.id === id); if (!c) throw err('not_found', id); for (const p of ids) if (!c.projects.includes(p)) c.projects.push(p); collChanged(); return { ...c }; },
    async removeFromCollection(id, ids) { const c = collections.find((x) => x.id === id); if (!c) throw err('not_found', id); c.projects = c.projects.filter((p) => !ids.includes(p)); collChanged(); return { ...c }; },
    async reorderCollection(id, order) { const c = collections.find((x) => x.id === id); if (!c) throw err('not_found', id); const next = order.filter((p) => c.projects.includes(p)); for (const p of c.projects) if (!next.includes(p)) next.push(p); c.projects = next; collChanged(); return { ...c }; },
    async getSmartCollections() { return smart.map((s) => ({ ...s })); },
    async createSmartCollection(name, query) { if (!name.trim()) throw err('invalid_name', 'collection name is empty'); const s = { id: 's_' + Math.random().toString(36).slice(2, 8), name: name.trim(), query: { ...query, limit: undefined, offset: undefined, collection_id: undefined } }; smart.push(s); collChanged(); return { ...s }; },
    async updateSmartCollection(id, name, query) { const s = smart.find((x) => x.id === id); if (!s) throw err('not_found', id); if (name !== undefined) s.name = name; if (query) s.query = query; collChanged(); return { ...s }; },
    async deleteSmartCollection(id) { const i = smart.findIndex((x) => x.id === id); if (i < 0) throw err('not_found', id); smart.splice(i, 1); collChanged(); },
    async listSmartCollection(id, overrides) { const s = smart.find((x) => x.id === id); if (!s) throw err('not_found', id); return applyQuery(projects.slice(), { ...s.query, sort: overrides?.sort ?? s.query.sort, text: overrides?.text ?? s.query.text }).map(summary); },
    onImportProgress: (cb) => sub(listeners.imp, cb),
    onPackProgress: (cb) => sub(listeners.pack, cb),
    // LIB-9 in browser mode: the file list changes the way the engine's does; a packed zip is ~60 % of its models
    async packProjects(ids) {
      const report: PackReport = { projects: [], failed: [], bytes_before: 0, bytes_after: 0, warnings: [] };
      for (const id of ids) {
        const p = projects.find((x) => x.id === id);
        const models = p?.files.filter((x) => x.kind === 'model') ?? [];
        if (!p || p.packed || models.length === 0) { report.failed.push({ project_id: id, message: !p ? 'not found' : p.packed ? 'not allowed: the project is packed already' : 'not allowed: the project has no model files to pack' }); continue; }
        const zip = `${p.rel_path.split('/').pop()}.zip`;
        for (const [i, m] of models.entries()) { await delay(40); listeners.pack.forEach((cb) => cb({ project_id: id, phase: 'pack', index: i, total: models.length, name: m.rel_path })); }
        listeners.pack.forEach((cb) => cb({ project_id: id, phase: 'verify', index: models.length, total: models.length, name: zip }));
        report.bytes_before += p.total_bytes;
        const zipSize = Math.round(models.reduce((a, x) => a + x.size, 0) * 0.6);
        p.files = [f(zip, zipSize, 0), ...p.files.map((x) => (x.kind === 'model' ? { ...x, rel_path: `${zip}/${x.rel_path}` } : x))].sort((a, b) => a.rel_path.localeCompare(b.rel_path));
        p.packed = zip; ownPacks.add(id);
        p.total_bytes = p.files.filter((x) => !x.rel_path.startsWith(`${zip}/`)).reduce((a, x) => a + x.size, 0);
        if (p.thumb) thumbs.delete(p.thumb);
        p.thumb = null; failed.delete(id);
        p.has_sidecar = true; p.sidecar = { state: 'ok' }; p.sidecar_stamp = { mtime_unix_nanos: String(Date.now() * 1e6), size: 230 };
        report.bytes_after += p.total_bytes;
        report.projects.push({ ...p });
      }
      listeners.lib.forEach((cb) => cb({ rootId: null, report: null, reason: 'pack' }));
      return report;
    },
    async unpackProjects(ids, keepArchive) {
      const report: PackReport = { projects: [], failed: [], bytes_before: 0, bytes_after: 0, warnings: [] };
      for (const id of ids) {
        const p = projects.find((x) => x.id === id);
        if (!p || !p.packed) { report.failed.push({ project_id: id, message: !p ? 'not found' : 'not allowed: the project is not packed' }); continue; }
        const zip = p.packed;
        const inside = p.files.filter((x) => x.rel_path.startsWith(`${zip}/`));
        // a download bundle's single wrapper folder is stripped; an archive the app packed keeps its layout
        const inner = inside.map((x) => x.rel_path.slice(zip.length + 1));
        const top = inner.every((n) => n.includes('/')) ? new Set(inner.map((n) => n.split('/')[0])) : new Set<string>();
        const strip = !ownPacks.has(id) && top.size === 1 ? `${[...top][0]}/` : '';
        for (const [i, e] of inside.entries()) { await delay(40); listeners.pack.forEach((cb) => cb({ project_id: id, phase: 'unpack', index: i, total: inside.length, name: e.rel_path })); }
        report.bytes_before += p.total_bytes;
        p.files = p.files
          .filter((x) => keepArchive || x.rel_path !== zip)
          .map((x) => (x.rel_path.startsWith(`${zip}/`) ? { ...x, rel_path: x.rel_path.slice(zip.length + 1).slice(strip.length) } : x))
          .sort((a, b) => a.rel_path.localeCompare(b.rel_path));
        p.packed = null; ownPacks.delete(id);
        p.total_bytes = p.files.reduce((a, x) => a + x.size, 0);
        if (p.thumb) thumbs.delete(p.thumb);
        p.thumb = null; failed.delete(id);
        report.bytes_after += p.total_bytes;
        report.projects.push({ ...p });
      }
      listeners.lib.forEach((cb) => cb({ rootId: null, report: null, reason: 'pack' }));
      return report;
    },
    onCollectionsChanged: (cb) => sub(listeners.coll, cb),
    onInboxChanged: (cb) => sub(listeners.inbox, cb),
    async onWatchError() { return () => {}; },
    async getNetworkSettings() { return { ...network }; },
    async getMcpSettings() { return { ...mcp, import_dirs: mcp.import_dirs.slice() }; },
    async setMcpSettings(s) {
      await delay(60);
      if (s.port < 1024) throw err('not_allowed', `port ${s.port} is reserved; choose one above 1023`);
      Object.assign(mcp, { ...s, import_dirs: s.import_dirs.slice() });
      if (!mcp.allow_writes) mcp.allow_deletes = false; // deletes never stay on without writes
      if (mcp.enabled && !mcp.token) mcp.token = mintToken();
      const w = window as unknown as { __mockMcp?: McpSettings[] }; (w.__mockMcp ??= []).push({ ...mcp });
      return { ...mcp, import_dirs: mcp.import_dirs.slice() };
    },
    async mcpAudit(limit, offset) { await delay(20); return { entries: mcpAudit.slice(offset, offset + limit).map((e) => ({ ...e })), total: mcpAudit.length }; },
    async clearMcpAudit() { await delay(20); mcpAudit.length = 0; },
    async regenerateMcpToken() { await delay(40); mcp.token = mintToken(); return { ...mcp, import_dirs: mcp.import_dirs.slice() }; },
    // conventions (#58): per root in memory; a text with "pattern:" is "parsed", "bad:" is invalid
    async getConventions(rootId) {
      const r = roots.find((x) => x.id === rootId); if (!r) throw err('not_found', rootId);
      const text = conventions.get(rootId) ?? null;
      const error = text && text.includes('bad:') ? 'invalid conventions.yaml: layout.pattern must end with {title}' : null;
      return { root_id: rootId, path: `${r.path}\\.meshkeep\\conventions.yaml`, text, parsed: text && !error ? { version: 1 } : null, error };
    },
    async setConventions(rootId, text) {
      await delay(40);
      if (text.includes('bad:')) throw err('conventions_invalid', 'invalid conventions.yaml: layout.pattern must end with {title}');
      if (text.trim()) conventions.set(rootId, text); else conventions.delete(rootId);
      return this.getConventions(rootId);
    },
    async starterConventions() { return STARTER_CONVENTIONS; },
    async checkConventions(rootId) {
      await delay(80);
      const text = conventions.get(rootId);
      if (!text) return { root_id: rootId, checked: projects.filter((p) => p.root_id === rootId).length, deviations: [] };
      const mine = projects.filter((p) => p.root_id === rootId);
      const deviations: ConventionDeviation[] = mine.filter((p) => p.creator && !p.rel_path.startsWith(`${p.creator}/`)).slice(0, 3).map((p) => ({ project_id: p.id, rel_path: p.rel_path, kind: 'folder', current: p.rel_path, expected: `${p.creator}/${p.rel_path.split('/').pop()}`, fixable: true }));
      deviations.push({ project_id: mine[0]!.id, rel_path: mine[0]!.rel_path, kind: 'license', current: 'GPL-3.0', expected: 'Personal use', fixable: false });
      return { root_id: rootId, checked: mine.length, deviations };
    },
    async mcpStatus() {
      if (mcp.enabled) mcpRequests += 1;
      return { running: mcp.enabled && !!mcp.token, port: mcp.port, error: mcp.enabled && mcp.port === 7341 ? 'cannot listen on 127.0.0.1:7341: address in use' : null, requests: mcp.enabled ? mcpRequests : 0, rejected: 0, lastRequestAt: mcp.enabled ? new Date().toISOString() : null, exePath: 'C:\\Program Files\\Meshkeep\\meshkeep.exe', downloadsDir: 'C:\\Users\\mock\\Downloads' };
    },
    async setNetworkSettings(s) { network.fetch_model_pages = !!s.fetch_model_pages; return { ...network }; },
    async getAiSettings() { return aiView(); },
    async setAiSettings(s) {
      const base = (s.base_url ?? '').trim().replace(/\/+$/, '');
      if (base && !/^https?:\/\//.test(base)) throw err('not_allowed', `base URL must start with http:// or https://: ${base}`);
      aiSettings.provider = s.provider; aiSettings.base_url = base || null; aiSettings.model = s.model.trim() || AI_DEFAULTS[s.provider].model;
      return aiView();
    },
    async setAiKey(key) { if (key && key.trim()) aiKeys.add(aiSettings.provider); else aiKeys.delete(aiSettings.provider); return aiKeys.has(aiSettings.provider); },
    async testAi() { await aiCall(); return { model: aiSettings.model }; },
    async suggestMetadata(projectId) {
      await aiCall();
      const p = find(projectId);
      if (p.offline) throw err('root_offline', 'root is offline');
      const folder = p.rel_path.split('/').pop() ?? p.title;
      const key = `${projectId}|${p.tags.join(',')}|${p.creator}|${p.description}`;
      const cached = aiCache.get(key);
      if (cached) return { ...cached, cached: true };
      const vocabulary = new Set(projects.flatMap((x) => x.tags));
      const words = folder.split(/[^\p{L}\p{N}]+/u).filter((w) => w.length > 2).map((w) => w.toLowerCase());
      const tags = [...new Set([...words, 'mock'])];
      // as the engine (#138): README and license text only, READMEs first
      const rank = (name: string) => (/^readme[^.]*(\.(md|txt))?$/i.test(name) ? 0 : /^(license|licence|copying)[^.]*(\.(md|txt))?$/i.test(name) ? 1 : -1);
      const docs = p.files.filter((f) => rank(f.name) >= 0).sort((a, b) => rank(a.name) - rank(b.name)).slice(0, 2).map((f) => f.rel_path);
      const s: MetadataSuggestion = {
        title: folder.split(/[^\p{L}\p{N}]+/u).filter(Boolean).map((w) => w[0]!.toUpperCase() + w.slice(1)).join(' '),
        creator: 'Mock Creator',
        license: 'CC-BY-4.0',
        description: `Mock description for ${folder}.`,
        tags,
        new_tags: tags.filter((t) => !vocabulary.has(t)),
        model: 'mock',
        cached: false,
        sent: { thumbnail: !!p.thumb, files: p.files.length, documents: docs, sidecar: p.has_sidecar, vocabulary: vocabulary.size },
      };
      aiCache.set(key, s);
      return s;
    },
    async checkUpdate() { await delay(300); return { available: true, version: '0.2.0', notes: 'Mock release notes', date: null }; },
    async installUpdate() { await delay(300); },
    async onFileDrop() { return () => {}; },
    async setThumbnailImage(projectId, relPath) {
      await delay(60);
      const p = find(projectId);
      if (relPath && !p.files.some((x) => x.rel_path === relPath && x.kind === 'image')) throw err('not_allowed', `${relPath} is not an image of this project`);
      if (relPath !== '.meshkeep/preview.png') { captures.delete(projectId); p.files = p.files.filter((x) => x.rel_path !== '.meshkeep/preview.png'); }
      if (relPath !== '.meshkeep/cover.jpg') p.files = p.files.filter((x) => x.rel_path !== '.meshkeep/cover.jpg');
      p.thumbnail = relPath;
      if (p.thumb) thumbs.delete(p.thumb);
      p.thumb = null; failed.delete(projectId);
      p.has_sidecar = true; p.sidecar = { state: 'ok' }; p.sidecar_stamp = { mtime_unix_nanos: String(Date.now() * 1e6), size: 220 };
      const w = window as unknown as { __mockThumbPicks?: Array<string | null> }; (w.__mockThumbPicks ??= []).push(relPath);
      listeners.proj.forEach((cb) => cb({ projectId }));
      return { ...p };
    },
    async setPageThumbnail(projectId) {
      const page = await this.fetchModelPage(projectId);
      if (!page.image) throw err('page_fetch', `${page.url} names no picture`);
      const p = find(projectId);
      if (!p.files.some((x) => x.rel_path === '.meshkeep/cover.jpg')) p.files.push({ rel_path: '.meshkeep/cover.jpg', name: 'cover.jpg', kind: 'image', size: 90_000, modified: new Date().toISOString(), slicer: null, embedded_thumbnail: false });
      return this.setThumbnailImage(projectId, '.meshkeep/cover.jpg');
    },
    async setViewThumbnail(projectId, png) {
      await delay(60);
      const p = find(projectId);
      if (new Uint8Array(png, 0, 4).join(',') !== '137,80,78,71') throw err('not_allowed', 'the view capture is not a PNG');
      captures.set(projectId, png.slice(0));
      if (!p.files.some((x) => x.rel_path === '.meshkeep/preview.png')) p.files.push({ rel_path: '.meshkeep/preview.png', name: 'preview.png', kind: 'image', size: png.byteLength, modified: new Date().toISOString(), slicer: null, embedded_thumbnail: false });
      return this.setThumbnailImage(projectId, '.meshkeep/preview.png');
    },
    async resetThumbnail(projectId) {
      const p = find(projectId);
      if (p.thumb) thumbs.delete(p.thumb);
      p.thumb = null; failed.delete(projectId);
      dropFileThumbs(projectId);
      const w = window as unknown as { __mockThumbResets?: string[] }; (w.__mockThumbResets ??= []).push(projectId);
      listeners.proj.forEach((cb) => cb({ projectId }));
    },
    async clearThumbnails() { thumbs.clear(); failed.clear(); fileThumbs.clear(); for (const p of projects) p.thumb = null; listeners.lib.forEach((cb) => cb({ rootId: null, report: null, reason: 'thumbs_cleared' })); },
    async pickFolder() { return 'E:\\More Models'; },
    async getIgnorePatterns() { return ignore.slice(); },
    async setIgnorePatterns(p) { ignore = p.slice(); return ignore.slice(); },
    async getContainerDirs() { return containers.slice(); },
    async setContainerDirs(n) { containers = n.map((x) => x.trim()).filter(Boolean); return containers.slice(); },
    onScanProgress: (cb) => sub(listeners.scan, cb),
    onLibraryChanged: (cb) => sub(listeners.lib, cb),
    onProjectChanged: (cb) => sub(listeners.proj, cb),
  };
}
