// The detail pane of a torrent: what it says about the torrent and what
// can be done with it there, each checked against the daemon as well.
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import { MAGNET, SIZES, expect, inspect, test, type Daemon } from './fixtures';

const PANE = 'aside[aria-label="Torrent details"]';
const TRACKER = 'http://tracker.example.invalid/announce';
const TRACKER_UDP = 'udp://tracker.example.invalid:6969/announce';
const MIRROR = 'http://mirror.example.invalid/pub/';
const PIECE = 16384;

/** A torrent of one file whose piece hash matches no data: it stays downloading. */
const single = (name: string, more = '') =>
  `d${more}4:infod6:lengthi5e4:name${Buffer.byteLength(name)}:${name}12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee`;
/** The same, with a tracker that does not exist. */
const announced = (name: string) => single(name, `8:announce${TRACKER.length}:${TRACKER}`);

const rowOf = (page: Page, name: string) => page.locator('li.row').filter({ has: page.locator(`.title[title="${name}"]`) });
/** The newest message at the foot of the window that says this. */
const toast = (page: Page, text: string | RegExp) => page.locator('.toast').filter({ hasText: text }).last();
/** A section of the pane, by its heading. */
const section = (pane: Locator, title: string) => pane.locator('section').filter({ has: pane.page().locator('h3').filter({ hasText: new RegExp(`^\\s*${title}`) }) });
/** What the pane says about the torrent under a name, such as `Size`. */
const fact = (pane: Locator, name: string) => pane.locator(`xpath=.//dl[contains(@class,"about")]/dt[normalize-space()="${name}"]/following-sibling::dd[1]`);
const figure = (pane: Locator, name: string) => pane.locator('dl.figures div').filter({ has: pane.page().locator('dt', { hasText: new RegExp(`^${name}$`) }) }).locator('dd');
const fileRow = (pane: Locator, name: string) => pane.locator('ul.files > li:not(.folder)').filter({ has: pane.page().locator('span.wrap', { hasText: new RegExp(`^${name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}$`) }) });
const folderRow = (pane: Locator, dir: string) => pane.locator('ul.files > li.folder').filter({ has: pane.page().locator(`input[aria-label="Download the folder ${dir}"]`) });

/** Opens the pane of the torrent of that name and waits for its details. */
async function open(page: Page, name: string, loaded = true): Promise<Locator> {
  await rowOf(page, name).locator('.open').click();
  const pane = page.locator(PANE);
  await expect(pane.locator('h2')).toHaveText(name);
  if (loaded) await expect(section(pane, 'Files')).toBeVisible();
  return pane;
}

/**
 * Looks at the pane in both themes and three widths, with `target` brought
 * to the top of what the pane scrolls. A fault of layout fails the test at
 * its end, so that the rest of it is still carried out.
 */
async function look(page: Page, name: string, target?: Locator): Promise<void> {
  const ready = target
    ? () =>
        target.evaluate((element) => {
          const scroll = element.closest('.scroll');
          if (!scroll) return;
          const top = scroll.getBoundingClientRect().top;
          scroll.scrollTop += element.getBoundingClientRect().top - top;
          // The audit takes a control's whole box, also where the upper edge of what
          // scrolls cuts it and hides the rest: such a control is brought in whole.
          for (let pass = 0; pass < 4; pass += 1) {
            const cut = [...scroll.querySelectorAll('button, a[href], input, select, textarea')]
              .map((control) => control.getBoundingClientRect())
              .filter((box) => box.height > 0 && box.top < top && box.bottom > top);
            if (cut.length === 0) break;
            scroll.scrollTop -= top - Math.min(...cut.map((box) => box.top)) + 4;
          }
        })
    : undefined;
  const fault = await inspect(page, `detail-${name}`, { within: PANE, ready }).then(
    () => '',
    (error: Error) => error.message,
  );
  expect.soft(fault, `the look of ${name}`).toBe('');
  // The window itself has nothing to scroll: the pane scrolls within it.
  const [tall, high] = await page.evaluate(() => [document.scrollingElement!.scrollHeight, document.scrollingElement!.clientHeight]);
  expect.soft(tall, `the height of the page against that of the window, in ${name}`).toBeLessThanOrEqual(high);
}

const detailOf = (daemon: Daemon, id: string) => daemon.json(`/torrents/${id}`);
const wantedOf = async (daemon: Daemon, id: string) =>
  Object.fromEntries(((await detailOf(daemon, id)).files as any[]).map((file) => [file.path.split('/').slice(1).join('/') || file.path, file.wanted]));
const turnsOf = async (daemon: Daemon, id: string) =>
  Object.fromEntries(
    ((await detailOf(daemon, id)).files as any[]).map((file) => [file.path.split('/').slice(1).join('/') || file.path, file.high ? 'first' : file.low ? 'last' : 'normal']),
  );
const pathsOf = async (daemon: Daemon, id: string) => ((await detailOf(daemon, id)).files as any[]).map((file) => file.path).sort();
const tiersOf = async (daemon: Daemon, id: string) => (await detailOf(daemon, id)).trackers as string[][];

test.afterEach(async ({ daemon }) => {
  await daemon.clear();
});

test.describe('opening and closing', () => {
  test('the pane opens from a row, follows the row chosen, and closes by the row, its button and Escape', async ({ app, daemon }) => {
    const first = await daemon.add(single('mock-first'));
    const second = await daemon.add(single('mock-second'));
    const pane = app.locator(PANE);
    await expect(rowOf(app, 'mock-second')).toBeVisible();
    await expect(pane).toHaveCount(0);

    await rowOf(app, 'mock-first').locator('.open').click();
    await expect(pane.locator('h2')).toHaveText('mock-first');
    await expect(fact(pane, 'Info-hash')).toHaveText(first);
    await expect(rowOf(app, 'mock-first').locator('.open')).toHaveAttribute('aria-pressed', 'true');
    await expect(rowOf(app, 'mock-first')).toHaveClass(/selected/);
    for (const title of ['About', 'Options', 'Files', 'Peers', 'Trackers', 'Web seeds']) await expect(section(pane, title)).toBeVisible();
    await look(app, 'beside-the-list');

    // Another row: the pane is about that torrent.
    await rowOf(app, 'mock-second').locator('.open').click();
    await expect(pane.locator('h2')).toHaveText('mock-second');
    await expect(fact(pane, 'Info-hash')).toHaveText(second);
    await expect(rowOf(app, 'mock-first').locator('.open')).toHaveAttribute('aria-pressed', 'false');
    await expect(rowOf(app, 'mock-second')).toHaveClass(/selected/);
    // What was open for the first torrent is not carried over.
    await pane.getByRole('button', { name: 'Add a label' }).click();
    await expect(pane.getByLabel('Label of this torrent')).toBeVisible();
    await rowOf(app, 'mock-first').locator('.open').click();
    await expect(pane.locator('h2')).toHaveText('mock-first');
    await expect(pane.getByLabel('Label of this torrent')).toHaveCount(0);

    // The same row again closes it.
    await rowOf(app, 'mock-first').locator('.open').click();
    await expect(pane).toHaveCount(0);

    // Its own button.
    await rowOf(app, 'mock-first').locator('.open').click();
    await expect(pane).toBeVisible();
    await pane.getByRole('button', { name: 'Close details' }).click();
    await expect(pane).toHaveCount(0);

    // By the keyboard: Enter on the row, Escape to close.
    await rowOf(app, 'mock-second').locator('.open').focus();
    await app.keyboard.press('Enter');
    await expect(pane.locator('h2')).toHaveText('mock-second');
    await app.keyboard.press('Escape');
    await expect(pane).toHaveCount(0);
    await rowOf(app, 'mock-second').locator('.open').focus();
    await app.keyboard.press('Space');
    await expect(pane.locator('h2')).toHaveText('mock-second');

    // In a field, Escape leaves the field first and closes the pane after.
    await pane.getByRole('button', { name: 'Add a label' }).click();
    await expect(pane.getByLabel('Label of this torrent')).toBeFocused();
    await app.keyboard.press('Escape');
    await expect(pane.getByLabel('Label of this torrent')).not.toBeFocused();
    await expect(pane).toBeVisible();
    await app.keyboard.press('Escape');
    await expect(pane).toHaveCount(0);
  });

  test('in a window of middling width the pane leaves the list and what is above it in reach', async ({ app, daemon }) => {
    await daemon.add(single('mock-middling'));
    await app.setViewportSize(SIZES.medium);
    const pane = await open(app, 'mock-middling');
    const [aside, add, title] = [(await pane.boundingBox())!, (await app.getByRole('button', { name: 'Add torrent' }).boundingBox())!, (await rowOf(app, 'mock-middling').locator('.title').boundingBox())!];
    // The pane stands beside the list there, so nothing of the list's side lies under it.
    expect.soft(add.x + add.width, 'the right edge of the button to add a torrent, against the left edge of the pane').toBeLessThanOrEqual(aside.x);
    expect.soft(title.width, 'the room for the name of a torrent in the list').toBeGreaterThan(80);
    await pane.getByRole('button', { name: 'Close details' }).click();
    await expect(pane).toHaveCount(0);
  });

  test('in a narrow window the pane takes the screen, scrolls to its end and can be closed', async ({ app, daemon }) => {
    await daemon.seed('mock-narrow', { 'a/one.bin': PIECE, 'two.bin': 100 }, { trackers: [[TRACKER]], web_seeds: [MIRROR] });
    await app.setViewportSize(SIZES.narrow);
    const pane = await open(app, 'mock-narrow');
    await expect.poll(async () => pane.boundingBox()).toEqual({ x: 0, y: 0, ...SIZES.narrow });
    // Nothing of it is wider than the window.
    expect(await pane.locator('.scroll').evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true);
    for (const title of ['About', 'Options', 'Files', 'Peers', 'Trackers', 'Web seeds']) {
      await section(pane, title).scrollIntoViewIfNeeded();
      await expect(section(pane, title)).toBeInViewport();
    }
    // The controls work there as elsewhere.
    await section(pane, 'Files').getByRole('checkbox', { name: 'Download the folder a' }).uncheck();
    await expect(section(pane, 'Files').locator('h3')).toContainText('1 of 2');
    await section(pane, 'Files').getByRole('checkbox', { name: 'Download the folder a' }).check();
    // The button to close stays in reach wherever the pane is scrolled to.
    await expect(pane.getByRole('button', { name: 'Close details' })).toBeInViewport();
    await pane.getByRole('button', { name: 'Close details' }).click();
    await expect(pane).toHaveCount(0);
    await expect(rowOf(app, 'mock-narrow')).toBeVisible();
    await rowOf(app, 'mock-narrow').locator('.open').click();
    await expect(pane).toBeVisible();
    await app.keyboard.press('Escape');
    await expect(pane).toHaveCount(0);
  });
});

test.describe('what the pane says about the torrent', () => {
  test('the figures and facts of a seeding torrent', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-data', { 'a/one.bin': 2 * PIECE, 'two.bin': PIECE }, { piece_length: PIECE, comment: 'Mock data for the tests', trackers: [[TRACKER]] });
    const pane = await open(app, 'mock-data');
    const told = await detailOf(daemon, id);

    await expect(pane.locator('.status')).toHaveText('Seeding');
    await expect(pane.locator('.status')).toHaveClass(/seeding/);
    await expect(pane.locator('.dial .reading')).toHaveText('100%');
    await expect(pane.locator('.dial svg.halo')).toHaveClass(/seeding/);
    await expect(figure(pane, 'Down')).toHaveText('—');
    await expect(figure(pane, 'Up')).toHaveText('—');
    await expect(figure(pane, 'Peers')).toHaveText('0');
    await expect(figure(pane, 'Have')).toHaveText('48.0 KiB');
    await expect(figure(pane, 'Uploaded')).toHaveText('0 B');
    await expect(figure(pane, 'Ratio')).toHaveText('0.00');

    await expect(fact(pane, 'Pieces')).toHaveText(/^3 \/ 3\s×\s16\.0 KiB$/);
    await expect(fact(pane, 'Size')).toHaveText('48.0 KiB');
    await expect(fact(pane, 'Downloaded')).toHaveText('0 B');
    await expect(fact(pane, 'Added')).toHaveText(await app.evaluate((at) => new Date(at * 1000).toLocaleString(), told.added_at));
    await expect(fact(pane, 'Saved in').locator('.mono')).toHaveText(daemon.downloads);
    await expect(fact(pane, 'Created by')).toHaveText(told.created_by);
    await expect(fact(pane, 'Comment')).toHaveText('Mock data for the tests');
    await expect(fact(pane, 'Privacy')).toHaveText('Public torrent');
    await expect(fact(pane, 'Info-hash')).toHaveText(id);
    await expect(fact(pane, 'Seeded for')).toHaveText(/^\d+s$|^\d+m \d+s$/);
    await expect(fact(pane, 'Magnet link').getByRole('button')).toHaveText('Copy with the current trackers');
    await expect(fact(pane, 'Torrent file').getByRole('link')).toHaveText('Save with the current trackers');

    // The piece map says in words what it draws, and is drawn as wide as the pane allows.
    const map = pane.getByRole('img', { name: /^Piece map/ });
    await expect(map).toHaveAttribute('aria-label', 'Piece map: 3 of 3 pieces are there, 0 on their way');
    const drawn = await map.locator('canvas').evaluate((canvas: HTMLCanvasElement) => {
      const data = canvas.getContext('2d')!.getImageData(0, 0, canvas.width, canvas.height).data;
      let inked = 0;
      for (let at = 3; at < data.length; at += 4) if (data[at] > 0) inked += 1;
      return { width: canvas.width, inked };
    });
    expect(drawn.width).toBeGreaterThan(200);
    expect(drawn.inked).toBeGreaterThan(1000);
    await look(app, 'seeding');
    await look(app, 'about', section(pane, 'About'));
  });

  test('a torrent in the second version of the format is marked as such, and a hybrid one shows its info-hash', async ({ app, daemon }) => {
    const two = await daemon.seed('mock-v2', { 'one.bin': PIECE, 'two.bin': 100 }, { format: 'v2' });
    const hybrid = await daemon.seed('mock-hybrid', { 'one.bin': PIECE, 'two.bin': 100 }, { format: 'hybrid' });
    let pane = await open(app, 'mock-v2');
    await expect(fact(pane, 'Pieces')).toHaveText(/BitTorrent v2$/);
    await expect(fact(pane, 'Info-hash')).toHaveText(two);
    await look(app, 'v2', section(pane, 'About'));
    pane = await open(app, 'mock-hybrid');
    await expect(fact(pane, 'Info-hash')).toHaveText(hybrid);
    // The padding between the files of a hybrid torrent is no file of it.
    await expect(section(pane, 'Files').locator('ul.files > li')).toHaveCount(2);
    await expect(section(pane, 'Files').locator('h3 .mono')).toHaveText('2');
  });

  test('a torrent of the second version made of a folder with a single file seeds its data like any other', async ({ app, daemon }) => {
    daemon.write('mock-v2-folder/one.bin', 3 * PIECE);
    const made = await daemon.request('POST', '/creations', { path: join(daemon.downloads, 'mock-v2-folder'), add: true, format: 'v2', piece_length: PIECE });
    expect(made.status).toBe(202);
    await expect(rowOf(app, 'mock-v2-folder')).toBeVisible();
    const pane = await open(app, 'mock-v2-folder', false);
    // The data it was made of is there, whole.
    await expect.soft(pane.locator('.status'), 'the state of a torrent made of data that is there').toHaveText('Seeding');
    await expect.soft(pane.locator('.error-text'), 'an error for data that is there').toHaveCount(0);
    await look(app, 'v2-folder-of-one-file');
    const [told] = await daemon.json<any[]>('/torrents');
    expect([told.state, told.error, told.pieces_done]).toEqual(['seeding', null, 3]);
  });

  test('a private torrent says so and offers no magnet link', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-private', PIECE, { private: true, trackers: [[TRACKER]] });
    expect((await detailOf(daemon, id)).private).toBe(true);
    const pane = await open(app, 'mock-private');
    await expect(fact(pane, 'Privacy')).toHaveText('Private torrent');
    await expect(fact(pane, 'Info-hash')).toHaveText(id);
    await expect(fact(pane, 'Magnet link')).toHaveCount(0);
    await expect(pane.getByText('magnet', { exact: false })).toHaveCount(0);
    await expect(pane.getByRole('button', { name: /Copy/ })).toHaveCount(0);
    // The torrent file is its owner's to save all the same.
    await expect(fact(pane, 'Torrent file').getByRole('link')).toBeVisible();
    await look(app, 'private', section(pane, 'About'));
  });

  test('the magnet link of a public torrent is copied with its trackers, or shown where there is no clipboard', async ({ app, daemon, context }) => {
    const id = await daemon.seed('mock-magnet', PIECE, { trackers: [[TRACKER], [TRACKER_UDP]] });
    const link = `magnet:?xt=urn:btih:${id}&dn=mock-magnet&tr=${encodeURIComponent(TRACKER)}&tr=${encodeURIComponent(TRACKER_UDP)}`;
    await context.grantPermissions(['clipboard-read', 'clipboard-write']);
    const pane = await open(app, 'mock-magnet');
    await expect(section(pane, 'Trackers').locator('ol.trackers > li')).toHaveCount(2);
    await fact(pane, 'Magnet link').getByRole('button').click();
    await expect(fact(pane, 'Magnet link').getByRole('button')).toHaveText('Copied');
    expect(await app.evaluate(() => navigator.clipboard.readText())).toBe(link);
    await expect(fact(pane, 'Magnet link').getByRole('button')).toHaveText('Copy with the current trackers');
    // The daemon takes the link for the same torrent.
    const again = await daemon.request('POST', '/torrents/magnet', { uri: link });
    expect([again.status, ((await again.json()) as { error: string }).error]).toEqual([409, 'this torrent has already been added']);

    // A clipboard that refuses: the link is shown, to be copied by hand.
    await app.evaluate(() => {
      navigator.clipboard.writeText = () => Promise.reject(new Error('no clipboard'));
    });
    await fact(pane, 'Magnet link').getByRole('button').click();
    await expect(pane.getByLabel('Magnet link')).toHaveValue(link);
    await pane.getByLabel('Magnet link').focus();
    expect(await pane.getByLabel('Magnet link').evaluate((field: HTMLInputElement) => field.selectionEnd! - field.selectionStart!)).toBe(link.length);
    await look(app, 'magnet-shown', section(pane, 'About'));
  });

  test('the torrent file is saved under the name of the torrent, with the trackers as they are now', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-file', PIECE, { trackers: [[TRACKER]] });
    const pane = await open(app, 'mock-file');
    const [download] = await Promise.all([app.waitForEvent('download'), fact(pane, 'Torrent file').getByRole('link').click()]);
    await expect(fact(pane, 'Torrent file').getByRole('link')).toHaveAttribute('download', 'mock-file.torrent');
    expect.soft(download.suggestedFilename(), 'the name the file is saved under').toBe('mock-file.torrent');
    const saved = readFileSync(await download.path());
    const served = Buffer.from(await (await daemon.request('GET', `/torrents/${id}/file`)).arrayBuffer());
    expect(saved.equals(served)).toBe(true);
    expect(saved.toString('latin1')).toContain(`8:announce${TRACKER.length}:${TRACKER}`);
    expect(saved.toString('latin1')).toContain('4:name9:mock-file');
  });
});

test.describe('the states of a torrent', () => {
  test('downloading, paused and resumed by the button of the pane', async ({ app, daemon }) => {
    const id = await daemon.add(announced('mock-down'));
    const pane = await open(app, 'mock-down');
    const status = pane.locator('.status');
    const main = pane.locator('.hero .buttons button').first();
    await expect(status).toHaveText('Downloading');
    await expect(status).toHaveClass(/downloading/);
    await expect(pane.locator('.dial .reading')).toHaveText('0.0%');
    await expect(fact(pane, 'Pieces')).toHaveText(/^0 \/ 1\s×\s16\.0 KiB$/);
    await expect(figure(pane, 'Ratio')).toHaveText('—');
    await expect(pane.getByRole('img', { name: /^Piece map/ })).toHaveAttribute('aria-label', /^Piece map: 0 of 1 pieces are there, 0 on their way/);
    await expect(section(pane, 'Peers').locator('p.more')).toHaveText('No peer is connected at the moment.');
    await expect(section(pane, 'Files').locator('.meter').first()).toHaveAttribute('title', '0 B of 5 B');
    await look(app, 'downloading');

    await expect(main).toHaveText('Pause');
    await main.click();
    await expect(status).toHaveText('Paused');
    await expect(status).toHaveClass(/paused/);
    expect((await detailOf(daemon, id)).state).toBe('paused');
    await expect(main).toHaveText('Resume');
    // A stopped torrent has nobody to call on and nothing to announce.
    await expect(section(pane, 'Peers').locator('p.more')).toHaveText('A paused torrent has no connections.');
    await expect(section(pane, 'Peers').locator('form')).toHaveCount(0);
    await expect(section(pane, 'Trackers').getByRole('button', { name: 'Announce now' })).toHaveCount(0);
    await expect(section(pane, 'Trackers').locator('.note')).toHaveText('Not in use while the torrent is stopped');
    await look(app, 'paused');
    await look(app, 'paused-trackers', section(pane, 'Peers'));

    await main.click();
    await expect(status).toHaveText('Downloading');
    expect((await detailOf(daemon, id)).state).toBe('downloading');
    await expect(section(pane, 'Peers').locator('form')).toBeVisible();
  });

  test('a torrent that cannot be written says what went wrong and is tried again', async ({ app, daemon }) => {
    // A directory lies where the file of the torrent belongs.
    mkdirSync(join(daemon.downloads, 'mock-error'), { recursive: true });
    const id = await daemon.add(single('mock-error'));
    await daemon.until(id, (torrent) => torrent.state === 'error');
    const pane = await open(app, 'mock-error');
    const main = pane.locator('.hero .buttons button').first();
    await expect(pane.locator('.status')).toHaveText('Error');
    await expect(pane.locator('.status')).toHaveClass(/error/);
    await expect(pane.locator('.error-text')).toHaveText(/a directory lies where a file belongs/i);
    await expect(main).toHaveText('Try again');
    await look(app, 'error');
    // The three buttons stay within the column of the pane, as everything below them does.
    const [buttons, column] = [(await pane.locator('.hero .buttons').boundingBox())!, (await pane.locator('dl.figures').boundingBox())!];
    expect.soft(buttons.x + buttons.width, 'the right edge of the buttons, against that of the figures below').toBeLessThanOrEqual(column.x + column.width + 0.5);
    expect.soft(buttons.x, 'the left edge of the buttons, against that of the figures below').toBeGreaterThanOrEqual(column.x - 0.5);
    // Tried again in vain, then with the way cleared.
    const [vain] = await Promise.all([app.waitForResponse((answer) => answer.url().endsWith(`/torrents/${id}/resume`)), main.click()]);
    expect(vain.status()).toBe(204);
    await daemon.until(id, (torrent) => torrent.state === 'error');
    await expect(pane.locator('.status')).toHaveText('Error');
    rmSync(join(daemon.downloads, 'mock-error'), { recursive: true });
    await main.click();
    await expect(pane.locator('.status')).toHaveText('Downloading');
    await expect(pane.locator('.error-text')).toHaveCount(0);
    expect((await detailOf(daemon, id)).state).toBe('downloading');
  });

  test('a magnet link without its metadata says that its files are not known yet', async ({ app, daemon }) => {
    const answer = await daemon.request('POST', '/torrents/magnet', { uri: MAGNET });
    const { id } = (await answer.json()) as { id: string };
    const pane = await open(app, 'mock-link', false);
    await expect(pane.locator('.status')).toHaveText('Fetching metadata');
    await expect(pane.locator('.status')).toHaveClass(/metadata/);
    await expect(pane.locator('.dial .reading')).toHaveText('0.0%');
    await expect(pane.getByRole('button', { name: 'Re-check' })).toBeDisabled();
    await expect(pane.locator('.hero .buttons button').first()).toHaveText('Pause');
    await expect(fact(pane, 'Info-hash')).toHaveText(id);
    await expect(fact(pane, 'Privacy')).toHaveText('Public torrent');
    await expect(pane.getByRole('img', { name: /^Piece map/ })).toHaveCount(0);
    await expect(section(pane, 'Trackers').locator('p.more')).toHaveText('This torrent has no tracker.');
    await look(app, 'metadata');
    await look(app, 'metadata-files', section(pane, 'Options'));
    // What is not known is not given as a figure, and there are no files to choose or filter.
    await expect.soft(fact(pane, 'Size'), 'the size of a torrent that is not known yet').not.toHaveText('0 B');
    await expect.soft(fact(pane, 'Pieces'), 'the pieces of a torrent that is not known yet').not.toHaveText(/^0 \/ 0/);
    await expect.soft(section(pane, 'Files').locator('p.more'), 'the note under the files of a magnet link').not.toHaveText('No file matches.');
    // What is offered can be had: a torrent file only once there is one.
    const file = await daemon.request('GET', `/torrents/${id}/file`);
    if (!file.ok) await expect.soft(fact(pane, 'Torrent file'), `the offer of a torrent file the daemon answers ${file.status} for`).toHaveCount(0);
    // It can be stopped and removed like any other.
    await pane.locator('.hero .buttons button').first().click();
    await expect(pane.locator('.status')).toHaveText('Paused');
    expect((await detailOf(daemon, id)).state).toBe('paused');
    await expect(pane.getByRole('button', { name: 'Re-check' })).toBeDisabled();
  });

  test('a torrent that waits its turn is shown as queued', async ({ app, daemon }) => {
    const { alternative_active, effective_limit_down, effective_limit_up, time_zone, ...limits } = await daemon.json('/settings');
    void [alternative_active, effective_limit_down, effective_limit_up, time_zone];
    try {
      expect((await daemon.request('PUT', '/settings', { ...limits, max_downloads: 1 })).status).toBe(204);
      await daemon.add(single('mock-running'));
      const waiting = await daemon.add(single('mock-waiting'));
      await daemon.until(waiting, (torrent) => torrent.state === 'queued');
      const pane = await open(app, 'mock-waiting');
      await expect(pane.locator('.status')).toHaveText('Queued');
      await expect(pane.locator('.hero .buttons button').first()).toHaveText('Pause');
      await look(app, 'queued');
      await rowOf(app, 'mock-running').locator('.open').click();
      await expect(pane.locator('.status')).toHaveText('Downloading');
    } finally {
      await daemon.request('PUT', '/settings', limits);
    }
  });

  test('a check of the data shows its progress and ends where it began', async ({ app, daemon }) => {
    test.setTimeout(120_000);
    // Data enough for the check to take a moment.
    const size = 384 * 1024 * 1024;
    const block = Buffer.alloc(1024 * 1024);
    for (let at = 0; at < block.length; at += 1) block[at] = (at * 31) % 251;
    const path = join(daemon.downloads, 'mock-large.bin');
    writeFileSync(path, Buffer.concat(Array.from({ length: size / block.length }, () => block)));
    const made = await daemon.request('POST', '/creations', { path, add: true, piece_length: PIECE });
    expect(made.status).toBeLessThan(300);
    let id = '';
    await expect
      .poll(
        async () => {
          const one = (await daemon.json<any[]>('/creations')).at(-1);
          id = one?.torrent ?? '';
          return one?.stage === 'done' && one.added;
        },
        { timeout: 60_000 },
      )
      .toBe(true);
    try {
      await daemon.until(id, (torrent) => torrent.state === 'seeding', 60);
      const pane = await open(app, 'mock-large.bin');
      await expect(pane.locator('.status')).toHaveText('Seeding');
      const [asked] = await Promise.all([
        app.waitForResponse((answer) => answer.url().endsWith(`/torrents/${id}/recheck`)),
        pane.getByRole('button', { name: 'Re-check' }).click(),
      ]);
      expect(asked.status()).toBe(204);
      await expect(toast(app, 'Checking the data')).toBeVisible();
      await expect(pane.locator('.status')).toHaveText('Checking');
      await expect(pane.locator('.status')).toHaveClass(/checking/);
      // The dial counts the pieces checked, not those there.
      await expect(pane.locator('.dial .reading')).not.toHaveText('100%');
      await expect(pane.locator('.status')).toHaveText('Seeding', { timeout: 60_000 });
      await expect(pane.locator('.dial .reading')).toHaveText('100%');
      expect((await detailOf(daemon, id)).state).toBe('seeding');
    } finally {
      await daemon.request('DELETE', `/torrents/${id}?delete_data=true`);
      rmSync(path, { force: true });
    }
  });
});

test.describe('the actions of the pane', () => {
  test('a check is asked for at once, or for when a paused torrent is resumed', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-check', { 'one.bin': PIECE });
    const pane = await open(app, 'mock-check');
    await expect(pane.getByRole('button', { name: 'Re-check' })).toHaveAttribute('title', 'Verify every piece on disk again');
    const [asked] = await Promise.all([
      app.waitForResponse((answer) => answer.url().endsWith(`/torrents/${id}/recheck`) && answer.request().method() === 'POST'),
      pane.getByRole('button', { name: 'Re-check' }).click(),
    ]);
    expect(asked.status()).toBe(204);
    await expect(toast(app, 'Checking the data')).toBeVisible();
    await daemon.until(id, (torrent) => torrent.state === 'seeding');
    await expect(pane.locator('.status')).toHaveText('Seeding');

    // Data that went missing is found missing.
    rmSync(join(daemon.downloads, 'mock-check', 'one.bin'));
    await pane.getByRole('button', { name: 'Re-check' }).click();
    await expect(pane.locator('.status')).not.toHaveText('Seeding');
    await expect(pane.locator('.dial .reading')).toHaveText('0.0%');
    expect((await daemon.until(id, (torrent) => torrent.state !== 'checking')).pieces_done).toBe(0);
    await expect(pane.getByRole('img', { name: /^Piece map/ })).toHaveAttribute('aria-label', /^Piece map: 0 of 1 pieces are there/);

    await pane.locator('.hero .buttons button').first().click();
    await expect(pane.locator('.status')).toHaveText('Paused');
    await pane.getByRole('button', { name: 'Re-check' }).click();
    await expect(toast(app, 'The data will be checked when the torrent is resumed')).toBeVisible();
    await look(app, 'recheck-said');
  });

  test('the trackers are asked for peers at once', async ({ app, daemon }) => {
    const id = await daemon.add(announced('mock-announce'));
    const pane = await open(app, 'mock-announce');
    const now = section(pane, 'Trackers').getByRole('button', { name: 'Announce now' });
    await expect(now).toHaveAttribute('title', 'Trackers contacted within the last minute are left alone');
    const [asked] = await Promise.all([
      app.waitForResponse((answer) => answer.url().endsWith(`/torrents/${id}/announce`) && answer.request().method() === 'POST'),
      now.click(),
    ]);
    expect(asked.status()).toBe(204);
    await expect(toast(app, 'Asked the trackers for peers')).toBeVisible();
  });

  test('removing opens the dialog for it, by the button and by the Delete key', async ({ app, daemon }) => {
    const id = await daemon.add(single('mock-remove'));
    const pane = await open(app, 'mock-remove');
    const dialog = app.locator('dialog[open]');
    await pane.locator('.hero').getByRole('button', { name: 'Remove' }).click();
    await expect(dialog.locator('h2')).toHaveText('Remove this torrent?');
    await expect(dialog.locator('.name')).toHaveText('mock-remove');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await expect(dialog).toHaveCount(0);
    await expect(pane).toBeVisible();
    expect((await daemon.json<any[]>('/torrents')).map((torrent) => torrent.id)).toContain(id);

    // The Delete key is about the torrent the pane shows.
    await pane.locator('h2').click();
    await app.keyboard.press('Delete');
    await expect(dialog.locator('.name')).toHaveText('mock-remove');
    await dialog.getByRole('button', { name: 'Remove', exact: true }).click();
    await expect(dialog).toHaveCount(0);
    // The pane goes with its torrent.
    await expect(pane).toHaveCount(0);
    await expect(rowOf(app, 'mock-remove')).toHaveCount(0);
    expect((await daemon.json<any[]>('/torrents')).map((torrent) => torrent.id)).not.toContain(id);
  });
});

test.describe('moving the data', () => {
  test('the data is moved to a directory chosen in the browser', async ({ app, daemon }) => {
    mkdirSync(join(daemon.elsewhere, 'mock-shelf', 'mock-inner'), { recursive: true });
    const id = await daemon.seed('mock-move', { 'a/one.bin': PIECE, 'two.bin': 100 });
    const pane = await open(app, 'mock-move');
    const saved = fact(pane, 'Saved in');
    await saved.getByRole('button', { name: 'Move…' }).click();
    const field = pane.getByLabel('Directory to move the data to');
    await expect(field).toBeFocused();
    await expect(field).toHaveValue(daemon.downloads);
    // Where it is already is nowhere to move it to.
    await expect(saved.getByRole('button', { name: 'Move', exact: true })).toBeDisabled();
    await expect(saved.locator('datalist option')).toHaveCount(2);
    await look(app, 'move-form', saved);

    await saved.getByRole('button', { name: 'Browse…' }).click();
    const picker = saved.locator('.picker');
    await expect(picker.locator('.where')).toHaveText(daemon.downloads);
    await expect(picker.locator('.places .chip')).toHaveText([daemon.downloads, daemon.elsewhere]);
    await expect(picker.getByRole('button', { name: 'mock-move', exact: true })).toBeVisible();
    await look(app, 'move-browser', saved);
    // The other location, into a directory of it, and up again.
    await picker.locator('.places .chip').nth(1).click();
    await expect(picker.locator('.where')).toHaveText(daemon.elsewhere);
    await picker.getByRole('button', { name: 'mock-shelf', exact: true }).click();
    await expect(picker.locator('.where')).toHaveText(join(daemon.elsewhere, 'mock-shelf'));
    await picker.getByRole('button', { name: 'mock-inner', exact: true }).click();
    await expect(picker.locator('.where')).toHaveText(join(daemon.elsewhere, 'mock-shelf', 'mock-inner'));
    await expect(picker.locator('li.note')).toHaveText('No directories in here.');
    await look(app, 'move-browser-deep', saved);
    await picker.getByRole('button', { name: 'Up one level' }).click();
    await picker.getByRole('button', { name: 'Up one level' }).click();
    await expect(picker.locator('.where')).toHaveText(daemon.elsewhere);
    await picker.getByRole('button', { name: 'Use this directory' }).click();
    await expect(picker.locator('.panel')).toHaveCount(0);
    await expect(field).toHaveValue(daemon.elsewhere);

    await saved.getByRole('button', { name: 'Move', exact: true }).click();
    await expect(toast(app, 'Moved the data')).toBeVisible();
    await expect(saved.locator('.mono')).toHaveText(daemon.elsewhere);
    expect((await detailOf(daemon, id)).download_dir).toBe(daemon.elsewhere);
    for (const file of ['a/one.bin', 'two.bin']) {
      expect(existsSync(join(daemon.elsewhere, 'mock-move', file)), `${file} at the new place`).toBe(true);
      expect(existsSync(join(daemon.downloads, 'mock-move', file)), `${file} at the old place`).toBe(false);
    }
    // It seeds from there.
    await daemon.until(id, (torrent) => torrent.state === 'seeding');
    await expect(pane.locator('.status')).toHaveText('Seeding');
  });

  test('a directory the daemon may not save to is refused, and the data stays', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-stay', PIECE);
    const pane = await open(app, 'mock-stay');
    const saved = fact(pane, 'Saved in');
    for (const [typed, refusal] of [
      ['/nonexistent-mock', 'the directory is outside the locations this daemon may save to'],
      ['mock/relative', 'the directory must be an absolute path without `..`'],
    ]) {
      await saved.getByRole('button', { name: 'Move…' }).click();
      await pane.getByLabel('Directory to move the data to').fill(typed);
      await pane.getByLabel('Directory to move the data to').press('Enter');
      await expect(toast(app, refusal)).toBeVisible();
      await expect(toast(app, refusal)).toHaveClass(/error/);
      if (typed.startsWith('/')) await look(app, 'move-refused', saved);
      // What was typed stays, to be put right; giving it up shows where the data is.
      await expect(pane.getByLabel('Directory to move the data to')).toHaveValue(typed);
      await saved.getByRole('button', { name: 'Cancel' }).click();
      await expect(saved.locator('.mono')).toHaveText(daemon.downloads);
      expect((await detailOf(daemon, id)).download_dir).toBe(daemon.downloads);
    }
    expect(existsSync(join(daemon.downloads, 'mock-stay'))).toBe(true);

    // The browser does not leave the locations either: at their top there is no way up.
    await saved.getByRole('button', { name: 'Move…' }).click();
    await saved.getByRole('button', { name: 'Browse…' }).click();
    await expect(saved.locator('.picker .where')).toHaveText(daemon.downloads);
    await expect(saved.getByRole('button', { name: 'Up one level' })).toHaveCount(0);
    await saved.getByRole('button', { name: 'Close the browser' }).click();
    await expect(saved.locator('.picker .panel')).toHaveCount(0);
    await saved.getByRole('button', { name: 'Cancel' }).click();
    await expect(pane.getByLabel('Directory to move the data to')).toHaveCount(0);
    await expect(saved.locator('.mono')).toHaveText(daemon.downloads);
  });
});

test.describe('the files', () => {
  const TREE = { 'a/one.bin': PIECE, 'a/deep/two.bin': 2 * PIECE, 'b/three.bin': 100, 'top.bin': 50 };

  test('the files are shown as a tree of folders with their sizes, which fold', async ({ app, daemon }) => {
    await daemon.seed('mock-tree', TREE);
    const pane = await open(app, 'mock-tree');
    const files = section(pane, 'Files');
    await expect(files.locator('h3 .mono')).toHaveText('4');
    await expect(files.locator('ul.files > li.folder')).toHaveCount(3);
    await expect(files.locator('ul.files > li:not(.folder)')).toHaveCount(4);
    // Fewer than a dozen files need no filter.
    await expect(files.getByLabel('Filter the files of this torrent')).toHaveCount(0);
    await expect(folderRow(pane, 'a').locator('.folder-head > .mono')).toHaveText('2 · 48.0 KiB');
    await expect(folderRow(pane, 'a/deep').locator('.folder-head > .mono')).toHaveText('1 · 32.0 KiB');
    await expect(folderRow(pane, 'a/deep').locator('.fold')).toHaveText('deep/');
    await expect(folderRow(pane, 'b').locator('.folder-head > .mono')).toHaveText('1 · 100 B');
    await expect(fileRow(pane, 'one.bin').locator('label > .mono')).toHaveText('16.0 KiB');
    await expect(fileRow(pane, 'top.bin').locator('label > .mono')).toHaveText('50 B');
    await expect(fileRow(pane, 'top.bin').locator('.meter')).toHaveAttribute('title', '50 B of 50 B');
    await expect(folderRow(pane, 'a').locator('.meter')).toHaveAttribute('title', '48.0 KiB of 48.0 KiB');
    // What lies deeper stands further in.
    const left = async (row: Locator) => (await row.locator('input[type=checkbox]').boundingBox())!.x;
    // The pane slides in: positions read one after another agree once it rests.
    await expect(async () => {
      expect(await left(folderRow(pane, 'a/deep'))).toBeGreaterThan(await left(folderRow(pane, 'a')));
      expect(await left(fileRow(pane, 'two.bin'))).toBeGreaterThan(await left(folderRow(pane, 'a/deep')));
      expect(await left(fileRow(pane, 'top.bin'))).toBeCloseTo(await left(folderRow(pane, 'a')), 0);
    }).toPass({ timeout: 5_000 });
    await look(app, 'files-tree', files);

    await folderRow(pane, 'a/deep').locator('.fold').click();
    await expect(folderRow(pane, 'a/deep').locator('.fold')).toHaveAttribute('aria-expanded', 'false');
    await expect(fileRow(pane, 'two.bin')).toHaveCount(0);
    await expect(fileRow(pane, 'one.bin')).toHaveCount(1);
    await folderRow(pane, 'a').locator('.fold').click();
    await expect(files.locator('ul.files > li')).toHaveText([/^\s*a\//, /^\s*b\//, /three\.bin/, /top\.bin/]);
    await look(app, 'files-folded', files);
    await folderRow(pane, 'a').locator('.fold').click();
    // The folder below is as it was left.
    await expect(folderRow(pane, 'a/deep').locator('.fold')).toHaveAttribute('aria-expanded', 'false');
    await expect(fileRow(pane, 'one.bin')).toHaveCount(1);
  });

  test('files and whole folders are skipped and wanted again', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-choose', TREE);
    const pane = await open(app, 'mock-choose');
    const files = section(pane, 'Files');
    const all = { 'a/one.bin': true, 'a/deep/two.bin': true, 'b/three.bin': true, 'top.bin': true };

    await fileRow(pane, 'top.bin').getByRole('checkbox').uncheck();
    await expect.poll(() => wantedOf(daemon, id)).toEqual({ ...all, 'top.bin': false });
    await expect(files.locator('h3 .mono')).toHaveText('3 of 4');
    await expect(fileRow(pane, 'top.bin')).toHaveClass(/skipped/);
    // A file that is skipped has no turn to take.
    await expect(fileRow(pane, 'top.bin').locator('button.first:not(.rename-btn)')).toBeDisabled();
    await expect(fileRow(pane, 'top.bin').locator('button.first:not(.rename-btn)')).toBeHidden();

    // One file of a folder: the folder is neither in nor out.
    await fileRow(pane, 'one.bin').getByRole('checkbox').uncheck();
    await expect.poll(() => wantedOf(daemon, id)).toEqual({ ...all, 'top.bin': false, 'a/one.bin': false });
    const folder = folderRow(pane, 'a').getByRole('checkbox');
    await expect.poll(() => folder.evaluate((box: HTMLInputElement) => [box.checked, box.indeterminate])).toEqual([false, true]);
    await look(app, 'files-skipped', files);
    // A click on it takes the whole folder, the next gives it up.
    await folder.click();
    await expect.poll(() => wantedOf(daemon, id)).toEqual({ ...all, 'top.bin': false });
    await expect.poll(() => folder.evaluate((box: HTMLInputElement) => [box.checked, box.indeterminate])).toEqual([true, false]);
    await folder.click();
    await expect.poll(() => wantedOf(daemon, id)).toEqual({ 'a/one.bin': false, 'a/deep/two.bin': false, 'b/three.bin': true, 'top.bin': false });
    await expect(folderRow(pane, 'a')).toHaveClass(/skipped/);
    await expect(folderRow(pane, 'a/deep')).toHaveClass(/skipped/);
    await expect(files.locator('h3 .mono')).toHaveText('1 of 4');
    await expect(folderRow(pane, 'a').locator('button.first:not(.rename-btn)')).toBeDisabled();

    await files.getByRole('button', { name: 'None' }).click();
    await expect.poll(() => wantedOf(daemon, id)).toEqual({ 'a/one.bin': false, 'a/deep/two.bin': false, 'b/three.bin': false, 'top.bin': false });
    await expect(files.locator('h3 .mono')).toHaveText('0 of 4');
    await expect(files.getByRole('button', { name: 'None' })).toBeDisabled();
    await look(app, 'files-none', files);
    await files.getByRole('button', { name: 'All' }).click();
    await expect.poll(() => wantedOf(daemon, id)).toEqual(all);
    await expect(files.locator('h3 .mono')).toHaveText('4');
    await expect(files.getByRole('button', { name: 'All' })).toBeDisabled();
    // What the pane shows after the daemon was asked anew is the same.
    await expect(files.locator('ul.files > li.skipped')).toHaveCount(0);
  });

  test('a file or a folder is downloaded first, last or in the usual order', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-turns', TREE);
    const pane = await open(app, 'mock-turns');
    const usual = { 'a/one.bin': 'normal', 'a/deep/two.bin': 'normal', 'b/three.bin': 'normal', 'top.bin': 'normal' };
    const top = fileRow(pane, 'top.bin').getByRole('button', { name: /^top\.bin: / });

    await expect(top).toHaveAccessibleName('top.bin: in the usual order');
    await expect(top).toHaveAttribute('title', 'Download this file first');
    await top.click();
    await expect.poll(() => turnsOf(daemon, id)).toEqual({ ...usual, 'top.bin': 'first' });
    await expect(top).toHaveAccessibleName('top.bin: downloaded first');
    await expect(top).toHaveClass(/\bon\b/);
    await top.click();
    await expect.poll(() => turnsOf(daemon, id)).toEqual({ ...usual, 'top.bin': 'last' });
    await expect(top).toHaveAccessibleName('top.bin: downloaded last');
    await expect(top).toHaveClass(/\blast\b/);

    // A folder: every file below it.
    const folder = folderRow(pane, 'a').getByRole('button', { name: /^The folder a: / });
    await expect(folder).toHaveAccessibleName('The folder a: in the usual order');
    await folder.click();
    await expect.poll(() => turnsOf(daemon, id)).toEqual({ ...usual, 'top.bin': 'last', 'a/one.bin': 'first', 'a/deep/two.bin': 'first' });
    await expect(folder).toHaveAccessibleName('The folder a: downloaded first');
    await expect(folderRow(pane, 'a/deep').getByRole('button', { name: /^The folder a\/deep: / })).toHaveAccessibleName('The folder a/deep: downloaded first');
    await expect(fileRow(pane, 'one.bin').getByRole('button', { name: /^a\/one\.bin: / })).toHaveAccessibleName('a/one.bin: downloaded first');
    await look(app, 'files-turns', section(pane, 'Files'));
    await folder.click();
    await expect.poll(() => turnsOf(daemon, id)).toEqual({ ...usual, 'top.bin': 'last', 'a/one.bin': 'last', 'a/deep/two.bin': 'last' });
    await expect(folder).toHaveAccessibleName('The folder a: downloaded last');
    await folder.click();
    await top.click();
    await expect.poll(() => turnsOf(daemon, id)).toEqual(usual);
    await expect(top).toHaveAccessibleName('top.bin: in the usual order');
    // The turn of a file is lost with the wish for it.
    await top.click();
    await expect.poll(() => turnsOf(daemon, id)).toEqual({ ...usual, 'top.bin': 'first' });
    await fileRow(pane, 'top.bin').getByRole('checkbox').uncheck();
    await expect.poll(() => turnsOf(daemon, id)).toEqual(usual);
  });

  test('a file is given another path, and what cannot be one is refused', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-rename', { 'a/one.bin': PIECE, 'a/two.bin': 100, 'top.bin': 50 });
    const pane = await open(app, 'mock-rename');
    const files = section(pane, 'Files');
    const here = (path: string) => existsSync(join(daemon.downloads, path));

    await files.getByRole('button', { name: 'Rename top.bin', exact: true }).click();
    const field = files.getByLabel('The new path of the file');
    await expect(field).toHaveValue('mock-rename/top.bin');
    // The field is where the typing goes, without a click on it first.
    await expect.soft(field, 'the field for the new path, opened by a click of the mouse').toBeFocused({ timeout: 2000 });
    // And wide enough to read the path in.
    expect.soft((await field.boundingBox())!.width, 'the width of the field for the new path').toBeGreaterThan(120);
    await look(app, 'rename-form', files);
    await field.fill('mock-rename/kept/first.bin');
    await field.press('Enter');
    await expect(toast(app, 'Renamed')).toBeVisible();
    await expect(field).toHaveCount(0);
    await expect(fileRow(pane, 'first.bin')).toHaveCount(1);
    await expect(folderRow(pane, 'kept')).toHaveCount(1);
    expect(await pathsOf(daemon, id)).toEqual(['mock-rename/a/one.bin', 'mock-rename/a/two.bin', 'mock-rename/kept/first.bin']);
    expect([here('mock-rename/kept/first.bin'), here('mock-rename/top.bin')]).toEqual([true, false]);

    // The place of another file, and a place outside: refused, and the field stays as typed.
    await files.getByRole('button', { name: 'Rename a/one.bin', exact: true }).click();
    for (const [typed, refusal] of [
      ['mock-rename/a/two.bin', 'mock-rename/a/two.bin would be the place of more than one file'],
      ['../outside', '../outside cannot be the path of a file'],
      ['/tmp/mock-outside', 'cannot be the path of a file'],
    ]) {
      await field.fill(typed);
      await field.press('Enter');
      await expect(toast(app, refusal)).toBeVisible();
      await expect(field).toHaveValue(typed);
      if (typed.startsWith('..')) await look(app, 'rename-refused', files);
    }
    expect(await pathsOf(daemon, id)).toEqual(['mock-rename/a/one.bin', 'mock-rename/a/two.bin', 'mock-rename/kept/first.bin']);
    expect(existsSync('/tmp/mock-outside')).toBe(false);
    // Nothing typed is nothing to rename to; Escape gives up the form and leaves the pane open.
    await field.fill('  ');
    await expect(files.getByRole('button', { name: 'Rename', exact: true })).toBeDisabled();
    await field.press('Escape');
    await expect(field).toHaveCount(0);
    await expect(pane).toBeVisible();
    await files.getByRole('button', { name: 'Rename a/one.bin', exact: true }).click();
    await files.getByRole('button', { name: 'Cancel' }).click();
    await expect(field).toHaveCount(0);
    // The data is still whole where it is.
    await daemon.request('POST', `/torrents/${id}/recheck`);
    expect((await daemon.until(id, (torrent) => torrent.state === 'seeding')).left).toBe(0);
  });

  test('a folder is given another name, with everything in it', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-folders', { 'a/one.bin': PIECE, 'a/deep/two.bin': 100, 'top.bin': 50 });
    const pane = await open(app, 'mock-folders');
    const files = section(pane, 'Files');
    await files.getByRole('button', { name: 'Rename the folder a', exact: true }).click();
    const field = files.getByLabel('The new path of the folder');
    await expect(field).toBeVisible();
    // Whatever the field names the folder by, its last part is what changes.
    const from = await field.inputValue();
    expect(from).toMatch(/(^|\/)a$/);
    expect.soft((await field.boundingBox())!.width, 'the width of the field for the new path').toBeGreaterThan(120);
    await look(app, 'rename-folder-form', files);
    await field.fill(from.replace(/a$/, 'renamed'));
    await field.press('Enter');
    // Whatever is answered is said at the foot of the window.
    await expect(app.locator('.toast')).not.toHaveCount(0);
    expect(await app.locator('.toast').last().textContent()).toBe('Renamed');
    await expect(field).toHaveCount(0);
    await expect(folderRow(pane, 'renamed')).toHaveCount(1);
    await expect(folderRow(pane, 'renamed/deep')).toHaveCount(1);
    expect(await pathsOf(daemon, id)).toEqual(['mock-folders/renamed/deep/two.bin', 'mock-folders/renamed/one.bin', 'mock-folders/top.bin']);
    expect(existsSync(join(daemon.downloads, 'mock-folders/renamed/deep/two.bin'))).toBe(true);
    expect(existsSync(join(daemon.downloads, 'mock-folders/a'))).toBe(false);
  });

  test('the file of a single-file torrent goes into a folder, which is renamed in turn', async ({ app, daemon }) => {
    const id = await daemon.add(single('mock-hello'));
    const pane = await open(app, 'mock-hello');
    const files = section(pane, 'Files');
    await files.getByRole('button', { name: 'Rename mock-hello', exact: true }).click();
    const field = files.locator('.rename input');
    await expect(field).toHaveValue('mock-hello');
    await field.fill('kept/greeting.txt');
    await field.press('Enter');
    await expect(fileRow(pane, 'greeting.txt')).toHaveCount(1);
    await expect(folderRow(pane, 'kept')).toHaveCount(1);
    expect(await pathsOf(daemon, id)).toEqual(['kept/greeting.txt']);
    await files.getByRole('button', { name: 'Rename the folder kept', exact: true }).click();
    await expect(files.getByLabel('The new path of the folder')).toHaveValue('kept');
    await field.fill('../outside');
    await field.press('Enter');
    await expect(toast(app, 'cannot be the path of a file')).toBeVisible();
    await expect(field).toHaveValue('../outside');
    await field.fill('other');
    await field.press('Enter');
    await expect(folderRow(pane, 'other')).toHaveCount(1);
    expect(await pathsOf(daemon, id)).toEqual(['other/greeting.txt']);
  });

  test('a torrent of very many files is shown in parts, folded, and searched', async ({ app, daemon }) => {
    test.setTimeout(120_000);
    const many: Record<string, number> = {};
    for (let at = 0; at < 305; at += 1) many[`file-${String(at).padStart(3, '0')}.bin`] = 64;
    for (let at = 0; at < 10; at += 1) many[`archive/part-${String(at).padStart(2, '0')}.bin`] = 64;
    const id = await daemon.seed('mock-many', many);
    const pane = await open(app, 'mock-many');
    const files = section(pane, 'Files');
    const rows = files.locator('ul.files > li');
    await expect(files.locator('h3 .mono')).toHaveText('315');
    // A long list starts with its folders closed, and with its first rows only.
    await expect(folderRow(pane, 'archive').locator('.fold')).toHaveAttribute('aria-expanded', 'false');
    await expect(rows).toHaveCount(300);
    await expect(files.locator('p.more')).toHaveText(/^and 6 more rows\s+Show more$/);
    await look(app, 'files-many', files);
    await files.locator('p.more').scrollIntoViewIfNeeded();
    await look(app, 'files-many-end', files.locator('p.more'));
    await files.getByRole('button', { name: 'Show more' }).click();
    await expect(rows).toHaveCount(306);
    await expect(files.getByRole('button', { name: 'Show more' })).toHaveCount(0);
    await folderRow(pane, 'archive').locator('.fold').click();
    await expect(rows).toHaveCount(316);

    // The filter finds files wherever they are, and All and None are about those found.
    const filter = files.getByLabel('Filter the files of this torrent');
    await filter.fill('PART-03');
    await expect(rows).toHaveCount(2);
    await expect(fileRow(pane, 'part-03.bin')).toHaveCount(1);
    await expect(folderRow(pane, 'archive').locator('.fold')).toBeDisabled();
    await expect(files.getByRole('button', { name: 'None' })).toHaveAttribute('title', 'Deselect the files shown');
    await look(app, 'files-filtered', files);
    await files.getByRole('button', { name: 'None' }).click();
    await expect.poll(async () => Object.entries(await wantedOf(daemon, id)).filter(([, wanted]) => !wanted).map(([path]) => path)).toEqual(['archive/part-03.bin']);
    await expect(files.locator('h3 .mono')).toHaveText('314 of 315');
    await files.getByRole('button', { name: 'All' }).click();
    await expect.poll(async () => Object.values(await wantedOf(daemon, id)).every(Boolean)).toBe(true);
    await filter.fill('file-30');
    await expect(rows).toHaveCount(5);
    await filter.fill('no such file');
    await expect(rows).toHaveCount(0);
    await expect(files.locator('p.more')).toHaveText('No file matches.');
    await expect(files.getByRole('button', { name: 'All' })).toBeDisabled();
    await look(app, 'files-no-match', files);
    await filter.fill('');
    await expect(rows).toHaveCount(316);
    // A folder of many files is chosen as one.
    await folderRow(pane, 'archive').getByRole('checkbox').uncheck();
    await expect.poll(async () => Object.values(await wantedOf(daemon, id)).filter((wanted) => !wanted).length).toBe(10);
    await expect(files.locator('h3 .mono')).toHaveText('305 of 315');
  });

  test('very long names of the torrent, its folders and its files stay within the pane', async ({ app, daemon }) => {
    const name = `mock-${'long-name-'.repeat(11)}end`;
    const unbroken = `${'a'.repeat(180)}.bin`;
    const folder = `directory-${'b'.repeat(120)}`;
    const worded = `inner file with a long name ${'word '.repeat(20)}end.bin`;
    await daemon.seed(name, { [unbroken]: 100, [`${folder}/${worded}`]: PIECE });
    const pane = await open(app, name);
    const files = section(pane, 'Files');
    await expect(fileRow(pane, unbroken)).toHaveCount(1);
    await expect(folderRow(pane, folder)).toHaveCount(1);
    // Nothing reaches out of the pane, and the controls of each row are in it.
    const within = async (what: Locator) => {
      const [box, outer] = [(await what.boundingBox())!, (await pane.boundingBox())!];
      return box.x >= outer.x && box.x + box.width <= outer.x + outer.width + 0.5;
    };
    expect(await pane.locator('.scroll').evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true);
    expect(await within(pane.locator('h2'))).toBe(true);
    expect(await within(files.getByRole('button', { name: `Rename ${unbroken}`, exact: true }))).toBe(true);
    expect(await within(files.getByRole('button', { name: `Rename the folder ${folder}`, exact: true }))).toBe(true);
    await look(app, 'long-names');
    await look(app, 'long-names-files', files);
    await files.getByRole('button', { name: `Rename ${unbroken}`, exact: true }).click();
    await expect(files.getByLabel('The new path of the file')).toHaveValue(`${name}/${unbroken}`);
    await look(app, 'long-names-rename', files);
  });
});

test.describe('the peers', () => {
  test('a peer is named by hand, and what is no address is refused', async ({ app, daemon }) => {
    const id = await daemon.add(single('mock-peers'));
    const pane = await open(app, 'mock-peers');
    const peers = section(pane, 'Peers');
    const field = peers.getByLabel('Address and port of a peer to call on');
    const add = peers.getByRole('button', { name: 'Add peer' });
    await expect(peers.locator('h3 .mono')).toHaveText('0');
    await expect(peers.locator('p.more')).toHaveText('No peer is connected at the moment.');
    await expect(add).toBeDisabled();
    await look(app, 'peers', peers);

    for (const address of ['192.0.2.7:6881', '[2001:db8::7]:6881', '  198.51.100.9:51413  ']) {
      await field.fill(address);
      const [asked] = await Promise.all([
        app.waitForResponse((answer) => answer.url().endsWith(`/torrents/${id}/peers`) && answer.request().method() === 'POST'),
        add.click(),
      ]);
      expect(asked.request().postDataJSON()).toEqual({ peers: [address.trim()] });
      expect(asked.status()).toBe(204);
      await expect(toast(app, 'Calling on the peer')).toBeVisible();
      // Taken: the field is free for the next.
      await expect(field).toHaveValue('');
    }

    // What is no address and port stays in the field, with the reason said.
    for (const typed of ['nowhere', '192.0.2.7', '192.0.2.7:99999', 'tracker.example.invalid:6881']) {
      await field.fill(typed);
      await field.press('Enter');
      await expect(toast(app, 'a peer is named by its address and port')).toBeVisible();
      await expect(field).toHaveValue(typed);
    }
    await look(app, 'peers-refused', peers);
    // Nobody answers at a documentation address: the list stays empty.
    expect(await daemon.json(`/torrents/${id}/peers`)).toEqual([]);
    await expect(peers.locator('ul.peers')).toHaveCount(0);
  });
});

test.describe('the trackers', () => {
  test('a tracker that cannot be reached says why, in words', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-trackers', PIECE, { trackers: [[TRACKER], [TRACKER_UDP]] });
    const pane = await open(app, 'mock-trackers');
    const trackers = section(pane, 'Trackers');
    const rows = trackers.locator('ol.trackers > li');
    await expect(trackers.locator('h3 .mono')).toHaveText('2');
    await expect(rows).toHaveCount(2);
    await expect(rows.nth(0).locator('.tier')).toHaveText('T1');
    await expect(rows.nth(1).locator('.tier')).toHaveText('T2');
    await expect(rows.nth(0).locator('.address')).toHaveText(TRACKER);
    await expect(rows.nth(1).locator('.address')).toHaveText(TRACKER_UDP);
    // The name does not resolve: said as a sentence, with the time of the next try.
    for (const row of [rows.nth(0), rows.nth(1)]) {
      await expect(row.locator('.note')).toHaveClass(/failed/, { timeout: 20_000 });
      await expect(row.locator('.note')).toHaveText(/^[A-Z][^{}[\]]+ · next in \d+(s|m \d+s)$/);
      await expect(row.locator('.note')).not.toHaveText(/undefined|null|NaN|os error|Error \{/);
    }
    const told = await daemon.json<any[]>(`/torrents/${id}/trackers`);
    expect(told.map((tracker) => [tracker.url, tracker.tier, tracker.state])).toEqual([
      [TRACKER, 0, 'failed'],
      [TRACKER_UDP, 1, 'failed'],
    ]);
    await look(app, 'trackers-failed', trackers);
    // An address this short has room in the pane beside the list: it is there to be read whole.
    expect.soft(await rows.nth(0).locator('.address').evaluate((address) => address.scrollWidth <= address.clientWidth), `${TRACKER} is shown whole`).toBe(true);
    // A person is told that the name was not found, not how the program came to know.
    await expect.soft(rows.nth(0).locator('.note'), 'the reason, for a reader who is no programmer').not.toHaveText(/failed to lookup address information|^HTTP error:/);
    await expect.soft(rows.nth(1).locator('.note'), 'the reason, for a reader who is no programmer').not.toHaveText(/failed to lookup address information|^I\/O error:/);
  });

  test('trackers are added, moved between tiers and removed, and what is no tracker is refused', async ({ app, daemon }) => {
    const id = await daemon.add(announced('mock-tiers'));
    const pane = await open(app, 'mock-tiers');
    const trackers = section(pane, 'Trackers');
    const rows = trackers.locator('ol.trackers > li');
    const field = trackers.getByLabel('Address of a tracker to add');
    const second = 'https://tracker2.example.invalid/announce';
    await expect(rows).toHaveCount(1);
    await expect(trackers.getByRole('button', { name: 'Add', exact: true })).toBeDisabled();
    // The only tracker has nowhere to move to.
    await expect(trackers.getByRole('button', { name: `Move the tracker ${TRACKER} one tier earlier` })).toBeDisabled();
    await expect(trackers.getByRole('button', { name: `Move the tracker ${TRACKER} one tier later` })).toBeDisabled();

    await field.fill(second);
    await field.press('Enter');
    await expect(toast(app, 'Added the tracker')).toBeVisible();
    await expect(field).toHaveValue('');
    await expect(rows).toHaveCount(2);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER], [second]]);
    await field.fill(`  ${TRACKER_UDP}  `);
    await trackers.getByRole('button', { name: 'Add', exact: true }).click();
    await expect(rows).toHaveCount(3);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER], [second], [TRACKER_UDP]]);
    await expect(rows.locator('.tier')).toHaveText(['T1', 'T2', 'T3']);

    // No tracker: refused, and the field stays.
    for (const typed of ['ftp://tracker.example.invalid/announce', 'not an address']) {
      await field.fill(typed);
      await field.press('Enter');
      await expect(toast(app, `not a tracker address this client can use (http, https or udp): ${typed}`)).toBeVisible();
      await expect(field).toHaveValue(typed);
    }
    await look(app, 'trackers-refused', trackers);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER], [second], [TRACKER_UDP]]);
    await field.fill('');

    // Earlier and later.
    await expect(trackers.getByRole('button', { name: `Move the tracker ${TRACKER} one tier earlier` })).toBeDisabled();
    await expect(trackers.getByRole('button', { name: `Move the tracker ${TRACKER_UDP} one tier later` })).toBeDisabled();
    // From a tier of its own a tracker joins the next one that way, and from a shared tier it gets one of its own.
    const tierMarks = rows.locator('.tier');
    await trackers.getByRole('button', { name: `Move the tracker ${TRACKER_UDP} one tier earlier` }).click();
    await expect(toast(app, 'Moved the tracker earlier')).toBeVisible();
    await expect(tierMarks).toHaveText(['T1', 'T2', 'T2']);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER], [second, TRACKER_UDP]]);
    await trackers.getByRole('button', { name: `Move the tracker ${TRACKER_UDP} one tier earlier` }).click();
    await expect(tierMarks).toHaveText(['T1', 'T2', 'T3']);
    await expect(rows.locator('.address')).toHaveText([TRACKER, TRACKER_UDP, second]);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER], [TRACKER_UDP], [second]]);
    await trackers.getByRole('button', { name: `Move the tracker ${TRACKER} one tier later` }).click();
    await expect(toast(app, 'Moved the tracker later').last()).toBeVisible();
    await expect(tierMarks).toHaveText(['T1', 'T1', 'T2']);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER_UDP, TRACKER], [second]]);
    await trackers.getByRole('button', { name: `Move the tracker ${TRACKER} one tier later` }).click();
    await expect(tierMarks).toHaveText(['T1', 'T2', 'T3']);
    await expect(rows.locator('.address')).toHaveText([TRACKER_UDP, TRACKER, second]);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER_UDP], [TRACKER], [second]]);

    await trackers.getByRole('button', { name: `Remove the tracker ${TRACKER}`, exact: true }).click();
    await expect(toast(app, 'Removed the tracker')).toBeVisible();
    await expect(rows.locator('.address')).toHaveText([TRACKER_UDP, second]);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER_UDP], [second]]);
    await trackers.getByRole('button', { name: `Remove the tracker ${TRACKER_UDP}`, exact: true }).click();
    await trackers.getByRole('button', { name: `Remove the tracker ${second}`, exact: true }).click();
    await expect(trackers.locator('p.more')).toHaveText('This torrent has no tracker.');
    await expect(trackers.locator('h3 .mono')).toHaveText('0');
    await expect(trackers.getByRole('button', { name: 'Announce now' })).toHaveCount(0);
    expect(await tiersOf(daemon, id)).toEqual([]);
    await look(app, 'trackers-none', trackers);
    // The magnet link and the torrent file follow the list.
    expect(Buffer.from(await (await daemon.request('GET', `/torrents/${id}/file`)).arrayBuffer()).toString('latin1')).not.toContain('announce');
  });

  test('a tracker that was moved a tier later for failing is marked', async ({ app, daemon }) => {
    await daemon.seed('mock-moved', PIECE, { trackers: [[TRACKER], [TRACKER_UDP]] });
    // A tracker is moved after three failed announces, minutes apart:
    // the daemon's answer is given as it is then.
    await app.route('**/api/v1/torrents/*/trackers', async (route) => {
      const response = await route.fetch();
      const listed = (await response.json()) as { url: string; moved: boolean }[];
      expect(listed.map((tracker) => tracker.moved)).toEqual([false, false]);
      await route.fulfill({ response, json: listed.map((tracker) => ({ ...tracker, moved: tracker.url === TRACKER_UDP })) });
    });
    const pane = await open(app, 'mock-moved');
    const rows = section(pane, 'Trackers').locator('ol.trackers > li');
    await expect(rows).toHaveCount(2);
    await expect(rows.nth(1).locator('.note.moved')).toHaveText('Moved here from an earlier tier because it kept failing');
    await expect(rows.nth(0).locator('.note.moved')).toHaveCount(0);
    // The note has a line of its own below the tracker's state.
    const [state, note] = await Promise.all([rows.nth(1).locator('.note').first().boundingBox(), rows.nth(1).locator('.note.moved').boundingBox()]);
    expect(note!.y).toBeGreaterThanOrEqual(state!.y + state!.height - 1);
    await look(app, 'trackers-moved', section(pane, 'Trackers'));
  });

  test('the whole list of trackers is edited as text, tiers and all', async ({ app, daemon }) => {
    const id = await daemon.add(announced('mock-list'));
    const pane = await open(app, 'mock-list');
    const trackers = section(pane, 'Trackers');
    const rows = trackers.locator('ol.trackers > li');
    const hosts = Array.from({ length: 12 }, (_, at) => `https://tracker-${String(at).padStart(2, '0')}.example.invalid/announce/with/a/long/path/of/mock/data`);
    await expect(rows).toHaveCount(1);
    await trackers.getByRole('button', { name: 'Edit list' }).click();
    const text = trackers.getByLabel('Trackers, one address a line, tiers separated by a blank line');
    await expect(text).toBeFocused();
    await expect(text).toHaveValue(TRACKER);
    // The form takes the place of the list and of the field for one tracker.
    await expect(rows).toHaveCount(0);
    await expect(trackers.getByLabel('Address of a tracker to add')).toHaveCount(0);
    await expect(trackers.getByRole('button', { name: 'Edit list' })).toHaveCount(0);
    await look(app, 'trackers-text', trackers);

    // Given up: nothing changes.
    await text.fill('https://unsaved.example.invalid/announce');
    await trackers.getByRole('button', { name: 'Cancel' }).click();
    await expect(rows).toHaveCount(1);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER]]);

    // What is no tracker is refused, and the text stays to be put right.
    await trackers.getByRole('button', { name: 'Edit list' }).click();
    await text.fill(`${TRACKER}\nftp://tracker.example.invalid/announce`);
    await trackers.getByRole('button', { name: 'Save' }).click();
    await expect(toast(app, 'not a tracker address this client can use')).toBeVisible();
    await expect(text).toHaveValue(`${TRACKER}\nftp://tracker.example.invalid/announce`);
    expect(await tiersOf(daemon, id)).toEqual([[TRACKER]]);
    await look(app, 'trackers-text-refused', trackers);

    // Many trackers, in tiers of two, with stray blanks.
    const tiers = Array.from({ length: 6 }, (_, at) => [hosts[2 * at], hosts[2 * at + 1]]);
    await text.fill(tiers.map((tier) => `  ${tier.join('  \n')}`).join('\n\n  \n'));
    await look(app, 'trackers-text-many', trackers);
    await trackers.getByRole('button', { name: 'Save' }).click();
    await expect(toast(app, 'Saved the trackers')).toBeVisible();
    await expect(text).toHaveCount(0);
    await expect(rows).toHaveCount(12);
    await expect(trackers.locator('h3 .mono')).toHaveText('12');
    expect(await tiersOf(daemon, id)).toEqual(tiers);
    await expect(rows.locator('.tier')).toHaveText(['T1', 'T1', 'T2', 'T2', 'T3', 'T3', 'T4', 'T4', 'T5', 'T5', 'T6', 'T6']);
    // The whole address is there to be read, however long.
    await expect(rows.nth(0).locator('.address')).toHaveAttribute('title', hosts[0]);
    await look(app, 'trackers-many', trackers);

    // Out of a shared tier, a tracker gets one of its own before it.
    await trackers.getByRole('button', { name: `Move the tracker ${hosts[1]} one tier earlier` }).click();
    await expect(toast(app, 'Moved the tracker earlier')).toBeVisible();
    expect((await tiersOf(daemon, id)).slice(0, 3)).toEqual([[hosts[1]], [hosts[0]], [hosts[2], hosts[3]]]);
    await expect(rows.locator('.tier')).toHaveText(['T1', 'T2', 'T3', 'T3', 'T4', 'T4', 'T5', 'T5', 'T6', 'T6', 'T7', 'T7']);
    // The text shows the tiers as they are now.
    await trackers.getByRole('button', { name: 'Edit list' }).click();
    await expect(text).toHaveValue([[hosts[1]], [hosts[0]], ...tiers.slice(1)].map((tier) => tier.join('\n')).join('\n\n'));
    // Emptied, the torrent has no tracker.
    await text.fill('');
    await trackers.getByRole('button', { name: 'Save' }).click();
    await expect(trackers.locator('p.more')).toHaveText('This torrent has no tracker.');
    expect(await tiersOf(daemon, id)).toEqual([]);
  });
});

test.describe('the web seeds', () => {
  test('web seeds are listed, added, removed and set back to those of the torrent', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-seeds', PIECE, { web_seeds: [MIRROR] });
    const seedsOf = async () => (await daemon.json<any[]>(`/torrents/${id}/web-seeds`)).map((seed) => seed.url);
    const pane = await open(app, 'mock-seeds');
    const seeds = section(pane, 'Web seeds');
    const rows = seeds.locator('ol.trackers > li');
    const field = seeds.getByLabel('Address of a web seed to add');
    const second = 'https://mirror2.example.invalid/pub/mock-seeds';
    await expect(seeds.locator('h3 .mono')).toHaveText('1');
    await expect(rows).toHaveCount(1);
    await expect(rows.locator('.address')).toHaveText(MIRROR);
    await expect(rows.locator('.note')).toHaveText(/^(in use, nothing asked of it now|not in use while the torrent is stopped or being checked)/);
    await expect(seeds.getByRole('button', { name: 'Add', exact: true })).toBeDisabled();
    await look(app, 'web-seeds', seeds);
    // What a web seed is doing stands right under its address, as with a tracker.
    const [address, note] = [(await rows.locator('.address').boundingBox())!, (await rows.locator('.note').boundingBox())!];
    expect.soft(note.y - (address.y + address.height), 'the gap between the address of a web seed and its note').toBeLessThan(10);

    await field.fill(second);
    await field.press('Enter');
    await expect(toast(app, 'Added the web seed')).toBeVisible();
    await expect(field).toHaveValue('');
    await expect(rows.locator('.address')).toHaveText([MIRROR, second]);
    expect(await seedsOf()).toEqual([MIRROR, second]);
    // A change starts the torrent anew; it comes back to seeding.
    await daemon.until(id, (torrent) => torrent.state === 'seeding');

    // What is no web seed is refused, and the field stays.
    for (const typed of ['ftp://mirror.example.invalid/pub/', 'udp://mirror.example.invalid:6969/pub', 'no address']) {
      await field.fill(typed);
      await field.press('Enter');
      await expect(toast(app, `not a web seed this client can use (an http or https address): ${typed}`)).toBeVisible();
      await expect(field).toHaveValue(typed);
    }
    await look(app, 'web-seeds-refused', seeds);
    expect(await seedsOf()).toEqual([MIRROR, second]);
    await field.fill('');

    await seeds.getByRole('button', { name: `Remove the web seed ${MIRROR}`, exact: true }).click();
    await expect(toast(app, 'Removed the web seed')).toBeVisible();
    await expect(rows.locator('.address')).toHaveText([second]);
    expect(await seedsOf()).toEqual([second]);
    await seeds.getByRole('button', { name: `Remove the web seed ${second}`, exact: true }).click();
    await expect(rows).toHaveCount(0);
    await expect(seeds.locator('h3 .mono')).toHaveText('0');
    expect(await seedsOf()).toEqual([]);
    await look(app, 'web-seeds-none', seeds);

    await seeds.getByRole('button', { name: "Use the torrent's own" }).click();
    await expect(toast(app, "The web seeds are the torrent's own again")).toBeVisible();
    await expect(rows.locator('.address')).toHaveText([MIRROR]);
    expect(await seedsOf()).toEqual([MIRROR]);
    expect((await daemon.until(id, (torrent) => torrent.state === 'seeding')).left).toBe(0);

    // More than a torrent uses: those beyond the third say so; more than it may have are refused.
    const more = Array.from({ length: 7 }, (_, at) => `https://mirror-${at}.example.invalid/pub/a/long/path/of/mock/data/for/the/tests/`);
    expect((await daemon.request('PUT', `/torrents/${id}/web-seeds`, { web_seeds: [MIRROR, ...more] })).status).toBe(204);
    await expect(rows).toHaveCount(8);
    await expect(rows.nth(7).locator('.note')).toHaveText(/^not in use/);
    await look(app, 'web-seeds-many', seeds);
    await field.fill('https://mirror-9.example.invalid/pub/');
    await field.press('Enter');
    await expect(toast(app, 'too many web seeds: at most 8')).toBeVisible();
    await expect(field).toHaveValue('https://mirror-9.example.invalid/pub/');
    expect((await seedsOf()).length).toBe(8);
  });
});

test.describe('the rates of a torrent', () => {
  test('the chart of the last half hour appears with its second reading and reads out a moment', async ({ app, daemon }) => {
    test.setTimeout(120_000);
    await daemon.add(single('mock-rates'));
    const pane = await open(app, 'mock-rates');
    const rates = section(pane, 'Rates');
    // A reading is taken every quarter of a minute; two make a line.
    await expect(rates).toBeVisible({ timeout: 70_000 });
    await expect(rates.locator('h3')).toHaveText(/Rates\s+last half hour/);
    const chart = rates.getByRole('img', { name: /^Download and upload rate of this torrent over the last half hour it ran/ });
    await expect(chart.locator('polyline.down')).toHaveCount(1);
    await expect(chart.locator('polyline.up')).toHaveCount(1);
    await expect(rates.locator('thead th')).toHaveText(['Direction', 'Now', 'Average', 'Peak']);
    await expect(rates.locator('tbody tr')).toHaveText([/^Download\s*—\s*—\s*—$/, /^Upload\s*—\s*—\s*—$/]);
    await look(app, 'rates', rates);
    // Under the pointer, and by the arrow keys.
    const box = (await chart.boundingBox())!;
    await app.mouse.move(box.x + box.width - 12, box.y + 40);
    await expect(rates.locator('.tip')).toHaveText(/^now\s*— down\s*— up$/);
    await app.mouse.move(box.x + 80, box.y + 40);
    await expect(rates.locator('.tip')).toHaveText(/ago/);
    await look(app, 'rates-reading', rates);
    await app.mouse.move(box.x + box.width / 2, box.y - 60);
    await expect(rates.locator('.tip')).toHaveCount(0);
    await chart.focus();
    await app.keyboard.press('End');
    await expect(rates.locator('.tip .when')).toHaveText('now');
    await app.keyboard.press('ArrowLeft');
    await expect(rates.locator('.tip .when')).toHaveText('15 s ago');
    // The chart is as wide as the pane lets it be, and no wider.
    const [inner, outer] = [(await chart.boundingBox())!, (await rates.boundingBox())!];
    expect(inner.width).toBeLessThanOrEqual(outer.width + 0.5);
    expect(inner.width).toBeGreaterThan(outer.width - 4);
  });
});

test.describe('the options of a torrent', () => {
  const NONE = { sequential: false, edges_first: false, limit_down: 0, limit_up: 0, seed_ratio_percent: null, seed_minutes: null };
  const optionsOf = async (daemon: Daemon, id: string) => (await detailOf(daemon, id)).options;
  /** Saves the form and waits until it shows what the daemon then says, so that what is typed next is not written over. */
  const saveIt = async (page: Page, options: Locator, id: string) => {
    const [put] = await Promise.all([
      page.waitForResponse((answer) => answer.url().endsWith(`/torrents/${id}/options`) && answer.request().method() === 'PUT'),
      options.getByRole('button', { name: 'Save' }).click(),
    ]);
    expect(put.status()).toBe(204);
    const from = Date.now();
    await page.waitForResponse((answer) => answer.url().endsWith(`/torrents/${id}`) && answer.request().method() === 'GET' && answer.request().timing().startTime >= from);
  };

  test('the order of download and the rate limits are saved and read back', async ({ app, daemon }) => {
    const id = await daemon.add(single('mock-options'));
    const pane = await open(app, 'mock-options');
    const options = section(pane, 'Options');
    const save = options.getByRole('button', { name: 'Save' });
    const [order, edges] = [options.getByLabel('Download in order'), options.getByLabel('First and last piece of each file first')];
    const [down, up] = [options.getByLabel('Download limit'), options.getByLabel('Upload limit')];
    expect(await optionsOf(daemon, id)).toEqual(NONE);
    await expect(order).not.toBeChecked();
    await expect(edges).not.toBeChecked();
    await expect(down).toHaveValue('');
    await expect(up).toHaveValue('');
    await expect(options.getByLabel('Seeding')).toHaveValue('general');
    await expect(options.getByLabel('Stop at ratio')).toHaveCount(0);
    await look(app, 'options', options);

    await order.check();
    await saveIt(app, options, id);
    await expect(toast(app, 'Saved the options of this torrent')).toBeVisible();
    expect(await optionsOf(daemon, id)).toEqual({ ...NONE, sequential: true });
    await edges.check();
    await order.uncheck();
    await saveIt(app, options, id);
    await expect.poll(() => optionsOf(daemon, id)).toEqual({ ...NONE, edges_first: true });
    await down.fill('50');
    await up.fill('7');
    // Enter in a field saves as the button does.
    const sent = Date.now();
    await Promise.all([app.waitForResponse((answer) => answer.url().endsWith(`/torrents/${id}/options`) && answer.request().method() === 'PUT'), up.press('Enter')]);
    await app.waitForResponse((answer) => answer.url().endsWith(`/torrents/${id}`) && answer.request().timing().startTime >= sent);
    await expect(toast(app, 'Saved the options of this torrent')).toBeVisible();
    await expect.poll(() => optionsOf(daemon, id)).toEqual({ ...NONE, edges_first: true, limit_down: 50 * 1024, limit_up: 7 * 1024 });

    // No whole number, or one below zero, does not leave the form.
    for (const typed of ['1.5', '-3']) {
      await down.fill(typed);
      expect(await down.evaluate((field: HTMLInputElement) => field.validity.valid)).toBe(false);
      await save.click();
    }
    // A number too large is said to be none.
    await down.fill('2000000000');
    await save.click();
    await expect(options.locator('.problem')).toHaveText('A limit is a whole number of KiB/s up to 4000000, or empty for none.');
    await look(app, 'options-problem', options);
    expect(await optionsOf(daemon, id)).toEqual({ ...NONE, edges_first: true, limit_down: 50 * 1024, limit_up: 7 * 1024 });

    // Emptied, a limit is lifted; the message goes with the next save.
    await down.fill('');
    await up.fill('0');
    await edges.uncheck();
    await saveIt(app, options, id);
    await expect.poll(() => optionsOf(daemon, id)).toEqual(NONE);
    await expect(options.locator('.problem')).toHaveCount(0);
    await expect(up).toHaveValue('');

    // What is saved elsewhere shows in the form by itself, and after the page is loaded anew.
    const elsewhere = { ...NONE, sequential: true, limit_down: 3 * 1024, limit_up: 2 * 1024, seed_ratio_percent: 150, seed_minutes: 90 };
    expect((await daemon.request('PUT', `/torrents/${id}/options`, elsewhere)).status).toBe(204);
    await expect(down).toHaveValue('3');
    await expect(up).toHaveValue('2');
    await expect(order).toBeChecked();
    await expect(options.getByLabel('Seeding')).toHaveValue('own');
    await expect(options.getByLabel('Stop at ratio')).toHaveValue('1.5');
    await expect(options.getByLabel('Stop after')).toHaveValue('1.5');
    await app.reload();
    await open(app, 'mock-options');
    await expect(down).toHaveValue('3');
    await expect(options.getByLabel('Stop after')).toHaveValue('1.5');
  });

  test('a torrent seeds to the general limits, to limits of its own, or without limit', async ({ app, daemon }) => {
    const id = await daemon.seed('mock-seeding', PIECE);
    const pane = await open(app, 'mock-seeding');
    const options = section(pane, 'Options');
    const save = options.getByRole('button', { name: 'Save' });
    const seeding = options.getByLabel('Seeding');
    const [ratio, hours] = [options.getByLabel('Stop at ratio'), options.getByLabel('Stop after')];
    await expect(seeding.locator('option')).toHaveText(['Stop at the general limits', 'Stop at limits of its own', 'Seed without limit']);

    await seeding.selectOption('none');
    await expect(ratio).toHaveCount(0);
    await saveIt(app, options, id);
    await expect.poll(() => optionsOf(daemon, id)).toEqual({ ...NONE, seed_ratio_percent: 0, seed_minutes: 0 });
    await expect(seeding).toHaveValue('none');

    await seeding.selectOption('own');
    await expect(ratio).toBeVisible();
    await look(app, 'options-own', options);
    // Limits of its own need at least one.
    await save.click();
    await expect(options.locator('.problem')).toHaveText('Enter a ratio or a number of hours, or choose another way of seeding.');
    await ratio.fill('20000');
    await save.click();
    await expect(options.locator('.problem')).toHaveText('The ratio is a number up to 10000 and the hours up to 87840, or empty for none.');
    await look(app, 'options-own-problem', options);
    expect(await optionsOf(daemon, id)).toEqual({ ...NONE, seed_ratio_percent: 0, seed_minutes: 0 });

    await ratio.fill('2.5');
    await saveIt(app, options, id);
    await expect.poll(() => optionsOf(daemon, id)).toEqual({ ...NONE, seed_ratio_percent: 250, seed_minutes: 0 });
    await expect(options.locator('.problem')).toHaveCount(0);
    await hours.fill('1.5');
    await saveIt(app, options, id);
    await expect.poll(() => optionsOf(daemon, id)).toEqual({ ...NONE, seed_ratio_percent: 250, seed_minutes: 90 });
    await ratio.fill('');
    await hours.fill('48');
    await saveIt(app, options, id);
    await expect.poll(() => optionsOf(daemon, id)).toEqual({ ...NONE, seed_ratio_percent: 0, seed_minutes: 2880 });
    await expect(seeding).toHaveValue('own');
    await expect(hours).toHaveValue('48');

    await seeding.selectOption('general');
    await expect(ratio).toHaveCount(0);
    await saveIt(app, options, id);
    await expect.poll(() => optionsOf(daemon, id)).toEqual(NONE);
    expect((await detailOf(daemon, id)).state).toBe('seeding');
  });
});

test.describe('the label and the tags', () => {
  test('a torrent is given a label, another, and none', async ({ app, daemon }) => {
    const other = await daemon.add(single('mock-other'), '?label=mock-shelf');
    const id = await daemon.add(single('mock-label'));
    expect((await detailOf(daemon, other)).label).toBe('mock-shelf');
    const labelOf = async () => (await detailOf(daemon, id)).label;
    const pane = await open(app, 'mock-label');
    const label = fact(pane, 'Label');
    const field = pane.getByLabel('Label of this torrent');
    await expect(label.locator('.chip')).toHaveCount(0);

    await label.getByRole('button', { name: 'Add a label' }).click();
    await expect(field).toBeFocused();
    await expect(field).toHaveAttribute('placeholder', 'Empty removes the label');
    // The labels in use are offered.
    await expect(label.locator('datalist option')).toHaveCount(1);
    await expect(label.locator('datalist option')).toHaveAttribute('value', 'mock-shelf');
    await look(app, 'label-form', section(pane, 'About'));
    // Given up: nothing is set.
    await field.fill('mock-unsaved');
    await label.getByRole('button', { name: 'Cancel' }).click();
    await expect(field).toHaveCount(0);
    expect(await labelOf()).toBe(null);

    await label.getByRole('button', { name: 'Add a label' }).click();
    await field.fill('  mock-films  ');
    await field.press('Enter');
    await expect(label.locator('.chip')).toHaveText('mock-films');
    expect(await labelOf()).toBe('mock-films');
    await expect(rowOf(app, 'mock-label').locator('.chip')).toHaveText('mock-films');

    // No more than a label may hold can be typed.
    await label.getByRole('button', { name: 'Change' }).click();
    await expect(field).toHaveValue('mock-films');
    await field.fill('');
    await field.pressSequentially('mock-'.repeat(8));
    await expect(field).toHaveValue('mock-'.repeat(8).slice(0, 32));
    await label.getByRole('button', { name: 'Save' }).click();
    await expect(label.locator('.chip')).toHaveText('mock-'.repeat(8).slice(0, 32));
    expect(await labelOf()).toBe('mock-'.repeat(8).slice(0, 32));
    await look(app, 'label-long', section(pane, 'About'));

    // Emptied, the label is taken off.
    await label.getByRole('button', { name: 'Change' }).click();
    await field.fill('');
    await field.press('Enter');
    await expect(label.locator('.chip')).toHaveCount(0);
    await expect(label.getByRole('button', { name: 'Add a label' })).toBeVisible();
    await expect.poll(labelOf).toBe(null);
    await expect(rowOf(app, 'mock-label').locator('.chip')).toHaveCount(0);
  });

  test('a torrent is given tags, and more or longer ones than it may have are refused', async ({ app, daemon }) => {
    const id = await daemon.add(single('mock-tags'));
    const tagsOf = async () => (await detailOf(daemon, id)).tags;
    const pane = await open(app, 'mock-tags');
    const tags = fact(pane, 'Tags');
    const field = pane.getByLabel('Tags of this torrent');

    await tags.getByRole('button', { name: 'Add tags' }).click();
    await expect(field).toBeFocused();
    await look(app, 'tags-form', section(pane, 'About'));
    // Twice the same is one tag; they are kept in order.
    await field.fill('mock two, mock one,, mock two ,');
    await field.press('Enter');
    await expect(tags.locator('.chip.tag')).toHaveText(['mock one', 'mock two']);
    expect(await tagsOf()).toEqual(['mock one', 'mock two']);
    await expect(rowOf(app, 'mock-tags').locator('.chip.tag')).toHaveText(['mock one', 'mock two']);
    await expect(field).toHaveCount(0);

    // More than eight, or one longer than a label: refused, and the form stays as typed.
    await tags.getByRole('button', { name: 'Change' }).click();
    await expect(field).toHaveValue('mock one, mock two');
    const nine = Array.from({ length: 9 }, (_, at) => `mock-${at}`).join(', ');
    for (const typed of [nine, `mock one, ${'m'.repeat(33)}`]) {
      await field.fill(typed);
      await field.press('Enter');
      await expect(toast(app, 'a torrent has at most 8 tags')).toBeVisible();
      await expect(field).toHaveValue(typed);
      expect(await tagsOf()).toEqual(['mock one', 'mock two']);
    }
    await look(app, 'tags-refused', section(pane, 'About'));
    await tags.getByRole('button', { name: 'Cancel' }).click();
    await expect(tags.locator('.chip.tag')).toHaveText(['mock one', 'mock two']);

    // As many as it may have, each as long as it may be.
    const eight = Array.from({ length: 8 }, (_, at) => `mock-${at}-${'t'.repeat(25)}`);
    await tags.getByRole('button', { name: 'Change' }).click();
    await field.fill(eight.join(','));
    await tags.getByRole('button', { name: 'Save' }).click();
    await expect(tags.locator('.chip.tag')).toHaveText(eight);
    expect(await tagsOf()).toEqual(eight);
    await look(app, 'tags-many', section(pane, 'About'));

    // Emptied, they are taken off.
    await tags.getByRole('button', { name: 'Change' }).click();
    await field.fill('');
    await field.press('Enter');
    await expect(tags.locator('.chip.tag')).toHaveCount(0);
    await expect(tags.getByRole('button', { name: 'Add tags' })).toBeVisible();
    expect(await tagsOf()).toEqual([]);
    await expect(rowOf(app, 'mock-tags').locator('.chip.tag')).toHaveCount(0);
  });
});
