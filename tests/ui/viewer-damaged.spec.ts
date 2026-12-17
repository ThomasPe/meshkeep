import { expect, test, type Page } from '@playwright/test';

// What the viewer says about an STL that is damaged or no STL at all (#142). The mock backend
// serves `?sample=<url>` as the model files of one project; the tests answer that address.
const SAMPLE = '/__sample.stl';

/** A binary STL that announces `announced` triangles and holds `held`, plus a piece of the next. */
function cutStl(announced: number, held: number): Buffer {
  const out = Buffer.alloc(84 + held * 50 + 20);
  out.writeUInt32LE(announced, 80);
  for (let i = 0; i < held; i++) {
    const at = 84 + i * 50;
    out.writeFloatLE(1, at + 8); // normal 0 0 1
    const corners = [[i * 10, 0, 0], [i * 10 + 10, 0, i], [i * 10, 10, 5]];
    corners.flat().forEach((value, k) => out.writeFloatLE(value, at + 12 + k * 4));
  }
  return out;
}

async function openWith(page: Page, body: Buffer, lang: 'en' | 'de') {
  await page.addInitScript((l) => { localStorage.setItem('mm.lang', l); localStorage.setItem('mm.theme', 'light'); }, lang);
  await page.route(`**${SAMPLE}`, (route) => route.fulfill({ status: 200, contentType: 'model/stl', body }));
  await page.goto(`/?sample=${encodeURIComponent(SAMPLE)}#/library`);
  await expect(page.getByTestId('library')).toBeVisible();
  await page.getByTestId('project-card').filter({ hasText: 'Robotic Arm v4' }).dblclick();
}

test('a file cut short is shown as far as it goes, and the viewer says what is missing', async ({ page }) => {
  await openWith(page, cutStl(10, 6), 'en');
  await expect(page.getByTestId('viewer-triangles')).toHaveText('6 triangles', { timeout: 30_000 });
  await expect(page.getByTestId('viewer-incomplete')).toHaveText('File cut short: 4 triangles missing');
});

test('a whole file carries no such note', async ({ page }) => {
  const whole = cutStl(6, 6).subarray(0, 84 + 6 * 50);
  await openWith(page, Buffer.from(whole), 'en');
  await expect(page.getByTestId('viewer-triangles')).toHaveText('6 triangles', { timeout: 30_000 });
  await expect(page.getByTestId('viewer-incomplete')).toHaveCount(0);
});

test('a file that is no STL is refused in the language of the window', async ({ page }) => {
  // bytes without a pattern, as an archive named .stl has them
  const noise = Buffer.from(Array.from({ length: 5000 }, (_, i) => (i * 197 + 91) % 256));
  await openWith(page, noise, 'de');
  await expect(page.getByTestId('viewer-status')).toContainText('ist aber keines', { timeout: 30_000 });
  await expect(page.getByTestId('viewer-triangles')).toHaveCount(0);
});

test('an STL without a triangle is an error, not an empty viewer', async ({ page }) => {
  await openWith(page, Buffer.alloc(84), 'de');
  await expect(page.getByTestId('viewer-status')).toContainText('enthält keine Dreiecke', { timeout: 30_000 });
  await expect(page.getByTestId('viewer-triangles')).toHaveCount(0);
});
