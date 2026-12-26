import { expect, test } from '@playwright/experimental-ct-react';
import type { Page } from 'playwright/test';

import { AgentInstallHost } from './AgentInstall.ct.harness';

const attemptsPath = '/api/agents/install-attempts';
const attempts = Array.from({ length: 8 }, (_, index) => ({
  id: `00000000-0000-0000-0000-${String(index + 1).padStart(12, '0')}`,
  created_at: 1793400000 - index * 60,
  expires_at: 1793403600 - index * 60,
  os: 'linux',
  status: 'succeeded',
}));

async function setup(page: Page, role: 'operator' | 'viewer') {
  await page.evaluate(() => localStorage.setItem('kanade_token', 'installer-test-token'));
  let allowedFeatures = ['agent-install'];
  const historyRequests: string[] = [];
  const unexpectedRequests: string[] = [];
  await page.route('**/api/**', (route) => {
    const request = route.request();
    const { pathname, searchParams } = new URL(request.url());
    const method = request.method();
    if (pathname === attemptsPath || pathname.startsWith(`${attemptsPath}/`)) {
      historyRequests.push(pathname);
    }
    if (method === 'GET') {
      if (pathname === '/api/auth/me') {
        return route.fulfill({
          json: { username: 'installer', role, must_change_pw: false, mfa_enabled: false, allowed_features: allowedFeatures },
        });
      }
      if (pathname === '/api/command-signing') return route.fulfill({ json: {} });
      if (pathname === attemptsPath) return route.fulfill({ json: attempts });
      const attemptIndex = attempts.findIndex(({ id }) => pathname === `${attemptsPath}/${id}`);
      if (attemptIndex !== -1) {
        const stage = attemptIndex === 0 ? 'complete' : 'download';
        return route.fulfill({ json: [{ seq: 1, stage, outcome: 'succeeded', exit_code: 0, received_at: 1793400000 }] });
      }
      if (role === 'viewer' && pathname === '/api/agents/installer' &&
          searchParams.get('os') === 'linux' && searchParams.get('arch') === 'aarch64') {
        return route.fulfill({
          headers: { 'Content-Disposition': 'attachment; filename="installer-linux-aarch64.tar.gz"' },
          body: 'installer fixture',
        });
      }
    }
    unexpectedRequests.push(`${method} ${pathname}${searchParams.size ? `?${searchParams}` : ''}`);
    return route.fulfill({ status: 404 });
  });
  return { historyRequests, unexpectedRequests, setFeatures: (features: string[]) => { allowedFeatures = features; } };
}

test('installation stays above the fold until an operator opens records', async ({ mount, page }) => {
  await page.setViewportSize({ width: 1280, height: 640 });
  await page.clock.install();
  const { historyRequests, unexpectedRequests, setFeatures } = await setup(page, 'operator');
  const component = await mount(<AgentInstallHost />);
  const tabs = component.getByRole('tablist', { name: 'Agent install sections' });
  const installTab = tabs.getByRole('tab', { name: 'Install', exact: true });
  const historyTab = tabs.getByRole('tab', { name: 'Installation records' });
  const instructions = component.getByText('How to install', { exact: true });

  await expect(installTab).toHaveAttribute('aria-selected', 'true');
  await expect(instructions).toBeInViewport({ ratio: 1 });
  await expect(component.getByRole('tabpanel', { name: 'Install', exact: true })
    .locator('ol > li').first()).toBeInViewport({ ratio: 1 });
  await expect(component.getByText('Installation logs', { exact: true })).toHaveCount(0);
  await component.getByRole('button', { name: 'Linux', exact: true }).click();
  await component.getByLabel('Architecture').selectOption('aarch64');
  expect(historyRequests).toEqual([]);

  await installTab.focus();
  await installTab.press('End');
  await expect(historyTab).toBeFocused();
  const history = component.getByRole('tabpanel', { name: 'Installation records' });
  const rows = history.getByRole('button', { expanded: true }).or(history.getByRole('button', { expanded: false }));
  await expect(rows).toHaveCount(attempts.length);
  await expect(instructions).toBeHidden();
  await expect(history.getByText(attempts[0].id, { exact: true })).toBeVisible();
  await expect(history.getByText('Installer finished · Installer completed', { exact: true })).toBeVisible();
  await rows.nth(1).click();
  await expect(history.getByText(attempts[1].id, { exact: true })).toBeVisible();
  await expect(history.getByText('Download installer · Installer completed', { exact: true })).toBeVisible();
  await expect(history.getByText(attempts[0].id, { exact: true })).toHaveCount(0);
  expect(historyRequests).toEqual(expect.arrayContaining([
    attemptsPath, `${attemptsPath}/${attempts[0].id}`, `${attemptsPath}/${attempts[1].id}`,
  ]));

  await historyTab.press('ArrowRight');
  await expect(installTab).toBeFocused();
  await expect(instructions).toBeInViewport();
  await expect(component.getByLabel('Architecture')).toHaveValue('aarch64');
  await expect(component.getByText('Installation logs', { exact: true })).toHaveCount(0);
  const requestCount = historyRequests.length;
  await page.clock.fastForward(6000);
  expect(historyRequests).toHaveLength(requestCount);

  await historyTab.click();
  await expect(history.getByText(attempts[0].id, { exact: true })).toBeVisible();
  setFeatures(['audit']);
  await component.getByRole('button', { name: 'Refresh identity' }).click();
  await expect(tabs).toHaveCount(0);
  await expect(instructions).toBeInViewport();
  await expect(component.getByText('Installation logs', { exact: true })).toHaveCount(0);
  setFeatures(['agent-install']);
  await component.getByRole('button', { name: 'Refresh identity' }).click();
  await expect(installTab).toHaveAttribute('aria-selected', 'true');
  expect(unexpectedRequests).toEqual([]);
});

test('installer-only viewers can download and copy without access to records', async ({ mount, page, context }) => {
  const { historyRequests, unexpectedRequests } = await setup(page, 'viewer');
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const component = await mount(<AgentInstallHost />);
  await expect(component.getByLabel('Resolved role')).toHaveText('viewer');
  await expect(component.getByRole('tablist')).toHaveCount(0);
  await expect(component.getByText('How to install', { exact: true })).toBeInViewport();
  await component.getByRole('button', { name: 'Windows', exact: true }).click();
  await expect(component.getByText('/api/agents/installer.ps1', { exact: false })).toBeVisible();
  await component.getByRole('button', { name: 'macOS', exact: true }).click();
  await expect(component.getByText('paste this one-liner into Terminal on the target Mac', { exact: false })).toBeVisible();
  await component.getByRole('button', { name: 'Linux', exact: true }).click();
  await component.getByLabel('Architecture').selectOption('aarch64');
  const download = page.waitForEvent('download');
  await component.getByRole('button', { name: 'Download installer', exact: true }).click();
  expect((await download).suggestedFilename()).toBe('installer-linux-aarch64.tar.gz');
  await component.getByRole('button', { name: 'Copy command to clipboard' }).click();
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toContain('/api/agents/installer.sh');
  await expect(component.getByText('Installation logs', { exact: true })).toHaveCount(0);
  expect(historyRequests).toEqual([]);
  expect(unexpectedRequests).toEqual([]);
});
