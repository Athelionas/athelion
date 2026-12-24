// The settings dialog: every control of it is changed, saved and read back
// from the daemon, and every section is looked at in both themes and three
// widths. The tests share one daemon, so each leaves it as it found it.
import { createServer, type Server } from 'node:net';
import type { Locator, Page, Route } from '@playwright/test';
import { HELLO, PASSWORD, SIZES, expect, inspect, test, type Daemon } from './fixtures';

test.describe.configure({ timeout: 120_000 });

const KIB = 1024;
/** The limits of a daemon that was never given any. */
const NONE = {
  limit_down: 0,
  limit_up: 0,
  peer_limit_down: 0,
  peer_limit_up: 0,
  seed_ratio_percent: 0,
  seed_minutes: 0,
  seed_idle_minutes: 0,
  seed_action: 'stop',
  alternative: { limit_down: 0, limit_up: 0, enabled: false, scheduled: false, from_minute: 0, to_minute: 0, days: 0, more: [] as unknown[] },
  max_downloads: 0,
  queue_stalled_minutes: 0,
};
const EVERY_DAY = 0b1111111;
/** The other rates as the dialog saves them before a schedule was ever set up: every day is chosen for it. */
const UNSET = { ...NONE.alternative, days: EVERY_DAY };

/** The dialog, once it has read what it shows. */
async function shown(page: Page): Promise<Locator> {
  const dialog = page.locator('dialog[open]').filter({ has: page.locator('#settings-title') });
  await expect(dialog).toBeVisible();
  await expect(part(dialog, 'Limits').getByRole('button', { name: 'Save' })).toBeEnabled();
  await expect(part(dialog, 'Network').locator('select').first()).toBeVisible();
  await expect(part(dialog, 'Sign-ins').locator('li').first()).toBeVisible();
  return dialog;
}

async function open(page: Page): Promise<Locator> {
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  return shown(page);
}

async function close(page: Page): Promise<void> {
  await page.getByRole('button', { name: 'Close settings' }).click();
  await expect(page.locator('dialog[open]')).toHaveCount(0);
}

/** A section of the dialog, by its heading. */
const part = (dialog: Locator, title: string): Locator => dialog.locator('section').filter({ has: dialog.page().locator('h3', { hasText: title }) });

/** The field or the box under a caption; `nth` tells apart those of the same caption. */
const field = (within: Locator, caption: string | RegExp, nth = 0): Locator =>
  within
    .locator('label')
    .filter({ has: within.page().locator(':scope > span', { hasText: typeof caption === 'string' ? new RegExp(`^\\s*${caption}\\s*$`) : caption }) })
    .nth(nth)
    .locator('input, select');

/** A word of the page about what was done or refused. */
const said = (page: Page, text: string | RegExp): Promise<void> => expect(page.locator('.toast').filter({ hasText: text }).first()).toBeVisible();

/** The limits as the daemon stores them. */
async function limits(daemon: Daemon): Promise<typeof NONE & Record<string, any>> {
  const { alternative_active, effective_limit_down, effective_limit_up, time_zone, ...stored } = await daemon.json('/settings');
  void [alternative_active, effective_limit_down, effective_limit_up, time_zone];
  return stored;
}

/** Waits until the daemon has the limits asked for. */
const stored = (daemon: Daemon, wanted: Record<string, unknown>): Promise<void> => expect.poll(() => limits(daemon)).toMatchObject(wanted);

/** The network settings, also while the daemon starts anew and does not answer. */
const network = (daemon: Daemon): Promise<any> => daemon.json('/settings/network').catch(() => ({ restarting: true, settings: {}, file: {} }));

/**
 * Looks at the dialog with `target` scrolled to, in both themes and three
 * widths. A fault of layout fails the test at its end, so that the rest of
 * it is still carried out.
 */
async function look(page: Page, name: string, target: Locator, block: 'start' | 'center' | 'end' = 'start', sizes?: (keyof typeof SIZES)[]): Promise<void> {
  const ready = () => target.evaluate((element, block) => element.scrollIntoView({ block, behavior: 'instant' }), block);
  const found = await inspect(page, `settings-${name}`, { within: 'dialog[open]', ready, sizes }).then(
    () => '',
    (error: Error) => error.message,
  );
  expect.soft(found, `faults of layout in settings-${name}`).toBe('');
}

/** What the page sends to a route of the API with a method, from now on. */
function sent(page: Page, method: string, path: string): unknown[] {
  const bodies: unknown[] = [];
  page.on('request', (request) => {
    if (request.method() === method && new URL(request.url()).pathname === `/api/v1${path}`) bodies.push(request.postDataJSON());
  });
  return bodies;
}

/** A request with an API token in the place of the session. */
const bearer = (daemon: Daemon, token: string, method = 'GET', path = '/torrents', body?: unknown): Promise<Response> =>
  fetch(`${daemon.origin}/api/v1${path}`, {
    method,
    headers: { Authorization: `Bearer ${token}`, Origin: daemon.origin, ...(body === undefined ? {} : { 'Content-Type': 'application/json' }) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });

const listening = (server: Server): Promise<number> =>
  new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve((server.address() as { port: number }).port)));

/** A port of loopback that nothing listens on. */
async function freePort(): Promise<number> {
  const server = createServer();
  const port = await listening(server);
  await new Promise((resolve) => server.close(resolve));
  return port;
}

// Whatever a test changed, also one that failed half way, is taken back.
test.afterEach(async ({ daemon }) => {
  await daemon.request('PUT', '/settings', NONE);
  await daemon.clear();
  for (const label of await daemon.json<any[]>('/labels')) await daemon.request('DELETE', `/labels/${encodeURIComponent(label.name)}`);
  for (const ban of await daemon.json<any[]>('/bans')) await daemon.request('DELETE', `/bans/${encodeURIComponent(ban.address)}`);
  await daemon.request('DELETE', '/tokens');
  await daemon.request('DELETE', '/sessions');
  if ((await network(daemon)).chosen !== false) {
    await daemon.request('DELETE', '/settings/network').catch(() => null);
    await expect
      .poll(async () => (await network(daemon)).chosen === false && !(await network(daemon)).restarting && (await daemon.json('/status').catch(() => null)) !== null, { timeout: 40_000 })
      .toBe(true);
  }
});

test.describe('the dialog', () => {
  test('the toolbar opens it, with the state of the daemon at its head, and its button closes it', async ({ app, daemon }) => {
    const dialog = await open(app);
    const status = await daemon.json('/status');
    const lines = dialog.locator('p.status');
    await expect(lines.nth(0)).toContainText(`Athelion ${status.version}`);
    await expect(lines.nth(0)).toContainText(`peers on port ${status.peer_port}`);
    await expect(lines.nth(0)).toContainText('0 connections');
    await expect(lines.nth(0)).toContainText('DHT off');
    await expect(lines.nth(0)).not.toContainText('local discovery');
    await expect(lines.nth(1)).toHaveText(/Reached from outside: IPv4 not yet · IPv6 not yet/);
    await expect(dialog.getByRole('button', { name: 'Show the log' })).toBeVisible();
    for (const title of ['Limits', 'Labels', 'Network', 'API tokens', 'Banned addresses', 'Sign-ins', 'Password']) await expect(part(dialog, title)).toHaveCount(1);
    await look(app, 'top', dialog.locator('header'));
    await close(app);
    await expect(app.locator('.shell')).toBeVisible();
  });

  test('the heading and the lines under it do not run into one another', async ({ app }) => {
    const dialog = await open(app);
    const [title, line] = [(await dialog.locator('#settings-title').boundingBox())!, (await dialog.locator('p.status').first().boundingBox())!];
    expect.soft(line.y, 'the top of the first line, against the bottom of the heading').toBeGreaterThanOrEqual(title.y + title.height);
  });

  test('the fields of a section are of one width', async ({ app }) => {
    const dialog = await open(app);
    for (const title of ['Limits', 'Network']) {
      const fields = part(dialog, title).locator('.fields .field');
      const edges = await fields.evaluateAll((all) => all.map((one) => `${one.closest('label')!.firstElementChild!.textContent}: ${Math.round(one.getBoundingClientRect().width)}`));
      const widths = new Set(edges.map((edge) => edge.split(': ')[1]));
      expect.soft([...widths], `the widths of the fields of ${title}: ${edges.join(', ')}`).toHaveLength(1);
    }
  });

  test('the palette opens it, and Escape closes it', async ({ app }) => {
    await app.keyboard.press('Control+k');
    const palette = app.locator('dialog[open] input');
    await palette.fill('open the settings');
    await expect(app.locator('dialog[open] li').filter({ hasText: 'Open the settings' })).toBeVisible();
    await palette.press('Enter');
    await shown(app);
    await app.keyboard.press('Escape');
    await expect(app.locator('dialog[open]')).toHaveCount(0);
  });

  test('the head tells a mapped port, the DHT, local discovery and when the port was last reached', async ({ app, daemon }) => {
    // None of these come about on loopback, so the answer is made up.
    const status = await daemon.json('/status');
    const made = { ...status, mapped_port: 50123, dht_nodes: 42, local_discovery: true, peers: 1, reached_ipv4_secs: 30, reached_ipv6_secs: 10800 };
    await app.route('**/api/v1/status', (route) => route.fulfill({ json: made }));
    const dialog = await open(app);
    const lines = dialog.locator('p.status');
    await expect(lines.nth(0)).toContainText(`peers on port ${status.peer_port} (public 50123)`);
    await expect(lines.nth(0)).toContainText('1 connection ·');
    await expect(lines.nth(0)).toContainText('DHT 42 nodes · local discovery');
    await expect(lines.nth(1)).toContainText('IPv4 30 s ago · IPv6 3 h ago');
    await look(app, 'top-full', dialog.locator('header'));
    made.reached_ipv4_secs = 600;
    await close(app);
    await expect((await open(app)).locator('p.status').nth(1)).toContainText('IPv4 10 min ago');
  });

  test('the log is shown from the settings', async ({ app }) => {
    const dialog = await open(app);
    await dialog.getByRole('button', { name: 'Show the log' }).click();
    await expect(app.locator('dialog[open] #log-title')).toBeVisible();
    await expect(app.locator('#settings-title')).toHaveCount(0);
    // The daemon said at least that it listens.
    await expect(app.locator('dialog[open] .lines li').filter({ hasText: 'listening' }).first()).toBeVisible();
    await app.locator('dialog[open] .only input').check();
    await expect(app.locator('dialog[open] .lines li.info')).toHaveCount(0);
    await app.locator('dialog[open] .actions button').first().click();
    await expect(app.locator('dialog[open]')).toHaveCount(0);
  });

  test('what was changed and not saved is dropped when the dialog is closed', async ({ app, daemon }) => {
    let dialog = await open(app);
    await field(part(dialog, 'Limits'), 'Download').fill('77');
    await field(part(dialog, 'Network'), 'Connections at most').fill('77');
    await part(dialog, 'Labels').getByLabel('A label to give settings to').fill('mock-unsaved');
    await part(dialog, 'Labels').getByRole('button', { name: 'Add' }).click();
    await expect(part(dialog, 'Labels').locator('.label-form')).toHaveCount(1);
    // Nothing asks whether the changes are to be kept.
    await app.keyboard.press('Escape');
    await expect(app.locator('dialog[open]')).toHaveCount(0);
    expect(await limits(daemon)).toEqual(NONE);
    expect((await network(daemon)).chosen).toBe(false);
    expect(await daemon.json('/labels')).toEqual([]);
    dialog = await open(app);
    await expect(field(part(dialog, 'Limits'), 'Download')).toHaveValue('');
    await expect(field(part(dialog, 'Network'), 'Connections at most')).toHaveValue('500');
    await expect(part(dialog, 'Labels').locator('.label-form')).toHaveCount(0);
  });

  test('a narrow window holds the dialog, which scrolls to every control', async ({ app, daemon }) => {
    await daemon.request('PUT', '/labels/mock-data', { limit_down: 50 * KIB, limit_up: 0, color: '#3366cc', download_dir: null });
    await daemon.request('POST', '/bans', { address: '192.0.2.7' });
    await daemon.request('POST', '/tokens', { name: 'mock-token' });
    await daemon.request('PUT', '/settings', { ...NONE, alternative: { ...NONE.alternative, scheduled: true, days: EVERY_DAY } });
    await daemon.login();
    await app.setViewportSize(SIZES.narrow);
    const dialog = await open(app);
    await part(dialog, 'Labels').getByRole('button', { name: 'Browse…' }).click();
    await expect(part(dialog, 'Labels').locator('.picker .where')).not.toBeEmpty();
    const box = (await dialog.boundingBox())!;
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(SIZES.narrow.width);
    expect(box.y + box.height).toBeLessThanOrEqual(SIZES.narrow.height);
    expect(await dialog.evaluate((element) => element.scrollHeight > element.clientHeight && element.scrollWidth <= element.clientWidth)).toBe(true);
    const lost = await dialog.evaluate((dialog) => {
      const found: string[] = [];
      const outer = dialog.getBoundingClientRect();
      for (const control of dialog.querySelectorAll<HTMLElement>('button, input, select')) {
        control.scrollIntoView({ block: 'center', behavior: 'instant' });
        const box = control.getBoundingClientRect();
        const top = document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2);
        const reached = top !== null && (control.contains(top) || top.contains(control));
        const inside = box.width > 1 && box.left >= outer.left && box.right <= outer.right && box.top >= outer.top && box.bottom <= outer.bottom;
        if (!reached || !inside) found.push(`${control.tagName.toLowerCase()} "${control.getAttribute('aria-label') ?? control.innerText ?? ''}" of "${control.closest('label, form, section')?.textContent?.trim().slice(0, 40)}"`);
      }
      return found;
    });
    expect(lost, 'controls that cannot be reached').toEqual([]);
    // The last of it can be scrolled to.
    await part(dialog, 'Password').getByRole('button', { name: 'Change password' }).scrollIntoViewIfNeeded();
    await expect(part(dialog, 'Password').getByRole('button', { name: 'Change password' })).toBeInViewport({ ratio: 1 });
    await app.setViewportSize(SIZES.wide);
  });

  test('a word about what was saved or refused can be read while the dialog is open', async ({ app, daemon }) => {
    const dialog = await open(app);
    const covered = (toast: Locator) =>
      toast.evaluate((element) => {
        const box = element.getBoundingClientRect();
        const top = document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2);
        return top === null || !(element.contains(top) || top.contains(element)) ? `under <${top?.tagName.toLowerCase()}> of the dialog` : '';
      });
    await field(part(dialog, 'Limits'), 'Downloads at once').fill('3');
    await part(dialog, 'Limits').getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { max_downloads: 3 });
    const saved = app.locator('.toast').filter({ hasText: 'Saved the limits' });
    await expect(saved).toBeVisible();
    await app.screenshot({ path: 'test-shots/settings-word-saved.png' });
    expect.soft(await covered(saved), 'the word that the limits were saved').toBe('');
    // A refusal of the daemon is said the same way.
    await part(dialog, 'Banned addresses').getByLabel('Address or range to ban').fill('nowhere');
    await part(dialog, 'Banned addresses').getByRole('button', { name: 'Ban' }).click();
    const refused = app.locator('.toast.error').filter({ hasText: 'not an IP address' });
    await expect(refused).toBeVisible();
    await part(dialog, 'Banned addresses').scrollIntoViewIfNeeded();
    await app.screenshot({ path: 'test-shots/settings-word-refused.png' });
    expect.soft(await covered(refused), 'the refusal of an address').toBe('');
  });
});

test.describe('limits', () => {
  test('the rates for all torrents and for each peer are saved, shown again and lifted', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Limits');
    for (const caption of ['Download', 'Upload', 'Download from each peer', 'Upload to each peer']) {
      await expect(field(section, caption)).toHaveValue('');
      await expect(field(section, caption)).toHaveAttribute('placeholder', 'Unlimited');
    }
    await look(app, 'limits', section);
    await field(section, 'Download').fill('100');
    await field(section, 'Upload').fill('50');
    await field(section, 'Download from each peer').fill('20');
    await field(section, 'Upload to each peer').fill('10');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { limit_down: 100 * KIB, limit_up: 50 * KIB, peer_limit_down: 20 * KIB, peer_limit_up: 10 * KIB });
    await said(app, 'Saved the limits');
    const now = await daemon.json('/settings');
    expect([now.effective_limit_down, now.effective_limit_up, now.alternative_active]).toEqual([100 * KIB, 50 * KIB, false]);
    await close(app);

    dialog = await open(app);
    section = part(dialog, 'Limits');
    await expect(field(section, 'Download')).toHaveValue('100');
    await expect(field(section, 'Upload')).toHaveValue('50');
    await expect(field(section, 'Download from each peer')).toHaveValue('20');
    await expect(field(section, 'Upload to each peer')).toHaveValue('10');
    await look(app, 'limits-set', section, 'start', ['wide', 'narrow']);
    // An emptied field is no limit.
    for (const caption of ['Download', 'Upload', 'Download from each peer', 'Upload to each peer']) await field(section, caption).fill('');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { ...NONE, alternative: UNSET });
  });

  test('seeding stops at a ratio, after a time and after a time of sending nothing', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Limits');
    await field(section, 'Stop seeding at ratio').fill('1.5');
    await field(section, 'Stop seeding after').fill('2.5');
    await field(section, 'Stop seeding when nothing was sent for').fill('0.5');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { seed_ratio_percent: 150, seed_minutes: 150, seed_idle_minutes: 30, seed_action: 'stop' });
    await close(app);
    dialog = await open(app);
    section = part(dialog, 'Limits');
    await expect(field(section, 'Stop seeding at ratio')).toHaveValue('1.5');
    await expect(field(section, 'Stop seeding after')).toHaveValue('2.5');
    await expect(field(section, 'Stop seeding when nothing was sent for')).toHaveValue('0.5');
    for (const caption of ['Stop seeding at ratio', 'Stop seeding after', 'Stop seeding when nothing was sent for']) await field(section, caption).fill('');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { ...NONE, alternative: UNSET });
  });

  test('what is done at a seeding limit is chosen, with a warning before data is deleted', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Limits');
    const action = () => field(section, 'At a seeding limit');
    await expect(action()).toHaveValue('stop');
    await expect(section.getByRole('note')).toHaveCount(0);
    await action().selectOption({ label: 'Remove it from the list, keep its data' });
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { seed_action: 'remove' });
    await expect(section.getByRole('note')).toHaveCount(0);
    await action().selectOption({ label: 'Remove it and delete its data' });
    await expect(section.getByRole('note')).toContainText('Data is then deleted without being asked for');
    await look(app, 'limits-delete-warning', action(), 'center');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { seed_action: 'remove_with_data' });
    await close(app);
    dialog = await open(app);
    section = part(dialog, 'Limits');
    await expect(action()).toHaveValue('remove_with_data');
    await expect(section.getByRole('note')).toBeVisible();
    await action().selectOption({ label: 'Stop the torrent' });
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { ...NONE, alternative: UNSET });
  });

  test('the number of downloads at once is saved and lifted', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Limits');
    await expect(field(section, 'Downloads at once')).toHaveAttribute('placeholder', 'Any number');
    await field(section, 'Downloads at once').fill('3');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { max_downloads: 3 });
    await close(app);
    dialog = await open(app);
    section = part(dialog, 'Limits');
    await expect(field(section, 'Downloads at once')).toHaveValue('3');
    await field(section, 'Downloads at once').fill('');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { max_downloads: 0 });
  });

  test('the settings take the time after which a download without data gives up its place', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Limits');
    const minutes = () => field(section, 'Give up a place after');
    const puts = sent(app, 'PUT', '/settings');
    await expect(minutes(), 'never, until it is set').toHaveValue('');
    // What is no whole number does not pass the field, and nothing is sent.
    await minutes().fill('1.5');
    expect(await minutes().evaluate((input: HTMLInputElement) => input.validity.valid)).toBe(false);
    await section.getByRole('button', { name: 'Save' }).click();
    await minutes().fill('15');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { queue_stalled_minutes: 15 });
    expect(puts).toHaveLength(1);
    await close(app);
    dialog = await open(app);
    section = part(dialog, 'Limits');
    await expect(minutes()).toHaveValue('15');
    // Emptied, it is never again.
    await minutes().fill('');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { queue_stalled_minutes: 0 });
  });

  test('the alternative rates are saved and switched on and off by hand', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Limits');
    const chip = () => section.locator('h4 .chip.live');
    await expect(chip()).toHaveCount(0);
    await field(section, 'Download').fill('100');
    await field(section, 'Download', 1).fill('30');
    await field(section, 'Upload', 1).fill('5');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { limit_down: 100 * KIB, alternative: { ...UNSET, limit_down: 30 * KIB, limit_up: 5 * KIB } });
    expect((await daemon.json('/settings')).effective_limit_down).toBe(100 * KIB);
    await expect(chip()).toHaveCount(0);

    await field(section, 'Use them now').check();
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { alternative: { ...UNSET, limit_down: 30 * KIB, limit_up: 5 * KIB, enabled: true } });
    await expect(chip()).toHaveText('in use now');
    const now = await daemon.json('/settings');
    expect([now.alternative_active, now.effective_limit_down, now.effective_limit_up]).toEqual([true, 30 * KIB, 5 * KIB]);
    await look(app, 'limits-alternative', section.locator('h4'), 'center');
    await close(app);

    dialog = await open(app);
    section = part(dialog, 'Limits');
    await expect(chip()).toHaveText('in use now');
    await expect(field(section, 'Download', 1)).toHaveValue('30');
    await expect(field(section, 'Upload', 1)).toHaveValue('5');
    await expect(field(section, 'Use them now')).toBeChecked();
    await field(section, 'Use them now').uncheck();
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { alternative: { ...UNSET, limit_down: 30 * KIB, limit_up: 5 * KIB, enabled: false } });
    await expect(chip()).toHaveCount(0);
    expect((await daemon.json('/settings')).effective_limit_down).toBe(100 * KIB);
  });

  test('a schedule of one period has its times and days', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Limits');
    const periods = () => section.locator('.row.schedule');
    const day = (period: Locator, name: string) => period.getByRole('button', { name, exact: true });
    await expect(periods()).toHaveCount(0);
    await field(section, 'Use them at set times').check();
    // A schedule never set up begins as every day, the whole day.
    await expect(periods()).toHaveCount(1);
    await expect(field(periods(), 'From')).toHaveValue('00:00');
    await expect(field(periods(), 'until')).toHaveValue('00:00');
    for (const name of ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun']) await expect(day(periods(), name)).toHaveAttribute('aria-pressed', 'true');
    await expect(section.locator('.hint').filter({ hasText: 'Times are in the time zone' })).toContainText('The same time twice means the whole day.');
    await expect(section.locator('.hint').filter({ hasText: 'Times are in the time zone' })).toContainText(`(${(await daemon.json('/settings')).time_zone})`);
    await expect(periods().getByRole('button', { name: /Remove/ })).toHaveCount(0);
    await look(app, 'limits-schedule', field(section, 'Use them at set times'), 'center');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { alternative: { ...UNSET, scheduled: true, days: EVERY_DAY } });
    // The whole of every day is now.
    await expect(section.locator('h4 .chip.live')).toHaveText('in use now');
    expect((await daemon.json('/settings')).alternative_active).toBe(true);

    await field(periods(), 'From').fill('22:30');
    await field(periods(), 'until').fill('06:15');
    await expect(section.locator('.hint').filter({ hasText: 'Times are in the time zone' })).toContainText('A period that ends before it begins runs into the next day');
    await expect(section.locator('.hint').filter({ hasText: 'Times are in the time zone' })).not.toContainText('The same time twice');
    await day(periods(), 'Sat').click();
    await day(periods(), 'Sun').click();
    await expect(day(periods(), 'Sat')).toHaveAttribute('aria-pressed', 'false');
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { alternative: { ...UNSET, scheduled: true, from_minute: 22 * 60 + 30, to_minute: 6 * 60 + 15, days: 0b0011111 } });
    await close(app);

    dialog = await open(app);
    section = part(dialog, 'Limits');
    await expect(field(section, 'Use them at set times')).toBeChecked();
    await expect(field(periods(), 'From')).toHaveValue('22:30');
    await expect(field(periods(), 'until')).toHaveValue('06:15');
    await expect(day(periods(), 'Fri')).toHaveAttribute('aria-pressed', 'true');
    await expect(day(periods(), 'Sun')).toHaveAttribute('aria-pressed', 'false');
    // A time left out is not sent.
    const puts = sent(app, 'PUT', '/settings');
    await field(periods(), 'From').fill('');
    await section.getByRole('button', { name: 'Save' }).click();
    await field(periods(), 'From').fill('22:30');
    await field(section, 'Use them at set times').uncheck();
    await expect(periods()).toHaveCount(0);
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { alternative: { ...UNSET, scheduled: false, from_minute: 22 * 60 + 30, to_minute: 6 * 60 + 15, days: 0b0011111 } });
    expect(puts).toHaveLength(1);
    expect((await daemon.json('/settings')).alternative_active).toBe(false);
  });

  test('a schedule takes up to eight periods, and gives them up one by one', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Limits');
    const periods = () => section.locator('.row.schedule');
    const add = () => section.getByRole('button', { name: 'Add a period' });
    await field(section, 'Use them at set times').check();
    await field(periods().nth(0), 'From').fill('01:00');
    await field(periods().nth(0), 'until').fill('02:00');
    await add().click();
    await expect(periods()).toHaveCount(2);
    await field(periods().nth(1), 'From').fill('12:00');
    await field(periods().nth(1), 'until').fill('13:30');
    for (const name of ['Mon', 'Tue', 'Wed', 'Thu', 'Fri']) await periods().nth(1).getByRole('button', { name, exact: true }).click();
    await expect(periods().getByRole('button', { name: /Remove period/ })).toHaveCount(2);
    await look(app, 'limits-schedule-two', periods().nth(0), 'center');
    await section.getByRole('button', { name: 'Save' }).click();
    const two = { ...UNSET, scheduled: true, from_minute: 60, to_minute: 120, days: EVERY_DAY, more: [{ from_minute: 720, to_minute: 810, days: 0b1100000 }] };
    await stored(daemon, { alternative: two });
    await close(app);

    dialog = await open(app);
    section = part(dialog, 'Limits');
    await expect(periods()).toHaveCount(2);
    await expect(field(periods().nth(1), 'From')).toHaveValue('12:00');
    await expect(field(periods().nth(1), 'until')).toHaveValue('13:30');
    await expect(periods().nth(1).getByRole('button', { name: 'Sat', exact: true })).toHaveAttribute('aria-pressed', 'true');
    await expect(periods().nth(1).getByRole('button', { name: 'Mon', exact: true })).toHaveAttribute('aria-pressed', 'false');
    for (let count = 3; count <= 8; count += 1) {
      await add().click();
      await expect(periods()).toHaveCount(count);
      await field(periods().nth(count - 1), 'From').fill(`${String(count + 10).padStart(2, '0')}:00`);
      await field(periods().nth(count - 1), 'until').fill(`${String(count + 10).padStart(2, '0')}:45`);
    }
    // Eight are the most.
    await expect(add()).toHaveCount(0);
    await look(app, 'limits-schedule-eight', periods().nth(0));
    await look(app, 'limits-schedule-eight-end', section.getByRole('button', { name: 'Save' }), 'end');
    await section.getByRole('button', { name: 'Save' }).click();
    await expect.poll(async () => (await limits(daemon)).alternative.more).toHaveLength(7);
    expect((await limits(daemon)).alternative.more[6]).toEqual({ from_minute: 18 * 60, to_minute: 18 * 60 + 45, days: EVERY_DAY });

    // The first is removed: the second takes its place.
    await section.getByRole('button', { name: 'Remove period 1', exact: true }).click();
    await expect(periods()).toHaveCount(7);
    await expect(add()).toBeVisible();
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { alternative: { from_minute: 720, to_minute: 810, days: 0b1100000 } });
    expect((await limits(daemon)).alternative.more).toHaveLength(6);
    while ((await periods().count()) > 1) await section.getByRole('button', { name: 'Remove period 2', exact: true }).click();
    await expect(periods().getByRole('button', { name: /Remove/ })).toHaveCount(0);
    await section.getByRole('button', { name: 'Save' }).click();
    await stored(daemon, { alternative: { from_minute: 720, to_minute: 810, days: 0b1100000, more: [] } });
  });

  test('a number that is none is not sent', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Limits');
    const puts = sent(app, 'PUT', '/settings');
    const save = section.getByRole('button', { name: 'Save' });
    const whole = ['Download', 'Upload', 'Download from each peer', 'Upload to each peer', 'Downloads at once', 'Give up a place after'];
    const parts = ['Stop seeding at ratio', 'Stop seeding after', 'Stop seeding when nothing was sent for'];
    const valid = (input: Locator) => input.evaluate((element: HTMLInputElement) => element.validity.valid);
    for (const caption of [...whole, ...parts]) {
      const input = field(section, caption);
      // Letters do not go into the field at all.
      await input.pressSequentially('abc');
      await expect(input).toHaveValue('');
      for (const wrong of ['-5', ...(whole.includes(caption) ? ['1.5'] : ['1.555'])]) {
        await input.fill(wrong);
        expect(await valid(input), `${caption}: ${wrong}`).toBe(false);
        await save.click();
      }
      // Half a number is none either.
      await input.fill('');
      await input.pressSequentially('1e');
      expect(await valid(input), `${caption}: 1e`).toBe(false);
      await save.click();
      await input.fill('');
    }
    for (const nth of [0, 1]) {
      const input = field(section, nth ? 'Upload' : 'Download', 1);
      await input.fill('-1');
      await save.click();
      await input.fill('2.5');
      await save.click();
      await input.fill('');
    }
    expect(puts).toHaveLength(0);

    // What the field lets through and the daemon would not take is said beside the button.
    const problem = section.locator('.hint.problem').filter({ hasNotText: 'Data is then deleted' });
    for (const [caption, wrong, why] of [
      ['Download', '4000001', 'A limit is a whole number of KiB/s up to 4000000, or empty for none.'],
      ['Upload to each peer', '4000001', 'A limit is a whole number of KiB/s up to 4000000, or empty for none.'],
      ['Stop seeding at ratio', '10001', 'The ratio is a number up to 10000 and the hours up to 87840, or empty for none.'],
      ['Stop seeding after', '87841', 'The ratio is a number up to 10000 and the hours up to 87840, or empty for none.'],
      ['Stop seeding when nothing was sent for', '87841', 'The ratio is a number up to 10000 and the hours up to 87840, or empty for none.'],
      ['Downloads at once', '10001', 'The number of downloads at once is a whole number up to 10000, or empty for any number.'],
      ['Give up a place after', '5270401', 'The minutes without data are a whole number up to 5270400, or empty for never.'],
    ]) {
      await field(section, caption).fill(wrong);
      await save.click();
      await expect(problem, `${caption}: ${wrong}`).toHaveText(why);
      if (caption === 'Downloads at once') await look(app, 'limits-problem', problem, 'end');
      await field(section, caption).fill('');
    }
    expect(puts).toHaveLength(0);
    // Once all is in order the message goes and the limits are saved.
    await field(section, 'Download').fill('4000000');
    await save.click();
    await stored(daemon, { limit_down: 4e6 * KIB });
    await expect(problem).toHaveCount(0);
    expect(puts).toHaveLength(1);
  });

  test('a refusal of the daemon is said, and the dialog keeps what was entered', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Limits');
    await app.route('**/api/v1/settings', (route) => (route.request().method() === 'PUT' ? route.fulfill({ status: 500, json: { error: 'mock refusal of the limits' } }) : route.fallback()));
    await field(section, 'Download').fill('64');
    await section.getByRole('button', { name: 'Save' }).click();
    await said(app, 'mock refusal of the limits');
    await expect(app.locator('.toast').filter({ hasText: 'Saved the limits' })).toHaveCount(0);
    await expect(field(section, 'Download')).toHaveValue('64');
    await expect(dialog).toBeVisible();
    expect(await limits(daemon)).toEqual(NONE);
  });
});

test.describe('labels', () => {
  const add = async (dialog: Locator, name: string): Promise<Locator> => {
    const section = part(dialog, 'Labels');
    await section.getByLabel('A label to give settings to').fill(name);
    await section.getByRole('button', { name: 'Add' }).click();
    const form = section.getByRole('form', { name: `Settings of the label ${name}`, exact: true });
    await expect(form).toBeVisible();
    return form;
  };

  test('a label is given limits in the settings', async ({ app, daemon }) => {
    let dialog = await open(app);
    const section = () => part(dialog, 'Labels');
    await expect(section().locator('.label-form')).toHaveCount(0);
    await expect(section().getByRole('button', { name: 'Add' })).toBeDisabled();
    await look(app, 'labels-none', section());
    let form = await add(dialog, 'mock-data');
    await expect(section().getByLabel('A label to give settings to')).toHaveValue('');
    await expect(form.locator('.label-head .chip')).toHaveText('mock-data');
    await expect(form.locator('.count')).toHaveText('0 torrents');
    // Known to the daemon only once it is saved.
    expect(await daemon.json('/labels')).toEqual([]);
    await look(app, 'labels-new', form, 'center');
    await field(form, 'Download, together').fill('50');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => daemon.json('/labels')).toEqual([{ name: 'mock-data', limit_down: 50 * KIB, limit_up: 0, color: null, download_dir: null, torrents: 0 }]);
    await said(app, 'Saved the settings of “mock-data”');
    await field(form, 'Upload, together').fill('7');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => daemon.json('/labels')).toMatchObject([{ limit_down: 50 * KIB, limit_up: 7 * KIB }]);
    await close(app);

    dialog = await open(app);
    form = section().getByRole('form', { name: 'Settings of the label mock-data' });
    await expect(field(form, 'Download, together')).toHaveValue('50');
    await expect(field(form, 'Upload, together')).toHaveValue('7');
    // One limit lifted, the other stays.
    await field(form, 'Download, together').fill('');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => daemon.json('/labels')).toMatchObject([{ limit_down: 0, limit_up: 7 * KIB }]);
  });

  test('a label is given a colour, which shows in the list, and loses it again', async ({ app, daemon }) => {
    await daemon.add(HELLO, '?label=mock-data');
    let dialog = await open(app);
    let form = part(dialog, 'Labels').getByRole('form', { name: 'Settings of the label mock-data' });
    // A label in use is there to be given settings.
    await expect(form.locator('.count')).toHaveText('1 torrent');
    await expect(form.locator('.label-head .chip')).not.toHaveClass(/tinted/);
    await expect(form.getByRole('button', { name: 'None' })).toHaveCount(0);
    await form.getByLabel('Colour of the label mock-data').fill('#3366cc');
    await expect(form.locator('.label-head .chip')).toHaveClass(/tinted/);
    await expect(form.getByRole('button', { name: 'None' })).toBeVisible();
    await look(app, 'labels-colour', form, 'center');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => daemon.json('/labels')).toEqual([{ name: 'mock-data', limit_down: 0, limit_up: 0, color: '#3366cc', download_dir: null, torrents: 1 }]);
    await close(app);
    const chip = app.locator('li.row .chip').filter({ hasText: 'mock-data' });
    await expect(chip).toHaveClass(/tinted/);
    expect(await chip.evaluate((element: HTMLElement) => element.style.getPropertyValue('--tint'))).toBe('#3366cc');

    dialog = await open(app);
    form = part(dialog, 'Labels').getByRole('form', { name: 'Settings of the label mock-data' });
    await expect(form.getByLabel('Colour of the label mock-data')).toHaveValue('#3366cc');
    await form.getByRole('button', { name: 'None' }).click();
    await expect(form.locator('.label-head .chip')).not.toHaveClass(/tinted/);
    await form.getByRole('button', { name: 'Save' }).click();
    // With nothing set the label has no settings; its torrent keeps it.
    await expect.poll(() => daemon.json('/labels')).toEqual([{ name: 'mock-data', limit_down: 0, limit_up: 0, color: null, download_dir: null, torrents: 1 }]);
    await close(app);
    await expect(chip).not.toHaveClass(/tinted/);
  });

  test('a label is given a directory, typed or chosen in the browser, and one outside is refused', async ({ app, daemon }) => {
    let dialog = await open(app);
    let form = await add(dialog, 'mock-data');
    const dir = () => form.getByPlaceholder('The default directory');
    await dir().fill(`${daemon.elsewhere}/typed`);
    await form.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => daemon.json('/labels')).toMatchObject([{ name: 'mock-data', download_dir: `${daemon.elsewhere}/typed` }]);

    // The browser shows where the daemon may save, and writes the choice to the field.
    await form.getByRole('button', { name: 'Browse…' }).click();
    await expect(form.locator('.picker .where')).toHaveText(`${daemon.elsewhere}/typed`);
    await expect(form.locator('.picker .note')).toContainText('Not there yet');
    await form.locator('.picker .places').getByRole('button', { name: daemon.downloads }).click();
    await expect(form.locator('.picker .where')).toHaveText(daemon.downloads);
    await look(app, 'labels-browser', form.locator('.picker'), 'center');
    await form.locator('.picker .places').getByRole('button', { name: daemon.elsewhere }).click();
    await expect(form.locator('.picker .where')).toHaveText(daemon.elsewhere);
    await form.getByRole('button', { name: 'Use this directory' }).click();
    await expect(form.locator('.picker .panel')).toHaveCount(0);
    await expect(dir()).toHaveValue(daemon.elsewhere);
    await form.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => daemon.json('/labels')).toMatchObject([{ download_dir: daemon.elsewhere }]);
    await close(app);

    dialog = await open(app);
    form = part(dialog, 'Labels').getByRole('form', { name: 'Settings of the label mock-data' });
    await expect(dir()).toHaveValue(daemon.elsewhere);
    // Where the daemon may not save is refused.
    await dir().fill('/nonexistent-mock');
    await form.getByRole('button', { name: 'Save' }).click();
    await said(app, 'the directory is outside the locations this daemon may save to');
    await dir().fill('relative/mock');
    await form.getByRole('button', { name: 'Save' }).click();
    await said(app, 'the directory must be an absolute path');
    expect(await daemon.json('/labels')).toMatchObject([{ download_dir: daemon.elsewhere }]);
    // Emptied, it is the default directory again.
    await dir().fill('');
    await field(form, 'Download, together').fill('1');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => daemon.json('/labels')).toMatchObject([{ download_dir: null, limit_down: KIB }]);
  });

  test('a directory that was refused stays in the field, to be put right', async ({ app, daemon }) => {
    await daemon.request('PUT', '/labels/mock-data', { limit_down: 0, limit_up: 0, color: null, download_dir: daemon.elsewhere });
    const dialog = await open(app);
    const form = part(dialog, 'Labels').getByRole('form', { name: 'Settings of the label mock-data' });
    const dir = form.getByPlaceholder('The default directory');
    await dir.fill('/nonexistent-mock/typed-with-care');
    await field(form, 'Download, together').fill('25');
    await form.getByRole('button', { name: 'Save' }).click();
    await said(app, 'the directory is outside the locations this daemon may save to');
    // What was typed is not replaced by what is stored.
    await look(app, 'labels-refused', form, 'center', ['wide']);
    await expect.soft(dir).toHaveValue('/nonexistent-mock/typed-with-care');
    await expect.soft(field(form, 'Download, together')).toHaveValue('25');
    expect(await daemon.json('/labels')).toMatchObject([{ download_dir: daemon.elsewhere, limit_down: 0 }]);
  });

  test('the browser of directories writes a path from its first stroke', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Labels');
    await section.getByLabel('A label to give settings to').fill('mock-data');
    await section.getByRole('button', { name: 'Add' }).click();
    await section.getByRole('button', { name: 'Browse…' }).click();
    const where = section.locator('.picker .where');
    await expect(where).toHaveText(daemon.downloads);
    // The stroke a path begins with stands before what follows it.
    const [stroke, next] = await where.evaluate((element) => {
      const text = (element.querySelector('bdi') ?? element).firstChild!;
      return [0, 1].map((at) => {
        const range = document.createRange();
        range.setStart(text, at);
        range.setEnd(text, at + 1);
        return range.getBoundingClientRect().left;
      });
    });
    expect.soft(stroke, 'the first stroke of the path is drawn after the rest of it').toBeLessThan(next);
  });

  test('the settings of a label are cleared; it stays in the list while a torrent has it', async ({ app, daemon }) => {
    await daemon.add(HELLO, '?label=mock-used');
    await daemon.request('PUT', '/labels/mock-used', { limit_down: 10 * KIB, limit_up: 0, color: '#cc3366', download_dir: null });
    await daemon.request('PUT', '/labels/mock-idle', { limit_down: 0, limit_up: 20 * KIB, color: null, download_dir: null });
    const dialog = await open(app);
    const section = part(dialog, 'Labels');
    await expect(section.locator('.label-form')).toHaveCount(2);
    await section.getByRole('form', { name: 'Settings of the label mock-idle' }).getByRole('button', { name: 'Clear these settings' }).click();
    await said(app, '“mock-idle” has no settings of its own any more');
    await expect(section.locator('.label-form')).toHaveCount(1);
    const used = section.getByRole('form', { name: 'Settings of the label mock-used' });
    await used.getByRole('button', { name: 'Clear these settings' }).click();
    await expect.poll(() => daemon.json('/labels')).toEqual([{ name: 'mock-used', limit_down: 0, limit_up: 0, color: null, download_dir: null, torrents: 1 }]);
    await expect(field(used, 'Download, together')).toHaveValue('');
    await expect(used.locator('.label-head .chip')).not.toHaveClass(/tinted/);
    // One added here and never saved goes the same way.
    const fresh = await (async () => {
      await section.getByLabel('A label to give settings to').fill('mock-new');
      await section.getByRole('button', { name: 'Add' }).click();
      return section.getByRole('form', { name: 'Settings of the label mock-new' });
    })();
    await expect(fresh).toBeVisible();
    await fresh.getByRole('button', { name: 'Clear these settings' }).click();
    await expect(fresh).toHaveCount(0);
  });

  test('a name too long, one there already and an empty one are not added', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Labels');
    const name = section.getByLabel('A label to give settings to');
    const button = section.getByRole('button', { name: 'Add' });
    await name.fill('   ');
    await expect(button).toBeDisabled();
    // The field takes no more than a label may have.
    await name.fill('');
    await name.pressSequentially('mock-'.repeat(8));
    await expect(name).toHaveValue('mock-'.repeat(8).slice(0, 32));
    await button.click();
    await expect(section.locator('.label-form')).toHaveCount(1);
    await section.locator('.label-form').getByRole('spinbutton').first().fill('1');
    await section.locator('.label-form').getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => daemon.json('/labels')).toMatchObject([{ name: 'mock-'.repeat(8).slice(0, 32) }]);
    // A name there already is not added again, and stays in the field.
    await name.fill('mock-data');
    await name.press('Enter');
    await expect(section.locator('.label-form')).toHaveCount(2);
    await name.fill(' mock-data ');
    await button.click();
    await expect(section.locator('.label-form')).toHaveCount(2);
    await expect(name).toHaveValue(' mock-data ');
  });

  test('a limit of a label that is no whole number is not sent, and a refusal of the daemon is said', async ({ app, daemon }) => {
    const dialog = await open(app);
    const form = await add(dialog, 'mock-data');
    const puts = sent(app, 'PUT', '/labels/mock-data');
    for (const caption of ['Download, together', 'Upload, together']) {
      for (const wrong of ['-1', '1.5']) {
        await field(form, caption).fill(wrong);
        await form.getByRole('button', { name: 'Save' }).click();
      }
      await field(form, caption).pressSequentially('abc');
      await field(form, caption).fill('');
    }
    expect(puts).toHaveLength(0);
    await field(form, 'Download, together').fill('1000000001');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect(part(dialog, 'Labels').locator('.hint.problem')).toHaveText('A limit is a whole number of KiB/s up to 4000000, or empty for none.');
    await look(app, 'labels-problem', part(dialog, 'Labels').locator('.hint.problem'), 'end');
    expect(puts).toHaveLength(0);
    await field(form, 'Download, together').fill('5');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => daemon.json('/labels')).toMatchObject([{ limit_down: 5 * KIB }]);
    await expect(part(dialog, 'Labels').locator('.hint.problem')).toHaveCount(0);
  });

  test('many labels keep their place', async ({ app, daemon }) => {
    await daemon.request('PUT', '/labels/mock-deep', { limit_down: 123456 * KIB, limit_up: 123456 * KIB, color: '#22aa66', download_dir: `${daemon.elsewhere}/${'mock-directory/'.repeat(6)}deep` });
    for (let at = 1; at <= 7; at += 1) await daemon.request('PUT', `/labels/mock-${at}`, { limit_down: at * KIB, limit_up: 0, color: null, download_dir: null });
    const dialog = await open(app);
    const section = part(dialog, 'Labels');
    await expect(section.locator('.label-form')).toHaveCount(8);
    await look(app, 'labels-many', section);
    await look(app, 'labels-many-end', section.locator('.add-label'), 'end');
    expect(await dialog.evaluate((element) => element.scrollWidth - element.clientWidth), 'the dialog scrolls sideways').toBe(0);
  });

  // A label may have 32 characters; the dialog has to hold the widest of them.
  for (const [what, name, size] of [
    ['the longest name', 'W'.repeat(32), 'wide'],
    ['the longest name', 'W'.repeat(32), 'narrow'],
    ['a name of several words and a colour', 'mock label with spaces in name', 'narrow'],
  ] as const) {
    test(`a label of ${what} stays inside the dialog of a ${size} window`, async ({ app, daemon }) => {
      await daemon.request('PUT', `/labels/${encodeURIComponent(name)}`, { limit_down: KIB, limit_up: 0, color: '#aa2266', download_dir: null });
      await app.setViewportSize(SIZES[size]);
      const dialog = await open(app);
      const form = part(dialog, 'Labels').locator('.label-form');
      await expect(form.locator('.label-head .chip')).toHaveText(name);
      await form.evaluate((element) => element.scrollIntoView({ block: 'center', behavior: 'instant' }));
      await app.screenshot({ path: `test-shots/settings-labels-${name.startsWith('W') ? 'longest' : 'words'}-${size}.png` });
      const [outer, inner] = [(await dialog.boundingBox())!, (await form.boundingBox())!];
      expect.soft(await dialog.evaluate((element) => element.scrollWidth - element.clientWidth), 'pixels the dialog scrolls sideways').toBe(0);
      expect.soft(inner.x + inner.width, 'the right edge of the form of the label').toBeLessThanOrEqual(outer.x + outer.width);
      for (const control of [form.getByRole('button', { name: 'Save' }), form.getByRole('button', { name: 'None' }), form.getByLabel(`Colour of the label ${name}`)]) {
        const box = (await control.boundingBox())!;
        expect.soft(box.x + box.width, `the right edge of ${control}`).toBeLessThanOrEqual(inner.x + inner.width);
      }
      // The count of its torrents is one line.
      expect.soft((await form.locator('.count').boundingBox())!.height, 'the height of the count of torrents').toBeLessThan(24);
    });
  }
});

test.describe('network', () => {
  const save = (section: Locator) => section.getByRole('button', { name: 'Save' });
  const note = (section: Locator) => section.locator('.row > .hint');

  test('how connections are encrypted is chosen, takes effect at once and shows against the configuration file', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Network');
    const encryption = () => field(section, 'Encrypted connections');
    await expect(encryption()).toHaveValue('prefer');
    await expect(encryption().locator('option')).toHaveText(['Accepted', 'Preferred', 'Preferred, handshake only', 'Required']);
    // Nothing chosen here yet: the configuration file holds.
    await expect(note(section)).not.toContainText('These go before the configuration file');
    await expect(section.getByRole('button', { name: "Use the file's" })).toHaveCount(0);
    await look(app, 'network', section);

    await encryption().selectOption('require');
    await expect(section.locator('.hint').filter({ hasText: 'peers that cannot encrypt are refused' })).toBeVisible();
    await save(section).click();
    await expect.poll(() => network(daemon)).toMatchObject({ chosen: true, restarting: false, settings: { encryption: 'require' }, file: { encryption: 'prefer' } });
    await said(app, 'Saved the network settings');
    await expect(section.locator('h3 .chip.live')).toHaveCount(0);
    await expect(save(section)).toBeEnabled();
    const file = (await network(daemon)).file;
    await expect(note(section)).toContainText(
      `These go before the configuration file, which has encryption preferred, TCP, then uTP, ${file.max_connections} connections, port ${file.port}, DHT off.`,
    );
    await look(app, 'network-chosen', section, 'end');
    await close(app);

    dialog = await open(app);
    section = part(dialog, 'Network');
    await expect(encryption()).toHaveValue('require');
    await expect(section.locator('.hint').filter({ hasText: 'peers that cannot encrypt are refused' })).toBeVisible();
    await expect(section.getByRole('button', { name: "Use the file's" })).toBeVisible();
    await encryption().selectOption('allow');
    await expect(section.locator('.hint').filter({ hasText: 'peers that cannot encrypt are refused' })).toHaveCount(0);
    await save(section).click();
    await expect.poll(() => network(daemon)).toMatchObject({ chosen: true, restarting: false, settings: { encryption: 'allow' } });
    // The handshake alone obfuscated: taken as it runs too, and said what it means.
    await encryption().selectOption({ label: 'Preferred, handshake only' });
    await expect(section.locator('p.hint').filter({ hasText: 'Handshake only:' })).toContainText('the data itself is sent in the clear where the peer agrees');
    await save(section).click();
    await expect.poll(() => network(daemon)).toMatchObject({ chosen: true, restarting: false, settings: { encryption: 'handshake' } });
    // The same as the file, chosen here, is said to be the same.
    await encryption().selectOption('prefer');
    await save(section).click();
    await expect.poll(() => network(daemon)).toMatchObject({ chosen: true, restarting: false, settings: { encryption: 'prefer' } });
    await expect(note(section)).toContainText('These go before the configuration file, and are the same.');

    // Back to the file: nothing is chosen any more.
    await encryption().selectOption('require');
    await save(section).click();
    await expect.poll(async () => (await network(daemon)).settings.encryption).toBe('require');
    await section.getByRole('button', { name: "Use the file's" }).click();
    await expect.poll(() => network(daemon)).toMatchObject({ chosen: false, restarting: false, settings: { encryption: 'prefer' } });
    await said(app, 'Back to the configuration file');
    await expect(encryption()).toHaveValue('prefer');
    await expect(section.getByRole('button', { name: "Use the file's" })).toHaveCount(0);
  });

  test('the number of connections and the order of uTP and TCP take effect at once', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Network');
    await expect(field(section, 'Transport')).toHaveValue('both');
    await expect(field(section, 'Transport').locator('option')).toHaveText(['TCP, then uTP', 'uTP, then TCP', 'TCP alone']);
    await expect(field(section, 'Connections at most')).toHaveValue('500');
    await field(section, 'Transport').selectOption('utp-first');
    await field(section, 'Connections at most').fill('200');
    await save(section).click();
    await expect.poll(() => network(daemon)).toMatchObject({ chosen: true, restarting: false, settings: { utp: true, utp_first: true, max_connections: 200 } });
    await expect(section.locator('h3 .chip.live')).toHaveCount(0);
    await expect(note(section)).toContainText('which has encryption preferred, TCP, then uTP, 500 connections');
    await close(app);
    dialog = await open(app);
    section = part(dialog, 'Network');
    await expect(field(section, 'Transport')).toHaveValue('utp-first');
    await expect(field(section, 'Connections at most')).toHaveValue('200');
    await field(section, 'Transport').selectOption('both');
    await field(section, 'Connections at most').fill('10000');
    await save(section).click();
    await expect.poll(() => network(daemon)).toMatchObject({ restarting: false, settings: { utp: true, utp_first: false, max_connections: 10000 } });
    await field(section, 'Connections at most').fill('10');
    await save(section).click();
    await expect.poll(() => network(daemon)).toMatchObject({ restarting: false, settings: { max_connections: 10 } });
  });

  test('doing without uTP makes the daemon start anew, and so does the way back to the configuration file', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Network');
    const chip = section.locator('h3 .chip.live');
    await field(section, 'Transport').selectOption('tcp');
    await save(section).click();
    // While it starts anew nothing can be changed.
    await expect(chip).toHaveText('starting anew…');
    await expect(save(section)).toBeDisabled();
    for (const control of await section.locator('select, input').all()) await expect(control).toBeDisabled();
    await look(app, 'network-starting-anew', section, 'start', ['wide']);
    await expect(chip).toHaveCount(0, { timeout: 60_000 });
    expect(await network(daemon)).toMatchObject({ chosen: true, restarting: false, settings: { utp: false, utp_first: false } });
    await expect(field(section, 'Transport')).toHaveValue('tcp');
    await expect(save(section)).toBeEnabled();
    await expect(note(section)).toContainText('These go before the configuration file, which has');
    // The session of the page holds over the new start.
    expect((await daemon.request('GET', '/session')).status).toBe(204);

    await section.getByRole('button', { name: "Use the file's" }).click();
    await expect(chip).toHaveText('starting anew…');
    await expect(chip).toHaveCount(0, { timeout: 60_000 });
    expect(await network(daemon)).toMatchObject({ chosen: false, restarting: false, settings: { utp: true, utp_first: false } });
    await expect(field(section, 'Transport')).toHaveValue('both');
    await expect(section.getByRole('button', { name: "Use the file's" })).toHaveCount(0);
  });

  test('another peer port is taken with a new start and told at the head of the dialog', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Network');
    const before = (await daemon.json('/status')).peer_port;
    const port = await freePort();
    await expect(field(section, 'Peer port')).toHaveValue(String(before));
    await expect(section.locator('.hint').filter({ hasText: 'opened in the firewall' })).toHaveCount(0);
    await field(section, 'Peer port').fill(String(port));
    await expect(section.locator('.hint').filter({ hasText: 'Another peer port has to be opened in the firewall' })).toBeVisible();
    await look(app, 'network-port', section, 'end', ['wide', 'narrow']);
    await save(section).click();
    await expect(section.locator('h3 .chip.live')).toHaveText('starting anew…');
    await expect(section.locator('h3 .chip.live')).toHaveCount(0, { timeout: 60_000 });
    expect(await network(daemon)).toMatchObject({ chosen: true, restarting: false, settings: { port }, file: { port: before } });
    expect((await daemon.json('/status')).peer_port).toBe(port);
    await expect(dialog.locator('p.status').first()).toContainText(`peers on port ${port}`);
    await expect(note(section)).toContainText(`port ${before}, DHT off`);
  });

  test('a port that cannot be had is refused, and nothing is taken as chosen', async ({ app, daemon }) => {
    const taken = createServer();
    const port = await listening(taken);
    try {
      const dialog = await open(app);
      const section = part(dialog, 'Network');
      await field(section, 'Peer port').fill(String(port));
      await save(section).click();
      await said(app, `port ${port} cannot be used`);
      expect(await network(daemon)).toMatchObject({ chosen: false, restarting: false });
      await expect(field(section, 'Peer port')).toHaveValue(String(port));
      await expect(section.locator('h3 .chip.live')).toHaveCount(0);
      // Nothing was stored, so there is nothing that goes before the file.
      await look(app, 'network-refused', section, 'end', ['wide']);
      await expect.soft(section.getByRole('button', { name: "Use the file's" }), 'the way back to the file, with nothing chosen').toHaveCount(0);
      await expect.soft(note(section)).not.toContainText('These go before the configuration file');
    } finally {
      await new Promise((resolve) => taken.close(resolve));
    }
  });

  test('a port below 1024 is refused in the dialog, as its message says', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Network');
    const puts = sent(app, 'PUT', '/settings/network');
    await field(section, 'Peer port').fill('80');
    await save(section).click();
    await expect.soft(section.locator('.hint.problem')).toHaveText('Peer port: a whole number from 1024 to 65535.');
    expect.soft(puts, 'sent to the daemon, which refuses it').toHaveLength(0);
    expect(await network(daemon)).toMatchObject({ chosen: false });
  });

  test('a number of connections or a port that is none is not sent', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Network');
    const puts = sent(app, 'PUT', '/settings/network');
    for (const [caption, wrongs, right] of [
      ['Connections at most', ['', '9', '10001', '50.5', '-20'], '500'],
      ['Peer port', ['', '0', '65536', '2000.5', '-2000'], String((await network(daemon)).file.port)],
    ] as const) {
      const input = field(section, caption);
      for (const wrong of wrongs) {
        await input.fill(wrong);
        expect(await input.evaluate((element: HTMLInputElement) => element.validity.valid), `${caption}: ${wrong}`).toBe(false);
        await save(section).click();
      }
      await input.fill('');
      await input.pressSequentially('abc');
      await expect(input).toHaveValue('');
      await save(section).click();
      await input.fill(right);
    }
    expect(puts).toHaveLength(0);
    expect(await network(daemon)).toMatchObject({ chosen: false });
    // A refusal of the daemon is said.
    await app.route('**/api/v1/settings/network', (route) =>
      route.request().method() === 'PUT' ? route.fulfill({ status: 400, json: { error: 'max_connections must be between 10 and 10000' } }) : route.fallback(),
    );
    await save(section).click();
    await said(app, 'max_connections must be between 10 and 10000');
  });

  test('the DHT, local discovery and port mapping are switched on, shown again and switched off', async ({ app, daemon }) => {
    // These reach beyond loopback: for nodes of the DHT, by multicast, and to
    // the router. The daemon of the test is therefore not given them; what
    // the dialog sends is kept here, and answered as the daemon answers.
    const real = await network(daemon);
    let chosen: Record<string, unknown> | null = null;
    const puts: Record<string, unknown>[] = [];
    await app.route('**/api/v1/settings/network', (route: Route) => {
      const method = route.request().method();
      if (method === 'PUT') {
        chosen = route.request().postDataJSON();
        puts.push(chosen!);
      } else if (method === 'DELETE') chosen = null;
      return route.fulfill({ json: method === 'GET' ? { ...real, settings: chosen ?? real.file, chosen: chosen !== null } : { restarting: false } });
    });
    let dialog = await open(app);
    let section = part(dialog, 'Network');
    const boxes = { dht: /^\s*DHT/, local_discovery: /^\s*Local discovery/, port_mapping: /^\s*Port mapping/, webrtc: /^\s*WebRTC peers/ } as const;
    for (const caption of Object.values(boxes)) await expect(field(section, caption)).not.toBeChecked();
    await expect(section.locator('.checks')).toContainText('finds peers without a tracker; needed for most magnet links');
    await expect(section.locator('.checks')).toContainText('hosts on the local network see which torrents are here');
    await expect(section.locator('.checks')).toContainText('asks the router (NAT-PMP or UPnP) to pass the peer port on');
    await expect(section.locator('.checks')).toContainText('meets browsers and other WebTorrent clients through the WebSocket trackers of a torrent');
    for (const [key, caption] of Object.entries(boxes)) {
      await field(section, caption).check();
      await save(section).click();
      await expect.poll(() => puts.at(-1)).toMatchObject({ ...real.file, ...Object.fromEntries(Object.keys(boxes).map((other) => [other, other === key])) });
      await field(section, caption).uncheck();
    }
    for (const caption of Object.values(boxes)) await field(section, caption).check();
    await save(section).click();
    await expect.poll(() => puts.at(-1)).toEqual({ ...real.file, dht: true, local_discovery: true, port_mapping: true, webrtc: true });
    await expect(note(section)).toContainText('DHT off.');
    await look(app, 'network-all-on', section.locator('.checks'), 'center');
    await close(app);

    dialog = await open(app);
    section = part(dialog, 'Network');
    for (const caption of Object.values(boxes)) await expect(field(section, caption)).toBeChecked();
    await field(section, boxes.dht).uncheck();
    await save(section).click();
    await expect.poll(() => puts.at(-1)).toEqual({ ...real.file, dht: false, local_discovery: true, port_mapping: true, webrtc: true });
    await section.getByRole('button', { name: "Use the file's" }).click();
    for (const caption of Object.values(boxes)) await expect(field(section, caption)).not.toBeChecked();
    await expect(section.getByRole('button', { name: "Use the file's" })).toHaveCount(0);
    // The daemon itself was never asked.
    expect(await network(daemon)).toMatchObject({ chosen: false });
  });

  test('what is done about trackers that keep failing is chosen, kept over a new start, and refused where it cannot be', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Network');
    const puts = sent(app, 'PUT', '/settings/network');
    const [failing, first, longest] = [field(section, 'Trackers that keep failing'), field(section, 'Asked again after, minutes'), field(section, 'At the longest every, minutes')];
    const second = field(section, /^\s*Second tracker for private torrents/);
    const told = section.locator('.hint').filter({ hasText: 'A tracker that fails three times in a row' });
    // As the file has it: moved and back, asked after five minutes and then up to an hour, private torrents left out.
    await expect(failing).toHaveValue('promote');
    await expect(failing.locator('option')).toHaveText(['Move a tier later and back', 'Move a tier later', 'Leave in their tier']);
    await expect(first).toHaveValue('5');
    await expect(longest).toHaveValue('60');
    await expect(second).not.toBeChecked();
    await expect(section.locator('.checks')).toContainText('a failing tracker is asked beside the one of its tier that answers; some private trackers forbid that');
    await expect(told).toContainText('goes back to its tier after three answers in a row');
    // The choice and the first wait share a line, the longest wait is below
    // the choice; the choice is read in full in its field.
    const [choice, beside, below] = await Promise.all([failing, first, longest].map((input) => input.locator('xpath=ancestor::label').boundingBox()));
    expect(Math.abs(choice!.y - beside!.y)).toBeLessThan(1);
    expect(beside!.x).toBeGreaterThan(choice!.x + choice!.width);
    expect(Math.abs(below!.x - choice!.x)).toBeLessThan(1);
    expect(below!.y).toBeGreaterThan(choice!.y + choice!.height);
    const fits = await failing.evaluate((select: HTMLSelectElement) => {
      const probe = document.createElement('span');
      const style = getComputedStyle(select);
      probe.style.cssText = `position:absolute;visibility:hidden;white-space:nowrap;font:${style.font};letter-spacing:${style.letterSpacing}`;
      probe.textContent = [...select.options].reduce((longest, option) => (option.text.length > longest.length ? option.text : longest), '');
      document.body.append(probe);
      const needed = probe.getBoundingClientRect().width + parseFloat(style.paddingLeft) + parseFloat(style.paddingRight);
      probe.remove();
      return [Math.ceil(needed), Math.floor(select.getBoundingClientRect().width)];
    });
    expect(fits[0], 'the longest choice fits its field').toBeLessThanOrEqual(fits[1]);
    await look(app, 'network-failing', failing, 'center', ['wide', 'narrow']);

    // Waits that are none are not sent, nor a longest one below the first.
    for (const [input, wrongs, right] of [
      [first, ['', '0', '1441', '2.5', '-5'], '10'],
      [longest, ['', '0', '1441', '7.5'], '120'],
    ] as const) {
      for (const wrong of wrongs) {
        await input.fill(wrong);
        expect(await input.evaluate((element: HTMLInputElement) => element.validity.valid), wrong).toBe(false);
        await save(section).click();
      }
      await input.fill(right);
    }
    await first.fill('121');
    await save(section).click();
    await expect(section.locator('.hint.problem')).toHaveText('Failing trackers: the longest wait cannot be shorter than the first.');
    expect(puts).toHaveLength(0);
    await first.fill('10');

    // Only moved: the waits have nothing to say, and the hint says no more than that.
    await failing.selectOption('demote');
    await expect(first).toBeDisabled();
    await expect(longest).toBeDisabled();
    await expect(second).toBeEnabled();
    await expect(told).toBeVisible();
    await expect(told).not.toContainText('goes back');
    // Left alone: nothing of it applies.
    await failing.selectOption('off');
    await expect(second).toBeDisabled();
    await expect(told).toHaveCount(0);
    await failing.selectOption('promote');
    await expect(first).toBeEnabled();
    await second.check();

    // Taken with a new start, and there when the dialog is opened again.
    await save(section).click();
    await expect(section.locator('.hint.problem')).toHaveCount(0);
    await expect(section.locator('h3 .chip.live')).toHaveText('starting anew…');
    await expect(section.locator('h3 .chip.live')).toHaveCount(0, { timeout: 60_000 });
    const chosen = { failing: 'promote', probe_first_minutes: 10, probe_longest_minutes: 120, probe_private: true };
    expect(puts.at(-1)).toMatchObject(chosen);
    expect(await network(daemon)).toMatchObject({ chosen: true, restarting: false, settings: chosen, file: { failing: 'promote', probe_first_minutes: 5, probe_longest_minutes: 60, probe_private: false } });
    await close(app);
    const again = part(await open(app), 'Network');
    await expect(field(again, 'Asked again after, minutes')).toHaveValue('10');
    await expect(field(again, 'At the longest every, minutes')).toHaveValue('120');
    await expect(field(again, /^\s*Second tracker for private torrents/)).toBeChecked();
    // A refusal of the daemon is said.
    await app.route('**/api/v1/settings/network', (route) =>
      route.request().method() === 'PUT' ? route.fulfill({ status: 400, json: { error: 'probe_longest_minutes must not be less than probe_first_minutes' } }) : route.fallback(),
    );
    await save(again).click();
    await said(app, 'probe_longest_minutes must not be less than probe_first_minutes');
    await app.unroute('**/api/v1/settings/network');
    // Back to the file's.
    await again.getByRole('button', { name: "Use the file's" }).click();
    await expect(again.locator('h3 .chip.live')).toHaveCount(0, { timeout: 60_000 });
    await expect(field(again, 'Asked again after, minutes')).toHaveValue('5');
    await expect(field(again, /^\s*Second tracker for private torrents/)).not.toBeChecked();
    expect(await network(daemon)).toMatchObject({ chosen: false, restarting: false });
  });
});

test.describe('API tokens', () => {
  const create = async (section: Locator, name: string): Promise<string> => {
    await section.getByLabel('Name of the new token').fill(name);
    await section.getByRole('button', { name: 'Create token' }).click();
    await expect(section.locator('.fresh p')).toContainText(`The token “${name}” is shown only now.`);
    return section.getByLabel('The new token', { exact: true }).inputValue();
  };

  test('a token is created, shown once, and opens the API', async ({ app, daemon, context }) => {
    await context.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: daemon.origin });
    let dialog = await open(app);
    let section = part(dialog, 'API tokens');
    await expect(section.locator('ul.tokens')).toHaveCount(0);
    await expect(section.getByRole('button', { name: 'Create token' })).toBeDisabled();
    await section.getByLabel('Name of the new token').fill('   ');
    await expect(section.getByRole('button', { name: 'Create token' })).toBeDisabled();
    await look(app, 'tokens-none', section);

    const token = await create(section, 'mock-script');
    expect(token.length).toBeGreaterThanOrEqual(32);
    await expect(section.getByLabel('Name of the new token')).toHaveValue('');
    await expect(section.locator('ul.tokens li')).toHaveCount(1);
    await expect(section.locator('ul.tokens li .name')).toHaveText('mock-script');
    await expect(section.locator('ul.tokens li .when')).toHaveText('created just now');
    await look(app, 'tokens-fresh', section, 'center');
    await section.getByRole('button', { name: 'Copy' }).click();
    await expect(section.getByRole('button', { name: 'Copied' })).toBeVisible();
    expect(await app.evaluate(() => navigator.clipboard.readText())).toBe(token);

    // It reads and changes, but does not manage tokens or sign-ins.
    expect((await bearer(daemon, token)).status).toBe(200);
    expect((await bearer(daemon, token, 'POST', '/bans', { address: '192.0.2.44' })).status).toBe(204);
    expect((await daemon.json<any[]>('/bans')).map((ban) => ban.address)).toEqual(['192.0.2.44']);
    expect((await bearer(daemon, token, 'GET', '/tokens')).status).toBe(403);
    expect((await bearer(daemon, 'not-the-token')).status).toBe(401);
    const listed = await daemon.json<any[]>('/tokens');
    expect(listed).toMatchObject([{ name: 'mock-script', read_only: false, expires_at: null }]);
    expect(JSON.stringify(listed)).not.toContain(token);
    await close(app);

    dialog = await open(app);
    section = part(dialog, 'API tokens');
    await expect(section.locator('ul.tokens li .name')).toHaveText('mock-script');
    await expect(section.locator('.fresh')).toHaveCount(0);
    await expect(section).not.toContainText(token);
    // One token alone is revoked by itself.
    await expect(section.getByRole('button', { name: /Revoke all/ })).toHaveCount(0);
  });

  test('a token may be read-only and may expire', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'API tokens');
    const expiry = section.getByLabel('When the new token expires');
    await expect(expiry.locator('option')).toHaveText(['never', 'after 30 days', 'after 90 days', 'after a year']);
    await field(section, 'Read only').check();
    await expiry.selectOption({ label: 'after 30 days' });
    const token = await create(section, 'mock-reader');
    // The box is cleared for the next token; the time stays.
    await expect(field(section, 'Read only')).not.toBeChecked();
    const [listed] = await daemon.json<any[]>('/tokens');
    expect(listed).toMatchObject({ name: 'mock-reader', read_only: true });
    expect(Math.abs(listed.expires_at - (listed.created_at + 30 * 86_400))).toBeLessThan(5);
    const until = await app.evaluate((at) => new Date(at * 1000).toLocaleDateString(), listed.expires_at);
    await expect(section.locator('ul.tokens li .when')).toHaveText(`read only · created just now · until ${until}`);
    expect((await bearer(daemon, token)).status).toBe(200);
    const refused = await bearer(daemon, token, 'POST', '/bans', { address: '192.0.2.45' });
    expect([refused.status, (await refused.json()).error]).toEqual([403, 'this API token may only read']);
    expect(await daemon.json('/bans')).toEqual([]);

    for (const [label, days] of [
      ['after 90 days', 90],
      ['after a year', 365],
      ['never', 0],
    ] as const) {
      await expiry.selectOption({ label });
      await create(section, `mock-${days}`);
      const made = (await daemon.json<any[]>('/tokens')).find((one) => one.name === `mock-${days}`);
      expect(made.read_only).toBe(false);
      if (days) expect(Math.abs(made.expires_at - (made.created_at + days * 86_400))).toBeLessThan(5);
      else expect(made.expires_at).toBeNull();
    }
    await expect(section.locator('ul.tokens li')).toHaveCount(4);
    await look(app, 'tokens-kinds', section, 'center', ['wide', 'medium']);
  });

  test('a token is revoked by itself, and all of them at once', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'API tokens');
    const tokens: string[] = [];
    for (const name of ['mock-one', 'mock-two', 'mock-three']) tokens.push(await create(section, name));
    await expect(section.locator('ul.tokens li')).toHaveCount(3);
    for (const token of tokens) expect((await bearer(daemon, token)).status).toBe(200);
    await section.locator('ul.tokens li').filter({ hasText: 'mock-two' }).getByRole('button', { name: 'Revoke' }).click();
    await said(app, 'Revoked the token “mock-two”');
    // Tokens of the same second are listed in no order of their own.
    await expect(section.locator('ul.tokens li')).toHaveCount(2);
    expect((await section.locator('ul.tokens li .name').allTextContents()).sort()).toEqual(['mock-one', 'mock-three']);
    expect((await daemon.json<any[]>('/tokens')).map((token) => token.name).sort()).toEqual(['mock-one', 'mock-three']);
    expect((await Promise.all(tokens.map((token) => bearer(daemon, token)))).map((answer) => answer.status)).toEqual([200, 401, 200]);

    await section.getByRole('button', { name: 'Revoke all 2 tokens' }).click();
    await said(app, 'Revoked every API token');
    await expect(section.locator('ul.tokens')).toHaveCount(0);
    await expect(section.getByRole('button', { name: /Revoke/ })).toHaveCount(0);
    expect(await daemon.json('/tokens')).toEqual([]);
    expect((await Promise.all(tokens.map((token) => bearer(daemon, token)))).map((answer) => answer.status)).toEqual([401, 401, 401]);
  });

  test('many tokens, one of the longest name, keep their place, and one too many is refused', async ({ app, daemon }) => {
    const long = 'W'.repeat(64);
    await daemon.request('POST', '/tokens', { name: long, read_only: true, expires_in_days: 365 });
    for (let at = 2; at <= 32; at += 1) await daemon.request('POST', '/tokens', { name: `mock-${at}` });
    const dialog = await open(app);
    const section = part(dialog, 'API tokens');
    await expect(section.locator('ul.tokens li')).toHaveCount(32);
    await expect(section.getByRole('button', { name: 'Revoke all 32 tokens' })).toBeVisible();
    await look(app, 'tokens-many', section);
    await look(app, 'tokens-many-end', section.getByLabel('When the new token expires'), 'end', ['wide', 'medium']);
    // The field takes no longer a name than a token may have.
    await section.getByLabel('Name of the new token').pressSequentially('m'.repeat(70));
    await expect(section.getByLabel('Name of the new token')).toHaveValue('m'.repeat(64));
    await section.getByRole('button', { name: 'Create token' }).click();
    await said(app, 'the limit of 32 API tokens is reached; revoke one first');
    await expect(section.locator('.fresh')).toHaveCount(0);
    await expect(section.getByLabel('Name of the new token')).toHaveValue('m'.repeat(64));
    expect(await daemon.json('/tokens')).toHaveLength(32);
  });
});

test.describe('banned addresses', () => {
  const ban = async (section: Locator, address: string) => {
    await section.getByLabel('Address or range to ban').fill(address);
    await section.getByLabel('Address or range to ban').press('Enter');
  };
  const banned = async (daemon: Daemon) => (await daemon.json<any[]>('/bans')).map((entry) => entry.address).sort();

  test('an address and a range are banned, of either family, and the bans are lifted', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Banned addresses');
    await expect(section.locator('ul.tokens')).toHaveCount(0);
    await expect(section.getByRole('button', { name: 'Ban' })).toBeDisabled();
    await look(app, 'bans-none', section);
    await section.getByLabel('Address or range to ban').fill('192.0.2.7');
    await section.getByRole('button', { name: 'Ban' }).click();
    await expect(section.locator('ul.tokens li')).toHaveCount(1);
    await expect(section.getByLabel('Address or range to ban')).toHaveValue('');
    await ban(section, '198.51.100.0/24');
    await expect(section.locator('ul.tokens li')).toHaveCount(2);
    await ban(section, '2001:db8::7');
    await expect(section.locator('ul.tokens li')).toHaveCount(3);
    await ban(section, '2001:db8:1::/48');
    await expect(section.locator('ul.tokens li')).toHaveCount(4);
    // As the peer list writes it, with its port, and with blanks around it.
    await ban(section, '  203.0.113.9:6881 ');
    await expect(section.locator('ul.tokens li')).toHaveCount(5);
    expect(await banned(daemon)).toEqual(['192.0.2.7', '198.51.100.0/24', '2001:db8:1::/48', '2001:db8::7', '203.0.113.9']);
    expect((await daemon.json<any[]>('/bans')).every((entry) => entry.permanent && entry.expires_in === null)).toBe(true);
    for (const row of await section.locator('ul.tokens li').all()) await expect(row.locator('.when')).toHaveText('until lifted');
    await look(app, 'bans', section, 'center');
    await close(app);

    dialog = await open(app);
    section = part(dialog, 'Banned addresses');
    await expect(section.locator('ul.tokens li')).toHaveCount(5);
    await section.locator('ul.tokens li').filter({ hasText: '198.51.100.0/24' }).getByRole('button', { name: 'Lift' }).click();
    await said(app, 'Lifted the ban of 198.51.100.0/24');
    await expect(section.locator('ul.tokens li')).toHaveCount(4);
    await section.locator('ul.tokens li').filter({ hasText: '2001:db8::7' }).getByRole('button', { name: 'Lift' }).click();
    await expect(section.locator('ul.tokens li')).toHaveCount(3);
    expect(await banned(daemon)).toEqual(['192.0.2.7', '2001:db8:1::/48', '203.0.113.9']);
    for (let left = 2; left >= 0; left -= 1) {
      await section.getByRole('button', { name: 'Lift' }).first().click();
      await expect(section.locator('ul.tokens li')).toHaveCount(left);
    }
    expect(await banned(daemon)).toEqual([]);
    await expect(section.locator('ul.tokens')).toHaveCount(0);
  });

  test('what is no address, and a range too wide, are refused and stay in the field', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Banned addresses');
    const puts = sent(app, 'POST', '/bans');
    await section.getByLabel('Address or range to ban').fill('   ');
    await expect(section.getByRole('button', { name: 'Ban' })).toBeDisabled();
    await section.getByLabel('Address or range to ban').press('Enter');
    expect(puts).toHaveLength(0);
    for (const wrong of ['nowhere', 'tracker.example.invalid', '192.0.2.300', '192.0.2.0/33', '203.0.113.0/4', '2001:db8::/8']) {
      await ban(section, wrong);
      await expect.poll(() => puts.length, wrong).toBeGreaterThan(0);
      await said(app, 'not an IP address or a range of at least /8 (IPv4) or /16 (IPv6)');
      await expect(section.getByLabel('Address or range to ban'), wrong).toHaveValue(wrong);
      puts.length = 0;
    }
    await expect(section.locator('ul.tokens')).toHaveCount(0);
    expect(await daemon.json('/bans')).toEqual([]);
    // The same address twice is one ban.
    await ban(section, '192.0.2.7');
    await expect(section.locator('ul.tokens li')).toHaveCount(1);
    await ban(section, '192.0.2.7');
    await expect.poll(() => puts.length).toBe(2);
    await expect(section.locator('ul.tokens li')).toHaveCount(1);
    expect(await banned(daemon)).toEqual(['192.0.2.7']);
  });

  test('many bans keep their place', async ({ app, daemon }) => {
    for (let at = 1; at <= 12; at += 1) await daemon.request('POST', '/bans', { address: `198.51.100.${at}` });
    await daemon.request('POST', '/bans', { address: '2001:db8:aaaa:bbbb:cccc:dddd:eeee:ffff' });
    await daemon.request('POST', '/bans', { address: '2001:db8:aaaa:bbbb:cccc:dddd:eeee:0/112' });
    const dialog = await open(app);
    const section = part(dialog, 'Banned addresses');
    await expect(section.locator('ul.tokens li')).toHaveCount(14);
    await look(app, 'bans-many', section);
    await look(app, 'bans-many-end', section.getByLabel('Address or range to ban'), 'end');
  });
});

test.describe('sign-ins', () => {
  const remembered = async (daemon: Daemon): Promise<string> => {
    const answer = await fetch(`${daemon.origin}/api/v1/login`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ password: PASSWORD, remember: true }) });
    return (answer.headers.get('set-cookie') ?? '').split(';')[0];
  };
  const alive = (daemon: Daemon, cookie: string) => fetch(`${daemon.origin}/api/v1/session`, { headers: { Cookie: cookie } }).then((answer) => answer.status === 204);

  test('the sign-in of the page is marked and cannot be ended; another one is ended by itself', async ({ app, daemon }) => {
    let dialog = await open(app);
    let section = part(dialog, 'Sign-ins');
    await expect(section.locator('ul.tokens li')).toHaveCount(1);
    await expect(section.locator('ul.tokens li .name')).toHaveText('This browser');
    await expect(section.getByRole('button', { name: /Sign out/ })).toHaveCount(0);
    const [own] = await daemon.json<any[]>('/sessions');
    const [since, ends] = await app.evaluate((times) => times.map((at) => new Date(at * 1000).toLocaleString()), [own.created_at, own.ends_at]);
    await expect(section.locator('ul.tokens li .when')).toHaveText(`since ${since} · ends ${ends} at the latest`);
    await expect(section.locator('.hint')).toContainText('with "Keep me signed in", after 30 days without use and 90 days at the latest');
    await look(app, 'sessions-one', section);
    await close(app);

    const other = await daemon.login();
    const kept = await remembered(daemon);
    dialog = await open(app);
    section = part(dialog, 'Sign-ins');
    await expect(section.locator('ul.tokens li')).toHaveCount(3);
    await expect(section.locator('ul.tokens li .name').filter({ hasText: 'This browser' })).toHaveCount(1);
    await expect(section.locator('ul.tokens li .name').filter({ hasText: 'Another sign-in' })).toHaveCount(2);
    await expect(section.locator('ul.tokens li').filter({ hasText: 'This browser' }).getByRole('button')).toHaveCount(0);
    // The one that is kept says so, and lasts longer.
    const long = section.locator('ul.tokens li').filter({ hasText: 'kept signed in' });
    await expect(long).toHaveCount(1);
    const list = await daemon.json<any[]>('/sessions');
    expect(list.filter((session) => session.current)).toHaveLength(1);
    expect(list.find((session) => session.remembered).ends_at - list.find((session) => session.remembered).created_at).toBe(90 * 86_400);
    await look(app, 'sessions-three', section, 'center');
    await long.getByRole('button', { name: 'Sign out' }).click();
    await said(app, 'Signed that session out');
    await expect(section.locator('ul.tokens li')).toHaveCount(2);
    expect([await alive(daemon, kept), await alive(daemon, other), await alive(daemon, daemon.cookie)]).toEqual([false, true, true]);
    await section.locator('ul.tokens li').getByRole('button', { name: 'Sign out' }).click();
    await expect(section.locator('ul.tokens li')).toHaveCount(1);
    expect([await alive(daemon, other), await alive(daemon, daemon.cookie)]).toEqual([false, true]);
    // With no other left there is nothing to sign out of.
    await expect(section.getByRole('button', { name: 'Sign out everywhere else' })).toHaveCount(0);
  });

  test('all other sign-ins are ended at once', async ({ app, daemon }) => {
    const others = [await daemon.login(), await daemon.login(), await remembered(daemon)];
    for (let more = 0; more < 5; more += 1) others.push(await daemon.login());
    const dialog = await open(app);
    const section = part(dialog, 'Sign-ins');
    await expect(section.locator('ul.tokens li')).toHaveCount(9);
    await look(app, 'sessions-many', section);
    await look(app, 'sessions-many-end', section.getByRole('button', { name: 'Sign out everywhere else' }), 'end', ['wide', 'narrow']);
    await section.getByRole('button', { name: 'Sign out everywhere else' }).click();
    await said(app, 'Signed out everywhere else');
    await expect(section.locator('ul.tokens li')).toHaveCount(1);
    await expect(section.locator('ul.tokens li .name')).toHaveText('This browser');
    await expect(section.getByRole('button', { name: /Sign out/ })).toHaveCount(0);
    expect(await daemon.json('/sessions')).toHaveLength(1);
    expect(await Promise.all(others.map((cookie) => alive(daemon, cookie)))).toEqual(others.map(() => false));
    // The page itself is still signed in.
    expect(await alive(daemon, daemon.cookie)).toBe(true);
    await close(app);
    await expect(app.locator('.shell')).toBeVisible();
  });
});

test.describe('lists in a narrow window', () => {
  /** The names of a list that are broken inside a word. */
  const broken = (names: Locator) =>
    names.evaluateAll((all) =>
      all.filter((name) => name.getBoundingClientRect().height > 2.5 * parseFloat(getComputedStyle(name).lineHeight || '20') && !/\s/.test(name.textContent!.trim().slice(0, 4))).map((name) => `${name.textContent} (${Math.round(name.getBoundingClientRect().width)} px wide, ${Math.round(name.getBoundingClientRect().height)} px high)`),
    );

  test('the sign-ins are named in words, not letter under letter', async ({ app, daemon }) => {
    await daemon.login();
    await app.setViewportSize(SIZES.narrow);
    const dialog = await open(app);
    const section = part(dialog, 'Sign-ins');
    await expect(section.locator('ul.tokens li')).toHaveCount(2);
    await section.evaluate((element) => element.scrollIntoView({ block: 'start', behavior: 'instant' }));
    await app.screenshot({ path: 'test-shots/settings-sessions-narrow.png' });
    expect.soft(await broken(section.locator('ul.tokens li .name'))).toEqual([]);
  });

  test('the tokens are named in words, not letter under letter', async ({ app, daemon }) => {
    await daemon.request('POST', '/tokens', { name: 'mock-reader', read_only: true, expires_in_days: 30 });
    await daemon.request('POST', '/tokens', { name: 'mock token of several words that is there to wrap around', read_only: true, expires_in_days: 365 });
    await daemon.request('POST', '/tokens', { name: 'mock-script' });
    await app.setViewportSize(SIZES.narrow);
    const dialog = await open(app);
    const section = part(dialog, 'API tokens');
    await expect(section.locator('ul.tokens li')).toHaveCount(3);
    await look(app, 'tokens-names', section.locator('ul.tokens'), 'center', ['narrow']);
    expect.soft(await broken(section.locator('ul.tokens li .name'))).toEqual([]);
  });

  test('the bans are written out', async ({ app, daemon }) => {
    await daemon.request('POST', '/bans', { address: '2001:db8:aaaa:bbbb:cccc:dddd:eeee:ffff' });
    await daemon.request('POST', '/bans', { address: '198.51.100.0/24' });
    await app.setViewportSize(SIZES.narrow);
    const dialog = await open(app);
    const section = part(dialog, 'Banned addresses');
    await expect(section.locator('ul.tokens li')).toHaveCount(2);
    await look(app, 'bans-names', section.locator('ul.tokens'), 'center', ['narrow']);
    expect(await dialog.evaluate((element) => element.scrollWidth - element.clientWidth)).toBe(0);
  });
});

// The last of the file: the password is changed here, and changed back.
test.describe('password', () => {
  const OTHER = 'another-mock-password-2';

  test('a new password too short, one repeated wrongly and a wrong current one are refused in place', async ({ app, daemon }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Password');
    const puts = sent(app, 'PUT', '/password');
    const change = section.getByRole('button', { name: 'Change password' });
    const problem = section.locator('.hint.problem');
    await expect(section.locator('.hint').last()).toContainText('At least 12 characters. Other sessions are signed out; API tokens stay valid.');
    await look(app, 'password', section, 'end');
    // Nothing to send until all three are there.
    await expect(change).toBeDisabled();
    await field(section, 'Current password').fill(PASSWORD);
    await field(section, 'New password').fill('short-mock1');
    await expect(change).toBeDisabled();
    await field(section, 'Repeat it').fill('short-mock1');
    await change.click();
    await expect(problem).toHaveText('The new password needs at least 12 characters.');
    await look(app, 'password-problem', section, 'end');
    await field(section, 'New password').fill(OTHER);
    await field(section, 'Repeat it').fill(`${OTHER}-not`);
    await field(section, 'Repeat it').press('Enter');
    await expect(problem).toHaveText('The new password and its repetition differ.');
    expect(puts).toHaveLength(0);

    await field(section, 'Current password').fill('not the password');
    await field(section, 'Repeat it').fill(OTHER);
    await change.click();
    await expect(problem).toHaveText('The current password is not correct.');
    expect(puts).toHaveLength(1);
    // The page stays signed in, with what was entered; the password is as it was.
    await expect(dialog).toBeVisible();
    await expect(field(section, 'New password')).toHaveValue(OTHER);
    expect((await daemon.request('GET', '/session')).status).toBe(204);
    await expect(daemon.login(OTHER)).rejects.toThrow('login refused: 401');
    expect((await daemon.login()).length).toBeGreaterThan(0);
    for (const caption of ['Current password', 'New password', 'Repeat it']) await expect(field(section, caption)).toHaveAttribute('type', 'password');
  });

  test('the password is changed: other sign-ins end, tokens stay, and the page stays signed in', async ({ app, daemon }) => {
    const other = await daemon.login();
    const token = (await (await daemon.request('POST', '/tokens', { name: 'mock-script' })).json()).token as string;
    const alive = (cookie: string) => fetch(`${daemon.origin}/api/v1/session`, { headers: { Cookie: cookie } }).then((answer) => answer.status === 204);
    try {
      const dialog = await open(app);
      const section = part(dialog, 'Password');
      await expect(part(dialog, 'Sign-ins').locator('ul.tokens li')).toHaveCount(2);
      await field(section, 'Current password').fill(PASSWORD);
      await field(section, 'New password').fill(OTHER);
      await field(section, 'Repeat it').fill(OTHER);
      await section.getByRole('button', { name: 'Change password' }).click();
      await said(app, 'Changed the password; other sessions were signed out');
      for (const caption of ['Current password', 'New password', 'Repeat it']) await expect(field(section, caption)).toHaveValue('');
      await expect(section.locator('.hint.problem')).toHaveCount(0);
      // Every sign-in from before is over, that of the tests too; the page has a new one.
      await expect(part(dialog, 'Sign-ins').locator('ul.tokens li')).toHaveCount(1);
      await expect(part(dialog, 'Sign-ins').locator('ul.tokens li .name')).toHaveText('This browser');
      expect([await alive(other), await alive(daemon.cookie)]).toEqual([false, false]);
      expect((await bearer(daemon, token)).status).toBe(200);
      await expect(daemon.login(PASSWORD)).rejects.toThrow('login refused: 401');
      await close(app);
      // The page goes on as before.
      await app.reload();
      await expect(app.locator('.shell')).toBeVisible();
      await expect(app.locator('#password')).toHaveCount(0);
    } finally {
      // Back to the password every other test signs in with, whatever came of this one.
      const changed = await daemon.login(OTHER).catch(() => '');
      if (changed) {
        daemon.cookie = changed;
        const back = await daemon.request('PUT', '/password', { current: OTHER, new: PASSWORD });
        expect(back.status).toBe(204);
      }
      daemon.cookie = await daemon.login();
    }
  });
});

test.describe('finding the way in a long dialog', () => {
  test('the heading and the way out stay in view while the dialog scrolls', async ({ app }) => {
    const dialog = await open(app);
    for (const size of ['wide', 'medium', 'narrow'] as const) {
      await app.setViewportSize(SIZES[size]);
      await dialog.evaluate((element) => element.scrollTo(0, element.scrollHeight));
      await expect.poll(() => dialog.evaluate((element) => element.scrollTop)).toBeGreaterThan(200);
      await expect(dialog.locator('#settings-title'), size).toBeInViewport({ ratio: 1 });
      await expect(dialog.getByRole('button', { name: 'Close settings' }), size).toBeInViewport({ ratio: 1 });
      // Nothing shows above the heading, and what is brought into view is not hidden under it.
      const [top, head] = await dialog.evaluate((element) => [element.getBoundingClientRect().top, element.querySelector('header')!.getBoundingClientRect().top]);
      expect(head - top, size).toBeLessThanOrEqual(2);
      await part(dialog, 'Limits').getByRole('button', { name: 'Save' }).evaluate((button) => button.scrollIntoView({ block: 'start', behavior: 'instant' }));
      const [under, save] = await dialog.evaluate((element) => [
        element.querySelector('header')!.getBoundingClientRect().bottom,
        [...element.querySelectorAll('section')].find((section) => section.querySelector('h3')?.textContent?.includes('Limits'))!.querySelector('button.primary')!.getBoundingClientRect().top,
      ]);
      expect(save, size).toBeGreaterThanOrEqual(under);
    }
    await dialog.evaluate((element) => element.scrollTo(0, element.scrollHeight));
    await close(app);
  });

  test('a label that is there already is not added again, and that is said', async ({ app }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Labels');
    const name = section.getByLabel('A label to give settings to');
    await name.fill('mock-twice');
    await section.getByRole('button', { name: 'Add', exact: true }).click();
    await expect(section.locator('form[aria-label="Settings of the label mock-twice"]')).toBeVisible();
    await name.fill('  mock-twice ');
    await name.press('Enter');
    await expect(section.locator('.hint.problem')).toHaveText('There is a label “mock-twice” already.');
    await expect(name).toHaveValue('  mock-twice ');
    await look(app, 'labels-twice', section.locator('.hint.problem'), 'end');
    // Another name is taken, and the remark goes.
    await name.fill('mock-thrice');
    await name.press('Enter');
    await expect(section.locator('.hint.problem')).toHaveCount(0);
    await expect(name).toHaveValue('');
    await close(app);
  });

  test('tokens made in the same second are listed by name', async ({ app, daemon }) => {
    for (const name of ['mock-c', 'mock-a', 'mock-b']) expect((await daemon.request('POST', '/tokens', { name })).ok).toBe(true);
    const listed = await daemon.json<any[]>('/tokens');
    const order = [...listed].sort((a, b) => a.created_at - b.created_at || a.name.localeCompare(b.name)).map((token) => token.name);
    expect(listed.map((token) => token.name)).toEqual(order);
    const dialog = await open(app);
    await expect(part(dialog, 'API tokens').locator('ul.tokens li .name')).toHaveText(order);
    await close(app);
  });

  test('what cannot be changed for the moment looks it', async ({ app }) => {
    const dialog = await open(app);
    const section = part(dialog, 'Network');
    const looks = () =>
      section.evaluate((element) => {
        const [select, number, box] = [element.querySelector('select')!, element.querySelector('input[type=number]')!, element.querySelector('input[type=checkbox]')!];
        return [select, number, box.closest('label')!].map((one) => [getComputedStyle(one).opacity, getComputedStyle(one).cursor].join(' '));
      });
    const free = await looks();
    expect(free.every((look) => look.startsWith('1 '))).toBe(true);
    // As while the daemon starts anew.
    await section.evaluate((element) => {
      for (const control of element.querySelectorAll<HTMLInputElement | HTMLSelectElement>('select, input')) control.disabled = true;
    });
    expect(await looks()).toEqual(['0.5 not-allowed', '0.5 not-allowed', '0.6 not-allowed']);
    await close(app);
  });
});
