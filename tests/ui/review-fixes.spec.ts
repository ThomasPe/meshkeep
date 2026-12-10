import { expect, test, type Page } from '@playwright/test';

// The bugs of the codebase review a user runs into (tracker #113, group 2). One test per
// issue, named by it; each fails on the code before its fix.

test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => { localStorage.setItem('mm.lang', 'en'); localStorage.setItem('mm.theme', 'light'); });
  await page.goto('/#/library');
  await expect(page.getByTestId('library')).toBeVisible();
});

const ARM = 'r1:Projects/Robotics/Arm v4';
const VASE = 'r1:Projects/Decor/Vase';
const card = (page: Page, title: string) => page.getByTestId('project-card').filter({ hasText: title });
const openProject = async (page: Page, title: string) => {
  await card(page, title).dblclick();
  await expect(page.getByTestId('project-page')).toBeVisible();
  await expect(page.getByTestId('project-title')).toHaveText(title);
};
/** Clicks an entry of a sub-menu the way a hand gets there (a jump across the gap closes it). */
const pickInSubmenu = async (page: Page, testId: string) => {
  const entry = page.getByTestId(testId);
  const box = (await entry.boundingBox())!;
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2, { steps: 5 });
  await entry.click();
};

test('#122: a collection can be created from a project page, by its actions and by the sidebar', async ({ page }) => {
  await openProject(page, 'Decorative Vase');
  // "New collection…" among the project's actions used to do nothing here: the dialog lived
  // on the library page only
  await page.getByTestId('project-more').click();
  await page.getByTestId('project-add-to-collection').hover();
  await pickInSubmenu(page, 'project-new-collection');
  await page.getByTestId('collection-name').fill('Shelf');
  await page.getByTestId('collection-confirm').click();
  await expect(page.getByText('Collection “Shelf” created')).toBeVisible();
  await expect(page.getByTestId('project-page')).toBeVisible(); // made for this project: the page stays
  await page.getByTestId('filter-collection').filter({ hasText: 'Shelf' }).click();
  await expect(page.getByTestId('library')).toBeVisible();
  await expect(page.getByTestId('project-card')).toHaveCount(1);
  await expect(page.getByTestId('project-card')).toContainText('Decorative Vase');

  // the sidebar's "+" on a project page: the new collection is where the user lands
  await openProject(page, 'Decorative Vase');
  await page.getByTestId('collection-new').click();
  await page.getByTestId('collection-name').fill('Bench');
  await page.getByTestId('collection-confirm').click();
  await expect(page.getByTestId('library')).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Bench' })).toBeVisible();
  await expect(page.getByTestId('empty')).toContainText('This collection is empty');
});

test('#124: a changed source file gets a new picture on its card', async ({ page }) => {
  const img = card(page, 'Decorative Vase').getByTestId('thumb-img');
  await expect(img).toBeVisible({ timeout: 30_000 });
  const before = await img.getAttribute('src');
  // the file is overwritten, the watcher rescans, the queue renders it again; the picture is
  // stored under the key of the old one, which the card kept showing until a restart
  await page.evaluate((id) => (window as unknown as { __mockChangeSource: (id: string) => void }).__mockChangeSource(id), VASE);
  await expect.poll(() => img.getAttribute('src').catch(() => null), { timeout: 30_000 }).not.toBe(before);
  await expect(img).toBeVisible();
  expect(await img.evaluate((el: HTMLImageElement) => el.decode().then(() => el.naturalWidth))).toBeGreaterThan(0);
});

test('#124: a picture of the file as it was is not stored for the file as it is', async ({ page }) => {
  const img = card(page, 'Decorative Vase').getByTestId('thumb-img');
  await expect(img).toBeVisible({ timeout: 30_000 });
  const before = await img.getAttribute('src');
  // The file changes once more while its job is out (it is still being copied): the result
  // of that job is of the old state. The engine turns it away and hands the project out
  // again; the queue goes another round instead of stopping on "nothing moved".
  await page.evaluate((id) => {
    const w = window as unknown as { __mockChangeSource: (id: string) => void; __mockAfterThumbQueue?: (jobs: Array<{ project_id: string }>) => void };
    let again = true;
    w.__mockAfterThumbQueue = (jobs) => { if (again && jobs.some((j) => j.project_id === id)) { again = false; w.__mockChangeSource(id); } };
    w.__mockChangeSource(id);
  }, VASE);
  await expect.poll(() => page.evaluate(() => (window as unknown as { __mockThumbDiscards?: string[] }).__mockThumbDiscards ?? [])).toEqual([VASE]);
  // rendered again for the state that is there now: the card gets that picture
  await expect.poll(() => img.getAttribute('src').catch(() => null), { timeout: 30_000 }).not.toBe(before);
  await expect(img).toBeVisible();
  expect(await page.evaluate(() => (window as unknown as { __mockThumbDiscards?: string[] }).__mockThumbDiscards)).toEqual([VASE]); // turned away once, not again and again
});

test('#125: in a smart collection the star answers at once, and an edit that ends membership removes the card', async ({ page }) => {
  await page.getByTestId('filter-smart').filter({ hasText: 'Gridfinity PLA' }).click();
  await expect(page.getByTestId('result-count')).toHaveText('3');
  const first = page.getByTestId('project-card').first();
  const title = (await first.locator('h4').textContent())!;
  const star = first.getByTestId('card-favorite');
  await first.hover();
  await expect(star).toHaveAttribute('aria-pressed', 'false');
  await star.click();
  await expect(star).toHaveAttribute('aria-pressed', 'true');
  await star.click();
  await expect(star).toHaveAttribute('aria-pressed', 'false');

  // the collection is "tagged gridfinity": without the tag the project is not in it
  await first.click();
  await expect(page.getByTestId('inspector-title')).toHaveText(title);
  await page.getByTestId('tag-editor').getByTestId('tag').filter({ hasText: 'gridfinity' }).getByTestId('tag-remove').click();
  await expect(page.getByTestId('result-count')).toHaveText('2');
  await expect(card(page, title)).toHaveCount(0);
  // and it leaves the selection with the list: the inspector would go on offering Rename
  // and Delete for a project that is not in view (#132)
  await expect(page.getByTestId('inspector-title')).toHaveCount(0);
  await expect(page.getByTestId('status-selected')).toHaveCount(0);
});

test('#126: a file that cannot be rendered does not keep the previous model on screen', async ({ page }) => {
  await openProject(page, 'Robotic Arm v4');
  const canvas = page.getByTestId('viewer').locator('canvas');
  await expect(page.getByTestId('viewer-triangles')).toBeVisible({ timeout: 30_000 });
  await expect.poll(async () => Number(await canvas.getAttribute('data-triangles'))).toBeGreaterThan(0);
  // a format the viewer has no parser for shows up in the project and is picked in the strip
  await page.evaluate((id) => (window as unknown as { __mockAddFile: (id: string, name: string, size: number) => void }).__mockAddFile(id, 'bracket.ply', 4_000_000), ARM);
  await page.locator('[data-testid="viewer-model"][data-file="bracket.ply"]').click();
  await expect(canvas).toHaveAttribute('data-file', 'bracket.ply');
  await expect(page.getByTestId('viewer-status')).toContainText('PLY');
  await expect(canvas).toHaveAttribute('data-triangles', '0');
  // and a model that can be rendered comes back
  await page.locator('[data-testid="viewer-model"][data-file="base.stl"]').click();
  await expect(page.getByTestId('viewer-triangles')).toBeVisible({ timeout: 30_000 });
  await expect.poll(async () => Number(await canvas.getAttribute('data-triangles'))).toBeGreaterThan(0);
});

test('#128: Ctrl+K reaches the search from a project with several models', async ({ page }) => {
  await openProject(page, 'Robotic Arm v4');
  // the strip of models is a listbox that is part of the page; it counted as an open overlay
  // and switched every hotkey off
  await expect(page.getByTestId('viewer-models')).toBeVisible();
  await page.getByTestId('project-title').click();
  await page.keyboard.press('Control+k');
  await expect(page.getByTestId('search')).toBeFocused();
  // an open select still keeps the keys to itself
  await page.keyboard.press('Escape');
  await page.getByTestId('field-license').click();
  await expect(page.getByRole('listbox')).toBeVisible();
  await page.keyboard.press('Control+k');
  await expect(page.getByTestId('search')).not.toBeFocused();
  await page.keyboard.press('Escape');
});

test('#129: a tag edit in the inspector that meets a changed project.yaml offers the choice', async ({ page }) => {
  const touch = () => page.evaluate((id) => { const w = window as unknown as { __mockTouched?: Set<string> }; (w.__mockTouched ??= new Set()).add(id); }, ARM);
  const addTag = async (tag: string) => {
    await page.getByTestId('tag-add').click();
    await page.getByTestId('tag-input').fill(tag);
    await page.getByTestId('tag-input').press('Enter');
  };
  const tag = (name: string) => page.getByTestId('tag-editor').getByTestId('tag').filter({ hasText: name });
  await card(page, 'Robotic Arm v4').click();
  await expect(page.getByTestId('inspector-title')).toHaveText('Robotic Arm v4');

  // it used to end in an error toast, with no way to go on
  await touch();
  await addTag('lost');
  await expect(page.getByTestId('conflict-dialog')).toBeVisible();
  await page.getByTestId('conflict-reload').click();
  await expect(page.getByTestId('conflict-dialog')).toHaveCount(0);
  await expect(tag('lost')).toHaveCount(0);
  await expect(tag('robotics')).toBeVisible();

  // after the reload the next edit goes through
  await addTag('kept');
  await expect(page.getByText('project.yaml saved')).toBeVisible();
  await expect(tag('kept')).toBeVisible();
  await expect(page.getByTestId('conflict-dialog')).toHaveCount(0);

  // and "overwrite" writes the edit over what changed on disk
  await touch();
  await addTag('mine');
  await expect(page.getByTestId('conflict-dialog')).toBeVisible();
  await page.getByTestId('conflict-overwrite').click();
  await expect(page.getByTestId('conflict-dialog')).toHaveCount(0);
  await expect(tag('mine')).toBeVisible();
});

test('#129: the form keeps a dismissed conflict in sight instead of asking again and again', async ({ page }) => {
  await openProject(page, 'Robotic Arm v4');
  const status = page.getByTestId('autosave-status');
  await page.evaluate((id) => { const w = window as unknown as { __mockTouched?: Set<string> }; (w.__mockTouched ??= new Set()).add(id); }, ARM);
  await page.getByTestId('field-creator').fill('Someone Else');
  await expect(page.getByTestId('conflict-dialog')).toBeVisible({ timeout: 5000 });
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('conflict-dialog')).toHaveCount(0);
  // closed is not answered: the edit is not saved, the status says why, and typing on does
  // not bring the dialog back with every keystroke
  await expect(status).toHaveAttribute('data-state', 'conflict');
  await page.getByTestId('field-creator').fill('Someone Else Entirely');
  await page.waitForTimeout(1800);
  await expect(page.getByTestId('conflict-dialog')).toHaveCount(0);
  await expect(status).toHaveAttribute('data-state', 'conflict');
  const saves = await page.evaluate(() => (window as unknown as { __mockUpdates?: unknown[] }).__mockUpdates?.length ?? 0);
  await page.waitForTimeout(1200);
  expect(await page.evaluate(() => (window as unknown as { __mockUpdates?: unknown[] }).__mockUpdates?.length ?? 0)).toBe(saves);
  // the status is the way back to the choice
  await page.getByTestId('autosave-resolve').click();
  await expect(page.getByTestId('conflict-dialog')).toBeVisible();
  await page.getByTestId('conflict-overwrite').click();
  await expect(page.getByTestId('conflict-dialog')).toHaveCount(0);
  await expect(status).toHaveAttribute('data-state', 'saved', { timeout: 5000 });
  await expect(page.getByTestId('field-creator')).toHaveValue('Someone Else Entirely');
});

test('#129: a conflict stays open when the file is read again, until the user answers', async ({ page }) => {
  await openProject(page, 'Robotic Arm v4');
  const status = page.getByTestId('autosave-status');
  await page.evaluate((id) => { const w = window as unknown as { __mockTouched?: Set<string> }; (w.__mockTouched ??= new Set()).add(id); }, ARM);
  await page.getByTestId('field-creator').fill('Mine');
  await expect(page.getByTestId('conflict-dialog')).toBeVisible({ timeout: 5000 });
  const saves = () => page.evaluate(() => (window as unknown as { __mockUpdates?: unknown[] }).__mockUpdates?.length ?? 0);
  const before = await saves();

  // the watcher tells the window about the other program's write a moment later: the
  // project is read again, with a new stamp and the other program's creator
  await page.evaluate((id) => (window as unknown as { __mockExternalEdit: (id: string, patch: object) => void }).__mockExternalEdit(id, { creator: 'Theirs', license: 'MIT' }), ARM);
  await page.waitForTimeout(1800);
  // that is no answer: the question is still there, and nothing was written over "Theirs"
  await expect(page.getByTestId('conflict-dialog')).toBeVisible();
  await expect(status).toHaveAttribute('data-state', 'conflict');
  expect(await saves()).toBe(before);
  // what the user typed is kept; the field they did not touch follows the file
  await expect(page.getByTestId('field-creator')).toHaveValue('Mine');

  await page.getByTestId('conflict-overwrite').click();
  await expect(page.getByTestId('conflict-dialog')).toHaveCount(0);
  await expect(status).toHaveAttribute('data-state', 'saved', { timeout: 5000 });
  await expect(page.getByTestId('field-creator')).toHaveValue('Mine');
});

test('#129: the question is asked even when the window hears late that the save was taken back', async ({ page }) => {
  // For the length of a save the page holds the values the save hopes for, and takes them
  // back a zero timer after the save failed. Where that timer ran after the render that
  // opens the conflict (CI did that, a fast machine did not), the form saw nothing left to
  // save and closed the question unasked. Here every zero timer runs late.
  await page.addInitScript(() => {
    const real = window.setTimeout.bind(window);
    (window as unknown as { setTimeout: unknown }).setTimeout = (cb: TimerHandler, ms?: number, ...rest: unknown[]) => real(cb, ms ? ms : 30, ...rest);
  });
  await page.reload();
  await expect(page.getByTestId('library')).toBeVisible();
  await openProject(page, 'Robotic Arm v4');
  await page.evaluate((id) => { const w = window as unknown as { __mockTouched?: Set<string> }; (w.__mockTouched ??= new Set()).add(id); }, ARM);
  await page.getByTestId('field-creator').fill('Mine');
  await expect(page.getByTestId('conflict-dialog')).toBeVisible({ timeout: 5000 });
  await expect(page.getByTestId('autosave-status')).toHaveAttribute('data-state', 'conflict');
});

test('#130: the sort control always names the order in use, in a collection and outside', async ({ page }) => {
  const sort = page.getByTestId('sort');
  const pick = async (key: string) => { await sort.click(); await page.getByTestId(`sort-${key}`).click(); };
  await expect(sort).toContainText('Date modified');
  await page.getByTestId('filter-collection').click();
  await expect(sort).toContainText('Collection order');
  // another order inside the collection belongs to collections; the library keeps its own
  await pick('title');
  await expect(sort).toContainText('Title');
  await expect(page.getByTestId('reorder-handle')).toHaveCount(0);
  await page.getByTestId('filter-all').click();
  await expect(sort).toContainText('Date modified'); // was empty: "collection order" is no order of the library
  await pick('size');
  await page.getByTestId('filter-collection').click();
  await expect(sort).toContainText('Title');
  await pick('collection');
  await expect(page.getByTestId('reorder-handle').first()).toBeVisible();
  await page.getByTestId('filter-all').click();
  await expect(sort).toContainText('Size');
  // the library's list never offers the manual order
  await sort.click();
  await expect(page.getByTestId('sort-modified')).toBeVisible();
  await expect(page.getByTestId('sort-collection')).toHaveCount(0);
  await page.keyboard.press('Escape');
  // and both survive a reload
  await page.reload();
  await expect(page.getByTestId('sort')).toContainText('Size');
});

test('#131: Enter and Space on a card\'s own buttons press the button, not the card', async ({ page }) => {
  const vase = card(page, 'Decorative Vase');
  await vase.hover();
  const star = vase.getByTestId('card-favorite');
  await star.focus();
  await page.keyboard.press('Enter');
  await expect(star).toHaveAttribute('aria-pressed', 'true');
  await expect(page.getByTestId('library')).toBeVisible(); // Enter used to open the project as well
  await expect(page.getByTestId('project-page')).toHaveCount(0);
  await page.keyboard.press('Space');
  await expect(star).toHaveAttribute('aria-pressed', 'false');
  // the check mark: Space selects, and only that
  const check = vase.getByTestId('card-select');
  await check.focus();
  await page.keyboard.press('Space');
  await expect(page.getByTestId('status-selected')).toHaveText('1 selected');
  await expect(page.getByTestId('project-page')).toHaveCount(0);
  // the card itself still opens on Enter
  await vase.focus();
  await page.keyboard.press('Enter');
  await expect(page.getByTestId('project-page')).toBeVisible();
  await page.getByTestId('back').click();

  // the same in the list
  await page.getByTestId('view-list').click();
  const row = page.getByTestId('project-row').filter({ hasText: 'Decorative Vase' });
  await row.hover();
  await row.getByTestId('row-favorite').focus();
  await page.keyboard.press('Enter');
  await expect(row.getByTestId('row-favorite')).toHaveAttribute('aria-pressed', 'true');
  await expect(page.getByTestId('project-page')).toHaveCount(0);
  await page.getByTestId('view-grid').click();
});

test('#132: a selection does not outlive the filter that showed it, nor the library page', async ({ page }) => {
  await card(page, 'Decorative Vase').click();
  await expect(page.getByTestId('inspector-title')).toHaveText('Decorative Vase');
  await expect(page.getByTestId('status-selected')).toHaveText('1 selected');
  // the project is filtered out of view: Delete and F2 would still have acted on it
  await page.getByTestId('search').fill('robo');
  await expect(page.getByTestId('result-count')).toHaveText('1');
  await expect(page.getByTestId('status-selected')).toHaveCount(0);
  await expect(page.getByTestId('inspector-title')).toHaveCount(0);
  await page.getByTestId('library').click({ position: { x: 5, y: 5 } });
  await page.keyboard.press('Delete');
  await expect(page.getByTestId('delete-dialog')).toHaveCount(0);

  // a tag filter does the same
  await page.getByTestId('search-chip-clear').click();
  await card(page, 'Decorative Vase').click();
  await expect(page.getByTestId('status-selected')).toHaveText('1 selected');
  await card(page, 'Gridfinity Baseplates').locator('[data-testid="card-tag"][data-tag="gridfinity"]').click();
  await expect(page.getByTestId('tag-chip')).toBeVisible();
  await expect(page.getByTestId('status-selected')).toHaveCount(0);

  // the count belongs to the library: Settings does not carry "1 selected" along
  await page.getByTestId('tag-chip-clear').click();
  await card(page, 'Decorative Vase').click();
  await expect(page.getByTestId('status-selected')).toHaveText('1 selected');
  await page.getByTestId('nav-settings').click();
  await expect(page.getByTestId('statusbar')).toBeVisible();
  await expect(page.getByTestId('status-selected')).toHaveCount(0);
});

test('#135: a start that had to repair something says so, once, until dismissed', async ({ page }) => {
  await page.addInitScript(() => {
    (window as unknown as { __mockStartupNotices: unknown[] }).__mockStartupNotices = [
      { kind: 'store_reset', file: 'collections.json', kept: 'collections.json.broken-1765000000' },
      { kind: 'index_rebuilt' },
    ];
  });
  await page.reload();
  await expect(page.getByTestId('library')).toBeVisible();
  const reset = page.locator('[data-sonner-toast]').filter({ hasText: 'Favorites and collections could not be read' });
  await expect(reset).toContainText('collections.json.broken-1765000000');
  await expect(page.locator('[data-sonner-toast]').filter({ hasText: 'index was damaged' })).toBeVisible();
  // they do not go away by themselves
  await page.waitForTimeout(6000);
  await expect(reset).toBeVisible();
});

test('#138: the suggestion dialog lists the tag vocabulary among what was sent', async ({ page }) => {
  await page.goto('/#/settings/ai');
  await expect(page.getByTestId('ai-sent')).toContainText('the tags your library already uses');
  await page.getByTestId('ai-key').fill('sk-ant-mock-key');
  await page.getByTestId('ai-key-save').click();
  await expect(page.getByTestId('ai-key-status')).toHaveAttribute('data-state', 'stored');
  await page.getByTestId('nav-library').click();
  await card(page, 'Decorative Vase').click({ button: 'right' });
  await page.getByTestId('menu-suggest').click();
  await expect(page.getByTestId('suggest-dialog')).toContainText(/Sent: .*\d+ tags your library uses/, { timeout: 10_000 });
});

test('#154: a sync problem of a folder is worded in the language of the window', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('mm.lang', 'de'));
  await page.reload();
  await page.evaluate(() => (window as unknown as { __mockHoldOffline: (rootId: string) => void }).__mockHoldOffline('r1'));
  await page.getByTestId('nav-settings').click();
  const problem = page.locator('[data-testid="root-error"][data-kind="empty"]');
  await expect(problem).toBeVisible();
  await expect(problem).not.toContainText('folder is empty');
  await expect(problem).toContainText('leer');
  // the engine's own message stays at hand for a report
  await expect(problem).toHaveAttribute('title', /folder is empty/);
});
