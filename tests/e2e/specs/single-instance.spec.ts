import { browser, $, expect } from '@wdio/globals';

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

// #134: one running app per user. Two of them held the same settings, favorites and index
// and wrote over each other. A second start now hands over to the running app and exits
// before it opens anything. The suite runs with the guard on (`MESHKEEP_SINGLE_INSTANCE`,
// see wdio.conf.ts); test mode alone leaves it off. The e2e build has an identifier of its
// own, which is what the guard goes by: an installed Meshkeep that is open counts as another
// app, and neither ends the other.
describe('Meshkeep single instance', () => {
  it('a second start exits, opens nothing, and the running window keeps its state', async () => {
    await $('[data-testid="app"]').waitForDisplayed({ timeout: 30000 });
    await browser.url(await browser.getUrl().then((u) => u.split('#')[0] + '#/library'));
    await $('[data-testid="library"]').waitForDisplayed({ timeout: 20000 });
    await $('[data-testid="search"]').setValue('Arm');
    await browser.waitUntil(async () => (await $('[data-testid="result-count"]').getText()) === '1', { timeout: 15000, timeoutMsg: 'the search did not narrow the library' });

    // a data folder of its own: had the second one started for real, its index would be in there
    const otherData = fs.mkdtempSync(path.join(os.tmpdir(), 'meshkeep-e2e-second-'));
    const second = spawn(process.env.MESHKEEP_E2E_APP!, ['--test-mode'], { env: { ...process.env, MESHKEEP_DATA_DIR: otherData }, stdio: 'ignore' });
    const code = await new Promise<number | null>((resolve, reject) => {
      const timer = setTimeout(() => { second.kill(); reject(new Error('the second instance kept running')); }, 30000);
      second.on('exit', (c) => { clearTimeout(timer); resolve(c); });
      second.on('error', (e) => { clearTimeout(timer); reject(e); });
    });
    expect(code).toBe(0);
    expect(fs.readdirSync(otherData)).toEqual([]);

    // the first one is still the app that answers, on its own data, with the window as it was
    const info = await browser.tauri.execute(({ core }) => core.invoke('app_info')) as { dataDir: string; testMode: boolean };
    expect(path.resolve(info.dataDir)).toBe(path.resolve(process.env.MESHKEEP_E2E_DATA_DIR!));
    expect(await $('[data-testid="search"]').getValue()).toBe('Arm');
    expect(await $('[data-testid="result-count"]').getText()).toBe('1');
    await $('[data-testid="search"]').clearValue();
    fs.rmSync(otherData, { recursive: true, force: true });
  });
});
