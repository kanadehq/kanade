import { expect, test } from '@playwright/experimental-ct-react';
import type { Page } from 'playwright/test';

import { AgentsTableHarness } from './Agents.table.harness';

const PC = 'Pc-Mixed+&/#?日本';
const OTHER_PC = 'Pc-Other';

async function mockApi(page: Page, {
  lang = 'en', role = 'operator', features = null,
}: { lang?: string; role?: string; features?: string[] | null } = {}) {
  await page.evaluate(({ lang }) => {
    localStorage.setItem('kanade_token', 'browser-test');
    localStorage.setItem('kanade_lang', lang);
  }, { lang });
  // CT has already loaded its host page; reload so i18n reads the saved locale.
  await page.reload();
  const writes: string[] = [];
  await page.route('**/api/**', async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    if (request.method() !== 'GET') writes.push(`${request.method()} ${path}`);
    let json: unknown = [];
    if (path === '/api/auth/me') {
      json = { username: 'test', role, allowed_features: features, must_change_pw: false, mfa_enabled: false };
    } else if (path === '/api/agents') {
      json = [PC, OTHER_PC].map((pc_id) => ({ pc_id, os_family: 'windows', last_heartbeat: null }));
    } else if (path === '/api/jobs') {
      json = [{ id: 'registered-job', version: '1', description: null }];
    }
    await route.fulfill({ json, headers: { 'X-Total-Count': '2' } });
  });
  return writes;
}

for (const { name, width, lang, openRun, runJob, actions, submit } of [
  { name: 'desktop English', width: 1440, lang: 'en', openRun: 'open Run screen', runJob: 'run job', actions: `Open actions menu for ${PC}`, submit: 'POST /api/run' },
  { name: 'mobile Japanese', width: 390, lang: 'ja', openRun: '実行画面を開く', runJob: 'ジョブを実行', actions: `${PC} の操作メニューを開く`, submit: 'POST /api/run' },
]) {
  test(`${name}: row menu opens Run with the exact agent, without execution`, async ({ mount, page }, testInfo) => {
    await page.setViewportSize({ width, height: 900 });
    const writes = await mockApi(page, { lang });
    const c = await mount(<AgentsTableHarness />);
    await c.getByRole('button', { name: actions, exact: true }).click();
    await expect(page.getByRole('menuitem', { name: runJob, exact: true })).toHaveAttribute('href', `/exec?pc=${encodeURIComponent(PC)}`);
    await page.screenshot({ path: testInfo.outputPath('agent-menu.png'), fullPage: true });
    await page.getByRole('menuitem', { name: openRun, exact: true }).click();
    await expect(c.getByTestId('location')).toHaveText(`/run?pc=${encodeURIComponent(PC)}`);
    await expect(c.getByRole('combobox').first()).toHaveValue(PC);
    await expect(c.getByRole('button', { name: submit, exact: true })).toBeDisabled();
    await page.screenshot({ path: testInfo.outputPath('run-selected.png'), fullPage: true });
    // A user edit must survive subsequent form rerenders despite the original URL.
    const picker = c.getByRole('combobox').first();
    await picker.fill(OTHER_PC);
    await page.getByRole('option', { name: OTHER_PC, exact: false }).click();
    await c.getByRole('spinbutton').fill('90');
    await expect(picker).toHaveValue(OTHER_PC);
    expect(writes).toEqual([]);
  });
}

test('registered-job entry still opens Command with the selected agent', async ({ mount, page }) => {
  const writes = await mockApi(page);
  const c = await mount(<AgentsTableHarness />);
  await c.getByRole('button', { name: `Open actions menu for ${PC}`, exact: true }).click();
  await page.getByRole('menuitem', { name: 'run job', exact: true }).click();
  await expect(c.getByTestId('location')).toHaveText(`/exec?pc=${encodeURIComponent(PC)}`);
  await expect(c.getByRole('button', { name: `Remove ${PC}`, exact: true })).toBeVisible();
  expect(writes).toEqual([]);
});

for (const features of [['agents', 'run'], ['agents', 'exec']]) {
  test(`menu respects independent page access: ${features.join(', ')}`, async ({ mount, page }) => {
    await mockApi(page, { features });
    const c = await mount(<AgentsTableHarness />);
    // The operator-only import action proves that identity has resolved.
    await expect(c.getByRole('button', { name: 'Import CSV', exact: true })).toBeVisible();
    await c.getByRole('button', { name: `Open actions menu for ${PC}`, exact: true }).click();
    await expect(page.getByRole('menuitem', { name: 'open Run screen', exact: true })).toHaveCount(features.includes('run') ? 1 : 0);
    await expect(page.getByRole('menuitem', { name: 'run job', exact: true })).toHaveCount(features.includes('exec') ? 1 : 0);
  });
}

test('viewer can open Run but cannot execute even with a target and script', async ({ mount, page }) => {
  const writes = await mockApi(page, { role: 'viewer', features: ['agents', 'run'] });
  const c = await mount(<AgentsTableHarness />);
  await c.getByRole('button', { name: `Open actions menu for ${PC}`, exact: true }).click();
  await expect(page.getByRole('menuitem', { name: 'run job', exact: true })).toHaveCount(0);
  await page.getByRole('menuitem', { name: 'open Run screen', exact: true }).click();
  await expect(c.getByRole('combobox').first()).toHaveValue(PC);
  await c.getByRole('textbox').last().fill('echo test');
  await expect(c.getByRole('button', { name: 'POST /api/run', exact: true })).toBeDisabled();
  expect(writes).toEqual([]);
});

test('Run without a target starts empty and cannot execute', async ({ mount, page }) => {
  const writes = await mockApi(page);
  const c = await mount(<AgentsTableHarness initial="/run" />);
  await expect(c.getByRole('combobox').first()).toHaveValue('');
  await c.getByRole('textbox').last().fill('echo test');
  await expect(c.getByRole('button', { name: 'POST /api/run', exact: true })).toBeDisabled();
  expect(writes).toEqual([]);
});
