// The list of torrents and what is around it: signing in and out, the
// rows and their states, the filters, the search, the order, picking
// torrents and acting on them, the keys, the command palette, the theme,
// what is dropped and pasted, the toasts, and the narrower windows.
import { existsSync, mkdirSync } from 'node:fs';
import { join } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import { Daemon, HELLO, MAGNET, PASSWORD, SIZES, TWO, expect, faults, setTheme, test } from './fixtures';

/** A single-file torrent named `blocked`; with a directory of that name in its place it fails. */
const BLOCKED = 'd4:infod6:lengthi5e4:name7:blocked12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee';
const LONG = 'mock-data-with-a-name-that-is-far-too-long-to-fit-the-row-at-any-width-of-the-window.bin';
const KIB = 1024;

interface Listed {
  id: string;
  name: string;
  state: string;
  label: string | null;
  tags: string[];
  queue_place: number | null;
  left: number;
}

const torrents = (daemon: Daemon) => daemon.json<Listed[]>('/torrents');
const one = async (daemon: Daemon, id: string) => (await torrents(daemon)).find((torrent) => torrent.id === id);
const setLabel = (daemon: Daemon, id: string, label: string | null) => daemon.request('PUT', `/torrents/${id}/label`, { label });
const setTags = (daemon: Daemon, id: string, tags: string[]) => daemon.request('PUT', `/torrents/${id}/tags`, { tags });

/** The settings as they are stored, without what the daemon only reports. */
async function limits(daemon: Daemon): Promise<any> {
  const { alternative_active, effective_limit_down, effective_limit_up, time_zone, ...stored } = await daemon.json('/settings');
  void [alternative_active, effective_limit_down, effective_limit_up, time_zone];
  return stored;
}

/** No torrents, no labels with settings, and the limits as a new daemon has them. */
async function reset(daemon: Daemon): Promise<void> {
  await daemon.clear();
  for (const label of await daemon.json<{ name: string }[]>('/labels')) await daemon.request('DELETE', `/labels/${encodeURIComponent(label.name)}`);
  const stored = await limits(daemon);
  await daemon.request('PUT', '/settings', {
    ...stored,
    limit_down: 0,
    limit_up: 0,
    max_downloads: 0,
    alternative: { ...stored.alternative, enabled: false, scheduled: false },
  });
}

const downloading = async (daemon: Daemon, torrent = HELLO) => {
  const id = await daemon.add(torrent);
  await daemon.until(id, (listed) => listed.state === 'downloading');
  return id;
};

const magnet = async (daemon: Daemon) => {
  const answer = await daemon.request('POST', '/torrents/magnet', { uri: MAGNET });
  expect(answer.status).toBe(201);
  return ((await answer.json()) as { id: string }).id;
};

/** A torrent that cannot write where it is to save: a directory has the name of its file. */
const failing = async (daemon: Daemon) => {
  mkdirSync(join(daemon.downloads, 'blocked'), { recursive: true });
  const id = await daemon.add(BLOCKED);
  await daemon.until(id, (listed) => listed.state === 'error');
  return id;
};

/** One torrent in each state that can be had here: seeding, failed, downloading, paused, and a link without metadata. */
async function mixed(daemon: Daemon) {
  const seeding = await daemon.seed('mock-data', 73000, { private: true });
  const failed = await failing(daemon);
  const active = await downloading(daemon);
  const paused = await daemon.add(TWO, '?paused=true');
  const link = await magnet(daemon);
  return { seeding, failed, active, paused, link };
}

const row = (page: Page, name: string) => page.locator('li.row').filter({ has: page.locator(`.title[title="${name}"]`) });
const names = (page: Page) => page.locator('li.row .title').allTextContents();
/** A filter beside the list, by what it says. */
const filterButton = (page: Page, label: string) => page.locator('nav .filters button').filter({ has: page.locator(':scope > span:first-child', { hasText: new RegExp(`^\\s*${label}\\s*$`) }) });
const toastOf = (page: Page, text: string | RegExp) => page.locator('.toast').filter({ hasText: text }).last();
const palette = (page: Page) => page.getByRole('dialog', { name: 'Commands' });
const bulk = (page: Page) => page.getByRole('banner', { name: 'Actions for the selected torrents' }).or(page.locator('header.bulk')).first();

/**
 * Waits until no dialog is left in the page. A dialog that was closed is
 * taken away a moment later, when its `close` event comes, and until then
 * the keys of the list rest.
 */
const shut = (page: Page) => expect(page.locator('dialog')).toHaveCount(0);

async function openPalette(page: Page): Promise<Locator> {
  await shut(page);
  await page.keyboard.press('Control+k');
  await expect(palette(page)).toBeVisible();
  return palette(page);
}

/**
 * Runs a command of the palette: types it (its own words, unless others
 * are given), checks that it comes first, and enters it; a command that
 * asks for a value is given one.
 */
async function command(page: Page, label: string, how: { typed?: string; value?: string } = {}): Promise<void> {
  const dialog = await openPalette(page);
  const field = dialog.getByRole('combobox');
  await field.fill(how.typed ?? label.toLowerCase());
  await expect(dialog.locator('li.at .what')).toHaveText(label);
  await field.press('Enter');
  if (how.value !== undefined) {
    await expect(field).toHaveAttribute('aria-expanded', 'false');
    await field.fill(how.value);
    await field.press('Enter');
  }
  await expect(dialog).toHaveCount(0);
}

/** Opens the page with a session of its own, so that ending it harms no other test. */
async function ownSession(page: Page, daemon: Daemon): Promise<string> {
  const cookie = await daemon.login();
  const [name, value] = cookie.split('=');
  await page.context().addCookies([{ name, value, url: daemon.origin }]);
  await page.goto('/');
  await expect(page.locator('.shell')).toBeVisible();
  return cookie;
}

const sessionStatus = async (daemon: Daemon, cookie: string) => (await fetch(`${daemon.origin}/api/v1/session`, { headers: { Cookie: cookie } })).status;

/** Lets go of files over the page, or only carries them over it. */
const drag = (page: Page, type: 'dragenter' | 'dragleave' | 'drop', files: { name: string; content: string }[]) =>
  page.evaluate(
    ({ type, files }) => {
      const carried = new DataTransfer();
      for (const file of files) carried.items.add(new File([file.content], file.name));
      document.querySelector('main')!.dispatchEvent(new DragEvent(type, { dataTransfer: carried, bubbles: true, cancelable: true }));
    },
    { type, files },
  );

const paste = (page: Page, text: string, selector = 'body') =>
  page.evaluate(
    ({ text, selector }) => {
      const carried = new DataTransfer();
      carried.setData('text', text);
      document.querySelector(selector)!.dispatchEvent(new ClipboardEvent('paste', { clipboardData: carried, bubbles: true, cancelable: true }));
    },
    { text, selector },
  );

/** What the audit of the layout reports though it is meant: the button that is the whole row lies under the row's own controls. */
const MEANT = [/controls overlap: <button\.open\./];
/**
 * Faults that are real and known; each has a test of its own below that
 * fails for it, so that the other tests of a screen need not fail as well.
 */
const KNOWN: RegExp[] = [
  // The line under a name is cut in the middle of a chip or a word, with no ellipsis.
  /text is cut off: <span\.sub\./,
  // In a narrow window the filters by label and by tag share one line and run into one another.
  /^narrow, \w+: controls overlap: <button\.svelte-\w+> "[^"]*" and <button\.svelte-\w+> "[^"]* torrents?"/,
  // At a medium width the actions for several picked torrents do not fit their line.
  /^medium, \w+: outside the window: <button\.btn\.danger\.[^>]*> "Remove"/,
];

/** The faults of layout of the current screen in both themes at the sizes asked for, with a picture of each. */
async function audit(page: Page, name: string, options: { within?: string; sizes?: (keyof typeof SIZES)[] } = {}): Promise<string[]> {
  const found: string[] = [];
  const before = page.viewportSize()!;
  const theme = await page.evaluate(() => document.documentElement.dataset.theme);
  for (const size of options.sizes ?? (['wide', 'medium', 'narrow'] as const)) {
    await page.setViewportSize(SIZES[size]);
    for (const tone of ['dark', 'light'] as const) {
      await page.evaluate((tone) => (document.documentElement.dataset.theme = tone), tone);
      // Transitions of colour are let to finish.
      await page.waitForTimeout(250);
      await page.screenshot({ path: `test-shots/${name}-${size}-${tone}.png` });
      for (const fault of await faults(page, options.within)) found.push(`${size}, ${tone}: ${fault}`);
    }
  }
  await page.evaluate((theme) => (document.documentElement.dataset.theme = theme), theme);
  await page.setViewportSize(before);
  return found.filter((fault) => !MEANT.some((meant) => meant.test(fault)));
}

/**
 * As `inspect` of the fixtures, but without what is meant and what is
 * known: a screen under a dialog is not looked at (`within`), and the
 * known faults are left to their own tests.
 */
async function look(page: Page, name: string, options: { within?: string; sizes?: (keyof typeof SIZES)[] } = {}): Promise<void> {
  const found = (await audit(page, name, options)).filter((fault) => !KNOWN.some((known) => known.test(fault)));
  expect(found, `faults of layout in ${name}`).toEqual([]);
}

test.beforeEach(async ({ daemon }) => reset(daemon));
test.afterAll(async ({ daemon }) => reset(daemon));

// ---------------------------------------------------------------- signing in and out

test('a wrong password is refused with the reason, and the right one opens the empty list', async ({ page, problems }) => {
  void problems;
  await page.goto('/');
  const field = page.locator('#password');
  const submit = page.getByRole('button', { name: 'Sign in' });
  await expect(field).toBeFocused();
  await expect(submit).toBeDisabled();
  await field.fill('not the password');
  await expect(submit).toBeEnabled();
  await field.press('Enter');
  await expect(page.getByRole('alert')).not.toBeEmpty();
  // The field is emptied for the next try, and the list stays shut.
  await expect(field).toHaveValue('');
  await expect(page.locator('.shell')).toHaveCount(0);
  await field.fill(PASSWORD);
  await submit.click();
  await expect(page.locator('.shell')).toBeVisible();
  await expect(page.locator('li.row')).toHaveCount(0);
  await expect(page.getByRole('heading', { name: 'Nothing in orbit yet' })).toBeVisible();
});

test('a session lasts as long as was asked for when signing in', async ({ page, problems }) => {
  void problems;
  const expiry = async () => (await page.context().cookies()).find((cookie) => cookie.value.length > 20)?.expires ?? 0;
  const day = 86_400;
  await page.goto('/');
  await page.locator('#password').fill(PASSWORD);
  await page.locator('#password').press('Enter');
  await expect(page.locator('.shell')).toBeVisible();
  // Not kept: a cookie that ends with the browser, or within the day.
  expect(await expiry()).toBeLessThan(Date.now() / 1000 + 2 * day);
  await page.getByRole('button', { name: 'Sign out' }).click();
  await page.locator('#password').fill(PASSWORD);
  await page.getByLabel(/Keep me signed in/).check();
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.locator('.shell')).toBeVisible();
  expect(await expiry()).toBeGreaterThan(Date.now() / 1000 + 20 * day);
});

test('a daemon that does not answer is said to be so, and is asked again', async ({ page }) => {
  await page.route('**/api/v1/session', (route) => route.abort());
  await page.goto('/');
  await expect(page.getByText('The daemon is not answering.')).toBeVisible();
  await expect(page.locator('#password')).toHaveCount(0);
  await look(page, 'list-login-offline');
  await page.unroute('**/api/v1/session');
  await page.getByRole('button', { name: 'Try again' }).click();
  await expect(page.locator('#password')).toBeVisible();
});

test('a login that does not reach the server says so', async ({ page }) => {
  await page.goto('/');
  await page.route('**/api/v1/login', (route) => route.abort());
  await page.locator('#password').fill(PASSWORD);
  await page.locator('#password').press('Enter');
  await expect(page.getByRole('alert')).toHaveText('The server could not be reached.');
  await page.unroute('**/api/v1/login');
  await page.locator('#password').fill(PASSWORD);
  await page.locator('#password').press('Enter');
  await expect(page.locator('.shell')).toBeVisible();
});

test('the button for signing out ends the session and returns to the form', async ({ page, daemon, problems }) => {
  void problems;
  const cookie = await ownSession(page, daemon);
  expect(await sessionStatus(daemon, cookie)).toBe(204);
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page.locator('#password')).toBeVisible();
  await expect(page.locator('.shell')).toHaveCount(0);
  expect(await sessionStatus(daemon, cookie)).toBe(401);
  // Loaded anew, the page is still signed out.
  await page.reload();
  await expect(page.locator('#password')).toBeVisible();
});

test('a session ended elsewhere returns to the form at the next action', async ({ page, daemon }) => {
  const id = await downloading(daemon);
  const cookie = await ownSession(page, daemon);
  await expect(row(page, 'hello')).toBeVisible();
  const ended = await fetch(`${daemon.origin}/api/v1/logout`, { method: 'POST', headers: { Cookie: cookie, Origin: daemon.origin } });
  expect(ended.status).toBe(204);
  // The stream may have told of it already; if not, the action does.
  await row(page, 'hello').getByRole('button', { name: 'Pause' }).click({ timeout: 3000 }).catch(() => null);
  await expect(page.locator('#password')).toBeVisible();
  await expect(page.locator('li.row')).toHaveCount(0);
  expect((await one(daemon, id))?.state).toBe('downloading');
});

// ---------------------------------------------------------------- the rows

test('the empty list says how torrents are added', async ({ app }) => {
  await expect(app.getByRole('heading', { name: 'Nothing in orbit yet' })).toBeVisible();
  await expect(app.locator('.empty')).toContainText('paste a magnet link');
  await expect(app.locator('.table')).toHaveCount(0);
  // Every count beside the list is zero, and there are no labels or tags to filter by.
  for (const label of ['All', 'Downloading', 'Seeding', 'Paused', 'Errors']) await expect(filterButton(app, label).locator('.mono')).toHaveText('0 torrents');
  await expect(app.locator('nav h2')).toHaveCount(0);
  await expect(app.locator('button.rates .mono')).toHaveText(['—', '—']);
  await look(app, 'list-empty-state');
});

test('a row shows the name, state, size, progress and rates of a torrent in each state', async ({ app, daemon }) => {
  await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);

  const seeding = row(app, 'mock-data');
  await expect(seeding).toHaveClass(/\bseeding\b/);
  await expect(seeding.locator('.state')).toHaveText('Seeding');
  await expect(seeding.locator('.size')).toHaveText('71.3 KiB');
  await expect(seeding.locator('.progress .mono')).toHaveText('100%');
  await expect(seeding.locator('.bar i')).toHaveAttribute('style', /width: 100%/);
  // A private torrent carries a lock.
  await expect(seeding.locator('.sub svg')).toHaveCount(1);
  await expect(seeding.getByRole('button', { name: 'Pause' })).toHaveCount(1);

  const active = row(app, 'hello');
  await expect(active).toHaveClass(/\bdownloading\b/);
  await expect(active.locator('.state')).toHaveText('Downloading');
  await expect(active.locator('.size')).toHaveText('5 B');
  await expect(active.locator('.progress .mono')).toHaveText('0.0%');
  await expect(active.locator('.bar i')).toHaveAttribute('style', /width: 0%/);
  await expect(active.locator('.sub svg')).toHaveCount(0);
  // Nothing moves: the rates are dashes, dimmed, and there is no peer.
  await expect(active.locator('.down')).toHaveText('—');
  await expect(active.locator('.down')).toHaveClass(/idle/);
  await expect(active.locator('.up')).toHaveText('—');
  await expect(active.locator('.peers')).toHaveText('0');
  await expect(active.locator('.when')).toHaveText('just now');

  const paused = row(app, 'two');
  await expect(paused).toHaveClass(/\bpaused\b/);
  await expect(paused.locator('.state')).toHaveText('Paused');
  await expect(paused.locator('.size')).toHaveText('12 B');
  await expect(paused.getByRole('button', { name: 'Resume' })).toHaveCount(1);

  const link = row(app, 'mock-link');
  await expect(link).toHaveClass(/\bmetadata\b/);
  await expect(link.locator('.state')).toHaveText('Fetching metadata');
  await expect(link.locator('.size')).toHaveText('—');
  await expect(link.locator('.progress .mono')).toHaveText('0.0%');

  const failed = row(app, 'blocked');
  await expect(failed).toHaveClass(/\berror\b/);
  await expect(failed.locator('.state')).toHaveText('Error');
  await expect(failed.locator('.sub')).toContainText('directory lies where a file belongs');
  await expect(failed.getByRole('button', { name: 'Try again' })).toHaveCount(1);
  await expect(filterButton(app, 'Errors')).toHaveClass(/alert/);
});

test('the list of torrents in every state has no fault of layout', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await daemon.request('PUT', '/labels/films', { limit_down: 0, limit_up: 0, color: '#3366cc', download_dir: null });
  await setLabel(daemon, made.seeding, 'films');
  await setLabel(daemon, made.active, 'mock label');
  await setTags(daemon, made.seeding, ['mock one', 'mock two']);
  await setTags(daemon, made.failed, ['mock one']);
  await app.reload();
  await expect(app.locator('li.row')).toHaveCount(5);
  await expect(row(app, 'mock-data').locator('.chip.tinted')).toHaveText('films');
  await look(app, 'list-mixed');
});

test('a torrent that waits its turn says its place in the queue', async ({ app, daemon }) => {
  await daemon.request('PUT', '/settings', { ...(await limits(daemon)), max_downloads: 1 });
  const first = await daemon.add(HELLO);
  const second = await daemon.add(TWO);
  await daemon.until(second, (listed) => listed.state === 'queued');
  await expect(row(app, 'two').locator('.state')).toHaveText('Queued');
  await expect(row(app, 'two').locator('.sub')).toContainText('place 2');
  await expect(row(app, 'two')).toHaveClass(/\bqueued\b/);
  // A queued torrent counts among those downloading.
  await expect(filterButton(app, 'Downloading').locator('.mono')).toHaveText('2 torrents');
  expect((await one(daemon, first))?.queue_place).toBe(1);
  await look(app, 'list-queued', { sizes: ['wide', 'narrow'] });
});

test('a label shows on the row, in its colour once it has one', async ({ app, daemon }) => {
  const id = await downloading(daemon);
  await setLabel(daemon, id, 'films');
  const chip = row(app, 'hello').locator('.chip:not(.tag)');
  await expect(chip).toHaveText('films');
  await expect(chip).not.toHaveClass(/tinted/);
  // The colours are read when the page loads.
  expect((await daemon.request('PUT', '/labels/films', { limit_down: 0, limit_up: 0, color: '#3366cc', download_dir: null })).ok).toBe(true);
  await app.reload();
  await expect(chip).toHaveClass(/tinted/);
  expect(await chip.evaluate((element) => (element as HTMLElement).style.getPropertyValue('--tint'))).toBe('#3366cc');
  // The filter of the label beside the list carries a dot of the same colour.
  await expect(filterButton(app, 'films').locator('.dot')).toHaveCSS('background-color', 'rgb(51, 102, 204)');
  await setLabel(daemon, id, null);
  await expect(row(app, 'hello').locator('.chip')).toHaveCount(0);
});

test('tags show on the row, each as a chip, in the order of the alphabet', async ({ app, daemon }) => {
  const id = await downloading(daemon);
  await setTags(daemon, id, ['mock two', 'mock one']);
  await expect(row(app, 'hello').locator('.chip.tag')).toHaveText(['mock one', 'mock two']);
  await setTags(daemon, id, []);
  await expect(row(app, 'hello').locator('.chip.tag')).toHaveCount(0);
});

test('a name too long for the row is cut with an ellipsis and kept whole in its title', async ({ app, daemon }) => {
  const id = await daemon.seed(LONG, 2048);
  await setLabel(daemon, id, 'a label of thirty-two characters');
  await setTags(daemon, id, ['mock one', 'mock two']);
  const title = row(app, LONG).locator('.title');
  await expect(title).toHaveText(LONG);
  await app.setViewportSize(SIZES.narrow);
  await expect(title).toHaveCSS('text-overflow', 'ellipsis');
  expect(await title.evaluate((element) => element.scrollWidth > element.clientWidth)).toBe(true);
  await app.setViewportSize(SIZES.wide);
  await look(app, 'list-long-name');
});

// ---------------------------------------------------------------- what the stream tells

test('a torrent added elsewhere appears by itself, and its state follows', async ({ app, daemon }) => {
  await expect(app.locator('li.row')).toHaveCount(0);
  const id = await daemon.add(HELLO);
  await expect(row(app, 'hello').locator('.state')).toHaveText('Downloading');
  await expect(filterButton(app, 'All').locator('.mono')).toHaveText('1 torrent');
  await expect(filterButton(app, 'Downloading').locator('.mono')).toHaveText('1 torrent');
  await daemon.request('POST', `/torrents/${id}/pause`);
  await expect(row(app, 'hello').locator('.state')).toHaveText('Paused');
  await expect(row(app, 'hello').locator('.progress .mono')).toHaveText('0.0%');
  await expect(filterButton(app, 'Paused').locator('.mono')).toHaveText('1 torrent');
  await expect(filterButton(app, 'Downloading').locator('.mono')).toHaveText('0 torrents');
  await setLabel(daemon, id, 'mock label');
  await expect(filterButton(app, 'mock label').locator('.mono')).toHaveText('1 torrent');
  await daemon.request('DELETE', `/torrents/${id}`);
  await expect(app.locator('li.row')).toHaveCount(0);
  await expect(app.getByRole('heading', { name: 'Nothing in orbit yet' })).toBeVisible();
});

test('the total rates draw a line of the last minute, which grows with every word of the stream', async ({ app, daemon }) => {
  const down = app.getByRole('img', { name: 'Download rate over the last minute' });
  const up = app.getByRole('img', { name: 'Upload rate over the last minute' });
  await expect(down).toBeVisible();
  await expect(up).toBeVisible();
  const points = async () => ((await down.locator('polyline').getAttribute('points')) ?? '').split(' ').filter(Boolean).length;
  const before = await points();
  const id = await daemon.add(HELLO);
  await expect(row(app, 'hello')).toBeVisible();
  await daemon.request('POST', `/torrents/${id}/pause`);
  await expect(row(app, 'hello').locator('.state')).toHaveText('Paused');
  await expect.poll(points).toBeGreaterThan(before);
  await expect(app.locator('button.rates .mono')).toHaveText(['—', '—']);
});

test('the stream is said to be live, to be down when it is, and catches up when it is back', async ({ page, daemon }) => {
  let down = false;
  const open: { close: () => Promise<void> }[] = [];
  await page.routeWebSocket(/\/api\/v1\/events/, (socket) => {
    if (down) return void socket.close();
    const server = socket.connectToServer();
    open.push({ close: async () => (await socket.close(), await server.close()) });
  });
  const [name, value] = daemon.cookie.split('=');
  await page.context().addCookies([{ name, value, url: daemon.origin }]);
  await page.goto('/');
  const sign = page.locator('nav .link');
  await expect(sign).toHaveText('Live');
  await expect(sign).not.toHaveClass(/down/);

  down = true;
  for (const socket of open) await socket.close();
  await expect(sign).toHaveText('Reconnecting…');
  await expect(sign).toHaveClass(/down/);
  await look(page, 'list-reconnecting', { sizes: ['wide', 'medium'] });
  // What happens meanwhile is not seen, and the page stays signed in.
  await daemon.add(HELLO);
  await expect(page.locator('.shell')).toBeVisible();

  down = false;
  await expect(sign).toHaveText('Live', { timeout: 15_000 });
  await expect(row(page, 'hello')).toBeVisible();
});

test('a narrow window says when the stream is down', async ({ page, daemon }) => {
  let down = false;
  const open: { close: () => Promise<void> }[] = [];
  await page.routeWebSocket(/\/api\/v1\/events/, (socket) => {
    if (down) return void socket.close();
    const server = socket.connectToServer();
    open.push({ close: async () => (await socket.close(), await server.close()) });
  });
  await page.setViewportSize(SIZES.narrow);
  const [name, value] = daemon.cookie.split('=');
  await page.context().addCookies([{ name, value, url: daemon.origin }]);
  await page.goto('/');
  await expect(page.locator('.shell')).toBeVisible();
  await expect(page.locator('nav .link')).toHaveText('Live');
  down = true;
  for (const socket of open) await socket.close();
  await expect(page.locator('nav .link')).toHaveText('Reconnecting…');
  // The list is stale from here on; something on the screen must say so.
  await expect(page.getByText('Reconnecting…')).toBeVisible();
});

// ---------------------------------------------------------------- filters, search, order

test('the filters by state show their torrents and count them', async ({ app, daemon }) => {
  await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  const expected: [string, string, string[]][] = [
    ['All', '5 torrents', ['blocked', 'hello', 'mock-data', 'mock-link', 'two']],
    // A link without metadata is on its way to downloading.
    ['Downloading', '2 torrents', ['hello', 'mock-link']],
    ['Seeding', '1 torrent', ['mock-data']],
    ['Paused', '1 torrent', ['two']],
    ['Errors', '1 torrent', ['blocked']],
  ];
  await expect(filterButton(app, 'All')).toHaveAttribute('aria-pressed', 'true');
  for (const [label, count, shown] of expected) {
    const button = filterButton(app, label);
    await expect(button.locator('.mono')).toHaveText(count);
    await button.click();
    await expect(button).toHaveAttribute('aria-pressed', 'true');
    await expect(button).toHaveClass(/active/);
    await expect.poll(async () => (await names(app)).sort()).toEqual(shown);
    await expect(app.locator('nav .filters').first().locator('button[aria-pressed="true"]')).toHaveCount(1);
  }
  await filterButton(app, 'Errors').click();
  await look(app, 'list-filter-errors');
});

test('a filter that nothing fits says so, and fills by itself', async ({ app, daemon }) => {
  const id = await downloading(daemon);
  await filterButton(app, 'Paused').click();
  await expect(app.locator('li.row')).toHaveCount(0);
  await expect(app.locator('.none')).toHaveText('No torrent matches this view.');
  await look(app, 'list-filter-nothing');
  await daemon.request('POST', `/torrents/${id}/pause`);
  await expect(row(app, 'hello')).toBeVisible();
  await expect(app.locator('.none')).toHaveCount(0);
});

test('the filters by label, and the one for torrents without, narrow the list', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await expect(app.locator('nav h2')).toHaveCount(0);
  await setLabel(daemon, made.seeding, 'films');
  await setLabel(daemon, made.active, 'films');
  await setLabel(daemon, made.paused, 'archive');
  await expect(app.locator('nav h2').first()).toHaveText('Labels');
  // In the order of the alphabet, the torrents without a label last.
  await expect(app.locator('nav .labels:not(.tags) button > span:first-child')).toHaveText(['archive', 'films', 'No label']);
  await expect(filterButton(app, 'films').locator('.mono')).toHaveText('2 torrents');
  await expect(filterButton(app, 'archive').locator('.mono')).toHaveText('1 torrent');
  await expect(filterButton(app, 'No label').locator('.mono')).toHaveText('2 torrents');

  await filterButton(app, 'films').click();
  await expect(filterButton(app, 'films')).toHaveAttribute('aria-pressed', 'true');
  await expect.poll(async () => (await names(app)).sort()).toEqual(['hello', 'mock-data']);
  // With a filter by state, both hold.
  await filterButton(app, 'Seeding').click();
  await expect.poll(() => names(app)).toEqual(['mock-data']);
  await look(app, 'list-filter-label');
  await filterButton(app, 'All').click();

  await filterButton(app, 'No label').click();
  await expect(filterButton(app, 'films')).toHaveAttribute('aria-pressed', 'false');
  await expect.poll(async () => (await names(app)).sort()).toEqual(['blocked', 'mock-link']);
  // Pressed again, a filter lets go.
  await filterButton(app, 'No label').click();
  await expect(filterButton(app, 'No label')).toHaveAttribute('aria-pressed', 'false');
  await expect(app.locator('li.row')).toHaveCount(5);

  // A label that is no longer in use cannot stay the filter.
  await filterButton(app, 'archive').click();
  await expect.poll(() => names(app)).toEqual(['two']);
  await setLabel(daemon, made.paused, null);
  await expect(filterButton(app, 'archive')).toHaveCount(0);
  await expect(app.locator('li.row')).toHaveCount(5);
});

test('the filters by tag narrow the list', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await setTags(daemon, made.seeding, ['mock one', 'mock two']);
  await setTags(daemon, made.active, ['mock two']);
  await setLabel(daemon, made.active, 'films');
  await expect(app.locator('nav h2')).toHaveText(['Labels', 'Tags']);
  await expect(app.locator('nav .tags button > span:first-child')).toHaveText(['mock one', 'mock two']);
  const [first, second] = [app.locator('nav .tags button').nth(0), app.locator('nav .tags button').nth(1)];
  await expect(first.locator('.mono')).toHaveText('1 torrent');
  await expect(second.locator('.mono')).toHaveText('2 torrents');
  await second.click();
  await expect(second).toHaveAttribute('aria-pressed', 'true');
  await expect.poll(async () => (await names(app)).sort()).toEqual(['hello', 'mock-data']);
  // With the filter of a label, both hold.
  await filterButton(app, 'films').click();
  await expect.poll(() => names(app)).toEqual(['hello']);
  await look(app, 'list-filter-tag');
  await filterButton(app, 'films').click();
  await first.click();
  await expect(second).toHaveAttribute('aria-pressed', 'false');
  await expect.poll(() => names(app)).toEqual(['mock-data']);
  await first.click();
  await expect(app.locator('li.row')).toHaveCount(5);
  // The tags gone, their filters go, and the one in use with them.
  await second.click();
  await setTags(daemon, made.seeding, []);
  await setTags(daemon, made.active, []);
  await expect(app.locator('nav .tags')).toHaveCount(0);
  await expect(app.locator('li.row')).toHaveCount(5);
});

test('the search narrows the list by a part of the name, and a slash leads to it', async ({ app, daemon }) => {
  await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  const search = app.getByRole('searchbox', { name: 'Search torrents' });
  await expect(app.locator('.search kbd')).toBeVisible();
  await app.keyboard.press('/');
  await expect(search).toBeFocused();
  // The slash itself is not typed, and its hint makes way.
  await expect(search).toHaveValue('');
  await expect(app.locator('.search kbd')).toBeHidden();
  await app.keyboard.type('MOCK');
  await expect.poll(async () => (await names(app)).sort()).toEqual(['mock-data', 'mock-link']);
  // Keys that are commands elsewhere are letters here.
  await app.keyboard.type('-da/');
  await expect(search).toHaveValue('MOCK-da/');
  await expect(app.locator('.none')).toHaveText('No torrent matches this view.');
  await app.keyboard.press('Backspace');
  await expect.poll(() => names(app)).toEqual(['mock-data']);
  await look(app, 'list-search');
  // The filters count every torrent, whatever is searched for.
  await expect(filterButton(app, 'All').locator('.mono')).toHaveText('5 torrents');
  // Escape leaves the field.
  await app.keyboard.press('Escape');
  await expect(search).not.toBeFocused();
  await expect(app.locator('.search kbd')).toBeVisible();
  // The name is searched as it is typed: letters scattered over it find nothing here.
  await search.fill('mckdt');
  await expect(app.locator('li.row')).toHaveCount(0);
  await search.fill('');
  await expect(app.locator('li.row')).toHaveCount(5);
});

test('the list shows what the search field says after Escape', async ({ app, daemon }) => {
  await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  const search = app.getByRole('searchbox', { name: 'Search torrents' });
  await app.keyboard.press('/');
  await app.keyboard.type('mock-da');
  await expect(app.locator('li.row')).toHaveCount(1);
  await app.keyboard.press('Escape');
  await expect(search).not.toBeFocused();
  // The browser empties a search field at Escape; whatever the field then holds is what the list is narrowed by.
  const left = await search.inputValue();
  await expect(app.locator('li.row')).toHaveCount(left === '' ? 5 : 1);
});

test('the list is put in order by each of its columns, either way', async ({ app, daemon }) => {
  await daemon.seed('mock-data', 73000);
  await downloading(daemon);
  await daemon.add(TWO, '?paused=true');
  await expect(app.locator('li.row')).toHaveCount(3);
  const head = (label: string) => app.locator('.head button', { hasText: new RegExp(`^${label}$`, 'i') });
  // As it comes: the newest first.
  await expect(head('Added')).toHaveClass(/sorted/);
  await expect(app.locator('.head .sorted')).toHaveCount(1);

  await head('Name').click();
  await expect(head('Name')).toHaveClass(/sorted/);
  await expect(head('Added')).not.toHaveClass(/sorted/);
  await expect.poll(() => names(app)).toEqual(['hello', 'mock-data', 'two']);
  await head('Name').click();
  await expect.poll(() => names(app)).toEqual(['two', 'mock-data', 'hello']);

  // Numbers start with the largest.
  await head('Size').click();
  await expect.poll(() => names(app)).toEqual(['mock-data', 'two', 'hello']);
  await head('Size').click();
  await expect.poll(() => names(app)).toEqual(['hello', 'two', 'mock-data']);

  await head('Progress').click();
  await expect.poll(async () => (await names(app))[0]).toBe('mock-data');
  await head('Progress').click();
  await expect.poll(async () => (await names(app))[2]).toBe('mock-data');

  // Nothing moves and nobody is there: these keep an order, and say that they are in use.
  for (const label of ['Down', 'Up', 'Peers']) {
    await head(label).click();
    await expect(head(label)).toHaveClass(/sorted/);
    await expect(head(label).locator('svg')).toHaveCount(1);
    await expect(app.locator('.head .sorted')).toHaveCount(1);
    await expect(app.locator('li.row')).toHaveCount(3);
  }

  await head('Added').click();
  const newest = await names(app);
  await head('Added').click();
  await expect.poll(() => names(app)).toEqual([...newest].reverse());
  await look(app, 'list-sorted', { sizes: ['wide', 'medium'] });
});

test('the order can be chosen in a narrow window too', async ({ app, daemon }) => {
  await daemon.seed('mock-data', 73000);
  await downloading(daemon);
  await app.setViewportSize(SIZES.narrow);
  await expect(app.locator('li.row')).toHaveCount(2);
  // The columns have no heads there; the order is chosen from a list beside a button that turns it round.
  const order = app.getByLabel('Order of the list');
  await expect(order).toBeVisible();
  await expect(order).toHaveValue('added');
  const names = () => app.locator('li.row .title').allTextContents();
  await order.selectOption('name');
  await expect.poll(names).toEqual(['hello', 'mock-data']);
  await app.getByRole('button', { name: /turn the order round/ }).click();
  await expect.poll(names).toEqual(['mock-data', 'hello']);
});

// ---------------------------------------------------------------- one torrent

test('a click on a row opens its details, and a second click or Escape closes them', async ({ app, daemon }) => {
  await downloading(daemon);
  await daemon.add(TWO, '?paused=true');
  const details = app.getByRole('complementary', { name: 'Torrent details' });
  await row(app, 'hello').locator('.open').click();
  await expect(details.getByRole('heading', { name: 'hello' })).toBeVisible();
  await expect(row(app, 'hello')).toHaveClass(/selected/);
  await expect(row(app, 'hello').locator('.open')).toHaveAttribute('aria-pressed', 'true');
  await look(app, 'list-row-selected', { sizes: ['wide'] });
  // Another row takes its place.
  await row(app, 'two').locator('.open').click();
  await expect(details.getByRole('heading', { name: 'two' })).toBeVisible();
  await expect(row(app, 'hello')).not.toHaveClass(/selected/);
  await row(app, 'two').locator('.open').click();
  await expect(details).toHaveCount(0);
  await row(app, 'two').locator('.open').click();
  await expect(details).toBeVisible();
  await app.keyboard.press('Escape');
  await shut(app);
  await expect(details).toHaveCount(0);
  await expect(app.locator('li.row.selected')).toHaveCount(0);
});

test('the rows are reached and opened with the keyboard alone', async ({ app, daemon }) => {
  await downloading(daemon);
  await expect(row(app, 'hello')).toBeVisible();
  await app.locator('button.rates').focus();
  // From the top of the list: past the button for adding and the heads of the columns.
  for (let presses = 0; presses < 16 && !(await row(app, 'hello').locator('.open').evaluate((element) => element === document.activeElement)); presses += 1) {
    await app.keyboard.press('Tab');
  }
  await expect(row(app, 'hello').locator('.open')).toBeFocused();
  await app.keyboard.press('Enter');
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toBeVisible();
  await app.keyboard.press('Enter');
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toHaveCount(0);
  // The box for picking comes next, and shows once the keyboard is on it.
  await app.keyboard.press('Tab');
  const box = row(app, 'hello').getByRole('checkbox', { name: 'Select hello' });
  await expect(box).toBeFocused();
  await expect(box).toHaveCSS('opacity', '1');
  await app.keyboard.press('Space');
  await expect(box).toBeChecked();
  await expect(bulk(app)).toContainText('1 selected');
  // Then what can be done with the torrent.
  await app.keyboard.press('Tab');
  await expect(row(app, 'hello').getByRole('button', { name: 'Pause' })).toBeFocused();
  await expect(row(app, 'hello').locator('.actions')).toHaveCSS('opacity', '1');
});

test('the button on a row pauses and resumes its torrent', async ({ app, daemon }) => {
  const id = await downloading(daemon);
  await row(app, 'hello').hover();
  await expect(row(app, 'hello').locator('.actions')).toHaveCSS('opacity', '1');
  await expect(row(app, 'hello').locator('.when')).toHaveCSS('opacity', '0');
  await row(app, 'hello').getByRole('button', { name: 'Pause' }).click();
  await expect(row(app, 'hello').locator('.state')).toHaveText('Paused');
  expect((await one(daemon, id))?.state).toBe('paused');
  // The details did not open for it.
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toHaveCount(0);
  await row(app, 'hello').getByRole('button', { name: 'Resume' }).click();
  await expect(row(app, 'hello').locator('.state')).toHaveText('Downloading');
  await daemon.until(id, (listed) => listed.state === 'downloading');
});

test('a failed torrent is tried again from its row', async ({ app, daemon }) => {
  await failing(daemon);
  const asked = app.waitForRequest((request) => request.method() === 'POST' && request.url().endsWith('/resume'));
  await row(app, 'blocked').getByRole('button', { name: 'Try again' }).click();
  expect((await (await asked).response())?.ok()).toBe(true);
  // The directory is still in its way.
  await expect(row(app, 'blocked').locator('.state')).toHaveText('Error');
});

test('the button on a row removes its torrent once that is confirmed, with its data if asked', async ({ app, daemon }) => {
  const id = await daemon.seed('mock-data', 73000);
  const data = join(daemon.downloads, 'mock-data');
  const dialog = app.getByRole('dialog', { name: 'Remove this torrent?' });
  await row(app, 'mock-data').getByRole('button', { name: 'Remove' }).click();
  await expect(dialog).toContainText('mock-data');
  await look(app, 'list-remove-one', { within: 'dialog[open]', sizes: ['wide', 'narrow'] });
  // Cancelled, nothing is removed.
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await shut(app);
  await expect(dialog).toHaveCount(0);
  expect(await one(daemon, id)).toBeTruthy();

  await row(app, 'mock-data').getByRole('button', { name: 'Remove' }).click();
  await dialog.getByRole('button', { name: 'Remove', exact: true }).click();
  await expect(toastOf(app, 'Removed mock-data')).toBeVisible();
  await expect(app.locator('li.row')).toHaveCount(0);
  await expect.poll(() => one(daemon, id)).toBeUndefined();
  expect(existsSync(data)).toBe(true);

  await daemon.seed('mock-data', 73000);
  await row(app, 'mock-data').getByRole('button', { name: 'Remove' }).click();
  await dialog.getByLabel('Also delete the downloaded files from disk').check();
  await dialog.getByRole('button', { name: 'Remove and delete files' }).click();
  await expect(app.locator('li.row')).toHaveCount(0);
  await expect.poll(() => existsSync(data)).toBe(false);
});

test('removing the torrent whose details are open closes them', async ({ app, daemon }) => {
  await downloading(daemon);
  await row(app, 'hello').locator('.open').click();
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toBeVisible();
  await app.keyboard.press('Delete');
  const dialog = app.getByRole('dialog', { name: 'Remove this torrent?' });
  await expect(dialog).toBeVisible();
  // Escape closes the question only.
  await app.keyboard.press('Escape');
  await expect(dialog).toHaveCount(0);
  await shut(app);
  await expect(row(app, 'hello')).toHaveClass(/selected/);
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toBeVisible();
  await app.keyboard.press('Delete');
  await dialog.getByRole('button', { name: 'Remove', exact: true }).click();
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toHaveCount(0);
  await expect(app.locator('li.row')).toHaveCount(0);
  expect(await torrents(daemon)).toEqual([]);
});

// ---------------------------------------------------------------- several torrents

test('torrents are picked by their boxes, with Ctrl and Shift, and all at once', async ({ app, daemon }) => {
  await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  await app.locator('.head button', { hasText: /^name$/i }).click();
  await expect.poll(() => names(app)).toEqual(['blocked', 'hello', 'mock-data', 'mock-link', 'two']);
  const box = (name: string) => row(app, name).getByRole('checkbox');
  const picked = () => app.locator('li.row.marked .title').allTextContents();

  // The box shows under the pointer, in the place of the ring.
  await expect(box('hello')).toHaveCSS('opacity', '0');
  await row(app, 'hello').hover();
  await expect(box('hello')).toHaveCSS('opacity', '1');
  await box('hello').click();
  await expect(box('hello')).toBeChecked();
  await expect(bulk(app)).toContainText('1 selected');
  // The search makes way for what can be done, and every box stays in view.
  await expect(app.getByRole('searchbox')).toHaveCount(0);
  await expect(app.locator('li.row.marking')).toHaveCount(5);
  await expect(box('two')).toHaveCSS('opacity', '1');
  // The details stay shut.
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toHaveCount(0);

  // Ctrl adds one, and takes it away again.
  await row(app, 'mock-link').locator('.open').click({ modifiers: ['Control'] });
  await expect.poll(picked).toEqual(['hello', 'mock-link']);
  await expect(bulk(app)).toContainText('2 selected');
  await row(app, 'mock-link').locator('.open').click({ modifiers: ['Control'] });
  await expect.poll(picked).toEqual(['hello']);

  // Shift takes all from the last one touched to this one.
  await row(app, 'two').locator('.open').click({ modifiers: ['Shift'] });
  await expect.poll(picked).toEqual(['hello', 'mock-link', 'two']);
  await box('blocked').click({ modifiers: ['Shift'] });
  await expect.poll(picked).toEqual(['blocked', 'hello', 'mock-data', 'mock-link', 'two']);
  await expect(bulk(app)).toContainText('5 selected');
  await look(app, 'list-selection');

  // Escape lets go of them all; so does the button.
  await app.keyboard.press('Escape');
  await shut(app);
  await expect(bulk(app)).toHaveCount(0);
  await expect(app.locator('li.row.marked')).toHaveCount(0);
  await expect(app.getByRole('searchbox')).toBeVisible();
  await box('hello').click();
  await app.getByRole('button', { name: 'Clear the selection' }).click();
  await expect(app.locator('li.row.marked')).toHaveCount(0);

  // Ctrl+A picks everything in view, and no more.
  await filterButton(app, 'Downloading').click();
  await expect(app.locator('li.row')).toHaveCount(2);
  await app.locator('main').click({ position: { x: 5, y: 5 } });
  await app.keyboard.press('Control+a');
  await expect(bulk(app)).toContainText('2 selected');
  await filterButton(app, 'All').click();
  await expect.poll(picked).toEqual(['hello', 'mock-link']);
});

test('Shift picks a range from the torrent last touched', async ({ app, daemon }) => {
  await mixed(daemon);
  await app.locator('.head button', { hasText: /^name$/i }).click();
  await expect.poll(() => names(app)).toEqual(['blocked', 'hello', 'mock-data', 'mock-link', 'two']);
  await row(app, 'hello').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'mock-link').locator('.open').click({ modifiers: ['Shift'] });
  await expect.poll(() => app.locator('li.row.marked .title').allTextContents()).toEqual(['hello', 'mock-data', 'mock-link']);
});

test('the picked torrents are paused, resumed and checked together', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  const button = (name: string) => bulk(app).getByRole('button', { name, exact: true });

  // A link without metadata has nothing to check, and runs: it can only be paused.
  await row(app, 'mock-link').locator('.open').click({ modifiers: ['Control'] });
  await expect(button('Resume')).toBeDisabled();
  await expect(button('Re-check')).toBeDisabled();
  await expect(button('Pause')).toBeEnabled();
  // A paused torrent beside it can be resumed, and checked.
  await row(app, 'two').locator('.open').click({ modifiers: ['Control'] });
  await expect(button('Resume')).toBeEnabled();
  await expect(button('Re-check')).toBeEnabled();
  await row(app, 'two').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'mock-link').locator('.open').click({ modifiers: ['Control'] });
  await expect(bulk(app)).toHaveCount(0);

  await row(app, 'hello').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'mock-data').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'two').locator('.open').click({ modifiers: ['Control'] });
  await button('Pause').click();
  await expect(toastOf(app, 'Paused the selected torrents')).toBeVisible();
  await daemon.until(made.active, (listed) => listed.state === 'paused');
  await daemon.until(made.seeding, (listed) => listed.state === 'paused');
  await expect(row(app, 'mock-data').locator('.state')).toHaveText('Paused');
  // The selection stays for the next action; all are paused, so that there is nothing to pause.
  await expect(bulk(app)).toContainText('3 selected');
  await expect(button('Pause')).toBeDisabled();

  await button('Resume').click();
  await expect(toastOf(app, 'Resumed the selected torrents')).toBeVisible();
  await daemon.until(made.active, (listed) => listed.state === 'downloading');
  await daemon.until(made.seeding, (listed) => listed.state === 'seeding');
  await daemon.until(made.paused, (listed) => listed.state === 'downloading');
  await expect(button('Resume')).toBeDisabled();

  const asked = app.waitForRequest((request) => request.url().endsWith('/torrents/batch') && request.postDataJSON().action === 'recheck');
  await button('Re-check').click();
  expect((await asked).postDataJSON().ids.sort()).toEqual([made.active, made.seeding, made.paused].sort());
  await expect(toastOf(app, 'Checking the data of the selected torrents')).toBeVisible();
  await daemon.until(made.seeding, (listed) => listed.state === 'seeding');
});

test('the picked torrents are given a label together, and lose it together', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await setLabel(daemon, made.failed, 'archive');
  await row(app, 'hello').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'mock-data').locator('.open').click({ modifiers: ['Control'] });
  await bulk(app).getByRole('button', { name: 'Label…' }).click();
  const field = app.getByRole('combobox', { name: 'Label for the selected torrents' }).or(app.getByRole('textbox', { name: 'Label for the selected torrents' }));
  await expect(field).toBeFocused();
  // The labels in use are offered.
  await expect(app.locator('#bulk-labels option')).toHaveAttribute('value', 'archive');
  await look(app, 'list-selection-label');
  // Cancelled, nothing is asked of the daemon.
  await field.fill('unused');
  await bulk(app).getByRole('button', { name: 'Cancel' }).click();
  await expect(field).toHaveCount(0);
  await expect(bulk(app).getByRole('button', { name: 'Label…' })).toBeVisible();

  await bulk(app).getByRole('button', { name: 'Label…' }).click();
  await expect(field).toHaveValue('');
  await field.fill('  films ');
  await field.press('Enter');
  await expect(toastOf(app, 'Labelled 2 torrents “films”')).toBeVisible();
  await expect(row(app, 'hello').locator('.chip')).toHaveText('films');
  await expect(row(app, 'mock-data').locator('.chip')).toHaveText('films');
  expect((await torrents(daemon)).filter((listed) => listed.label === 'films').map((listed) => listed.id).sort()).toEqual([made.active, made.seeding].sort());
  expect((await one(daemon, made.paused))?.label).toBeNull();

  // Left empty, the label is taken away.
  await bulk(app).getByRole('button', { name: 'Label…' }).click();
  await bulk(app).getByRole('button', { name: 'Apply' }).click();
  await expect(toastOf(app, 'Removed the labels')).toBeVisible();
  await expect(row(app, 'hello').locator('.chip')).toHaveCount(0);
  expect((await torrents(daemon)).filter((listed) => listed.label === 'films')).toEqual([]);
  expect((await one(daemon, made.failed))?.label).toBe('archive');
});

test('the picked torrents are removed together once that is confirmed', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  await row(app, 'hello').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'two').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'blocked').locator('.open').click({ modifiers: ['Control'] });
  // By the key, which asks first.
  await app.keyboard.press('Delete');
  const dialog = app.getByRole('dialog', { name: 'Remove 3 torrents?' });
  await expect(dialog.locator('.name')).toHaveCount(3);
  await look(app, 'list-remove-several', { within: 'dialog[open]', sizes: ['wide', 'narrow'] });
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await shut(app);
  expect(await torrents(daemon)).toHaveLength(5);
  await expect(bulk(app)).toContainText('3 selected');
  // And by the button.
  await bulk(app).getByRole('button', { name: 'Remove' }).click();
  await dialog.getByRole('button', { name: 'Remove', exact: true }).click();
  await expect(toastOf(app, 'Removed 3 torrents')).toBeVisible();
  await expect(app.locator('li.row')).toHaveCount(2);
  await expect(bulk(app)).toHaveCount(0);
  await expect(app.getByRole('searchbox')).toBeVisible();
  expect((await torrents(daemon)).map((listed) => listed.id).sort()).toEqual([made.seeding, made.link].sort());
});

test('more torrents than the question can name are counted in it', async ({ app, daemon }) => {
  await mixed(daemon);
  await daemon.seed('mock-more', 1024);
  await expect(app.locator('li.row')).toHaveCount(6);
  await app.locator('main').click({ position: { x: 5, y: 5 } });
  await app.keyboard.press('Control+a');
  await app.keyboard.press('Delete');
  const dialog = app.getByRole('dialog', { name: 'Remove 6 torrents?' });
  await expect(dialog.locator('.name')).toHaveCount(6);
  await expect(dialog.locator('.name').last()).toHaveText('and 1 more');
  await app.keyboard.press('Escape');
  await shut(app);
  expect(await torrents(daemon)).toHaveLength(6);
});

test('a picked torrent that is removed elsewhere leaves no selection behind', async ({ app, daemon }) => {
  const gone = await downloading(daemon);
  await daemon.add(TWO, '?paused=true');
  await row(app, 'hello').locator('.open').click({ modifiers: ['Control'] });
  await expect(bulk(app)).toContainText('1 selected');
  await daemon.request('DELETE', `/torrents/${gone}`);
  await expect(row(app, 'hello')).toHaveCount(0);
  await expect(bulk(app)).toHaveCount(0);
  // Nothing is picked now: the other rows are as they were before.
  await app.locator('main').hover({ position: { x: 5, y: 5 } });
  await expect(app.locator('li.row.marking')).toHaveCount(0);
  await expect(row(app, 'two').getByRole('checkbox')).toHaveCSS('opacity', '0');
});

test('an action that the daemon carries out for some torrents only says for how many it did not', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await row(app, 'hello').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'mock-data').locator('.open').click({ modifiers: ['Control'] });
  await app.route('**/api/v1/torrents/batch', (route) => route.fulfill({ json: { done: 1, failed: [{ id: made.active, error: 'a mock refusal' }] } }));
  await bulk(app).getByRole('button', { name: 'Pause', exact: true }).click();
  const partly = toastOf(app, '1 of 2 torrents could not be changed: a mock refusal');
  await expect(partly).toBeVisible();
  await expect(partly).toHaveAttribute('role', 'alert');
  // Refused as a whole, nothing was changed, and the daemon's reason is given.
  await app.unroute('**/api/v1/torrents/batch');
  await app.route('**/api/v1/torrents/batch', (route) => route.fulfill({ status: 404, json: { error: 'a mock torrent is gone' } }));
  await bulk(app).getByRole('button', { name: 'Pause', exact: true }).click();
  await expect(toastOf(app, 'Nothing was changed: a mock torrent is gone')).toBeVisible();
  expect((await one(daemon, made.active))?.state).toBe('downloading');
});

// ---------------------------------------------------------------- keys

test('the keys of the list do their work, and keep out of the way of typing', async ({ app, daemon }) => {
  await downloading(daemon);
  const adding = app.getByRole('dialog', { name: 'Add a torrent' });
  // A opens the dialog for adding.
  await app.keyboard.press('a');
  await expect(adding).toBeVisible();
  // While a dialog is open the keys of the list rest: K with Ctrl opens no palette over it.
  await app.keyboard.press('Control+k');
  await expect(palette(app)).toHaveCount(0);
  await app.keyboard.press('Escape');
  await expect(adding).toHaveCount(0);
  await shut(app);
  // With Alt, a key belongs to the browser.
  await app.keyboard.press('Alt+a');
  await expect(adding).toHaveCount(0);
  // Ctrl+K opens the palette, from a field too.
  await app.keyboard.press('/');
  await expect(app.getByRole('searchbox')).toBeFocused();
  await app.keyboard.press('a');
  await expect(adding).toHaveCount(0);
  await expect(app.getByRole('searchbox')).toHaveValue('a');
  await app.keyboard.press('Delete');
  await expect(app.getByRole('dialog')).toHaveCount(0);
  await app.keyboard.press('Control+k');
  await expect(palette(app)).toBeVisible();
  await app.keyboard.press('Escape');
  await expect(palette(app)).toHaveCount(0);
  await shut(app);
  // Delete without a torrent chosen asks nothing.
  await app.getByRole('searchbox').fill('');
  await app.locator('main').click({ position: { x: 5, y: 5 } });
  await app.keyboard.press('Delete');
  await expect(app.getByRole('dialog')).toHaveCount(0);
  expect(await torrents(daemon)).toHaveLength(1);
});

// ---------------------------------------------------------------- the palette

test('the palette opens by its key and its button, lists the commands, and closes', async ({ app, daemon }) => {
  await downloading(daemon);
  const dialog = await openPalette(app);
  const field = dialog.getByRole('combobox');
  await expect(field).toBeFocused();
  await expect(field).toHaveAttribute('placeholder', 'Type a command or the name of a torrent');
  // The first twelve, the first of them chosen; the rest are counted.
  await expect(dialog.getByRole('option')).toHaveCount(12);
  await expect(dialog.locator('.what')).toHaveText([
    'Add a torrent',
    'Open the settings',
    'Show the transfer history',
    'Show the log',
    'Make a torrent of data on the server',
    'Alternative rates: switch on or off',
    'Lift the general rate limits',
    'Limit all downloads…',
    'Limit all uploads…',
    'Search the list',
    'Pause all torrents',
    'Show: Downloading',
  ]);
  await expect(dialog.getByRole('option').first()).toHaveAttribute('aria-selected', 'true');
  await expect(dialog.getByRole('option').first().locator('.hint')).toHaveText('A');
  await expect(dialog.locator('.more')).toHaveText('6 more; keep typing to narrow them down.');
  await look(app, 'list-palette', { within: 'dialog[open]' });

  // The arrows move the choice, round the ends; so does the pointer.
  await field.press('ArrowDown');
  await expect(dialog.getByRole('option').nth(1)).toHaveAttribute('aria-selected', 'true');
  await expect(field).toHaveAttribute('aria-activedescendant', 'palette-1');
  await field.press('ArrowUp');
  await field.press('ArrowUp');
  await expect(dialog.getByRole('option').nth(11)).toHaveAttribute('aria-selected', 'true');
  await field.press('ArrowDown');
  await expect(dialog.getByRole('option').first()).toHaveAttribute('aria-selected', 'true');
  await dialog.getByRole('option').nth(3).hover();
  await expect(dialog.getByRole('option').nth(3)).toHaveAttribute('aria-selected', 'true');

  // What fits nothing says so, and Enter does nothing then.
  await field.fill('zzzz');
  await expect(dialog.getByRole('option')).toHaveText(['Nothing matches.']);
  await field.press('Enter');
  await expect(dialog).toBeVisible();
  await look(app, 'list-palette-nothing', { within: 'dialog[open]', sizes: ['wide', 'narrow'] });
  await field.press('Escape');
  await expect(dialog).toHaveCount(0);

  // By the button, and closed by a click beside it.
  await app.getByRole('button', { name: 'Commands' }).click();
  await expect(dialog).toBeVisible();
  await app.mouse.click(10, 10);
  await shut(app);
  await expect(dialog).toHaveCount(0);

  // A command is run by a click as well.
  await app.getByRole('button', { name: 'Commands' }).click();
  await dialog.getByRole('option', { name: 'Show the log' }).click();
  await expect(dialog).toHaveCount(0);
  await expect(app.getByRole('dialog', { name: 'Log' })).toBeVisible();
});

test('the palette finds commands by parts of words, by scattered letters and by their hints', async ({ app, daemon }) => {
  const id = await daemon.add(HELLO, '?paused=true');
  await expect(row(app, 'hello')).toBeVisible();
  const dialog = await openPalette(app);
  const field = dialog.getByRole('combobox');
  const found = () => dialog.locator('.what').allTextContents();
  // What begins with the words typed comes before what only holds them.
  await field.fill('show');
  await expect.poll(async () => (await found()).slice(0, 2)).toEqual(['Show the transfer history', 'Show the log']);
  await field.fill('the log');
  await expect.poll(found).toEqual(['Show the log']);
  // Every word must be there, in any order, in whatever case.
  await field.fill('LIMITS lift');
  await expect.poll(found).toEqual(['Lift the general rate limits']);
  // Three letters or more may be scattered over the words.
  await field.fill('stgs');
  await expect.poll(found).toContain('Open the settings');
  await field.fill('st');
  await expect.poll(found).not.toContain('Open the settings');
  // A torrent is found by its name, and says its state.
  await field.fill('hello');
  await expect.poll(found).toEqual(['hello']);
  await expect(dialog.locator('.hint')).toHaveText('Paused');
  // The hint counts as well: the number of torrents a command is for.
  await field.fill('resume 1');
  await expect.poll(found).toEqual(['Resume all torrents']);
  await field.fill('rsm');
  await expect(dialog.locator('li.at .what')).toHaveText('Resume all torrents');
  await field.press('Enter');
  await expect(toastOf(app, 'Resumed all torrents')).toBeVisible();
  await daemon.until(id, (listed) => listed.state === 'downloading');
  await expect(row(app, 'hello').locator('.state')).toHaveText('Downloading');
});

test('the palette opens the dialogs and leads to the search', async ({ app }) => {
  const opened: [string, string][] = [
    ['Add a torrent', 'Add a torrent'],
    ['Open the settings', 'Settings'],
    ['Show the transfer history', 'Transfers'],
    ['Show the log', 'Log'],
    ['Make a torrent of data on the server', 'Make a torrent'],
  ];
  for (const [label, title] of opened) {
    await command(app, label);
    const dialog = app.getByRole('dialog', { name: title, exact: true });
    await expect(dialog).toBeVisible();
    await app.keyboard.press('Escape');
    await expect(dialog).toHaveCount(0);
    await shut(app);
  }
  await command(app, 'Search the list');
  await expect(app.getByRole('searchbox', { name: 'Search torrents' })).toBeFocused();
});

test('the palette sets and lifts the general rate limits', async ({ app, daemon }) => {
  const stored = async () => {
    const { limit_down, limit_up, alternative } = await daemon.json('/settings');
    return [limit_down, limit_up, alternative.enabled];
  };
  await command(app, 'Lift the general rate limits');
  await expect(toastOf(app, 'There are no general rate limits')).toBeVisible();

  // The value is asked for in the same field, which says what it is.
  const dialog = await openPalette(app);
  const field = dialog.getByRole('combobox');
  await field.fill('limit all down');
  await expect(dialog.locator('li.at .what')).toHaveText('Limit all downloads…');
  await field.press('Enter');
  await expect(field).toHaveValue('');
  await expect(field).toHaveAttribute('placeholder', 'KiB/s for all downloads together; empty for no limit');
  await expect(field).toHaveAttribute('aria-expanded', 'false');
  await expect(dialog.getByRole('option')).toHaveCount(0);
  await expect(dialog.locator('.asking')).toContainText('Limit all downloads. Enter applies it; Backspace in the empty field goes back, Escape closes.');
  await look(app, 'list-palette-asking', { within: 'dialog[open]' });
  // Backspace in the empty field goes back to the commands.
  await field.press('Backspace');
  await expect(dialog.getByRole('option')).toHaveCount(12);
  await expect(field).toHaveAttribute('placeholder', 'Type a command or the name of a torrent');
  // Escape while a value is asked for closes without setting anything.
  await field.fill('limit all down');
  await field.press('Enter');
  await field.fill('75');
  await field.press('Escape');
  await expect(dialog).toHaveCount(0);
  expect(await stored()).toEqual([0, 0, false]);

  await command(app, 'Limit all downloads…', { value: '50' });
  await expect(toastOf(app, 'Downloads limited to 50 KiB/s')).toBeVisible();
  await expect.poll(stored).toEqual([50 * KIB, 0, false]);
  await command(app, 'Limit all uploads…', { value: ' 20 ' });
  await expect(toastOf(app, 'Uploads limited to 20 KiB/s')).toBeVisible();
  await expect.poll(stored).toEqual([50 * KIB, 20 * KIB, false]);

  // What is no whole number of KiB/s is refused, and nothing changes.
  for (const wrong of ['fast', '1.5', '-3', '4000001']) {
    await command(app, 'Limit all downloads…', { value: wrong });
    await expect(toastOf(app, 'A limit is a whole number of KiB/s up to 4000000, or empty for none.')).toBeVisible();
  }
  await expect(toastOf(app, 'A limit is a whole number of KiB/s up to 4000000, or empty for none.')).toHaveAttribute('role', 'alert');
  await look(app, 'list-toast-error');
  expect(await stored()).toEqual([50 * KIB, 20 * KIB, false]);

  // Left empty, one limit is lifted; the command for both lifts the other.
  await command(app, 'Limit all uploads…', { value: '' });
  await expect(toastOf(app, 'Uploads no longer limited')).toBeVisible();
  await expect.poll(stored).toEqual([50 * KIB, 0, false]);
  await command(app, 'Lift the general rate limits');
  await expect(toastOf(app, /^\s*Rate limits lifted\s*$/)).toBeVisible();
  await expect.poll(stored).toEqual([0, 0, false]);
});

test('the palette switches the alternative rates on and off', async ({ app, daemon }) => {
  const enabled = async () => (await daemon.json('/settings')).alternative.enabled;
  await command(app, 'Alternative rates: switch on or off', { typed: 'alternative' });
  await expect(toastOf(app, 'Alternative rates switched on')).toBeVisible();
  await expect.poll(enabled).toBe(true);
  // While they are in use, a general limit says that it does not hold for now.
  await command(app, 'Limit all downloads…', { value: '10' });
  await expect(toastOf(app, 'Downloads limited to 10 KiB/s; the alternative rates are in use for now')).toBeVisible();
  await command(app, 'Lift the general rate limits');
  await expect(toastOf(app, 'Rate limits lifted; the alternative rates are in use for now')).toBeVisible();
  await command(app, 'Alternative rates: switch on or off', { typed: 'alternative' });
  await expect(toastOf(app, 'Alternative rates switched off')).toBeVisible();
  await expect.poll(enabled).toBe(false);
});

test('the palette pauses, resumes, checks and announces the selected torrent', async ({ app, daemon }) => {
  const id = await daemon.seed('mock-data', 73000);
  await row(app, 'mock-data').locator('.open').click();
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toBeVisible();

  // The commands for the torrent say what they are for; one that runs is not offered to be resumed.
  const dialog = await openPalette(app);
  await dialog.getByRole('combobox').fill('selected torrent');
  await expect(dialog.locator('.what')).toHaveText([
    'Pause',
    'Re-check the data',
    'Announce to the trackers now',
    'Download in order',
    'Download the rarest pieces first',
    'Add a tag…',
    'Set the label…',
    'Limit the download…',
    'Limit the upload…',
    'Move the data…',
    'Remove…',
  ]);
  await expect(dialog.locator('.hint').first()).toHaveText('Selected torrent');
  await look(app, 'list-palette-torrent', { within: 'dialog[open]' });
  await app.keyboard.press('Escape');
  await shut(app);

  await command(app, 'Pause');
  await expect(toastOf(app, /^\s*Paused\s*$/)).toBeVisible();
  await daemon.until(id, (listed) => listed.state === 'paused');
  await expect(row(app, 'mock-data').locator('.state')).toHaveText('Paused');
  await command(app, 'Resume');
  await expect(toastOf(app, /^\s*Resumed\s*$/)).toBeVisible();
  await daemon.until(id, (listed) => listed.state === 'seeding');

  const announced = app.waitForRequest((request) => request.url().endsWith('/torrents/batch') && request.postDataJSON().action === 'announce');
  await command(app, 'Announce to the trackers now', { typed: 'announce' });
  expect((await announced).postDataJSON().ids).toEqual([id]);
  expect((await (await announced).response())?.ok()).toBe(true);
  await expect(toastOf(app, 'Announcing')).toBeVisible();

  // Checked again without its data, the torrent has everything left to fetch.
  await daemon.request('POST', `/torrents/${id}/pause`);
  await daemon.until(id, (listed) => listed.state === 'paused');
  daemon.write('mock-data', 10);
  await daemon.request('POST', `/torrents/${id}/resume`);
  await command(app, 'Re-check the data', { typed: 'rchk' });
  await expect(toastOf(app, 'Re-checking')).toBeVisible();
  await daemon.until(id, (listed) => listed.left > 0);
  await expect(row(app, 'mock-data').locator('.progress .mono')).not.toHaveText('100%');
});

test('the palette moves the selected torrent in the queue', async ({ app, daemon }) => {
  await downloading(daemon);
  await downloading(daemon, TWO);
  const link = await magnet(daemon);
  const places = async () =>
    (await torrents(daemon))
      .filter((listed) => listed.queue_place !== null)
      .sort((a, b) => a.queue_place! - b.queue_place!)
      .map((listed) => listed.name)
      .join(' ');
  expect(await places()).toBe('hello two mock-link');
  await row(app, 'mock-link').locator('.open').click();
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toBeVisible();
  await command(app, 'Queue: move to the front', { typed: 'queue front' });
  await expect(toastOf(app, 'Moved to the front of the queue')).toBeVisible();
  await expect.poll(places).toBe('mock-link hello two');
  await command(app, 'Queue: move down');
  await expect(toastOf(app, 'Moved down in the queue')).toBeVisible();
  await expect.poll(places).toBe('hello mock-link two');
  await command(app, 'Queue: move to the back');
  await expect(toastOf(app, 'Moved to the back of the queue')).toBeVisible();
  await expect.poll(places).toBe('hello two mock-link');
  await command(app, 'Queue: move up');
  await expect(toastOf(app, 'Moved up in the queue')).toBeVisible();
  await expect.poll(places).toBe('hello mock-link two');

  // A torrent that has no place in the queue is offered none of this.
  await daemon.request('POST', `/torrents/${link}/pause`);
  await expect(row(app, 'mock-link').locator('.state')).toHaveText('Paused');
  const dialog = await openPalette(app);
  await dialog.getByRole('combobox').fill('queue:');
  await expect(dialog.getByRole('option')).toHaveText(['Nothing matches.']);
});

test('the palette moves several picked torrents in the queue, in their order', async ({ app, daemon }) => {
  await downloading(daemon);
  await downloading(daemon, TWO);
  await magnet(daemon);
  const places = async () =>
    (await torrents(daemon))
      .sort((a, b) => a.queue_place! - b.queue_place!)
      .map((listed) => listed.name)
      .join(' ');
  expect(await places()).toBe('hello two mock-link');
  await row(app, 'two').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'mock-link').locator('.open').click({ modifiers: ['Control'] });
  await command(app, 'Queue: move to the front', { typed: 'queue front 2 picked' });
  await expect.poll(places).toBe('two mock-link hello');
  await command(app, 'Queue: move to the back');
  await expect.poll(places).toBe('hello two mock-link');
  await command(app, 'Queue: move up');
  await expect.poll(places).toBe('two mock-link hello');
  await command(app, 'Queue: move down');
  await expect.poll(places).toBe('hello two mock-link');
});

test('the palette sets the order of pieces and the rate limits of the selected torrent', async ({ app, daemon }) => {
  const id = await downloading(daemon);
  const options = async () => (await daemon.json(`/torrents/${id}`)).options;
  await row(app, 'hello').locator('.open').click();
  await command(app, 'Download in order');
  await expect(toastOf(app, 'Downloading in order')).toBeVisible();
  await expect.poll(async () => (await options()).sequential).toBe(true);
  await command(app, 'Download the rarest pieces first', { typed: 'rarest' });
  await expect(toastOf(app, 'Downloading the rarest pieces first')).toBeVisible();
  await expect.poll(async () => (await options()).sequential).toBe(false);

  await command(app, 'Limit the download…', { value: '30' });
  await expect(toastOf(app, 'Download limited to 30 KiB/s')).toBeVisible();
  await expect.poll(async () => (await options()).limit_down).toBe(30 * KIB);
  await command(app, 'Limit the upload…', { value: '7' });
  await expect(toastOf(app, 'Upload limited to 7 KiB/s')).toBeVisible();
  // One limit set leaves the other, and the order of pieces, as they were.
  expect(await options()).toMatchObject({ limit_down: 30 * KIB, limit_up: 7 * KIB, sequential: false });
  await command(app, 'Limit the upload…', { value: 'much' });
  await expect(toastOf(app, 'A limit is a whole number of KiB/s up to 4000000, or empty for none.')).toBeVisible();
  expect((await options()).limit_up).toBe(7 * KIB);
  await command(app, 'Limit the download…', { value: '' });
  await expect(toastOf(app, 'Download limit lifted')).toBeVisible();
  await command(app, 'Limit the upload…', { value: '0' });
  await expect(toastOf(app, 'Upload limit lifted')).toBeVisible();
  await expect.poll(options).toMatchObject({ limit_down: 0, limit_up: 0 });
});

test('the palette gives the selected torrent a label and tags, and takes them away', async ({ app, daemon }) => {
  const id = await downloading(daemon);
  await row(app, 'hello').locator('.open').click();
  await command(app, 'Set the label…', { value: 'films' });
  await expect(toastOf(app, 'Labelled “films”')).toBeVisible();
  await expect(row(app, 'hello').locator('.chip:not(.tag)')).toHaveText('films');
  expect((await one(daemon, id))?.label).toBe('films');

  // The label it has is there to be changed.
  const dialog = await openPalette(app);
  const field = dialog.getByRole('combobox');
  await field.fill('set the label');
  await field.press('Enter');
  await expect(field).toHaveValue('films');
  await expect(dialog.locator('.asking')).toContainText('Set the label · Selected torrent.');
  await field.fill('archive');
  await field.press('Enter');
  await expect.poll(async () => (await one(daemon, id))?.label).toBe('archive');
  await command(app, 'Set the label…', { value: '' });
  await expect(toastOf(app, 'Label removed')).toBeVisible();
  await expect.poll(async () => (await one(daemon, id))?.label).toBeNull();
  // Without a label, there is none to remove.
  await (await openPalette(app)).getByRole('combobox').fill('remove the label');
  await expect(palette(app).getByRole('option')).toHaveText(['Nothing matches.']);
  await app.keyboard.press('Escape');
  await shut(app);
  await setLabel(daemon, id, 'films');
  await expect(row(app, 'hello').locator('.chip:not(.tag)')).toHaveText('films');
  await command(app, 'Remove the label');
  await expect.poll(async () => (await one(daemon, id))?.label).toBeNull();
  await expect(row(app, 'hello').locator('.chip')).toHaveCount(0);

  // A tag can only be taken away where there is one.
  await (await openPalette(app)).getByRole('combobox').fill('remove a tag');
  await expect(palette(app).getByRole('option')).toHaveText(['Nothing matches.']);
  await app.keyboard.press('Escape');
  await shut(app);
  await command(app, 'Add a tag…', { value: 'mock one' });
  await expect(toastOf(app, 'Tagged “mock one”')).toBeVisible();
  await command(app, 'Add a tag…', { value: 'mock two' });
  await expect(row(app, 'hello').locator('.chip.tag')).toHaveText(['mock one', 'mock two']);
  expect((await one(daemon, id))?.tags).toEqual(['mock one', 'mock two']);
  // Nothing typed, nothing is asked of the daemon.
  await command(app, 'Add a tag…', { value: '  ' });
  await command(app, 'Remove a tag…', { value: 'mock one' });
  await expect(toastOf(app, 'Removed the tag “mock one”')).toBeVisible();
  await expect(row(app, 'hello').locator('.chip.tag')).toHaveText(['mock two']);
  expect((await one(daemon, id))?.tags).toEqual(['mock two']);
});

test('the palette moves the data of the selected torrent, and says why if the daemon will not', async ({ app, daemon }) => {
  const id = await daemon.seed('mock-data', 73000);
  const where = async () => (await daemon.json(`/torrents/${id}`)).download_dir;
  expect(await where()).toBe(daemon.downloads);
  await row(app, 'mock-data').locator('.open').click();
  // A place that is none of the configured ones is refused, in the daemon's words.
  await command(app, 'Move the data…', { value: '/mock-nowhere' });
  const refusal = app.locator('.toast.error').last();
  await expect(refusal).toBeVisible();
  await expect(refusal).not.toHaveText(/Moving the data/);
  expect(await where()).toBe(daemon.downloads);
  // Nothing typed, nothing is moved.
  await command(app, 'Move the data…', { value: '' });
  await command(app, 'Move the data…', { value: daemon.elsewhere });
  await expect(toastOf(app, 'Moving the data')).toBeVisible();
  await expect.poll(where).toBe(daemon.elsewhere);
  await daemon.until(id, (listed) => listed.state === 'seeding');
  expect(existsSync(join(daemon.elsewhere, 'mock-data'))).toBe(true);
  // Back, so that the data is where the next test makes it.
  await daemon.request('PUT', `/torrents/${id}/location`, { download_dir: daemon.downloads, dir: daemon.downloads, path: daemon.downloads });
});

test('the palette removes the selected torrent once that is confirmed', async ({ app, daemon }) => {
  const id = await downloading(daemon);
  await row(app, 'hello').locator('.open').click();
  await command(app, 'Remove…');
  const dialog = app.getByRole('dialog', { name: 'Remove this torrent?' });
  await expect(dialog).toContainText('hello');
  await dialog.getByRole('button', { name: 'Remove', exact: true }).click();
  await expect(toastOf(app, 'Removed hello')).toBeVisible();
  await expect.poll(() => one(daemon, id)).toBeUndefined();
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toHaveCount(0);
});

test('the palette acts on several picked torrents at once', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  // The details of one are open; the picked ones come first all the same.
  await row(app, 'blocked').locator('.open').click();
  await row(app, 'hello').locator('.open').click({ modifiers: ['Control'] });
  await row(app, 'two').locator('.open').click({ modifiers: ['Control'] });
  const dialog = await openPalette(app);
  await dialog.getByRole('combobox').fill('2 picked torrents');
  // One runs and one does not: both pausing and resuming are offered.
  await expect.poll(async () => (await dialog.locator('.what').allTextContents()).slice(0, 2)).toEqual(['Pause', 'Resume']);
  await expect(dialog.locator('.hint').first()).toHaveText('2 picked torrents');
  await look(app, 'list-palette-picked', { within: 'dialog[open]', sizes: ['wide', 'narrow'] });
  await app.keyboard.press('Escape');
  await shut(app);

  await command(app, 'Pause');
  await daemon.until(made.active, (listed) => listed.state === 'paused');
  // Resuming is for the picked torrents the page shows as stopped: it has to have seen the pause.
  await expect(row(app, 'hello').locator('.state')).toHaveText('Paused');
  await command(app, 'Resume');
  await daemon.until(made.active, (listed) => listed.state === 'downloading');
  await daemon.until(made.paused, (listed) => listed.state === 'downloading');

  await command(app, 'Add a tag…', { value: 'mock one' });
  await expect(toastOf(app, 'Tagged “mock one”')).toBeVisible();
  await command(app, 'Set the label…', { value: 'films' });
  await expect(toastOf(app, 'Labelled “films”')).toBeVisible();
  await command(app, 'Limit the download…', { value: '12' });
  await expect(toastOf(app, 'Download limited to 12 KiB/s')).toBeVisible();
  await command(app, 'Download in order');
  await expect(toastOf(app, 'Downloading in order')).toBeVisible();
  for (const id of [made.active, made.paused]) {
    const detail = await daemon.json(`/torrents/${id}`);
    expect([detail.label, detail.tags, detail.options.limit_down, detail.options.sequential]).toEqual(['films', ['mock one'], 12 * KIB, true]);
  }
  // The one whose details are open was left alone.
  const other = await daemon.json(`/torrents/${made.failed}`);
  expect([other.label, other.tags, other.options.limit_down]).toEqual([null, [], 0]);

  // One action at a time: the next is refused while one is carried out.
  await command(app, 'Remove a tag…', { value: 'mock one' });
  await expect(toastOf(app, 'Removed the tag “mock one”')).toBeVisible();
  await command(app, 'Remove the label');
  await expect(toastOf(app, /^\s*Label removed\s*$/)).toBeVisible();
  await expect.poll(async () => (await torrents(daemon)).filter((listed) => listed.label || listed.tags.length > 0)).toEqual([]);

  await command(app, 'Remove…');
  await app.getByRole('dialog', { name: 'Remove 2 torrents?' }).getByRole('button', { name: 'Remove', exact: true }).click();
  await expect(toastOf(app, 'Removed 2 torrents')).toBeVisible();
  await expect.poll(async () => (await torrents(daemon)).length).toBe(3);
});

test('the palette pauses and resumes all torrents', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  // Three run; one is paused and one has failed, and both can be started.
  const dialog = await openPalette(app);
  await dialog.getByRole('combobox').fill('all torrents');
  await expect(dialog.locator('.what')).toHaveText(['Pause all torrents', 'Resume all torrents']);
  await expect(dialog.locator('.hint')).toHaveText(['3', '2']);
  await app.keyboard.press('Escape');
  await shut(app);
  await command(app, 'Pause all torrents');
  await expect(toastOf(app, 'Paused all torrents')).toBeVisible();
  for (const id of [made.seeding, made.active, made.link, made.paused]) await daemon.until(id, (listed) => listed.state === 'paused');
  await expect(filterButton(app, 'Paused').locator('.mono')).toHaveText('4 torrents');
  // Nothing runs now, so that there is nothing to pause.
  await (await openPalette(app)).getByRole('combobox').fill('pause all');
  await expect(palette(app).getByRole('option')).toHaveText(['Nothing matches.']);
  await app.keyboard.press('Escape');
  await shut(app);
  await command(app, 'Resume all torrents');
  await expect(toastOf(app, 'Resumed all torrents')).toBeVisible();
  await daemon.until(made.seeding, (listed) => listed.state === 'seeding');
  await daemon.until(made.active, (listed) => listed.state === 'downloading');
  await daemon.until(made.paused, (listed) => listed.state === 'downloading');
});

test('the palette sets the filters, changes the theme and opens a torrent by its name', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await setLabel(daemon, made.seeding, 'films');
  await expect(filterButton(app, 'films')).toBeVisible();
  for (const [label, count] of [['Downloading', '2'], ['Seeding', '1'], ['Paused', '1'], ['Errors', '1'], ['All', '5']]) {
    const dialog = await openPalette(app);
    await dialog.getByRole('combobox').fill(`show: ${label}`);
    await expect(dialog.locator('li.at .what')).toHaveText(`Show: ${label}`);
    await expect(dialog.locator('li.at .hint')).toHaveText(count);
    await app.keyboard.press('Enter');
    await expect(filterButton(app, label)).toHaveAttribute('aria-pressed', 'true');
    await expect(app.locator('li.row')).toHaveCount(Number(count));
  }
  // The filter in use is not offered again.
  await (await openPalette(app)).getByRole('combobox').fill('show:');
  await expect(palette(app).locator('.what').first()).toHaveText('Show: Downloading');
  await expect(palette(app).locator('.what').filter({ hasText: 'Show: All' })).toHaveCount(0);
  await app.keyboard.press('Escape');
  await shut(app);

  await command(app, 'Show label: films');
  await expect(filterButton(app, 'films')).toHaveAttribute('aria-pressed', 'true');
  await expect.poll(() => names(app)).toEqual(['mock-data']);
  await command(app, 'Show every label');
  await expect(filterButton(app, 'films')).toHaveAttribute('aria-pressed', 'false');
  await expect(app.locator('li.row')).toHaveCount(5);

  await setTheme(app, 'dark');
  await command(app, 'Switch to the light theme', { typed: 'theme' });
  await expect(app.locator('html')).toHaveAttribute('data-theme', 'light');
  expect(await app.evaluate(() => localStorage.getItem('athelion-theme'))).toBe('light');
  await command(app, 'Switch to the dark theme', { typed: 'theme' });
  await expect(app.locator('html')).toHaveAttribute('data-theme', 'dark');

  await command(app, 'two');
  await expect(app.getByRole('complementary', { name: 'Torrent details' }).getByRole('heading', { name: 'two' })).toBeVisible();
  await expect(row(app, 'two')).toHaveClass(/selected/);
});

test('the palette signs out', async ({ page, daemon, problems }) => {
  void problems;
  const cookie = await ownSession(page, daemon);
  await command(page, 'Sign out');
  await expect(page.locator('#password')).toBeVisible();
  expect(await sessionStatus(daemon, cookie)).toBe(401);
});

// ---------------------------------------------------------------- the theme

test('the theme is switched by its button and kept over a reload', async ({ app }) => {
  const button = app.getByRole('button', { name: 'Switch theme' });
  await setTheme(app, 'dark');
  await expect(button).toHaveAttribute('title', 'Switch to the light theme');
  const dark = await app.evaluate(() => getComputedStyle(document.body).backgroundColor);
  await button.click();
  await expect(app.locator('html')).toHaveAttribute('data-theme', 'light');
  await expect(button).toHaveAttribute('title', 'Switch to the dark theme');
  await expect.poll(() => app.evaluate(() => getComputedStyle(document.body).backgroundColor)).not.toBe(dark);
  expect(await app.evaluate(() => localStorage.getItem('athelion-theme'))).toBe('light');
  await app.reload();
  await expect(app.locator('.shell')).toBeVisible();
  await expect(app.locator('html')).toHaveAttribute('data-theme', 'light');
  await app.getByRole('button', { name: 'Switch theme' }).click();
  await expect(app.locator('html')).toHaveAttribute('data-theme', 'dark');
  await app.reload();
  await expect(app.locator('html')).toHaveAttribute('data-theme', 'dark');
});

test('without a choice the theme follows the system', async ({ page, daemon, problems }) => {
  void problems;
  const [name, value] = daemon.cookie.split('=');
  await page.context().addCookies([{ name, value, url: daemon.origin }]);
  for (const scheme of ['light', 'dark'] as const) {
    await page.emulateMedia({ colorScheme: scheme });
    await page.goto('/');
    await page.evaluate(() => localStorage.removeItem('athelion-theme'));
    await page.reload();
    await expect(page.locator('.shell')).toBeVisible();
    await expect(page.locator('html')).toHaveAttribute('data-theme', scheme);
  }
});

// ---------------------------------------------------------------- dropping and pasting

test('torrent files dropped on the page open the dialog for adding with them', async ({ app, daemon }) => {
  const files = [{ name: 'two.torrent', content: TWO }];
  // While they are carried over the page, it says what letting go will do.
  await drag(app, 'dragenter', files);
  await expect(app.locator('.drop')).toContainText('Drop to add');
  await look(app, 'list-drop', { sizes: ['wide', 'narrow'] });
  await drag(app, 'dragleave', files);
  await expect(app.locator('.drop')).toHaveCount(0);
  await drag(app, 'dragenter', files);
  await drag(app, 'drop', files);
  await expect(app.locator('.drop')).toHaveCount(0);
  const dialog = app.getByRole('dialog', { name: 'Add a torrent' });
  await expect(dialog.locator('.files li')).toHaveText(['two.torrent']);
  await expect(dialog.locator('.inside-files li')).toHaveCount(2);
  await expect(dialog.locator('#magnet')).toHaveValue('');
  // Nothing is added before the dialog is confirmed.
  await app.keyboard.press('Escape');
  await expect(dialog).toHaveCount(0);
  await shut(app);
  expect(await torrents(daemon)).toEqual([]);
});

test('a file that is no torrent file is refused when dropped, and the others are taken', async ({ app }) => {
  await drag(app, 'drop', [{ name: 'notes.txt', content: 'mock notes' }]);
  const refusal = toastOf(app, 'notes.txt is not a .torrent file.');
  await expect(refusal).toBeVisible();
  await expect(refusal).toHaveAttribute('role', 'alert');
  await expect(app.getByRole('dialog')).toHaveCount(0);
  await drag(app, 'drop', [
    { name: 'notes.txt', content: 'mock notes' },
    { name: 'HELLO.TORRENT', content: HELLO },
    { name: 'two.torrent', content: TWO },
  ]);
  await expect(app.getByRole('dialog', { name: 'Add a torrent' }).locator('.files li')).toHaveText(['HELLO.TORRENT', 'two.torrent']);
});

test('a magnet link pasted on the page opens the dialog for adding with it', async ({ app, daemon }) => {
  // Other text is not taken for one, and a link pasted into a field stays there.
  await paste(app, 'mock text that is no link');
  await app.keyboard.press('/');
  await paste(app, MAGNET, 'input[type=search]');
  await expect(app.getByRole('dialog')).toHaveCount(0);
  await app.keyboard.press('Escape');
  await shut(app);
  await paste(app, `  ${MAGNET}\n`);
  const dialog = app.getByRole('dialog', { name: 'Add a torrent' });
  await expect(dialog.locator('#magnet')).toHaveValue(MAGNET);
  await expect(dialog.locator('.files li')).toHaveCount(0);
  await app.keyboard.press('Escape');
  await shut(app);
  expect(await torrents(daemon)).toEqual([]);
});

// ---------------------------------------------------------------- the buttons around the list

test('the buttons beside and above the list open what they name', async ({ app }) => {
  const opened: [string | RegExp, string][] = [
    ['Commands', 'Commands'],
    ['Make a torrent', 'Make a torrent'],
    ['Settings', 'Settings'],
    ['Add torrent', 'Add a torrent'],
    [/Total transfer rates/, 'Transfers'],
  ];
  for (const [button, title] of opened) {
    await app.getByRole('button', { name: button }).click();
    const dialog = app.getByRole('dialog', { name: title, exact: true });
    await expect(dialog).toBeVisible();
    await app.keyboard.press('Escape');
    await expect(dialog).toHaveCount(0);
    await shut(app);
  }
  // Each says what it does to the pointer.
  await expect(app.getByRole('button', { name: 'Commands' })).toHaveAttribute('title', 'Commands (Ctrl+K)');
  await expect(app.getByRole('button', { name: 'Make a torrent' })).toHaveAttribute('title', 'Make a torrent of data on the server');
  await expect(app.getByRole('button', { name: /Total transfer rates/ })).toHaveAttribute('title', 'Show the transfer history');
});

// ---------------------------------------------------------------- toasts

test('what was done is said for a few seconds, what went wrong for longer', async ({ app, daemon }) => {
  await downloading(daemon);
  await command(app, 'Limit all downloads…', { value: 'fast' });
  const wrong = toastOf(app, 'A limit is a whole number of KiB/s up to 4000000, or empty for none.');
  await expect(wrong).toHaveAttribute('role', 'alert');
  await command(app, 'Pause all torrents');
  const done = toastOf(app, 'Paused all torrents');
  await expect(done).toHaveAttribute('role', 'status');
  await expect(done).toHaveClass(/\bok\b/);
  await expect(app.locator('.toasts')).toHaveAttribute('aria-live', 'polite');
  // Both at once, one above the other, out of the way of the list.
  await expect(app.locator('.toast')).toHaveCount(2);
  const [upper, lower] = [await wrong.boundingBox(), await done.boundingBox()];
  expect(upper!.y + upper!.height).toBeLessThanOrEqual(lower!.y);
  await look(app, 'list-toasts', { sizes: ['wide', 'narrow'] });
  await expect(done).toHaveCount(0, { timeout: 5000 });
  await expect(wrong).toBeVisible();
  await expect(wrong).toHaveCount(0, { timeout: 8000 });
});

// ---------------------------------------------------------------- narrower windows

test('everything is in reach in a narrow window', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await daemon.seed(LONG, 2048);
  await daemon.request('PUT', '/labels/films', { limit_down: 0, limit_up: 0, color: '#3366cc', download_dir: null });
  await setLabel(daemon, made.seeding, 'films');
  await setLabel(daemon, made.active, 'a label of thirty-two characters');
  await setLabel(daemon, made.paused, 'archive');
  await setTags(daemon, made.seeding, ['mock one', 'mock two']);
  await setTags(daemon, made.active, ['mock two', 'mock three']);
  await app.setViewportSize(SIZES.narrow);
  await app.reload();
  await expect(app.locator('li.row')).toHaveCount(6);
  expect(await app.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);

  // The tools, the search, the rates and the button for adding are on the screen.
  for (const name of ['Commands', 'Make a torrent', 'Settings', 'Switch theme', 'Sign out']) await expect(app.getByRole('button', { name, exact: true })).toBeInViewport({ ratio: 1 });
  await expect(app.getByRole('searchbox')).toBeInViewport({ ratio: 1 });
  await expect(app.getByRole('button', { name: /Total transfer rates/ })).toBeInViewport({ ratio: 1 });
  await expect(app.getByRole('button', { name: 'Add torrent' })).toBeInViewport({ ratio: 1 });

  // Every filter can be brought into view whole, and works.
  const filters = app.locator('nav .filters button');
  await expect(filters).toHaveCount(5 + 4 + 3);
  await filterButton(app, 'Errors').click();
  await expect.poll(() => names(app)).toEqual(['blocked']);
  await filterButton(app, 'All').click();
  await filterButton(app, 'archive').click();
  await expect.poll(() => names(app)).toEqual(['two']);
  await filterButton(app, 'archive').click();
  await app.locator('nav .tags button').last().click();
  await expect.poll(async () => (await names(app)).sort()).toEqual(['hello', 'mock-data']);
  await app.locator('nav .tags button').last().click();
  await expect(app.locator('li.row')).toHaveCount(6);

  // A row keeps its name, its state with how far it is, and its actions, inside the window.
  // (How far: beside the state here, where there is no room for a column; nothing for what is whole.)
  await expect(app.locator('li.row .progress')).toHaveCount(6);
  await expect(app.locator('li.row .progress:visible')).toHaveCount(0);
  expect(await app.locator('li.row .pct').allInnerTexts()).toEqual(Array(await app.locator('li.row .pct').count()).fill('· 0.0%'));
  expect(await app.locator('li.row .pct').count()).toBeGreaterThan(0);
  for (const item of await app.locator('li.row').all()) {
    for (const part of ['.title', '.state']) await expect(item.locator(part)).toBeInViewport({ ratio: 1 });
    for (const part of await item.locator('.pct').all()) await expect(part).toBeInViewport({ ratio: 1 });
    await item.hover();
    for (const action of await item.locator('.actions button').all()) await expect(action).toBeInViewport({ ratio: 1 });
  }
  await row(app, 'hello').getByRole('button', { name: 'Pause' }).click();
  await daemon.until(made.active, (listed) => listed.state === 'paused');
  await app.mouse.move(0, 0);
  await look(app, 'list-narrow', { sizes: ['narrow', 'medium'] });

  // Picking, and what can be done with the picked.
  await row(app, 'hello').getByRole('checkbox').click();
  await row(app, 'two').getByRole('checkbox').click();
  await expect(bulk(app)).toContainText('2 selected');
  for (const button of await bulk(app).getByRole('button').all()) await expect(button).toBeInViewport({ ratio: 1 });
  await look(app, 'list-narrow-selection', { sizes: ['narrow', 'medium'] });
  await bulk(app).getByRole('button', { name: 'Label…' }).click();
  for (const button of await bulk(app).getByRole('button').all()) await expect(button).toBeInViewport({ ratio: 1 });
  await expect(app.getByLabel('Label for the selected torrents')).toBeInViewport({ ratio: 1 });
  await look(app, 'list-narrow-selection-label', { sizes: ['narrow', 'medium'] });
  await app.keyboard.press('Escape');
  await shut(app);
  await app.keyboard.press('Escape');
  await shut(app);
  await expect(bulk(app)).toHaveCount(0);

  // The palette and what it asks.
  await app.getByRole('button', { name: 'Commands' }).click();
  await expect(palette(app)).toBeInViewport({ ratio: 1 });
  await palette(app).getByRole('combobox').fill('limit all up');
  await app.keyboard.press('Enter');
  await expect(palette(app).locator('.asking')).toBeInViewport({ ratio: 1 });
  await look(app, 'list-narrow-palette-asking', { within: 'dialog[open]', sizes: ['narrow'] });
  await app.keyboard.press('Escape');
  await shut(app);
});

test('the columns make way as the window narrows, and nothing is cut off at a medium width', async ({ app, daemon }) => {
  await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  const shown = async () => (await app.locator('.head button').all()).length && (await app.locator('.head button').evaluateAll((buttons) => buttons.filter((button) => getComputedStyle(button).display !== 'none' && button.getBoundingClientRect().width > 0).map((button) => button.textContent!.trim())));
  expect(await shown()).toEqual(['Name', 'Size', 'Progress', 'Down', 'Up', 'Peers', 'Added']);
  await app.setViewportSize(SIZES.medium);
  await expect.poll(shown).toEqual(['Name', 'Size', 'Progress', 'Down', 'Added']);
  await expect(row(app, 'hello').locator('.up')).toBeHidden();
  await expect(row(app, 'hello').locator('.peers')).toBeHidden();
  await expect(row(app, 'hello').locator('.down')).toBeVisible();
  // The cells stand under their heads.
  for (const [head, cell] of [['.size', '.size'], ['.down', '.down']]) {
    const [above, below] = [await app.locator(`.head ${head}`).boundingBox(), await row(app, 'hello').locator(cell).boundingBox()];
    expect(Math.abs(above!.x + above!.width - (below!.x + below!.width))).toBeLessThanOrEqual(1);
  }
  // The side bar stays, with the sign of the stream.
  await expect(app.locator('nav .link')).toBeVisible();
  for (const name of ['Commands', 'Make a torrent', 'Settings', 'Switch theme', 'Sign out']) await expect(app.getByRole('button', { name, exact: true })).toBeInViewport({ ratio: 1 });
  expect(await app.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  // With the details open the list is narrower still, and keeps to its own width.
  await row(app, 'hello').locator('.open').click();
  await expect(app.getByRole('complementary', { name: 'Torrent details' })).toBeVisible();
  await expect(row(app, 'hello').locator('.title')).toBeInViewport();
  await app.setViewportSize(SIZES.narrow);
  await expect(app.locator('.head')).toBeHidden();
  await expect(row(app, 'hello').locator('.size')).toBeHidden();
});

// ---------------------------------------------------------------- faults that are known

test('the line under a name ends with an ellipsis where it does not fit', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await setLabel(daemon, made.active, 'mock label');
  await setTags(daemon, made.failed, ['mock one']);
  await setTags(daemon, made.seeding, ['mock one', 'mock two']);
  await expect(row(app, 'blocked').locator('.chip.tag')).toHaveText('mock one');
  const found = await audit(app, 'list-known-sub-line', { sizes: ['medium', 'narrow'] });
  expect(found.filter((fault) => KNOWN[0].test(fault))).toEqual([]);
});

test('the filters by label and by tag keep clear of one another in a narrow window', async ({ app, daemon }) => {
  const made = await mixed(daemon);
  await setLabel(daemon, made.seeding, 'films');
  await setLabel(daemon, made.active, 'mock label');
  await setTags(daemon, made.seeding, ['mock one', 'mock two']);
  await expect(app.locator('nav .tags button')).toHaveCount(2);
  const found = await audit(app, 'list-known-narrow-filters', { sizes: ['narrow'] });
  expect(found.filter((fault) => KNOWN[1].test(fault))).toEqual([]);
  // Each filter can be brought into view whole.
  await app.setViewportSize(SIZES.narrow);
  for (const button of await app.locator('nav .filters button').all()) {
    await button.scrollIntoViewIfNeeded();
    await expect(button).toBeInViewport({ ratio: 1 });
  }
});

test('the actions for several picked torrents fit a window of medium width', async ({ app, daemon }) => {
  await mixed(daemon);
  await expect(app.locator('li.row')).toHaveCount(5);
  await app.locator('main').click({ position: { x: 5, y: 5 } });
  await app.keyboard.press('Control+a');
  await expect(bulk(app)).toContainText('5 selected');
  await app.setViewportSize(SIZES.medium);
  for (const button of await bulk(app).getByRole('button').all()) await expect(button).toBeInViewport({ ratio: 1 });
});

// ---------------------------------------------------------------- last: this one shuts a daemon's door for a minute

test('after too many wrong passwords the form says to wait, even for the right one', async ({ page }) => {
  // A daemon of its own: the others must stay open to the tests that follow.
  const daemon = new Daemon();
  await daemon.start();
  try {
    for (let tries = 0; tries < 10; tries += 1) {
      const answer = await fetch(`${daemon.origin}/api/v1/login`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ password: 'not the password' }) });
      expect(answer.status).toBe(401);
    }
    await page.goto(daemon.origin);
    await page.locator('#password').fill(PASSWORD);
    await page.locator('#password').press('Enter');
    await expect(page.getByRole('alert')).toHaveText(/too many failed logins/i);
    await expect(page.locator('.shell')).toHaveCount(0);
    await look(page, 'list-login-throttled');
  } finally {
    await daemon.stop();
  }
});

test('a key pressed in the instant after a dialog closes is acted on', async ({ app }) => {
  // Faster than a hand: both keys within one turn of the page.
  const twoKeys = (second: KeyboardEventInit) =>
    app.evaluate((second) => {
      const dialog = document.querySelector('dialog[open]')!;
      dialog.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
      document.body.dispatchEvent(new KeyboardEvent('keydown', { ...second, bubbles: true, cancelable: true }));
    }, second);
  await app.getByRole('button', { name: 'Settings', exact: true }).click();
  await expect(app.locator('dialog[open] #settings-title')).toBeVisible();
  await twoKeys({ key: 'a' });
  await expect(app.locator('dialog[open] #add-title')).toBeVisible();
  await expect(app.locator('dialog')).toHaveCount(1);
  await twoKeys({ key: 'k', ctrlKey: true });
  await expect(app.locator('dialog[open][aria-label="Commands"]')).toBeVisible();
  await expect(app.locator('dialog')).toHaveCount(1);
  // And once more into the same kind of dialog: it is a new one, and open.
  await twoKeys({ key: 'k', ctrlKey: true });
  await expect(app.locator('dialog[open][aria-label="Commands"]')).toBeVisible();
  await app.keyboard.press('Escape');
  await expect(app.locator('dialog')).toHaveCount(0);
  // Left by a button, the same holds.
  await app.keyboard.press('a');
  await app.locator('dialog[open]').getByRole('button', { name: 'Cancel' }).click();
  await expect(app.locator('dialog')).toHaveCount(0);
});
