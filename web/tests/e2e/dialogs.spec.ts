// The dialogs other than the settings: adding and removing torrents, making
// a torrent of data on the server, the history of the rates and the log.
import { existsSync, mkdirSync, openSync, closeSync, ftruncateSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { join } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import { HELLO, MAGNET, SIZES, TWO, expect, faults, inspect, test, type Daemon } from './fixtures';

// Each screen state is looked at in six pictures, which takes its time.
test.describe.configure({ timeout: 120_000 });

/** A torrent of one file that is nowhere: it stays downloading. */
const single = (name: string, length = 5) => `d4:infod6:lengthi${length}e4:name${name.length}:${name}12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee`;
/** A torrent of several files, the first of one byte, the second of two and so on. */
const several = (name: string, paths: string[]) =>
  `d4:infod5:filesl${paths
    .map((path, index) => `d6:lengthi${index + 1}e4:pathl${path.split('/').map((part) => `${part.length}:${part}`).join('')}ee`)
    .join('')}e4:name${name.length}:${name}12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee`;
const file = (name: string, content: string) => ({ name, content });

/** A name as long as a file system takes, without a place to break it. */
const LONG = `mock-${'very-long-name-'.repeat(13)}end`;

const open = (page: Page) => page.locator('dialog[open]');
/** The dialog is closed and taken away; only then are the keys the page's again. */
const gone = (page: Page) => expect(page.locator('dialog')).toHaveCount(0);
const row = (page: Page, name: string) => page.locator('li.row').filter({ has: page.locator('.title', { hasText: new RegExp(`^${name}$`) }) });

/** Reads bencoded data; byte strings come as text of one character a byte. */
function bdecode(data: Buffer): any {
  let at = 0;
  const read = (): any => {
    const first = data[at];
    if (first === 0x69) {
      const end = data.indexOf(0x65, at);
      const value = Number(data.subarray(at + 1, end).toString());
      at = end + 1;
      return value;
    }
    if (first === 0x6c) {
      at += 1;
      const list: any[] = [];
      while (data[at] !== 0x65) list.push(read());
      at += 1;
      return list;
    }
    if (first === 0x64) {
      at += 1;
      const map: Record<string, any> = {};
      while (data[at] !== 0x65) {
        const key = read() as string;
        map[key] = read();
      }
      at += 1;
      return map;
    }
    const colon = data.indexOf(0x3a, at);
    const length = Number(data.subarray(at, colon).toString());
    at = colon + 1 + length;
    return data.subarray(colon + 1, at).toString('latin1');
  };
  return read();
}

/** What in the open dialog, or the dialog itself, is wider than its box and so scrolls sideways; fields of text are let be. */
const sideways = (page: Page): Promise<string[]> =>
  open(page).evaluate((dialog) =>
    [dialog, ...dialog.querySelectorAll('*')]
      .filter((element) => !element.matches('textarea, input, select') && /(auto|scroll)/.test(getComputedStyle(element).overflowX) && element.scrollWidth > element.clientWidth + 1)
      .map((element) => `<${element.tagName.toLowerCase()}${typeof element.className === 'string' && element.className ? `.${element.className.trim().split(/\s+/)[0]}` : ''}> ${element.scrollWidth} > ${element.clientWidth}`),
  );

/** Looks at the screen as `inspect` does, but lets the test go on, so that what follows a fault of layout is still tried. */
async function look(page: Page, name: string, ignore?: RegExp): Promise<void> {
  expect.soft(await sideways(page), `${name}: nothing in the dialog has to be scrolled sideways`).toEqual([]);
  if (!ignore) {
    await expect.soft(inspect(page, `dialogs-${name}`, { within: 'dialog[open]' }), `the layout of ${name}`).resolves.toBeUndefined();
    return;
  }
  // The same look, with the faults named left out: `inspect` has no way to say that one is none.
  const found: string[] = [];
  const before = page.viewportSize()!;
  const theme = await page.evaluate(() => document.documentElement.dataset.theme);
  for (const size of ['wide', 'medium', 'narrow'] as const) {
    await page.setViewportSize(SIZES[size]);
    for (const tone of ['dark', 'light'] as const) {
      await page.evaluate((tone) => (document.documentElement.dataset.theme = tone), tone);
      await page.waitForTimeout(250);
      await page.screenshot({ path: `test-shots/dialogs-${name}-${size}-${tone}.png` });
      for (const fault of await faults(page, 'dialog[open]')) if (!ignore.test(fault)) found.push(`${size}, ${tone}: ${fault}`);
    }
  }
  await page.evaluate((theme) => (document.documentElement.dataset.theme = theme), theme);
  await page.setViewportSize(before);
  expect.soft(found, `faults of layout in ${name}`).toEqual([]);
}

/** Whether the open dialog fits a narrow window, and each of the buttons named can be scrolled to and is not covered. */
async function reachable(page: Page, what: string, buttons: Locator[]): Promise<void> {
  const before = page.viewportSize()!;
  await page.setViewportSize(SIZES.narrow);
  const box = (await open(page).boundingBox())!;
  const inside = box.x >= 0 && box.y >= 0 && box.x + box.width <= SIZES.narrow.width + 1 && box.y + box.height <= SIZES.narrow.height + 1;
  expect.soft(inside, `${what}: the dialog fits the narrow window (${JSON.stringify(box)})`).toBe(true);
  for (const button of buttons) {
    await button.scrollIntoViewIfNeeded();
    const hit = await button.evaluate((element) => {
      const box = element.getBoundingClientRect();
      const top = document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2);
      return box.left >= 0 && box.right <= window.innerWidth + 1 && box.top >= 0 && box.bottom <= window.innerHeight + 1 && (top === element || element.contains(top));
    });
    expect.soft(hit, `${what}: "${(await button.innerText()).trim()}" can be reached in the narrow window`).toBe(true);
  }
  await page.setViewportSize(before);
}

/** Drops files on the page, as from a file manager. */
async function drop(page: Page, files: { name: string; content: string }[]): Promise<void> {
  await page.evaluate((files) => {
    const carried = new DataTransfer();
    for (const one of files) carried.items.add(new File([one.content], one.name, { type: 'application/x-bittorrent' }));
    document.body.dispatchEvent(new DragEvent('drop', { dataTransfer: carried, bubbles: true, cancelable: true }));
  }, files);
}

/** Pastes text on the page, outside any field. */
async function paste(page: Page, text: string): Promise<void> {
  await page.evaluate((text) => {
    const carried = new DataTransfer();
    carried.setData('text/plain', text);
    document.body.dispatchEvent(new ClipboardEvent('paste', { clipboardData: carried, bubbles: true, cancelable: true }));
  }, text);
}

/** Chooses torrent files with the dialog's own button. */
async function choose(page: Page, files: { name: string; content: string }[]): Promise<void> {
  const chooser = page.waitForEvent('filechooser');
  await open(page).getByRole('button', { name: /^Choose (more|\.torrent files)$/ }).click();
  await (await chooser).setFiles(files.map((one) => ({ name: one.name, mimeType: 'application/x-bittorrent', buffer: Buffer.from(one.content) })));
}

/** Runs a command of the palette. */
async function command(page: Page, typed: string, label: string): Promise<void> {
  await page.keyboard.press('Control+k');
  const field = open(page).locator('input');
  await field.fill(typed);
  await expect(open(page).locator('li').first()).toContainText(label);
  await field.press('Enter');
}

const torrents = (daemon: Daemon) => daemon.json<any[]>('/torrents');
const creations = (daemon: Daemon) => daemon.json<any[]>('/creations');
const named = async (daemon: Daemon, name: string) => (await torrents(daemon)).find((torrent) => torrent.name === name);

/** Presses "Make the torrent" and waits for what the daemon makes of it. */
async function make(page: Page, daemon: Daemon, stage = 'done'): Promise<any> {
  const before = new Set((await creations(daemon)).map((one) => one.id));
  await open(page).getByRole('button', { name: 'Make the torrent', exact: true }).click();
  let made: any;
  await expect
    .poll(async () => {
      made = (await creations(daemon)).find((one) => !before.has(one.id));
      return made?.stage;
    }, { timeout: 20_000 })
    .toBe(stage);
  return made;
}

/** The torrent file a creation made, as the daemon hands it out. */
async function made(daemon: Daemon, id: number): Promise<{ raw: Buffer; meta: any }> {
  const answer = await daemon.request('GET', `/creations/${id}/file`);
  expect(answer.status).toBe(200);
  const raw = Buffer.from(await answer.arrayBuffer());
  expect(raw.subarray(0, 1).toString(), 'a bencoded dictionary').toBe('d');
  return { raw, meta: bdecode(raw) };
}

// Every test leaves the daemon as it found it: no torrents, nothing made, no data.
test.afterEach(async ({ daemon }) => {
  for (const one of await creations(daemon)) await daemon.request('DELETE', `/creations/${one.id}`);
  for (const torrent of await torrents(daemon)) await daemon.request('DELETE', `/torrents/${torrent.id}`);
  await expect.poll(async () => (await torrents(daemon)).length).toBe(0);
  for (const root of [daemon.downloads, daemon.elsewhere]) {
    for (const name of readdirSync(root)) rmSync(join(root, name), { recursive: true, force: true });
  }
});

test.describe('adding', () => {
  test('the dialog opens by the button, the A key and the palette, and closes without adding', async ({ app, daemon }) => {
    const dialog = open(app);
    await app.getByRole('button', { name: 'Add torrent' }).click();
    await expect(dialog.locator('#add-title')).toHaveText('Add a torrent');
    await expect(dialog.locator('#magnet')).toBeFocused();
    await expect(dialog.locator('.btn.primary')).toHaveText('Add');
    await expect(dialog.locator('.btn.primary')).toBeDisabled();
    await expect(dialog.locator('#save-to')).toHaveAttribute('placeholder', daemon.downloads);
    await expect(dialog.locator('> .hint')).toContainText('in one of the listed places');
    await look(app, 'add-empty');
    await reachable(app, 'add, empty', [dialog.getByRole('button', { name: 'Cancel' }), dialog.locator('.btn.primary')]);
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await gone(app);

    await app.keyboard.press('a');
    await expect(dialog.locator('#add-title')).toBeVisible();
    await app.keyboard.press('Escape');
    await gone(app);

    await command(app, 'add a torrent', 'Add a torrent');
    await expect(dialog.locator('#add-title')).toBeVisible();
    // Enter in an empty dialog adds nothing.
    await dialog.locator('#add-label').press('Enter');
    await expect(dialog.locator('#add-title')).toBeVisible();
    await app.keyboard.press('Escape');
    await gone(app);
    expect(await torrents(daemon)).toEqual([]);
  });

  test('a magnet link is checked, added, pasted anywhere, and refused the second time', async ({ app, daemon }) => {
    const dialog = open(app);
    await app.getByRole('button', { name: 'Add torrent' }).click();
    await dialog.locator('#magnet').fill('http://tracker.example.invalid/mock-data.torrent');
    await expect(dialog.locator('.hint.problem')).toHaveText('A magnet link starts with magnet:?');
    await expect(dialog.locator('.btn.primary')).toBeDisabled();
    await look(app, 'add-bad-link');
    await dialog.locator('#magnet').fill(`  ${MAGNET}  `);
    await expect(dialog.locator('.hint.problem')).toHaveCount(0);
    await expect(dialog.locator('.btn.primary')).toBeEnabled();
    await look(app, 'add-link');
    await dialog.locator('.btn.primary').click();
    await gone(app);
    await expect(app.locator('.toast.ok')).toHaveText('Added the magnet link');
    await expect(row(app, 'mock-link')).toBeVisible();
    expect((await torrents(daemon)).map((torrent) => torrent.id)).toEqual(['0123456789abcdef0123456789abcdef01234567']);

    // Pasted outside a field, the link opens the dialog with itself in it.
    await paste(app, MAGNET);
    await expect(dialog.locator('#magnet')).toHaveValue(MAGNET);
    await expect(dialog.locator('.btn.primary')).toBeEnabled();
    await dialog.locator('.btn.primary').click();
    await gone(app);
    // The daemon has it already, and says so.
    await expect(app.locator('.toast.error')).toContainText('already');
    expect(await torrents(daemon)).toHaveLength(1);

    // What is no magnet link opens nothing.
    await paste(app, 'http://tracker.example.invalid/announce');
    await gone(app);
  });

  test('a dropped torrent file shows its files, and the choice among them arrives', async ({ app, daemon }) => {
    const dialog = open(app);
    await drop(app, [file('two.torrent', TWO)]);
    await expect(dialog.locator('.files li')).toHaveText(['two.torrent']);
    await expect(dialog.locator('.inside-files li')).toHaveCount(2);
    await expect(dialog.locator('.inside-head .count')).toHaveText('2 of 2 · 12 B');
    await expect(dialog.locator('.btn.primary')).toHaveText('Add');

    await dialog.getByRole('button', { name: 'None', exact: true }).click();
    await expect(dialog.locator('.inside-head .count')).toHaveText('0 of 2 · 0 B');
    await expect(dialog.locator('.inside .hint.problem')).toHaveText('Choose at least one file.');
    await expect(dialog.locator('.btn.primary')).toBeDisabled();
    await look(app, 'add-no-file-chosen');
    await dialog.getByRole('button', { name: 'All', exact: true }).click();
    await expect(dialog.locator('.inside-head .count')).toHaveText('2 of 2 · 12 B');
    await dialog.locator('.inside-files input').first().uncheck();
    await expect(dialog.locator('.inside-head .count')).toHaveText('1 of 2 · 7 B');
    await look(app, 'add-files');
    // Each file is a line: a box to tick, its path, its size.
    const line = dialog.locator('.inside-files li').first();
    await expect(line.locator('.path')).toHaveText('two/a');
    await expect(line.locator('.size')).toHaveText('5 B');
    const [tick, path, size] = [(await line.locator('input').boundingBox())!, (await line.locator('.path').boundingBox())!, (await line.locator('.size').boundingBox())!];
    expect.soft(Math.max(tick.width, tick.height), 'the box to tick is of the size of a checkbox').toBeLessThanOrEqual(24);
    expect.soft(path.width, 'the path of the file has room to be read').toBeGreaterThan(40);
    expect.soft(size.height, 'the size of the file is on one line').toBeLessThanOrEqual(24);

    await dialog.locator('.btn.primary').click();
    await gone(app);
    await expect(app.locator('.toast.ok')).toHaveText('Added two');
    await expect(row(app, 'two')).toBeVisible();
    const added = await named(daemon, 'two');
    // Added paused, told its files, then started.
    await daemon.until(added.id, (torrent) => torrent.state !== 'paused');
    const detail = await daemon.json(`/torrents/${added.id}`);
    expect(detail.files.map((one: any) => [one.path, one.wanted])).toEqual([['two/a', false], ['two/b', true]]);
  });

  test('what is no torrent file is refused, by the page and by the daemon', async ({ app, daemon }) => {
    const dialog = open(app);
    await drop(app, [file('mock-notes.txt', 'mock data')]);
    await expect(app.locator('.toast.error')).toHaveText('mock-notes.txt is not a .torrent file.');
    await gone(app);

    // A file of the right name and the wrong content: the daemon's refusal is shown.
    await drop(app, [file('mock-broken.torrent', 'this is not bencoded')]);
    await expect(dialog.locator('.files li')).toHaveText(['mock-broken.torrent']);
    await expect(dialog.locator('.inside')).toHaveCount(0);
    await dialog.locator('.btn.primary').click();
    await gone(app);
    await expect(app.locator('.toast.error').last()).not.toBeEmpty();
    await expect(app.locator('.toast.ok')).toHaveCount(0);
    expect(await torrents(daemon)).toEqual([]);
  });

  test('a torrent of one file is named with its size, labelled and added paused; then it is known to be in the list', async ({ app, daemon }) => {
    const dialog = open(app);
    await app.getByRole('button', { name: 'Add torrent' }).click();
    await choose(app, [file('hello.torrent', HELLO)]);
    await expect(dialog.locator('form > .hint')).toHaveText('hello · 5 B');
    await expect(dialog.locator('.inside')).toHaveCount(0);
    await expect(dialog.getByRole('button', { name: 'Choose more' })).toBeVisible();
    await dialog.locator('#add-label').fill('  mock-label ');
    await dialog.getByLabel('Start paused').check();
    await look(app, 'add-one-file');
    await dialog.locator('.btn.primary').click();
    await gone(app);
    await expect(app.locator('.toast.ok')).toHaveText('Added hello');
    const added = await named(daemon, 'hello');
    expect([added.state, added.label]).toEqual(['paused', 'mock-label']);
    await expect(row(app, 'hello').locator('.state')).toHaveText('Paused');
    await expect(row(app, 'hello').locator('.chip')).toHaveText('mock-label');
    // One torrent added paused is opened, for its files to be chosen.
    await expect(app.locator('aside')).toContainText('hello');
    await app.locator('aside [aria-label="Close details"]').click();

    // The label is offered from now on, and the same torrent is known.
    await app.getByRole('button', { name: 'Add torrent' }).click();
    await expect(dialog.locator('#add-labels option')).toHaveAttribute('value', 'mock-label');
    await expect(dialog.locator('#add-label')).toHaveAttribute('list', 'add-labels');
    await choose(app, [file('hello.torrent', HELLO)]);
    await expect(dialog.locator('.hint.problem')).toHaveText('This torrent is in the list already.');
    await look(app, 'add-present');
    // Removed from the choice, the word about it goes too.
    await dialog.getByRole('button', { name: 'Do not add hello.torrent' }).click();
    await expect(dialog.locator('.hint.problem')).toHaveCount(0);
    await expect(dialog.locator('.files')).toHaveCount(0);
    await expect(dialog.locator('.btn.primary')).toBeDisabled();
    // Added all the same, the daemon refuses it.
    await choose(app, [file('hello.torrent', HELLO)]);
    await expect(dialog.locator('.hint.problem')).toBeVisible();
    await dialog.locator('.btn.primary').click();
    await expect(app.locator('.toast.error')).toContainText('already');
    expect(await torrents(daemon)).toHaveLength(1);
  });

  test('several torrent files and a link are added at once', async ({ app, daemon }) => {
    const dialog = open(app);
    const [one, other, third, fourth] = ['mock-one', 'mock-other', 'mock-third', 'mock-fourth'].map((name) => file(`${name}.torrent`, single(name)));
    await app.getByRole('button', { name: 'Add torrent' }).click();
    await choose(app, [one, other, third]);
    await expect(dialog.locator('.files li')).toHaveText(['mock-one.torrent', 'mock-other.torrent', 'mock-third.torrent']);
    await expect(dialog.locator('.btn.primary')).toHaveText('Add 3 torrents');
    // The files of a torrent are shown for one alone.
    await expect(dialog.locator('.inside')).toHaveCount(0);
    await expect(dialog.locator('form > .hint')).toHaveCount(0);
    // A file chosen twice is in the list once.
    await choose(app, [other, fourth]);
    await expect(dialog.locator('.files li')).toHaveCount(4);
    await dialog.getByRole('button', { name: 'Do not add mock-third.torrent' }).click();
    await expect(dialog.locator('.files li')).toHaveText(['mock-one.torrent', 'mock-other.torrent', 'mock-fourth.torrent']);
    await dialog.locator('#magnet').fill(MAGNET);
    await expect(dialog.locator('.btn.primary')).toHaveText('Add 4 torrents');
    // A link that is none holds everything back.
    await dialog.locator('#magnet').fill('mock-link');
    await expect(dialog.locator('.btn.primary')).toBeDisabled();
    await dialog.locator('#magnet').fill(MAGNET);
    await dialog.locator('#add-label').fill('mock-many');
    await look(app, 'add-several');
    await dialog.locator('.btn.primary').click();
    await gone(app);
    await expect.poll(async () => (await torrents(daemon)).map((torrent) => torrent.name).sort()).toEqual(['mock-fourth', 'mock-link', 'mock-one', 'mock-other']);
    expect((await torrents(daemon)).map((torrent) => torrent.label)).toEqual(['mock-many', 'mock-many', 'mock-many', 'mock-many']);
    await expect(app.locator('li.row')).toHaveCount(4);
  });

  test('the directory browser goes through both locations and fills in the choice', async ({ app, daemon }) => {
    const dialog = open(app);
    mkdirSync(join(daemon.elsewhere, 'mock-dir', 'inner'), { recursive: true });
    mkdirSync(join(daemon.elsewhere, 'mock-second'));
    await app.getByRole('button', { name: 'Add torrent' }).click();
    await expect(dialog.locator('#save-to')).toHaveAttribute('list', 'save-to-places');
    await expect(dialog.locator('#save-to-places option')).toHaveCount(2);
    expect(await dialog.locator('#save-to-places option').evaluateAll((options) => options.map((option) => (option as HTMLOptionElement).value))).toEqual([daemon.downloads, daemon.elsewhere]);

    const picker = dialog.locator('.picker');
    await picker.getByRole('button', { name: 'Browse…' }).click();
    await expect(picker.locator('.places .chip')).toHaveText([daemon.downloads, daemon.elsewhere]);
    await expect(picker.locator('.where')).toHaveText(daemon.downloads);
    await expect(picker.locator('.places .chip.on')).toHaveText(daemon.downloads);
    await expect(picker.locator('.note')).toHaveText('No directories in here.');
    await expect(picker.getByRole('button', { name: 'Up one level' })).toHaveCount(0);
    await look(app, 'add-browser-empty');

    await picker.locator('.chip', { hasText: daemon.elsewhere }).click();
    await expect(picker.locator('.where')).toHaveText(daemon.elsewhere);
    await expect(picker.locator('.places .chip.on')).toHaveText(daemon.elsewhere);
    await expect(picker.locator('.entry')).toHaveText(['mock-dir', 'mock-second']);
    await picker.getByRole('button', { name: 'mock-dir', exact: true }).click();
    await expect(picker.locator('.where')).toHaveText(join(daemon.elsewhere, 'mock-dir'));
    await expect(picker.locator('.entry')).toHaveText(['Up one level', 'inner']);
    await look(app, 'add-browser');
    // The path is drawn as it is written, its first stroke first.
    const [first, second] = await picker.locator('.where').evaluate((where) => {
      const left = (at: number) => {
        const range = document.createRange();
        const text = (where.querySelector('bdi') ?? where).firstChild!;
        range.setStart(text, at);
        range.setEnd(text, at + 1);
        return range.getBoundingClientRect().left;
      };
      return [left(0), left(1)];
    });
    expect.soft(first, 'the leading stroke of the path is drawn before what follows it').toBeLessThan(second);
    await picker.getByRole('button', { name: 'inner', exact: true }).click();
    await expect(picker.locator('.where')).toHaveText(join(daemon.elsewhere, 'mock-dir', 'inner'));
    await expect(picker.locator('.note')).toHaveText('No directories in here.');
    await picker.getByRole('button', { name: 'Up one level' }).click();
    await expect(picker.locator('.where')).toHaveText(join(daemon.elsewhere, 'mock-dir'));
    await picker.getByRole('button', { name: 'Use this directory' }).click();
    await expect(picker.locator('.panel')).toHaveCount(0);
    await expect(dialog.locator('#save-to')).toHaveValue(join(daemon.elsewhere, 'mock-dir'));

    // The browser starts where the field points, and closes by its own button too.
    await picker.getByRole('button', { name: 'Browse…' }).click();
    await expect(picker.locator('.where')).toHaveText(join(daemon.elsewhere, 'mock-dir'));
    await picker.getByRole('button', { name: 'Close the browser' }).click();
    await expect(picker.locator('.panel')).toHaveCount(0);

    // A directory that is not there yet can be chosen: it is made when something is saved to it.
    const fresh = join(daemon.elsewhere, 'mock-dir', 'not-yet');
    await dialog.locator('#save-to').fill(fresh);
    await picker.getByRole('button', { name: 'Browse…' }).click();
    await expect(picker.locator('.where')).toHaveText(fresh);
    await expect(picker.locator('.note')).toHaveText('Not there yet; it is made when something is saved to it.');
    await look(app, 'add-browser-not-there');
    await picker.getByRole('button', { name: 'Use this directory' }).click();
    await expect(dialog.locator('#save-to')).toHaveValue(fresh);

    await choose(app, [file('hello.torrent', HELLO)]);
    await dialog.locator('.btn.primary').click();
    await gone(app);
    await expect(row(app, 'hello')).toBeVisible();
    const added = await named(daemon, 'hello');
    expect((await daemon.json(`/torrents/${added.id}`)).download_dir).toBe(fresh);
  });

  test('a directory outside the locations is refused, in the browser and on adding', async ({ app, daemon }) => {
    const dialog = open(app);
    const picker = dialog.locator('.picker');
    const refusal = await daemon.request('GET', `/directories?path=${encodeURIComponent('/mock-outside')}`);
    expect(refusal.ok).toBe(false);
    const { error } = (await refusal.json()) as { error: string };

    await app.getByRole('button', { name: 'Add torrent' }).click();
    await dialog.locator('#save-to').fill('/mock-outside');
    // The browser cannot start there: it starts at the default directory, without a word.
    await picker.getByRole('button', { name: 'Browse…' }).click();
    await expect(picker.locator('.where')).toHaveText(daemon.downloads);
    await expect(picker.getByRole('alert')).toHaveCount(0);
    await look(app, 'add-browser-fallback');

    // A refusal while browsing is shown below what was listed last. The
    // browser itself only asks for directories it was told of, so the
    // daemon's answer to another one is put in the place of the next.
    await app.route(
      '**/api/v1/directories*',
      async (route) => route.fulfill({ response: await route.fetch({ url: `${daemon.origin}/api/v1/directories?path=%2Fmock-outside` }) }),
      { times: 1 },
    );
    await picker.locator('.chip', { hasText: daemon.elsewhere }).click();
    await expect(picker.getByRole('alert')).toHaveText(error);
    await expect(picker.locator('.where')).toHaveText(daemon.downloads);
    // It is written as the dialog writes what went wrong.
    const colours = await picker.getByRole('alert').evaluate((alert) => {
      const probe = document.createElement('span');
      probe.style.color = 'var(--err)';
      alert.append(probe);
      const colours = [getComputedStyle(alert).color, getComputedStyle(probe).color];
      probe.remove();
      return colours;
    });
    expect.soft(colours[0], 'the refusal has the colour of an error').toBe(colours[1]);
    await look(app, 'add-browser-refused');
    // The next directory that can be listed takes the refusal away.
    await picker.locator('.chip', { hasText: daemon.elsewhere }).click();
    await expect(picker.locator('.where')).toHaveText(daemon.elsewhere);
    await expect(picker.getByRole('alert')).toHaveCount(0);
    await picker.getByRole('button', { name: 'Close the browser' }).click();

    // The field still names the place outside: the daemon refuses to add there.
    await expect(dialog.locator('#save-to')).toHaveValue('/mock-outside');
    await dialog.locator('#magnet').fill(MAGNET);
    await dialog.locator('.btn.primary').click();
    await gone(app);
    await expect(app.locator('.toast.error')).not.toBeEmpty();
    await expect(app.locator('.toast.ok')).toHaveCount(0);
    expect(await torrents(daemon)).toEqual([]);
  });

  test('long names and many entries stay inside the dialog', async ({ app, daemon }) => {
    const dialog = open(app);
    const paths = Array.from({ length: 60 }, (_, index) => `${LONG}-${index}/inner-directory/${LONG}-${index}.bin`);
    await drop(app, [file(`${LONG}.torrent`, several(LONG, paths))]);
    await expect(dialog.locator('.inside-files li')).toHaveCount(60);
    await expect(dialog.locator('.inside-head .count')).toContainText('60 of 60');
    await dialog.locator('#save-to').fill(join(daemon.elsewhere, LONG, LONG));
    await dialog.locator('#add-label').fill('mock-label-of-thirty-two-letters');
    await dialog.locator('#magnet').fill(`${MAGNET}&tr=${'http%3A%2F%2Ftracker.example.invalid%2Fannounce&tr='.repeat(8)}`);
    await look(app, 'add-long');
    // The list of its files scrolls by itself.
    expect(await dialog.locator('.inside-files').evaluate((list) => list.scrollHeight > list.clientHeight && list.clientHeight <= 200)).toBe(true);

    // With the browser open on a long path too, everything can still be reached.
    mkdirSync(join(daemon.elsewhere, LONG, LONG), { recursive: true });
    for (let index = 0; index < 30; index += 1) mkdirSync(join(daemon.elsewhere, LONG, `${LONG}-${index}`));
    await dialog.locator('#save-to').fill(join(daemon.elsewhere, LONG));
    await dialog.locator('.picker').getByRole('button', { name: 'Browse…' }).click();
    await expect(dialog.locator('.picker .entry')).toHaveCount(32);
    // An entry half hidden where its list scrolls does not lie over the button below the list.
    await look(app, 'add-long-browser', /controls overlap: <button\.entry.* and <button\.btn> "Use this directory"/);
    await reachable(app, 'add, long', [
      dialog.locator('.picker').getByRole('button', { name: 'Use this directory' }),
      dialog.getByRole('button', { name: 'Cancel' }),
      dialog.locator('.btn.primary'),
    ]);
    await dialog.locator('.picker').getByRole('button', { name: 'Close the browser' }).click();

    // Many torrent files with long names: their list scrolls, and each can be taken out.
    await choose(app, Array.from({ length: 14 }, (_, index) => file(`${LONG}-${index}.torrent`, single(`mock-${index}`))));
    await expect(dialog.locator('.files li')).toHaveCount(15);
    await expect(dialog.locator('.btn.primary')).toHaveText('Add 16 torrents');
    await look(app, 'add-many');
    // The button that takes a file out again lies inside the dialog, however long the name.
    const [edge, button] = [(await dialog.boundingBox())!, (await dialog.locator('.files li .icon-btn').first().boundingBox())!];
    expect.soft(button.x + button.width, 'the button to take a file with a long name out lies inside the dialog').toBeLessThanOrEqual(edge.x + edge.width);
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await gone(app);
    expect(await torrents(daemon)).toEqual([]);
  });
});

test.describe('removing', () => {
  test('one torrent is removed with its data kept, after the question was declined twice', async ({ app, daemon }) => {
    const dialog = open(app);
    const id = await daemon.seed('mock-kept', 3000);
    await expect(row(app, 'mock-kept')).toBeVisible();
    await row(app, 'mock-kept').hover();
    await row(app, 'mock-kept').getByRole('button', { name: 'Remove' }).click();
    await expect(dialog.locator('#remove-title')).toHaveText('Remove this torrent?');
    await expect(dialog.locator('.name')).toHaveText(['mock-kept']);
    await expect(dialog.getByRole('checkbox')).not.toBeChecked();
    await expect(dialog.locator('.btn.danger')).toHaveText('Remove');
    await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeFocused();
    await look(app, 'remove-one');
    await reachable(app, 'remove', [dialog.getByRole('button', { name: 'Cancel' }), dialog.locator('.btn.danger')]);
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await gone(app);
    expect((await torrents(daemon)).map((torrent) => torrent.id)).toEqual([id]);

    // The Delete key asks about the torrent whose details are open; Escape declines.
    await row(app, 'mock-kept').locator('.open').click();
    await expect(app.locator('aside')).toContainText('mock-kept');
    await app.keyboard.press('Delete');
    await expect(dialog.locator('#remove-title')).toHaveText('Remove this torrent?');
    await app.keyboard.press('Escape');
    await gone(app);
    expect(await torrents(daemon)).toHaveLength(1);

    // From the details, and this time for good.
    await app.locator('aside').getByRole('button', { name: 'Remove' }).click();
    await dialog.locator('.btn.danger').click();
    await gone(app);
    await expect(app.locator('.toast.ok')).toHaveText('Removed mock-kept');
    await expect(row(app, 'mock-kept')).toHaveCount(0);
    await expect(app.locator('aside')).toHaveCount(0);
    expect(await torrents(daemon)).toEqual([]);
    expect(existsSync(join(daemon.downloads, 'mock-kept'))).toBe(true);
    expect(readFileSync(join(daemon.downloads, 'mock-kept'))).toHaveLength(3000);
  });

  test('one torrent is removed together with its data', async ({ app, daemon }) => {
    const dialog = open(app);
    await daemon.seed('mock-deleted', { 'a.bin': 2000, 'inner/b.bin': 4000 });
    await daemon.write('mock-bystander.bin', 100);
    await row(app, 'mock-deleted').hover();
    await row(app, 'mock-deleted').getByRole('button', { name: 'Remove' }).click();
    await dialog.getByLabel('Also delete the downloaded files from disk').check();
    await expect(dialog.locator('.btn.danger')).toHaveText('Remove and delete files');
    await look(app, 'remove-delete');
    await dialog.locator('.btn.danger').click();
    await gone(app);
    await expect(row(app, 'mock-deleted')).toHaveCount(0);
    expect(await torrents(daemon)).toEqual([]);
    await expect.poll(() => existsSync(join(daemon.downloads, 'mock-deleted', 'a.bin'))).toBe(false);
    await expect.poll(() => existsSync(join(daemon.downloads, 'mock-deleted', 'inner', 'b.bin'))).toBe(false);
    // What no torrent owned is left alone.
    expect(existsSync(join(daemon.downloads, 'mock-bystander.bin'))).toBe(true);
  });

  test('several torrents are removed at once, with the first few named', async ({ app, daemon }) => {
    const dialog = open(app);
    await daemon.seed('mock-seed-one', 2000);
    await daemon.seed('mock-seed-two', { 'a.bin': 2000 });
    for (let index = 0; index < 5; index += 1) await daemon.add(single(`mock-${index}`));
    await expect(app.locator('li.row')).toHaveCount(7);

    // Two of them, kept on disk.
    for (const name of ['mock-0', 'mock-seed-one']) {
      await row(app, name).hover();
      await row(app, name).locator('.mark').click();
    }
    const bulk = app.locator('header.bulk');
    await bulk.getByRole('button', { name: 'Remove' }).click();
    await expect(dialog.locator('#remove-title')).toHaveText('Remove 2 torrents?');
    await expect(dialog.locator('.name')).toHaveCount(2);
    await look(app, 'remove-two');
    await dialog.locator('.btn.danger').click();
    await gone(app);
    await expect(app.locator('.toast.ok')).toHaveText('Removed 2 torrents');
    await expect(app.locator('li.row')).toHaveCount(5);
    expect((await torrents(daemon)).map((torrent) => torrent.name).sort()).toEqual(['mock-1', 'mock-2', 'mock-3', 'mock-4', 'mock-seed-two']);
    expect(existsSync(join(daemon.downloads, 'mock-seed-one'))).toBe(true);

    // The rest, more than are named, by the Delete key and with their data.
    await daemon.add(single(LONG));
    await daemon.add(single('mock-5'));
    await expect(app.locator('li.row')).toHaveCount(7);
    await app.locator('body').press('Control+a');
    await expect(bulk).toBeVisible();
    await app.keyboard.press('Delete');
    await expect(dialog.locator('#remove-title')).toHaveText('Remove 7 torrents?');
    await expect(dialog.locator('.name')).toHaveCount(6);
    await expect(dialog.locator('.name').last()).toHaveText('and 2 more');
    await dialog.getByRole('checkbox').check();
    await look(app, 'remove-several');
    await reachable(app, 'remove, several', [dialog.getByRole('button', { name: 'Cancel' }), dialog.locator('.btn.danger')]);
    await dialog.locator('.btn.danger').click();
    await gone(app);
    await expect(app.locator('.toast.ok', { hasText: 'Removed 7 torrents' })).toBeVisible();
    await expect(app.locator('li.row')).toHaveCount(0);
    expect(await torrents(daemon)).toEqual([]);
    await expect.poll(() => existsSync(join(daemon.downloads, 'mock-seed-two', 'a.bin'))).toBe(false);
    expect(existsSync(join(daemon.downloads, 'mock-seed-one'))).toBe(true);
  });

  test('a long name is broken inside the question', async ({ app, daemon }) => {
    const dialog = open(app);
    await daemon.add(single(LONG));
    await row(app, LONG).hover();
    await row(app, LONG).getByRole('button', { name: 'Remove' }).click();
    await expect(dialog.locator('.name')).toHaveText(LONG);
    await look(app, 'remove-long');
    await reachable(app, 'remove, long', [dialog.getByRole('button', { name: 'Cancel' }), dialog.locator('.btn.danger')]);
    await app.keyboard.press('Escape');
    await gone(app);
    expect(await torrents(daemon)).toHaveLength(1);
  });
});

test.describe('making a torrent', () => {
  const start = async (page: Page) => {
    await page.getByRole('button', { name: 'Make a torrent' }).click();
    await expect(open(page).locator('#create-title')).toHaveText('Make a torrent');
    await expect(open(page).locator('.where')).toBeVisible();
  };
  const entry = (page: Page, name: string) => open(page).locator('.panel .entry').filter({ hasText: new RegExp(`^${name}`) });
  const pick = (page: Page, name: string) => open(page).getByRole('button', { name: `Make the torrent of the directory ${name}`, exact: true });

  test('the dialog opens by the button and the palette, and browses both locations', async ({ app, daemon }) => {
    const dialog = open(app);
    await app.getByRole('button', { name: 'Make a torrent' }).click();
    await expect(dialog.locator('#create-title')).toHaveText('Make a torrent');
    await expect(dialog.locator('.chosen')).toHaveText('Choose a file, or a directory with Choose.');
    await expect(dialog.getByRole('button', { name: 'Make the torrent', exact: true })).toBeDisabled();
    await expect(dialog.locator('.places .chip')).toHaveText([daemon.downloads, daemon.elsewhere]);
    await expect(dialog.locator('.where')).toHaveText(daemon.downloads);
    await expect(dialog.locator('.panel .note')).toHaveText('Nothing in here.');
    await expect(dialog.locator('.made')).toHaveCount(0);
    await look(app, 'create-empty');
    await reachable(app, 'create, empty', [dialog.getByRole('button', { name: 'Close' }), dialog.getByRole('button', { name: 'Make the torrent', exact: true })]);
    await dialog.getByRole('button', { name: 'Close' }).click();
    await gone(app);

    daemon.write('mock-data/a.bin', 40_000);
    daemon.write('mock-data/inner/b.bin', 70_000);
    daemon.write('mock-file.bin', 50_000);
    mkdirSync(join(daemon.downloads, 'mock-empty'));
    daemon.write('other/c.bin', 1000, daemon.elsewhere);
    await command(app, 'make a torrent', 'Make a torrent of data on the server');
    await expect(dialog.locator('#create-title')).toBeVisible();
    await expect(dialog.locator('.places .chip.on')).toHaveText(daemon.downloads);
    await expect(dialog.locator('.panel .entry')).toHaveText(['mock-data/', 'mock-empty/', /^mock-file\.bin/]);
    await expect(dialog.getByRole('button', { name: 'Up one level' })).toHaveCount(0);
    await expect(entry(app, 'mock-file.bin').locator('.size')).toHaveText(/^48\.8 KiB$/);
    await look(app, 'create-listed');

    // Down into directories and up again.
    await entry(app, 'mock-data/').click();
    await expect(dialog.locator('.where')).toHaveText(join(daemon.downloads, 'mock-data'));
    await expect(dialog.locator('.panel .entry')).toHaveText(['Up one level', 'inner/', /^a\.bin/]);
    await entry(app, 'inner/').click();
    await expect(dialog.locator('.where')).toHaveText(join(daemon.downloads, 'mock-data', 'inner'));
    await expect(dialog.locator('.panel .entry')).toHaveText(['Up one level', /^b\.bin/]);
    await dialog.getByRole('button', { name: 'Up one level' }).click();
    await dialog.getByRole('button', { name: 'Up one level' }).click();
    await expect(dialog.locator('.where')).toHaveText(daemon.downloads);
    await entry(app, 'mock-empty/').click();
    await expect(dialog.locator('.panel .note')).toHaveText('Nothing in here.');

    // A file of the second location is chosen by itself.
    await dialog.locator('.chip', { hasText: daemon.elsewhere }).click();
    await expect(dialog.locator('.places .chip.on')).toHaveText(daemon.elsewhere);
    await entry(app, 'other/').click();
    await entry(app, 'c.bin').click();
    await expect(entry(app, 'c.bin')).toHaveAttribute('aria-pressed', 'true');
    await expect(dialog.locator('.chosen')).toHaveText(`Chosen: ${join(daemon.elsewhere, 'other', 'c.bin')}`);
    await expect(dialog.getByRole('button', { name: 'Make the torrent', exact: true })).toBeEnabled();

    // A directory is chosen with its own button, and one choice replaces the other.
    await dialog.locator('.chip', { hasText: daemon.downloads }).click();
    await pick(app, 'mock-data').click();
    await expect(pick(app, 'mock-data')).toHaveAttribute('aria-pressed', 'true');
    await expect(dialog.locator('.chosen')).toHaveText(`Chosen: ${join(daemon.downloads, 'mock-data')}`);
    await look(app, 'create-directory-chosen');
    await entry(app, 'mock-file.bin').click();
    await expect(pick(app, 'mock-data')).toHaveAttribute('aria-pressed', 'false');
    await expect(entry(app, 'mock-file.bin')).toHaveAttribute('aria-pressed', 'true');
    await expect(dialog.locator('.chosen')).toHaveText(`Chosen: ${join(daemon.downloads, 'mock-file.bin')}`);
    await look(app, 'create-file-chosen');

    await app.keyboard.press('Escape');
    await gone(app);
    expect(await creations(daemon)).toEqual([]);
  });

  test('trackers in tiers, web seeds and the other choices are in the torrent file, which is downloaded and forgotten', async ({ app, daemon }) => {
    const dialog = open(app);
    daemon.write('mock-file.bin', 50_000);
    await start(app);
    await entry(app, 'mock-file.bin').click();
    await dialog.locator('#create-trackers').fill(
      'http://tracker.example.invalid/announce\n  udp://tracker.example.invalid:6969/announce  \n\n   \n\nhttps://backup.example.invalid/announce\n',
    );
    await dialog.locator('#create-seeds').fill('https://seed.example.invalid/mock-data/\n\n  http://seed.example.invalid/mock-data/\n');
    await expect(dialog.locator('#create-format')).toHaveValue('v1');
    await dialog.locator('#create-piece').selectOption({ label: '32 KiB' });
    await dialog.locator('#create-comment').fill('  A mock comment  ');
    await dialog.locator('#create-source').fill('MOCK');
    await dialog.getByLabel('Private: peers through its trackers only').check();
    await expect(dialog.locator('#create-label')).toBeVisible();
    await dialog.getByLabel('Add it here once it is made').uncheck();
    await expect(dialog.locator('#create-label')).toHaveCount(0);
    await look(app, 'create-filled');

    const creation = await make(app, daemon);
    expect(creation).toMatchObject({ path: join(daemon.downloads, 'mock-file.bin'), format: 'v1', stage: 'done', done: 50_000, total: 50_000, error: null, added: false });
    expect(creation.torrent).toMatch(/^[0-9a-f]{40}$/);
    const item = dialog.locator('.made li');
    await expect(dialog.locator('h3')).toHaveText('Made since the daemon started');
    await expect(item).toHaveCount(1);
    await expect(item.locator('.name')).toHaveText('mock-file.bin');
    await expect(item.locator('.name')).toHaveAttribute('title', creation.path);
    await expect(item.locator('.stage')).toHaveText('Made');
    await expect(item.locator('progress')).toHaveCount(0);
    const link = item.getByRole('link', { name: 'Download the torrent file' });
    await expect(link).toHaveAttribute('href', `/api/v1/creations/${creation.id}/file`);
    await look(app, 'create-made');
    await reachable(app, 'create, made', [dialog.getByRole('button', { name: 'Close' }), dialog.getByRole('button', { name: 'Make the torrent', exact: true }), item.getByRole('button', { name: 'Forget' })]);

    const { raw, meta } = await made(daemon, creation.id);
    expect(raw.includes('mock-file.bin')).toBe(true);
    expect(meta.info).toMatchObject({ name: 'mock-file.bin', length: 50_000, 'piece length': 32_768, private: 1, source: 'MOCK' });
    expect(meta.info.pieces).toHaveLength(40);
    expect(meta.info['meta version']).toBeUndefined();
    expect(meta.comment).toBe('A mock comment');
    expect(meta.announce).toBe('http://tracker.example.invalid/announce');
    expect(meta['announce-list']).toEqual([['http://tracker.example.invalid/announce', 'udp://tracker.example.invalid:6969/announce'], ['https://backup.example.invalid/announce']]);
    expect(meta['url-list']).toEqual(['https://seed.example.invalid/mock-data/', 'http://seed.example.invalid/mock-data/']);
    // Not added, as asked.
    expect(await torrents(daemon)).toEqual([]);

    // The link hands out the same file, under the name of the data.
    const download = app.waitForEvent('download');
    await link.click();
    const fetched = await download;
    expect(readFileSync(await fetched.path()).equals(raw)).toBe(true);
    expect.soft(fetched.suggestedFilename(), 'the name the file is saved under').toBe('mock-file.bin.torrent');

    await item.getByRole('button', { name: 'Forget' }).click();
    await expect(dialog.locator('.made')).toHaveCount(0);
    await expect(dialog.locator('h3')).toHaveCount(0);
    expect(await creations(daemon)).toEqual([]);
    expect((await daemon.request('GET', `/creations/${creation.id}/file`)).status).toBe(404);
  });

  test('each format makes a torrent of its kind', async ({ app, daemon }) => {
    const dialog = open(app);
    daemon.write('mock-data/a.bin', 40_000);
    daemon.write('mock-data/inner/b.bin', 70_000);
    await start(app);
    await pick(app, 'mock-data').click();
    await dialog.getByLabel('Add it here once it is made').uncheck();
    expect(await dialog.locator('#create-format option').allInnerTexts()).toEqual([
      'Version 1: every client reads it',
      'Both: version 1 and 2 in one file',
      'Version 2 alone: newer clients only',
    ]);
    const seen: Record<string, any> = {};
    for (const format of ['v1', 'hybrid', 'v2']) {
      await dialog.locator('#create-format').selectOption(format);
      const creation = await make(app, daemon);
      expect(creation).toMatchObject({ path: join(daemon.downloads, 'mock-data'), format, stage: 'done', added: false, done: 110_000, total: 110_000 });
      seen[format] = (await made(daemon, creation.id)).meta.info;
      expect(seen[format].name).toBe('mock-data');
    }
    await expect(dialog.locator('.made li')).toHaveCount(3);
    await expect(dialog.locator('.made .stage')).toHaveText(['Made', 'Made', 'Made']);
    expect([typeof seen.v1.pieces, seen.v1['meta version'], seen.v1['file tree']]).toEqual(['string', undefined, undefined]);
    expect(seen.v1.files.map((one: any) => one.path.join('/')).sort()).toEqual(['a.bin', 'inner/b.bin']);
    expect([typeof seen.hybrid.pieces, seen.hybrid['meta version'], Object.keys(seen.hybrid['file tree']).sort()]).toEqual(['string', 2, ['a.bin', 'inner']]);
    expect([seen.v2.pieces, seen.v2.files, seen.v2['meta version'], Object.keys(seen.v2['file tree']).sort()]).toEqual([undefined, undefined, 2, ['a.bin', 'inner']]);
    // The three have torrents of their own.
    expect(new Set((await creations(daemon)).map((one) => one.torrent)).size).toBe(3);
    await look(app, 'create-made-three');
  });

  test('each piece length offered is the one the torrent has', async ({ app, daemon }) => {
    const dialog = open(app);
    daemon.write('mock-file.bin', 50_000);
    await start(app);
    await entry(app, 'mock-file.bin').click();
    await dialog.getByLabel('Add it here once it is made').uncheck();
    const offered = await dialog.locator('#create-piece option').allInnerTexts();
    expect(offered).toEqual(['By the size of the data', '16 KiB', '32 KiB', '64 KiB', '128 KiB', '256 KiB', '512 KiB', '1 MiB', '2 MiB', '4 MiB', '8 MiB', '16 MiB']);
    await expect(dialog.locator('#create-piece')).toHaveValue('0');
    for (const label of offered) {
      await dialog.locator('#create-piece').selectOption({ label });
      const creation = await make(app, daemon);
      const length = (await made(daemon, creation.id)).meta.info['piece length'];
      const [, count, unit] = /^(\d+) (KiB|MiB)$/.exec(label) ?? [];
      if (count) expect(length, label).toBe(Number(count) * (unit === 'MiB' ? 1024 * 1024 : 1024));
      else expect(length >= 16_384 && Number.isInteger(Math.log2(length)), `a power of two, by the size: ${length}`).toBe(true);
      // The daemon keeps only so many; each is forgotten once it was looked at.
      await dialog.locator('.made li').getByRole('button', { name: 'Forget' }).click();
      await expect(dialog.locator('.made')).toHaveCount(0);
    }
    expect(await creations(daemon)).toEqual([]);
  });

  test('a torrent made to be added seeds here under its label, and is not added twice', async ({ app, daemon }) => {
    const dialog = open(app);
    daemon.write('mock-data/a.bin', 40_000);
    daemon.write('mock-data/inner/b.bin', 70_000);
    await daemon.add(HELLO);
    await daemon.request('PUT', `/torrents/${(await named(daemon, 'hello')).id}/label`, { label: 'mock-known' });
    await expect(row(app, 'hello').locator('.chip')).toHaveText('mock-known');
    await start(app);
    await pick(app, 'mock-data').click();
    await expect(dialog.getByLabel('Add it here once it is made')).toBeChecked();
    // The labels in use are offered.
    await expect(dialog.locator('#create-label')).toHaveAttribute('list', 'create-labels');
    await expect(dialog.locator('#create-labels option')).toHaveAttribute('value', 'mock-known');
    await dialog.locator('#create-label').fill('mock-made');
    await dialog.locator('#create-trackers').fill('http://tracker.example.invalid/announce');

    const first = await make(app, daemon);
    await expect.poll(async () => (await creations(daemon))[0].added).toBe(true);
    const item = dialog.locator('.made li');
    await expect(item.locator('.stage')).toHaveText('Made, added');
    await expect(item.locator('.hint.problem')).toHaveCount(0);
    await expect(item.getByRole('link', { name: 'Download the torrent file' })).toBeVisible();
    await look(app, 'create-added');
    const added = await daemon.until(first.torrent, (torrent) => torrent.state === 'seeding');
    expect([added.name, added.label, added.size, added.left]).toEqual(['mock-data', 'mock-made', 110_000, 0]);
    const detail = await daemon.json(`/torrents/${first.torrent}`);
    expect([detail.download_dir, detail.trackers]).toEqual([daemon.downloads, [['http://tracker.example.invalid/announce']]]);
    // The list behind the dialog has it, seeding.
    await expect(row(app, 'mock-data').locator('.state')).toHaveText('Seeding');
    await expect(row(app, 'mock-data').locator('.chip')).toHaveText('mock-made');

    // The same data once more: made, but the daemon has that torrent already.
    const second = await make(app, daemon);
    expect(second.torrent).toBe(first.torrent);
    await expect(item).toHaveCount(2);
    await expect(item.first().locator('.hint.problem')).toHaveText(/made, but not added.*already/);
    await expect(item.first().locator('.stage')).toHaveText('Made');
    await expect(item.last().locator('.stage')).toHaveText('Made, added');
    const again = (await creations(daemon)).find((one) => one.id === second.id);
    expect([again.added, again.stage]).toEqual([false, 'done']);
    expect(again.error).toMatch(/already/);
    expect((await torrents(daemon)).filter((torrent) => torrent.name === 'mock-data')).toHaveLength(1);
    await look(app, 'create-added-twice');

    // Without a label it is added with none.
    daemon.write('mock-file.bin', 50_000);
    await dialog.locator('.chip', { hasText: daemon.downloads }).click();
    await entry(app, 'mock-file.bin').click();
    await dialog.locator('#create-label').fill('   ');
    const third = await make(app, daemon);
    const plain = await daemon.until(third.torrent, (torrent) => torrent.state === 'seeding');
    expect([plain.name, plain.label]).toEqual(['mock-file.bin', null]);
    await dialog.getByRole('button', { name: 'Close' }).click();
    await gone(app);
    await expect(app.locator('li.row')).toHaveCount(3);
  });

  test('what the daemon refuses is said in the dialog, and nothing is made', async ({ app, daemon }) => {
    const dialog = open(app);
    const full = daemon.write('mock-file.bin', 50_000);
    await start(app);
    await entry(app, 'mock-file.bin').click();
    const alert = dialog.locator('form').getByRole('alert');

    const refused = async (body: Record<string, unknown>) => {
      const answer = await daemon.request('POST', '/creations', { path: full, add: false, ...body });
      expect(answer.ok).toBe(false);
      return ((await answer.json()) as { error: string }).error;
    };
    await dialog.locator('#create-trackers').fill('http://tracker.example.invalid/announce\nnot an address');
    await dialog.getByRole('button', { name: 'Make the torrent', exact: true }).click();
    await expect(alert).toHaveText(await refused({ trackers: [['not an address']] }));
    await expect(alert).toContainText('not an address');
    await look(app, 'create-refused');
    await reachable(app, 'create, refused', [dialog.getByRole('button', { name: 'Close' }), dialog.getByRole('button', { name: 'Make the torrent', exact: true })]);

    await dialog.locator('#create-trackers').fill('');
    await dialog.locator('#create-seeds').fill('ftp://seed.example.invalid/mock-data/');
    await dialog.getByRole('button', { name: 'Make the torrent', exact: true }).click();
    await expect(alert).toHaveText(await refused({ web_seeds: ['ftp://seed.example.invalid/mock-data/'] }));

    await dialog.locator('#create-seeds').fill('');

    // The fields hold no more than the daemon takes.
    await expect(dialog.locator('#create-comment')).toHaveAttribute('maxlength', '1000');
    await expect(dialog.locator('#create-source')).toHaveAttribute('maxlength', '100');
    await expect(dialog.locator('#create-label')).toHaveAttribute('maxlength', '32');

    // The data is gone between the choice and the making.
    rmSync(full);
    await dialog.getByRole('button', { name: 'Make the torrent', exact: true }).click();
    await expect(alert).toHaveText('there is no file or directory at that path');
    expect(await creations(daemon)).toEqual([]);
    await expect(dialog.locator('.made')).toHaveCount(0);

    // Put right, the refusal goes and the torrent is made.
    daemon.write('mock-file.bin', 50_000);
    await make(app, daemon);
    await expect(alert).toHaveCount(0);
    await expect(dialog.locator('.made .stage')).toHaveText('Made, added');
  });

  test('a torrent in the making shows how far it is, another waits for its turn, and both are stopped', async ({ app, daemon }) => {
    const dialog = open(app);
    // Much to read, and nothing of it on the disk.
    const large = openSync(join(daemon.downloads, 'mock-large.bin'), 'w');
    ftruncateSync(large, 48 * 1024 ** 3);
    closeSync(large);
    daemon.write('mock-file.bin', 50_000);
    await start(app);
    await expect(entry(app, 'mock-large.bin').locator('.size')).toHaveText('48.0 GiB');
    await entry(app, 'mock-large.bin').click();
    await dialog.locator('#create-format').selectOption('hybrid');
    await dialog.getByLabel('Add it here once it is made').uncheck();
    const reading = await make(app, daemon, 'hashing');
    const item = dialog.locator('.made li');
    await expect(item.locator('.stage')).toHaveText(/^Reading the data: \d+ %$/);
    await expect(item.locator('progress')).toHaveAttribute('aria-label', 'How much of mock-large.bin is read');
    await expect(item.getByRole('button', { name: 'Stop' })).toBeVisible();
    await expect(item.getByRole('link')).toHaveCount(0);
    expect((await daemon.request('GET', `/creations/${reading.id}/file`)).ok).toBe(false);

    // One is read at a time.
    await entry(app, 'mock-file.bin').click();
    const waiting = await make(app, daemon, 'waiting');
    await expect(item).toHaveCount(2);
    await expect(item.first().locator('.name')).toHaveText('mock-file.bin');
    await expect(item.first().locator('.stage')).toHaveText('Waiting for its turn');
    await expect(item.first().locator('progress')).toHaveAttribute('value', '0');
    await look(app, 'create-working');
    await reachable(app, 'create, working', [dialog.getByRole('button', { name: 'Close' }), item.first().getByRole('button', { name: 'Stop' }), item.last().getByRole('button', { name: 'Stop' })]);

    // The share that is read grows, in the dialog as in the daemon.
    const share = async () => Number(/(\d+) %/.exec(await item.last().locator('.stage').innerText())?.[1] ?? -1);
    await expect.poll(share, { timeout: 30_000 }).toBeGreaterThan(0);
    const now = (await creations(daemon)).find((one) => one.id === reading.id);
    expect(now.total).toBe(48 * 1024 ** 3);
    expect(now.done).toBeGreaterThan(0);
    expect(Number(await item.last().locator('progress').getAttribute('value'))).toBeGreaterThan(0);

    await item.first().getByRole('button', { name: 'Stop' }).click();
    await expect(item).toHaveCount(1);
    expect((await creations(daemon)).map((one) => one.id)).toEqual([reading.id]);
    await item.getByRole('button', { name: 'Stop' }).click();
    await expect(dialog.locator('.made')).toHaveCount(0);
    expect(await creations(daemon)).toEqual([]);
    void waiting;

    // The reading has ended indeed: the next torrent has its turn at once.
    const next = await make(app, daemon);
    expect(next.path).toBe(join(daemon.downloads, 'mock-file.bin'));
    await expect(item.locator('.stage')).toHaveText('Made');
  });

  test('long names and many entries stay inside the dialog', async ({ app, daemon }) => {
    const dialog = open(app);
    daemon.write(join(LONG, `${LONG}.bin`), 3000);
    for (let index = 0; index < 40; index += 1) daemon.write(join(LONG, `mock-${String(index).padStart(2, '0')}.bin`), 100 + index);
    for (let index = 0; index < 12; index += 1) mkdirSync(join(daemon.downloads, LONG, `${LONG}-${index}`));
    await start(app);
    await expect(entry(app, LONG)).toBeVisible();
    await look(app, 'create-long-directory');
    await entry(app, LONG).click();
    await expect(dialog.locator('.panel .entry')).toHaveCount(1 + 12 + 41);
    // The list scrolls by itself.
    expect(await dialog.locator('.panel ul').evaluate((list) => list.scrollHeight > list.clientHeight)).toBe(true);
    await entry(app, `${LONG}.bin`).click();
    await expect(dialog.locator('.chosen')).toHaveText(`Chosen: ${join(daemon.downloads, LONG, `${LONG}.bin`)}`);
    await dialog.locator('#create-trackers').fill(`http://tracker.example.invalid/${LONG}/${LONG}/announce`);
    await dialog.locator('#create-comment').fill(`${LONG} ${LONG}`);
    await dialog.locator('#create-source').fill(LONG.slice(0, 100));
    await dialog.getByLabel('Add it here once it is made').uncheck();
    await look(app, 'create-long');
    await reachable(app, 'create, long', [pick(app, `${LONG}-0`), dialog.getByRole('button', { name: 'Close' }), dialog.getByRole('button', { name: 'Make the torrent', exact: true })]);

    // Many made, the long one among them: the dialog scrolls as a whole.
    await make(app, daemon);
    for (let index = 0; index < 7; index += 1) {
      const answer = await daemon.request('POST', '/creations', { path: join(daemon.downloads, LONG, `mock-0${index}.bin`), add: false, format: 'v1', trackers: [], web_seeds: [], private: false });
      expect(answer.status).toBe(202);
    }
    await expect(dialog.locator('.made li')).toHaveCount(8, { timeout: 15_000 });
    await expect(dialog.locator('.made .stage')).toHaveText(Array(8).fill('Made'), { timeout: 15_000 });
    await dialog.locator('.made li').last().scrollIntoViewIfNeeded();
    await look(app, 'create-long-made');
    const box = (await dialog.boundingBox())!;
    expect(box.y >= 0 && box.y + box.height <= app.viewportSize()!.height, 'the dialog is no taller than the window').toBe(true);
    await reachable(app, 'create, many made', [
      dialog.getByRole('button', { name: 'Close' }),
      dialog.getByRole('button', { name: 'Make the torrent', exact: true }),
      dialog.locator('.made li').last().getByRole('button', { name: 'Forget' }),
      dialog.locator('.made li').last().getByRole('link'),
    ]);
  });
});

test.describe('the history of the rates', () => {
  test('it opens from the rates and the palette, reads out a moment, and shows the totals', async ({ app, daemon }) => {
    const dialog = open(app);
    await app.locator('button.rates').click();
    await expect(dialog.locator('#history-title')).toHaveText('Transfers');
    await expect(dialog.getByRole('button', { name: 'Close' })).toBeFocused();
    const [recent, day] = [dialog.getByRole('button', { name: 'Last 5 minutes' }), dialog.getByRole('button', { name: 'Last 24 hours' })];
    await expect(recent).toHaveAttribute('aria-pressed', 'true');
    await expect(day).toHaveAttribute('aria-pressed', 'false');

    // Totals, as the daemon counts them.
    const history = await daemon.json('/history');
    expect(history.recent.step_secs).toBeGreaterThan(0);
    await expect(dialog.locator('.totals dt')).toHaveText(['Downloaded', 'Uploaded', 'Ratio']);
    await expect(dialog.locator('.totals dd')).toHaveText(['0 B', '0 B', history.total_downloaded > 0 ? /^\d+\.\d\d$/ : '—']);
    const since = new Date(history.totals_since * 1000);
    await expect(dialog.locator('.hint')).toContainText(`Totals count from`);
    await expect(dialog.locator('.hint')).toContainText(String(since.getFullYear()));

    // Two readings make a line; they come a second apart.
    const chart = dialog.locator('svg');
    await expect(chart.locator('polyline.down')).toBeAttached({ timeout: 15_000 });
    await expect(chart.locator('polyline.up')).toBeAttached();
    await expect(chart).toHaveAttribute('aria-label', /over the last five minutes/);
    await expect(dialog.locator('thead th')).toHaveText(['Direction', 'Now', 'Average', 'Peak']);
    await expect(dialog.locator('tbody th')).toHaveText(['Download', 'Upload']);
    // Nothing is transferred: a rate of nothing is a dash.
    await expect(dialog.locator('tbody td')).toHaveText(Array(6).fill('—'));
    await expect(chart.locator('text.axis').last()).toHaveText('now');
    await look(app, 'history');

    // Under the pointer, and gone when it leaves.
    // (Where the chart lies is asked anew at each try: the dialog settles after the look at it.)
    const tip = dialog.locator('.tip');
    let box = (await chart.boundingBox())!;
    await expect(async () => {
      box = (await chart.boundingBox())!;
      await app.mouse.move(box.x + box.width - 9, box.y + 50);
      await expect(tip.locator('.when')).toHaveText('now', { timeout: 1500 });
    }).toPass({ timeout: 15_000 });
    await expect(tip.locator('.value')).toHaveText(['— down', '— up']);
    await expect(chart.locator('.hair')).toHaveCount(1);
    await expect(chart.locator('circle.dot')).toHaveCount(2);
    // The readout lies inside the dialog, on the side that has room.
    const inside = async () => {
      const [outer, inner] = [(await dialog.boundingBox())!, (await tip.boundingBox())!];
      return inner.x >= outer.x && inner.x + inner.width <= outer.x + outer.width;
    };
    expect(await inside()).toBe(true);
    await look(app, 'history-readout');
    await app.mouse.move(box.x + 79, box.y + 50);
    await expect(tip.locator('.when')).toHaveText(/ago$/);
    expect(await inside()).toBe(true);
    await app.mouse.move(box.x + box.width / 2, box.y + box.height + 150);
    await expect(tip).toHaveCount(0);

    // By the keys: the newest first, then back, to the oldest and the newest again.
    await chart.focus();
    await chart.press('ArrowLeft');
    await expect(tip.locator('.when')).toHaveText(/^\d+ s ago$/);
    await chart.press('End');
    await expect(tip.locator('.when')).toHaveText('now');
    await chart.press('Home');
    await expect(tip.locator('.when')).toHaveText(/ago$/);
    // (Both are read anew at each try: the oldest moment grows older by the second.)
    await expect.poll(async () => (await tip.locator('.when').innerText()) === (await chart.locator('text.axis').nth(3).innerHTML())).toBe(true);
    await chart.press('ArrowRight');
    await expect(tip.locator('.when')).toHaveText(/ago$|^now$/);
    await dialog.getByRole('button', { name: 'Close' }).focus();
    await expect(tip).toHaveCount(0);

    // The day has a reading a minute: nothing to draw at first.
    await day.click();
    await expect(day).toHaveAttribute('aria-pressed', 'true');
    await expect(recent).toHaveAttribute('aria-pressed', 'false');
    if ((await daemon.json('/history')).day.down.length < 2) {
      await expect(dialog.locator('.empty')).toHaveText('Nothing to draw yet: the readings begin when the daemon starts.');
      await expect(dialog.locator('svg')).toHaveCount(0);
    } else {
      await expect(chart).toHaveAttribute('aria-label', /over the last day/);
    }
    await expect(dialog.locator('tbody th')).toHaveText(['Download', 'Upload']);
    await look(app, 'history-day');
    await reachable(app, 'history', [recent, day, dialog.getByRole('button', { name: 'Close' })]);
    await recent.click();
    await expect(chart.locator('polyline.down')).toBeAttached();

    await dialog.getByRole('button', { name: 'Close' }).click();
    await gone(app);

    await command(app, 'transfer history', 'Show the transfer history');
    await expect(dialog.locator('#history-title')).toBeVisible();
    await app.keyboard.press('Escape');
    await gone(app);
  });

  test('a history that cannot be loaded is said to be so', async ({ app }) => {
    const dialog = open(app);
    await app.route('**/api/v1/history', (route) => route.abort());
    await app.locator('button.rates').click();
    await expect(dialog.locator('.hint')).toHaveText('The history could not be loaded.');
    await look(app, 'history-not-loaded');
    // It is tried again, and shown once it comes.
    await app.unroute('**/api/v1/history');
    await expect(dialog.locator('.totals')).toBeVisible();
    await dialog.getByRole('button', { name: 'Close' }).click();
    await gone(app);
  });
});

test.describe('the log', () => {
  /** A login that fails: the daemon warns of it. */
  const fail = (daemon: Daemon) =>
    fetch(`${daemon.origin}/api/v1/login`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ password: 'not the password' }) });

  test('it opens from the palette and the settings, newest first, and can be held to what went wrong', async ({ app, daemon }) => {
    const dialog = open(app);
    const quiet = (await daemon.json<any[]>('/log')).every((line) => line.level === 'info');
    await command(app, 'show the log', 'Show the log');
    await expect(dialog.locator('#log-title')).toHaveText('Log');
    await expect(dialog.getByRole('button', { name: 'Close' })).toBeFocused();
    const lines = dialog.locator('.lines li');
    // The daemon said at least that it listens.
    await expect(lines.filter({ hasText: 'listening' }).first()).toBeVisible();
    await expect(lines.filter({ hasText: 'listening' }).first().locator('.level')).toHaveText('Note');
    await expect(dialog.locator('> .hint')).toContainText('newest first');
    const only = dialog.getByLabel('Warnings and errors only');
    await expect(only).not.toBeChecked();
    if (quiet) {
      await only.check();
      await expect(dialog.locator('.lines')).toHaveCount(0);
      await expect(dialog.locator('.hint').first()).toHaveText('No warnings or errors since the daemon started.');
      await look(app, 'log-nothing-wrong');
      await only.uncheck();
    }
    await look(app, 'log');
    await dialog.getByRole('button', { name: 'Close' }).click();
    await gone(app);

    // Something goes wrong, and something is done.
    expect((await fail(daemon)).status).toBe(401);
    daemon.write('mock-file.bin', 2000);
    for (let index = 0; index < 30; index += 1) {
      const answer = await daemon.request('POST', '/creations', { path: join(daemon.downloads, 'mock-file.bin'), add: false, comment: `mock ${index}` });
      expect(answer.status).toBe(202);
    }
    await expect.poll(async () => (await creations(daemon)).every((one) => one.stage === 'done')).toBe(true);

    await app.locator('button[aria-label="Settings"]').click();
    await dialog.locator('.show-log').click();
    await expect(dialog.locator('#log-title')).toHaveText('Log');
    const warning = lines.filter({ hasText: 'failed password check' }).first();
    await expect(warning).toHaveClass(/warning/);
    await expect(warning.locator('.level')).toHaveText('Warning');
    await expect(warning.locator('.when')).not.toBeEmpty();
    await expect(lines.filter({ hasText: 'made a torrent' }).first()).toHaveClass(/info/);
    // As many lines as the daemon has, the newest on top.
    const kept = await daemon.json<any[]>('/log');
    expect(kept.length).toBeGreaterThan(30);
    await expect(lines).toHaveCount(kept.length);
    await expect(lines.first().locator('.text')).toHaveText(kept.at(-1).text);
    await expect(lines.last().locator('.text')).toHaveText(kept[0].text);
    // The list scrolls inside the dialog, which fits the window.
    expect(await dialog.locator('.lines').evaluate((list) => list.scrollHeight > list.clientHeight)).toBe(true);
    const box = (await dialog.boundingBox())!;
    expect(box.y >= 0 && box.y + box.height <= app.viewportSize()!.height).toBe(true);
    await look(app, 'log-many');
    await reachable(app, 'log', [dialog.getByRole('button', { name: 'Close' })]);

    await only.check();
    await expect(lines.locator('.level').filter({ hasText: 'Note' })).toHaveCount(0);
    await expect(lines).toHaveCount(kept.filter((line) => line.level !== 'info').length);
    await expect(lines.first()).toContainText('failed password check');
    await look(app, 'log-warnings');

    // What is logged while the dialog is open comes by itself.
    const before = await lines.count();
    expect((await fail(daemon)).status).toBe(401);
    await expect(lines).toHaveCount(before + 1, { timeout: 12_000 });
    await only.uncheck();
    await expect(lines).toHaveCount(kept.length + 1);

    await app.keyboard.press('Escape');
    await gone(app);
  });

  test('a log that cannot be loaded is said to be so', async ({ app }) => {
    const dialog = open(app);
    await app.route('**/api/v1/log', (route) => route.abort());
    await command(app, 'show the log', 'Show the log');
    await expect(dialog.locator('.hint')).toHaveText('The log could not be loaded.');
    await look(app, 'log-not-loaded');
    await dialog.getByRole('button', { name: 'Close' }).click();
    await gone(app);
  });
});
