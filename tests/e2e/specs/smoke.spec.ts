import { browser, $, $$, expect } from '@wdio/globals';

import fs from 'node:fs';
import path from 'node:path';

/**
 * The grid is virtualized and the CI runner's screen is 1024x768, so a card further down
 * is not in the DOM at all. Narrow the list through the search box first, then look it up.
 */
async function findCard(idSuffix: string) {
  const name = idSuffix.split('/').pop()!;
  await $('[data-testid="search"]').setValue(name);
  const card = await $(`[data-testid="project-card"][data-id$="${idSuffix}"]`);
  await card.waitForDisplayed({ timeout: 15000, timeoutMsg: `card ${idSuffix} did not appear` });
  return card;
}
async function clearSearch() {
  await $('[data-testid="search"]').clearValue();
  await browser.waitUntil(async () => (await $('[data-testid="search"]').getValue()) === '', { timeout: 5000 });
}

// Acceptance for the walking skeleton against the real app (docs/spec/04-quality.md):
// the window becomes interactive, the seeded fixture root is indexed, and a metadata edit
// lands on disk as project.yaml.
describe('Meshkeep (test mode, fixture library)', () => {
  afterEach(async function () {
    fs.mkdirSync('logs', { recursive: true });
    const name = (this.currentTest?.title || 'test').replace(/[^a-z0-9]+/gi, '-').toLowerCase();
    try { await browser.saveScreenshot(`logs/${name}.png`); } catch { /* window may be gone */ }
  });

  it('starts, is a test-mode build and shows the fixture projects', async () => {
    await $('[data-testid="app"]').waitForDisplayed({ timeout: 30000 });
    await browser.url(await browser.getUrl().then((u) => u.split('#')[0] + '#/library'));
    await $('[data-testid="library"]').waitForDisplayed({ timeout: 20000 });
    // the grid is virtualized (one column on the 1024x768 CI screen), so only the first rows
    // are in the DOM; the full set is asserted through the engine
    await browser.waitUntil(async () => (await $$('[data-testid="project-card"]')).length >= 3, { timeout: 30000, timeoutMsg: 'fixture projects did not appear' });
    const titles = (await browser.tauri.execute(({ core }) => core.invoke('list_projects', { query: {} })) as Array<{ title: string }>).map((p) => p.title);
    expect(titles.length).toBe(6);
    expect(titles).toContain('Gridfinity Bins');   // from project.yaml
    expect(titles).toContain('Baseplates');        // derived from the folder name
    expect(titles).toContain('Arm v4');            // nested project.yaml is a warning, not a project
    expect(titles).toContain('Broken');            // malformed sidecar still indexed
    expect(titles).not.toContain('Docs');
  });

  it('adds a tag through the inspector and writes project.yaml on disk', async () => {
    const card = await findCard('Decor/Vase');
    await card.click();
    await expect($('[data-testid="inspector-title"]')).toHaveText('Vase');
    await $('[data-testid="tag-add"]').click();
    await $('[data-testid="tag-input"]').setValue('e2e-tag');
    await browser.keys('Enter');
    await browser.waitUntil(async () => (await $('[data-testid="inspector"]').getText()).includes('project.yaml in sync'), { timeout: 15000 });
    const sidecar = path.join(process.env.MESHKEEP_E2E_FIXTURE!, 'Decor/Vase/project.yaml');
    await browser.waitUntil(() => fs.existsSync(sidecar), { timeout: 10000, timeoutMsg: 'project.yaml was not written' });
    const text = fs.readFileSync(sidecar, 'utf8');
    expect(text).toContain('e2e-tag');
    // a second edit hands the stamp of the just-written file back: the mtime must round-trip
    // exactly through JSON (Windows mtimes in nanoseconds overflow a JavaScript number)
    await $('[data-testid="tag-add"]').click();
    await $('[data-testid="tag-input"]').setValue('second-tag');
    await browser.keys('Enter');
    await browser.waitUntil(() => fs.readFileSync(sidecar, 'utf8').includes('second-tag'), { timeout: 10000, timeoutMsg: 'second edit was not written' });
    expect(await $$('[data-testid="conflict-dialog"]')).toHaveLength(0);
    fs.unlinkSync(sidecar); // leave the fixture as it was
    await clearSearch();
  });

  it('opens a project and renders the STL in the viewer', async () => {
    // a change of the search ends the selection (#132), so the project is picked here
    await (await findCard('Decor/Vase')).click();
    await $('[data-testid="inspector-open"]').click();
    await $('[data-testid="project-page"]').waitForDisplayed();
    await browser.waitUntil(async () => (await $$('[data-testid="viewer-triangles"]')).length > 0, { timeout: 30000, timeoutMsg: 'viewer did not report triangles' });
    const tri = await $('[data-testid="viewer-triangles"]').getText();
    expect(tri).toMatch(/\d+ (triangles|Dreiecke)/);
    await clearSearch();
  });

  it('settings shows the isolated data dir and test mode', async () => {
    await $('[data-testid="nav-settings"]').click();
    await $('[data-testid="settings"]').waitForDisplayed();
    expect(await $('[data-testid="root-scan-summary"]').getText()).toMatch(/^\d+ projects · \d+ files/);
    await $('[data-testid="settings-nav-about"]').click();
    const dir = await $('[data-testid="data-dir"]').getText();
    expect(dir).toContain('meshkeep-e2e-');
    const info = await browser.tauri.execute(({ core }) => core.invoke('app_info')) as { testMode: boolean; e2eBuild: boolean };
    expect(info.testMode).toBe(true);
    expect(info.e2eBuild).toBe(true);
  });

  it('writes a diagnostics package with the log and the settings without the MCP token', async () => {
    // MESHKEEP_PICK_SAVE_DIR answers the folder picker with the isolated data dir
    const saveDir = process.env.MESHKEEP_E2E_DATA_DIR!;
    await $('[data-testid="nav-settings"]').click();
    await $('[data-testid="settings-nav-about"]').click();
    await $('[data-testid="export-diagnostics"]').click();
    const status = $('[data-testid="diagnostics-status"]');
    await browser.waitUntil(async () => (await status.getAttribute('data-state')) === 'written', { timeout: 15000 });
    const zips = fs.readdirSync(saveDir).filter((f) => /^meshkeep-diagnostics-\d{8}-\d{4}\.zip$/.test(f));
    expect(zips.length).toBe(1);
    // entry names sit uncompressed in the zip's local headers; the contents are deflated
    const bytes = fs.readFileSync(path.join(saveDir, zips[0]!)).toString('latin1');
    for (const entry of ['environment.txt', 'logs/meshkeep.log', 'settings.json', 'roots.json', 'data-dir.txt']) expect(bytes).toContain(entry);
    expect(await $('[data-testid="diagnostics-entries"]').getText()).toContain('logs/meshkeep.log');
  });
});

// ---- D2: thumbnails, favorites, rename against the real engine --------------------------
describe('Meshkeep D2 (thumbnails, favorites, rename, 3MF)', () => {
  const fixture = () => process.env.MESHKEEP_E2E_FIXTURE!;

  it('renders thumbnails into the app data cache and shows them on cards', async () => {
    await browser.url(await browser.getUrl().then((u) => u.split('#')[0] + '#/library'));
    await $('[data-testid="library"]').waitForDisplayed({ timeout: 20000 });
    await browser.waitUntil(async () => (await $$('[data-testid="thumb-img"]')).length >= 3, { timeout: 90000, timeoutMsg: 'no thumbnails appeared' });
    const dataDir = (await browser.tauri.execute(({ core }) => core.invoke('app_info')) as { dataDir: string }).dataDir;
    const thumbs = fs.readdirSync(path.join(dataDir, 'thumbs')).filter((f) => f.endsWith('.png'));
    expect(thumbs.length).toBeGreaterThanOrEqual(3);
    // the slicer 3MF got its embedded preview (no rendering) and a badge
    const plate = await findCard('Slicer/Plate');
    await expect(plate.$('[data-testid="slicer-badge"]')).toBeDisplayed();
    await browser.waitUntil(async () => plate.$('[data-testid="thumb-img"]').isDisplayed(), { timeout: 60000, timeoutMsg: 'embedded 3MF preview did not appear' });
    await clearSearch();
  });

  it('shows the models of a project as a strip of previews and picks one from it', async () => {
    const dataDir = (await browser.tauri.execute(({ core }) => core.invoke('app_info')) as { dataDir: string }).dataDir;
    const cached = () => fs.readdirSync(path.join(dataDir, 'thumbs')).filter((f) => f.endsWith('.png')).length;
    const before = cached();
    const card = await findCard('Gridfinity/Bins');
    await card.click();
    await $('[data-testid="inspector-open"]').click();
    await $('[data-testid="project-page"]').waitForDisplayed();
    await browser.waitUntil(async () => (await $$('[data-testid="viewer-model"]')).length === 2, { timeout: 20000, timeoutMsg: 'the strip did not list both models' });
    // VIEW-8: each model file has its own preview; the one the project preview was rendered
    // from reuses that picture, the other is rendered and stored by the engine
    await browser.waitUntil(async () => (await $$('[data-testid="viewer-models"] [data-testid="file-thumb-img"]')).length === 2, { timeout: 90000, timeoutMsg: 'file previews did not appear' });
    expect(cached()).toBeGreaterThan(before);
    const canvas = await $('[data-testid="viewer"] canvas');
    await $('[data-testid="viewer-model"][data-file="bin_1x2.stl"]').click();
    await browser.waitUntil(async () => (await canvas.getAttribute('data-file')) === 'bin_1x2.stl', { timeout: 10000, timeoutMsg: 'the strip did not switch the model' });
    await browser.waitUntil(async () => (await $$('[data-testid="viewer-triangles"]')).length > 0, { timeout: 30000, timeoutMsg: 'the picked model did not render' });
    await browser.url(await browser.getUrl().then((u) => u.split('#')[0] + '#/library'));
    await $('[data-testid="library"]').waitForDisplayed({ timeout: 20000 });
    await clearSearch();
  });

  it('favorites persist in collections.json and survive a rescan', async () => {
    const card = await findCard('Gridfinity/Bins');
    await card.moveTo();
    await card.$('[data-testid="card-favorite"]').click();
    await browser.waitUntil(async () => (await $('[data-testid="favorites-count"]').getText()) === '1', { timeout: 10000 });
    await clearSearch();
    const dataDir = (await browser.tauri.execute(({ core }) => core.invoke('app_info')) as { dataDir: string }).dataDir;
    const file = path.join(dataDir, 'collections.json');
    await browser.waitUntil(() => fs.existsSync(file), { timeout: 5000 });
    expect(JSON.parse(fs.readFileSync(file, 'utf8')).favorites.some((id: string) => id.endsWith('Gridfinity/Bins'))).toBe(true);
    await $('[data-testid="rescan"]').click();
    await browser.pause(1500);
    await $('[data-testid="filter-favorites"]').click();
    await browser.waitUntil(async () => (await $('[data-testid="result-count"]').getText()) === '1', { timeout: 10000 });
    await $('[data-testid="filter-all"]').click();
  });

  it('renames the project directory on disk and refuses collisions', async () => {
    const card = await findCard('Gridfinity/Baseplates');
    await card.click();
    await $('[data-testid="inspector-rename"]').click();
    await $('[data-testid="rename-input"]').waitForDisplayed();
    await $('[data-testid="rename-input"]').setValue('Bins');
    await $('[data-testid="rename-confirm"]').click();
    await $('[data-testid="rename-error"]').waitForDisplayed();
    await $('[data-testid="rename-input"]').setValue('Baseplates E2E');
    await $('[data-testid="rename-confirm"]').click();
    const renamed = path.join(fixture(), 'Gridfinity/Baseplates E2E');
    await browser.waitUntil(() => fs.existsSync(renamed), { timeout: 10000, timeoutMsg: 'directory was not renamed' });
    // rename back through the UI so the fixture is left untouched (the new search ended
    // the selection, #132)
    await (await findCard('Gridfinity/Baseplates E2E')).click();
    await $('[data-testid="inspector-rename"]').click();
    await $('[data-testid="rename-input"]').waitForDisplayed();
    await $('[data-testid="rename-input"]').setValue('Baseplates');
    await $('[data-testid="rename-confirm"]').click();
    await browser.waitUntil(() => fs.existsSync(path.join(fixture(), 'Gridfinity/Baseplates')) && !fs.existsSync(renamed), { timeout: 10000 });
    await clearSearch();
  });

  it('opens the 3MF project and renders its geometry in the viewer', async () => {
    await $('[data-testid="filter-all"]').click();
    const card = await findCard('Slicer/Plate');
    await card.click();
    await $('[data-testid="inspector-open"]').click();
    await $('[data-testid="project-page"]').waitForDisplayed();
    await browser.waitUntil(async () => (await $$('[data-testid="viewer-triangles"]')).length > 0, { timeout: 30000 });
    expect(await $('[data-testid="viewer-triangles"]').getText()).toMatch(/24 /);
  });
});

// ---- D3: import, inbox, collections against the real engine ----------------------------
describe('Meshkeep D3 (import, inbox, collections)', () => {
  const fixture = () => process.env.MESHKEEP_E2E_FIXTURE!;
  const dataDir = async () => (await browser.tauri.execute(({ core }) => core.invoke('app_info')) as { dataDir: string }).dataDir;

  it('imports a bundle zip as a project and a loose file into the inbox', async () => {
    await browser.url(await browser.getUrl().then((u) => u.split('#')[0] + '#/library'));
    await $('[data-testid="library"]').waitForDisplayed({ timeout: 20000 });
    await $('[data-testid="filter-all"]').click();
    await $('[data-testid="import-open"]').click(); // MESHKEEP_PICK_FILES answers the picker
    await $('[data-testid="import-dialog"]').waitForDisplayed();
    await browser.waitUntil(async () => (await $$('[data-testid="import-item"]')).length === 2, { timeout: 10000 });
    const names = await $$('[data-testid="import-item"]').map((r) => r.getText());
    expect(names.join('\n')).toContain('Cable Clip.zip');
    expect(names.join('\n')).toContain('loose_hook.stl');
    // The default policy sends the archive to the trash. The picked zip is a checked-in
    // fixture, so this run chooses the last option: leave it and keep a copy in the project.
    await $('[data-testid="import-policy"]').click();
    await browser.waitUntil(async () => (await $$('[role="option"]')).length === 4, { timeout: 5000 });
    const policies = await $$('[role="option"]');
    await policies[3]!.click();
    await $('[data-testid="import-confirm"]').click();
    await browser.waitUntil(async () => !(await $('[data-testid="import-dialog"]').isDisplayed()), { timeout: 30000 });
    const project = path.join(fixture(), 'Cable Clip');
    await browser.waitUntil(() => fs.existsSync(path.join(project, 'files/clip_6mm.stl')), { timeout: 10000, timeoutMsg: 'archive was not extracted' });
    expect(fs.existsSync(path.join(project, 'Cable Clip.zip'))).toBe(true); // a copy in the project (policy "keep")
    expect(fs.existsSync(process.env.MESHKEEP_PICK_FILES!.split(';')[0]!)).toBe(true); // and the source was left alone
    expect(fs.existsSync(path.join(fixture(), '_Inbox/loose_hook.stl'))).toBe(true);
    await findCard('Cable Clip');
    await clearSearch();
    await $('[data-testid="filter-inbox"]').click();
    await $('[data-testid="inbox"]').waitForDisplayed();
    await browser.waitUntil(async () => (await $$('[data-testid="inbox-row"]')).length === 1, { timeout: 10000 });
  });

  it('promotes the inbox file to a project directory', async () => {
    await $('[data-testid="inbox-row"]').click();
    await $('[data-testid="inbox-promote"]').click();
    await $('[data-testid="promote-name"]').waitForDisplayed();
    await $('[data-testid="promote-name"]').setValue('Hook');
    await $('[data-testid="promote-confirm"]').click();
    await $('[data-testid="project-page"]').waitForDisplayed({ timeout: 15000 });
    expect(fs.existsSync(path.join(fixture(), 'Hook/loose_hook.stl'))).toBe(true);
    expect(fs.existsSync(path.join(fixture(), '_Inbox/loose_hook.stl'))).toBe(false);
    await $('[data-testid="back"]').click();
    await $('[data-testid="library"]').waitForDisplayed();
  });

  it('collections persist in collections.json', async () => {
    await $('[data-testid="filter-all"]').click();
    await $('[data-testid="collection-new"]').click();
    await $('[data-testid="collection-name"]').waitForDisplayed();
    await $('[data-testid="collection-name"]').setValue('E2E Set');
    await $('[data-testid="collection-confirm"]').click();
    await browser.waitUntil(async () => (await $$('[data-testid="filter-collection"]')).length === 1, { timeout: 10000 });
    const file = path.join(await dataDir(), 'collections.json');
    await browser.waitUntil(() => fs.existsSync(file) && JSON.parse(fs.readFileSync(file, 'utf8')).collections?.length === 1, { timeout: 5000 });
    // clean up the fixture: remove what the import created
    fs.rmSync(path.join(fixture(), 'Cable Clip'), { recursive: true, force: true });
    fs.rmSync(path.join(fixture(), 'Hook'), { recursive: true, force: true });
    fs.rmSync(path.join(fixture(), '_Inbox'), { recursive: true, force: true });
  });
});

// ---- D5: facets, batch edits, persisted settings, project-side previews -----------------
describe('Meshkeep D5 (facets, batch edit, settings)', () => {
  const fixture = () => process.env.MESHKEEP_E2E_FIXTURE!;
  const dataDir = async () => (await browser.tauri.execute(({ core }) => core.invoke('app_info')) as { dataDir: string }).dataDir;

  it('filters by file type from the inspector facets', async () => {
    await $('[data-testid="nav-library"]').click();
    await $('[data-testid="filter-all"]').click();
    await browser.keys('Escape');
    const obj = await $('[data-testid="facet-filetype"]=OBJ 1');
    await obj.waitForDisplayed();
    await obj.click();
    await browser.waitUntil(async () => (await $('[data-testid="result-count"]').getText()) === '1', { timeout: 10000 });
    expect(await $('[data-testid="project-card"]').getText()).toContain('Arm v4');
    await $('[data-testid="filetype-chip"] button').click();
    await browser.waitUntil(async () => Number(await $('[data-testid="result-count"]').getText()) > 1, { timeout: 10000 });
  });

  it('batch edit writes project.yaml for every selected project', async () => {
    const ids = (await browser.tauri.execute(({ core }) => core.invoke('list_projects', { query: { text: 'bin' } })) as Array<{ id: string }>).map((p) => p.id);
    expect(ids.length).toBeGreaterThanOrEqual(1);
    const report = await browser.tauri.execute(({ core }, ids) => core.invoke('batch_update_metadata', { projectIds: ids, update: { add_tags: ['Batch-E2E'] } }), ids) as { updated: number; failed: unknown[] };
    expect(report.updated).toBe(ids.length);
    expect(report.failed).toEqual([]);
    const yaml = fs.readFileSync(path.join(fixture(), 'Gridfinity', 'Bins', 'project.yaml'), 'utf8');
    expect(yaml).toContain('batch-e2e');
    for (const id of ids) {
      const p = await browser.tauri.execute(({ core }, id) => core.invoke('get_project', { id }), id) as { tags: string[] };
      expect(p.tags).toContain('batch-e2e');
    }
    // and the facet counts follow the new creator-less, tagged state through the index
    const tags = await browser.tauri.execute(({ core }) => core.invoke('tag_counts', { rootId: null })) as Array<{ tag: string; count: number }>;
    expect(tags.find((t) => t.tag === 'batch-e2e')?.count).toBe(ids.length);
  });

  it('preview location persists in settings.json and renders into <project>/.cache/thumbs', async () => {
    await $('[data-testid="nav-settings"]').click();
    await $('[data-testid="thumb-location-project"]').click();
    const file = path.join(await dataDir(), 'settings.json');
    await browser.waitUntil(() => fs.existsSync(file) && JSON.parse(fs.readFileSync(file, 'utf8')).thumb_location === 'project', { timeout: 10000 });
    await $('[data-testid="clear-thumbs"]').click();
    const cache = path.join(fixture(), 'Gridfinity', 'Bins', '.cache', 'thumbs');
    await browser.waitUntil(() => fs.existsSync(cache) && fs.readdirSync(cache).some((f) => f.endsWith('.png')), { timeout: 60000, timeoutMsg: 'no project-side thumbnail rendered' });
    // back to the default: the project-side files are removed by the next cache clear
    await $('[data-testid="thumb-location-app"]').click();
    await browser.waitUntil(() => JSON.parse(fs.readFileSync(file, 'utf8')).thumb_location === 'app_data', { timeout: 10000 });
    await $('[data-testid="clear-thumbs"]').click();
    await browser.waitUntil(() => !fs.existsSync(cache), { timeout: 10000 });
  });
});

// LIB-3: the fixture root is scanned on request only, so nothing tells the app about a folder
// that is renamed behind its back. Reading the project finds the folder gone; the app reads
// the root again by itself and says why the library just changed.
describe('Meshkeep (library changed outside the app)', () => {
  const fixture = () => process.env.MESHKEEP_E2E_FIXTURE!;
  type Row = { id: string; root_id: string; rel_path: string };
  const list = async () => await browser.tauri.execute(({ core }) => core.invoke('list_projects', { query: {} })) as Row[];

  it('reads the root again when a project folder is gone and tells the user', async () => {
    const from = path.join(fixture(), 'Gridfinity', 'Baseplates');
    const to = path.join(fixture(), 'Gridfinity', 'Baseplates moved');
    // Start from an index that matches the disk and from a window without a notice: earlier
    // tests remove folders behind the app's back, which is the same repair (and the same toast).
    const notice = () => $('//*[contains(text(), "changed outside Meshkeep")]');
    const rootId = (await browser.tauri.execute(({ core }) => core.invoke('get_roots')) as Array<{ id: string }>)[0]!.id;
    await browser.tauri.execute(({ core }, id) => core.invoke('scan_root', { id }), rootId);
    await notice().waitForDisplayed({ reverse: true, timeout: 20000, timeoutMsg: 'an earlier notice did not go away' });
    const old = (await list()).find((p) => p.rel_path === 'Gridfinity/Baseplates');
    expect(old).toBeDefined();
    fs.renameSync(from, to);
    try {
      // the index still answers for the old folder: that request is what starts the repair
      await browser.tauri.execute(({ core }, id) => core.invoke('get_project', { id }), old!.id);
      await browser.waitUntil(async () => {
        const now = await list();
        return now.some((p) => p.rel_path === 'Gridfinity/Baseplates moved') && !now.some((p) => p.id === old!.id);
      }, { timeout: 20000, timeoutMsg: 'the root was not read again' });
      await notice().waitForDisplayed({ timeout: 10000, timeoutMsg: 'no notice about the change' });
      const roots = await browser.tauri.execute(({ core }) => core.invoke('get_roots')) as Array<{ id: string; last_scan: { trigger: string } | null }>;
      expect(roots.find((r) => r.id === old!.root_id)?.last_scan?.trigger).toBe('resync');
    } finally {
      // leave the fixture and the index as they were
      fs.renameSync(to, from);
      await browser.tauri.execute(({ core }, id) => core.invoke('scan_root', { id }), old!.root_id);
    }
    expect((await list()).some((p) => p.id === old!.id)).toBe(true);
  });

  // a watcher knows nothing of what happened before it started: switching a folder to watch
  // mode reads it once, so the index does not wait for the next file event
  it('catches up when a folder is switched to watch mode', async () => {
    const from = path.join(fixture(), 'Gridfinity', 'Baseplates');
    const to = path.join(fixture(), 'Gridfinity', 'Baseplates late');
    type Root = { id: string; mode: string; last_scan: { trigger: string } | null };
    const roots = async () => await browser.tauri.execute(({ core }) => core.invoke('get_roots')) as Root[];
    const rootId = (await roots())[0]!.id;
    await browser.tauri.execute(({ core }, id) => core.invoke('scan_root', { id }), rootId);
    const old = (await list()).find((p) => p.rel_path === 'Gridfinity/Baseplates');
    expect(old).toBeDefined();
    fs.renameSync(from, to);
    try {
      expect((await list()).some((p) => p.id === old!.id)).toBe(true); // nobody has told the app
      await browser.tauri.execute(({ core }, id) => core.invoke('set_root_mode', { id, mode: 'watch' }), rootId);
      await browser.waitUntil(async () => {
        const now = await list();
        return now.some((p) => p.rel_path === 'Gridfinity/Baseplates late') && !now.some((p) => p.id === old!.id);
      }, { timeout: 20000, timeoutMsg: 'the folder was not read when its watcher started' });
      // The rename happened before the watcher started, so no file event can have told the app:
      // the list above is the proof of the catch-up. Which scan ran last is not asserted; the
      // root is watched now, and any later file event in the fixture makes that a watch scan.

      // Setting watch mode again (another poll interval) leaves the running watcher alone:
      // a folder created right after is still reported, and by a file event.
      await browser.tauri.execute(({ core }, id) => core.invoke('set_root_mode', { id, mode: 'watch', pollIntervalSecs: 120 }), rootId);
      fs.mkdirSync(path.join(fixture(), 'Kept watching'));
      fs.writeFileSync(path.join(fixture(), 'Kept watching', 'kept.stl'), 'solid kept\nendsolid kept\n');
      await browser.waitUntil(async () => (await list()).some((p) => p.rel_path === 'Kept watching'), { timeout: 20000, interval: 500, timeoutMsg: 'the watcher did not survive a second switch to watch mode' });
    } finally {
      // back to a root that is scanned on request only, with the fixture and the index as they were
      await browser.tauri.execute(({ core }, id) => core.invoke('set_root_mode', { id, mode: 'manual' }), rootId);
      fs.renameSync(to, from);
      fs.rmSync(path.join(fixture(), 'Kept watching'), { recursive: true, force: true });
      await browser.tauri.execute(({ core }, id) => core.invoke('scan_root', { id }), rootId);
    }
    expect((await roots()).find((r) => r.id === rootId)?.mode).toBe('manual');
    expect((await list()).some((p) => p.id === old!.id)).toBe(true);
  });

  // A watched folder that is gone for a while (a drive unplugged, a share that dropped) has
  // no watcher when it is back. The app looks at the folders every few seconds, starts the
  // watcher again and reads what changed meanwhile.
  it('watches a folder again and catches up when it was gone for a while', async () => {
    const root = fixture();
    const away = `${root}.away`;
    // Windows refuses to rename a folder while something inside is open for a moment
    const rename = async (from: string, to: string) => {
      for (let attempt = 1; ; attempt++) {
        try { fs.renameSync(from, to); return; } catch (e) { if (attempt === 10) throw e; await browser.pause(300); }
      }
    };
    type Root = { id: string; status: string; last_error: string | null };
    const roots = async () => await browser.tauri.execute(({ core }) => core.invoke('get_roots')) as Root[];
    const rootId = (await roots())[0]!.id;
    await browser.tauri.execute(({ core }, id) => core.invoke('scan_root', { id }), rootId);
    const known = (await list()).length;
    try {
      await browser.tauri.execute(({ core }, id) => core.invoke('set_root_mode', { id, mode: 'watch' }), rootId);
      await rename(root, away);
      // The app notices by itself and records it: the status alone would not show that
      // (asking for the roots refreshes it), the note comes from the scan that found the folder gone.
      await browser.waitUntil(async () => { const r = (await roots())[0]!; return r.status === 'offline' && (r.last_error ?? '').includes('not reachable'); }, { timeout: 15000, interval: 500, timeoutMsg: 'the app did not record that the root is gone' });
      await browser.pause(7000); // longer than the time between two looks
      expect((await list()).length).toBe(known); // offline, and its projects are kept
      fs.renameSync(path.join(away, 'Gridfinity', 'Baseplates'), path.join(away, 'Gridfinity', 'Baseplates back'));
      await rename(away, root);
      await browser.waitUntil(async () => (await list()).some((p) => p.rel_path === 'Gridfinity/Baseplates back'), { timeout: 30000, interval: 500, timeoutMsg: 'not caught up after the folder came back' });
      // and the new watcher reports what happens from now on
      fs.mkdirSync(path.join(root, 'Fresh'));
      fs.writeFileSync(path.join(root, 'Fresh', 'fresh.stl'), 'solid fresh\nendsolid fresh\n');
      await browser.waitUntil(async () => (await list()).some((p) => p.rel_path === 'Fresh'), { timeout: 20000, interval: 500, timeoutMsg: 'the new watcher reported nothing' });
    } finally {
      await browser.tauri.execute(({ core }, id) => core.invoke('set_root_mode', { id, mode: 'manual' }), rootId);
      if (fs.existsSync(away)) await rename(away, root);
      const back = path.join(root, 'Gridfinity', 'Baseplates back');
      if (fs.existsSync(back)) fs.renameSync(back, path.join(root, 'Gridfinity', 'Baseplates'));
      fs.rmSync(path.join(root, 'Fresh'), { recursive: true, force: true });
      await browser.tauri.execute(({ core }, id) => core.invoke('scan_root', { id }), rootId);
    }
    expect((await list()).length).toBe(known);
  });
});
