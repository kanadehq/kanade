import { expect, test } from '@playwright/experimental-ct-react';

import { ForegroundLaneWithTitles } from './ForegroundLane.ct.harness';
import { OperationalTimeline } from './OperationalTimeline';

const now = Date.now();
const from = now - 120_000;
const to = now - 60_000;
const bounds = { from: new Date(from).toISOString(), to: new Date(to).toISOString() };
const wide = { id: 'wide', pc_id: 'synthetic-pc', app: 'Sample editor', start_ms: from + 1000, end_ms: from + 31_000 };
const narrow = { id: 'narrow', pc_id: 'synthetic-pc', app: 'Sample terminal', start_ms: from + 35_000, end_ms: from + 35_001 };
const foreground = { spans: [wide, narrow], scope: 'synthetic-admin' };
const syntheticTitle = 'Synthetic window title';
const expiredTitle = 'Expired synthetic title';
const titleRoute = '**/api/app_usage/titles/synthetic-pc/*';

test.use({ locale: 'en-US' });

test('titles are requested on hover or keyboard focus and discarded when the detail closes or expires', async ({ mount, page }) => {
  await page.clock.install({ time: now });
  let requests = 0;
  await page.route(titleRoute, (route) => {
    requests += 1;
    return route.fulfill({ json: { titles: [
      { title: syntheticTitle, start_ms: wide.start_ms, end_ms: wide.end_ms, expires_ms: now + 60_000 },
      { title: expiredTitle, start_ms: wide.start_ms - 1, end_ms: wide.start_ms, expires_ms: now - 1 },
    ] } });
  });

  const timeline = await mount(<ForegroundLaneWithTitles {...bounds} foreground={foreground} />);
  const bar = timeline.getByRole('button', { name: /^Sample editor:/ });
  const title = timeline.getByText(syntheticTitle, { exact: true });
  await expect(bar).toBeVisible();
  await expect(title).not.toBeAttached();
  expect(requests).toBe(0);

  await bar.hover();
  await expect(title).toBeVisible();
  await expect(timeline.getByText(expiredTitle)).not.toBeAttached();
  await timeline.getByText('Foreground app', { exact: true }).hover();
  await expect(title).not.toBeAttached();

  await page.keyboard.press('Tab');
  await expect(bar).toBeFocused();
  await expect(title).toBeVisible();
  expect(requests).toBe(2);
  await page.keyboard.press('Escape');
  await expect(title).not.toBeAttached();

  await page.keyboard.press('ArrowRight');
  await expect(timeline.getByRole('button', { name: /^Sample terminal:/ })).toBeFocused();
  await expect(title).toBeVisible();
  await page.clock.fastForward(61_000);
  await expect(title).not.toBeAttached();
  await expect(timeline.getByRole('status')).toContainText('No retained window titles');
});

test.describe('touch', () => {
  test.use({ hasTouch: true, viewport: { width: 360, height: 640 } });

  test('opens and closes app-only details, even for a subpixel span', async ({ mount, page }) => {
    let requests = 0;
    await page.route(titleRoute, (route) => {
      requests += 1;
      return route.fulfill({ json: { titles: [] } });
    });
    const timeline = await mount(
      <OperationalTimeline events={[]} {...bounds} foreground={foreground} />,
    );
    const detail = timeline.getByRole('status');
    await timeline.getByRole('button', { name: /^Sample editor:/ }).tap();
    await expect(detail).toContainText(wide.app);
    await timeline.getByRole('button', { name: 'Close details' }).tap();
    await expect(detail).not.toBeAttached();

    await timeline.getByRole('combobox', { name: 'Choose a foreground interval' }).selectOption(narrow.id);
    await expect(detail).toContainText(narrow.app);
    expect(requests).toBe(0);
  });
});
