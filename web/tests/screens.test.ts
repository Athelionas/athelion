// Tests of the screens themselves: a daemon built with the web UI is
// started on a loopback port with a state directory of its own, and a
// headless Chromium is driven over its debugging protocol with nothing
// but Node. Skipped where there is no such daemon or no Chromium.
//
//   ATHELION_DAEMON   the daemon to run (default: ../target/release/athelion-daemon)
//   CHROMIUM          the browser to run (default: the first found on this system)
import assert from 'node:assert/strict';
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, test } from 'node:test';

const PASSWORD = 'screen-test-password-1';
/** A single-file torrent named `hello` whose piece hash matches no data. */
const TORRENT = 'd4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee';

const daemonPath = process.env.ATHELION_DAEMON ?? join(import.meta.dirname, '../../target/release/athelion-daemon');
const browserPath =
  process.env.CHROMIUM ?? ['/usr/bin/chromium', '/usr/bin/chromium-browser', '/usr/bin/google-chrome-stable'].find((path) => existsSync(path));
const missing = !existsSync(daemonPath) ? `no daemon at ${daemonPath}` : !browserPath ? 'no Chromium on this system' : false;

const freePort = (): Promise<number> =>
  new Promise((resolve) => {
    const server = createServer();
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address() as { port: number };
      server.close(() => resolve(port));
    });
  });
const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/** The page of a browser, spoken to over the debugging protocol. */
class Page {
  socket: WebSocket;
  session = '';
  next = 1;
  waiting = new Map<number, { resolve: (value: any) => void; reject: (error: Error) => void }>();
  problems: string[] = [];

  constructor(socket: WebSocket) {
    this.socket = socket;
    socket.addEventListener('message', (event) => {
      const message = JSON.parse(String(event.data));
      if (message.id && this.waiting.has(message.id)) {
        const { resolve, reject } = this.waiting.get(message.id)!;
        this.waiting.delete(message.id);
        if (message.error) reject(new Error(message.error.message));
        else resolve(message.result);
      } else if (message.method === 'Runtime.exceptionThrown') {
        this.problems.push(message.params.exceptionDetails.exception?.description ?? message.params.exceptionDetails.text);
      }
    });
  }

  send(method: string, params: object = {}, session = this.session): Promise<any> {
    const id = this.next++;
    this.socket.send(JSON.stringify({ id, method, params, ...(session ? { sessionId: session } : {}) }));
    return new Promise((resolve, reject) => this.waiting.set(id, { resolve, reject }));
  }

  /** Runs an expression in the page; a promise is waited for. */
  async run<T>(expression: string): Promise<T> {
    const answer = await this.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (answer.exceptionDetails) throw new Error(answer.exceptionDetails.exception?.description ?? answer.exceptionDetails.text);
    return answer.result.value as T;
  }

  /** Waits until an expression is true in the page. */
  async until(what: string, expression: string, seconds = 10): Promise<void> {
    const end = Date.now() + seconds * 1000;
    while (Date.now() < end) {
      if (await this.run<boolean>(`Boolean(${expression})`).catch(() => false)) return;
      await wait(50);
    }
    throw new Error(`not seen in time: ${what}`);
  }

  async type(text: string): Promise<void> {
    await this.send('Input.insertText', { text });
  }

  async key(key: string, code: number, modifiers = 0): Promise<void> {
    const event = { key, code: key.length === 1 ? `Key${key.toUpperCase()}` : key, windowsVirtualKeyCode: code, modifiers };
    // Enter submits a form only as a key that also carries its character.
    const down = key === 'Enter' ? { type: 'keyDown', text: '\r' } : { type: 'rawKeyDown' };
    await this.send('Input.dispatchKeyEvent', { ...down, ...event });
    await this.send('Input.dispatchKeyEvent', { type: 'keyUp', ...event });
  }
}

let daemon: ChildProcess | undefined;
let browser: ChildProcess | undefined;
let page: Page;
let dir = '';
let origin = '';

before(async () => {
  if (missing) return;
  dir = mkdtempSync(join(tmpdir(), 'athelion-screens-'));
  const [apiPort, peerPort] = [await freePort(), await freePort()];
  origin = `http://127.0.0.1:${apiPort}`;
  const config = join(dir, 'config.toml');
  writeFileSync(
    config,
    `state_dir = "${dir}/state"\ndownload_dir = "${dir}/downloads"\n\n[api]\nlisten = "127.0.0.1:${apiPort}"\n\n` +
      `[peers]\nlisten = "127.0.0.1:${peerPort}"\n\n[dht]\nenabled = false\n`,
  );
  const set = spawnSync(daemonPath, ['--config', config, 'set-password'], { input: `${PASSWORD}\n` });
  assert.equal(set.status, 0, String(set.stderr));
  daemon = spawn(daemonPath, ['--config', config], { stdio: 'ignore' });
  for (let i = 0; i < 100; i += 1) {
    if (await fetch(`${origin}/api/v1/session`).then(() => true, () => false)) break;
    await wait(50);
  }

  browser = spawn(browserPath!, ['--headless=new', '--no-sandbox', '--remote-debugging-port=0', `--user-data-dir=${dir}/browser`, 'about:blank'], {
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  const endpoint = await new Promise<string>((resolve, reject) => {
    let seen = '';
    browser!.stderr!.on('data', (chunk) => {
      seen += chunk;
      const found = /DevTools listening on (ws:\/\/\S+)/.exec(seen);
      if (found) resolve(found[1]);
    });
    setTimeout(() => reject(new Error('the browser did not start')), 20000);
  });
  const socket = new WebSocket(endpoint);
  await new Promise((resolve, reject) => {
    socket.addEventListener('open', resolve);
    socket.addEventListener('error', () => reject(new Error('no connection to the browser')));
  });
  page = new Page(socket);
  const { targetId } = await page.send('Target.createTarget', { url: 'about:blank' }, '');
  page.session = (await page.send('Target.attachToTarget', { targetId, flatten: true }, '')).sessionId;
  await page.send('Runtime.enable');
  await page.send('Page.enable');
  await page.send('Emulation.setDeviceMetricsOverride', { width: 1440, height: 1000, deviceScaleFactor: 1, mobile: false });
  await page.send('Page.navigate', { url: origin });
});

after(async () => {
  for (const child of [browser, daemon]) {
    if (child && child.exitCode === null) {
      const gone = new Promise((resolve) => child.once('exit', resolve));
      child.kill();
      await gone;
    }
  }
  if (dir) rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
});

const options = { skip: missing };
const rowText = `document.querySelector('li.row')?.innerText ?? ''`;

test('a wrong password is refused and the right one opens the list', options, async () => {
  await page.until('the login form', `document.querySelector('#password')`);
  await page.run(`document.querySelector('#password').focus()`);
  await page.type('not the password');
  await page.key('Enter', 13);
  await page.until('a refusal', `document.querySelector('[role=alert]')?.innerText.length > 0`);
  assert.equal(await page.run(`Boolean(document.querySelector('.shell'))`), false);
  await page.run(`(() => { const field = document.querySelector('#password'); field.focus(); field.select(); })()`);
  await page.type(PASSWORD);
  await page.key('Enter', 13);
  await page.until('the list of torrents', `document.querySelector('.shell')`);
  assert.equal(await page.run(`document.querySelectorAll('li.row').length`), 0);
});

test('a torrent added elsewhere appears by itself, and its state follows', options, async () => {
  const id = await page.run<string>(
    `fetch('/api/v1/torrents', { method: 'POST', body: ${JSON.stringify(TORRENT)} }).then((answer) => answer.json()).then((made) => made.id)`,
  );
  assert.equal(id.length, 40);
  await page.until('the row', `(${rowText}).includes('hello')`);
  await page.until('its state', `(${rowText}).includes('Downloading')`);
  await page.run(`fetch('/api/v1/torrents/${id}/pause', { method: 'POST' }).then(() => null)`);
  await page.until('the pause, unasked', `(${rowText}).includes('Paused')`);
  assert.match(await page.run<string>(rowText), /0\.0%/);
});

test('the detail pane shows the torrent and what can be done with it', options, async () => {
  await page.run(`document.querySelector('li.row .open').click()`);
  await page.until('the pane', `document.querySelector('aside')?.innerText.includes('hello')`);
  const pane = await page.run<string>(`document.querySelector('aside').innerText`);
  for (const expected of ['Resume', 'Re-check', 'Remove', 'Info-hash', 'Public torrent']) {
    assert.ok(pane.includes(expected), `${expected} in the pane`);
  }
});

test('the directory browser lists where the daemon may save and fills in the choice', options, async () => {
  const click = (text: string) =>
    page.run(`[...document.querySelectorAll('aside button')].find((button) => button.innerText.trim() === ${JSON.stringify(text)}).click()`);
  await page.run(`document.querySelector('aside .text-btn.move').click()`);
  await page.until('the form for moving', `document.querySelector('aside input[aria-label="Directory to move the data to"]')`);
  await click('Browse…');
  await page.until('the directories', `document.querySelector('aside .picker .where')?.innerText.length > 0`);
  const where = await page.run<string>(`document.querySelector('aside .picker .where').innerText`);
  assert.ok(where.startsWith('/'), where);
  const panel = await page.run<string>(`document.querySelector('aside .picker .panel').innerText`);
  assert.ok(/No directories in here|Not there yet/.test(panel) || panel.split('\n').length > 2, panel);
  await click('Use this directory');
  await page.until('the browser closed', `!document.querySelector('aside .picker .panel')`);
  assert.equal(await page.run(`document.querySelector('aside input[aria-label="Directory to move the data to"]').value`), where);
  await click('Cancel');
});

test('the files of a torrent file are chosen in the dialog, before it is added', options, async () => {
  // Two files, `two/a` and `two/b`, dropped on the page.
  const two = 'd4:infod5:filesld6:lengthi5e4:pathl1:aeed6:lengthi7e4:pathl1:beee4:name3:two12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee';
  await page.run(`(() => {
    const carried = new DataTransfer();
    carried.items.add(new File([${JSON.stringify(two)}], 'two.torrent', { type: 'application/x-bittorrent' }));
    document.querySelector('main, body').dispatchEvent(new DragEvent('drop', { dataTransfer: carried, bubbles: true, cancelable: true }));
  })()`);
  await page.until('the files', `document.querySelector('dialog .inside-files')?.querySelectorAll('li').length === 2`);
  assert.match(await page.run<string>(`document.querySelector('dialog .inside-head').innerText`), /2 of 2/);
  await page.run(`document.querySelector('dialog .inside-files input').click()`);
  await page.until('the count', `document.querySelector('dialog .inside-head').innerText.includes('1 of 2')`);
  await page.run(`document.querySelector('dialog .btn.primary').click()`);
  await page.until('the row', `[...document.querySelectorAll('li.row')].some((row) => /\\btwo\\b/.test(row.innerText))`);
  const added = await page.run<{ id: string; state: string }[]>(`fetch('/api/v1/torrents').then((answer) => answer.json())`);
  const made = added.find((torrent: any) => torrent.name === 'two')!;
  // Added paused, told its files, then started: seen once the start is through.
  let detail: any;
  for (let tries = 0; tries < 100; tries += 1) {
    detail = await page.run(`fetch('/api/v1/torrents/${made.id}').then((answer) => answer.json())`);
    if (detail.state !== 'paused') break;
    await wait(50);
  }
  assert.deepEqual([detail.files[0].wanted, detail.files[1].wanted, detail.state === 'paused'], [false, true, false], JSON.stringify(detail));
  const removed = await page.run<number>(`fetch('/api/v1/torrents/${made.id}?delete_data=true', { method: 'DELETE' }).then((answer) => answer.status)`);
  assert.equal(removed, 204);
  await page.until('the row gone', `![...document.querySelectorAll('li.row')].some((row) => /\\btwo\\b/.test(row.innerText))`);
});

test('the palette finds a command by scattered letters and runs it', options, async () => {
  await page.key('k', 75, 2);
  await page.until('the palette', `document.querySelector('dialog[open] input')`);
  await page.type('rsm');
  await page.until('its matches', `[...document.querySelectorAll('dialog[open] li')].some((item) => item.innerText.includes('Resume'))`);
  await page.key('Enter', 13);
  await page.until('the torrent resumed', `(${rowText}).includes('Downloading')`);
});

test('a label is given limits in the settings, and its colour shows in the list', options, async () => {
  await page.key('k', 75, 2);
  await page.until('the palette', `document.querySelector('dialog[open] input')`);
  await page.type('open the settings');
  await page.until('its match', `[...document.querySelectorAll('dialog[open] li')].some((item) => item.innerText.includes('Open the settings'))`);
  await page.key('Enter', 13);
  await page.until('the labels section', `document.querySelector('dialog[open] .add-label input')`);
  await page.run(`document.querySelector('dialog[open] .add-label input').focus()`);
  await page.type('films');
  await page.run(`document.querySelector('dialog[open] .add-label button').click()`);
  await page.until('its form', `document.querySelector('dialog[open] .label-form input[type="number"]')`);
  await page.run(`document.querySelector('dialog[open] .label-form input[type="number"]').focus()`);
  await page.type('50');
  await page.run(`[...document.querySelectorAll('dialog[open] .label-form button')].find((button) => button.innerText.trim() === 'Save').click()`);
  let labels: any[] = [];
  for (let tries = 0; tries < 100 && labels.length === 0; tries += 1) {
    labels = await page.run(`fetch('/api/v1/labels').then((answer) => answer.json())`);
    if (labels.length === 0) await wait(50);
  }
  assert.deepEqual(labels, [{ name: 'films', limit_down: 51200, limit_up: 0, color: null, download_dir: null, torrents: 0 }]);

  // With a colour, and on a torrent, it shows in the list once the page is loaded anew.
  const id = await page.run<string>(`fetch('/api/v1/torrents').then((answer) => answer.json()).then((list) => list[0].id)`);
  const json = `headers: { 'Content-Type': 'application/json' }`;
  await page.run(`fetch('/api/v1/labels/films', { method: 'PUT', ${json}, body: JSON.stringify({ limit_down: 51200, color: '#3366cc' }) }).then(() => null)`);
  await page.run(`fetch('/api/v1/torrents/${id}/label', { method: 'PUT', ${json}, body: JSON.stringify({ label: 'films' }) }).then(() => null)`);
  await page.run(`location.reload()`).catch(() => null);
  await page.until('the coloured label', `document.querySelector('li.row .chip.tinted')?.innerText === 'films'`);
  assert.equal(await page.run(`document.querySelector('li.row .chip.tinted').style.getPropertyValue('--tint')`), '#3366cc');
  await page.run(`fetch('/api/v1/labels/films', { method: 'DELETE' }).then(() => null)`);
  await page.run(`fetch('/api/v1/torrents/${id}/label', { method: 'PUT', ${json}, body: JSON.stringify({ label: null }) }).then(() => null)`);
  await page.until('the label gone', `!document.querySelector('li.row .chip')`);
});

test('the settings take the time after which a download without data gives up its place', options, async () => {
  await page.key('k', 75, 2);
  await page.until('the palette', `document.querySelector('dialog[open] input')`);
  await page.type('open the settings');
  await page.until('its match', `[...document.querySelectorAll('dialog[open] li')].some((item) => item.innerText.includes('Open the settings'))`);
  await page.key('Enter', 13);
  const field = `[...document.querySelectorAll('dialog[open] label')].find((label) => label.innerText.includes('Give up a place after'))?.querySelector('input')`;
  await page.until('the field, once the settings are read', `(${field}) && !(${field}).disabled`);
  assert.equal(await page.run(`(${field}).value`), '', 'never, until it is set');
  // What is no whole number does not pass the field, and nothing is sent.
  await page.run(`(${field}).focus()`);
  await page.type('1.5');
  assert.equal(await page.run(`(${field}).validity.valid`), false);
  await page.run(`(${field}).closest('form').querySelector('.btn.primary').click()`);
  await wait(300);
  assert.equal(await page.run<number>(`fetch('/api/v1/settings').then((answer) => answer.json()).then((settings) => settings.queue_stalled_minutes)`), 0);
  await page.run(`(${field}).select()`);
  await page.type('15');
  await page.run(`(${field}).closest('form').querySelector('.btn.primary').click()`);
  let stored = 0;
  for (let tries = 0; tries < 100 && stored !== 15; tries += 1) {
    stored = await page.run<number>(`fetch('/api/v1/settings').then((answer) => answer.json()).then((settings) => settings.queue_stalled_minutes)`);
    if (stored !== 15) await wait(50);
  }
  assert.equal(stored, 15);
  // Emptied, it is never again.
  await page.run(`(${field}).select()`);
  await page.key('Backspace', 8);
  await page.run(`(${field}).closest('form').querySelector('.btn.primary').click()`);
  for (let tries = 0; tries < 100 && stored !== 0; tries += 1) {
    stored = await page.run<number>(`fetch('/api/v1/settings').then((answer) => answer.json()).then((settings) => settings.queue_stalled_minutes)`);
    if (stored !== 0) await wait(50);
  }
  assert.equal(stored, 0);
  await page.key('Escape', 27);
  await page.until('the dialog closed', `!document.querySelector('dialog[open]')`);
});

test('a torrent is given tags in its details, and they filter the list', options, async () => {
  await page.run(`document.querySelector('li.row .open').click()`);
  await page.until('the details', `[...document.querySelectorAll('aside button')].some((button) => button.innerText.trim() === 'Add tags')`);
  await page.run(`[...document.querySelectorAll('aside button')].find((button) => button.innerText.trim() === 'Add tags').click()`);
  await page.until('the field', `document.activeElement?.getAttribute('aria-label') === 'Tags of this torrent'`);
  await page.type('mock two, mock one, mock two');
  await page.key('Enter', 13);
  await page.until('the tags on the row', `[...document.querySelectorAll('li.row .chip.tag')].map((chip) => chip.innerText).join('|') === 'mock one|mock two'`);
  // Each tag is a filter beside the list.
  await page.until('the filters', `document.querySelectorAll('nav .tags button').length === 2`);
  await page.run(`document.querySelector('nav .tags button').click()`);
  assert.equal(await page.run(`document.querySelector('nav .tags button').getAttribute('aria-pressed')`), 'true');
  assert.equal(await page.run(`document.querySelectorAll('li.row').length`), 1);
  // A peer is named by hand below; an address that is none is refused and stays in the field.
  await page.until('the peer field', `document.querySelector('aside .add-peer input')`);
  await page.run(`document.querySelector('aside .add-peer input').focus()`);
  await page.type('nowhere');
  await page.key('Enter', 13);
  await page.until('the refusal', `/address and port/.test(document.body.innerText)`);
  assert.equal(await page.run(`document.querySelector('aside .add-peer input').value`), 'nowhere');
  const id = await page.run<string>(`fetch('/api/v1/torrents').then((answer) => answer.json()).then((list) => list[0].id)`);
  await page.run(`fetch('/api/v1/torrents/${id}/tags', { method: 'PUT', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ tags: [] }) }).then(() => null)`);
  await page.until('the tags gone, and their filter with them', `!document.querySelector('li.row .chip.tag') && !document.querySelector('nav .tags')`);
  await page.run(`document.querySelector('aside [aria-label="Close details"]').click()`);
});

test('a file is given another path in the details', options, async () => {
  await page.run(`document.querySelector('li.row .open').click()`);
  await page.until('the file', `document.querySelector('aside .files .rename-btn')`);
  await page.run(`document.querySelector('aside .files .rename-btn').click()`);
  await page.until('the field', `document.activeElement?.getAttribute('aria-label') === 'The new path of the file'`);
  assert.equal(await page.run(`document.activeElement.value`), 'hello');
  await page.run(`document.activeElement.select()`);
  await page.type('kept/greeting.txt');
  await page.key('Enter', 13);
  // Shown in its folder at once, and the daemon says the same.
  await page.until('the new path', `['kept/', 'greeting.txt'].every((part) => document.querySelector('aside .files')?.innerText.includes(part))`);
  const id = await page.run<string>(`fetch('/api/v1/torrents').then((answer) => answer.json()).then((list) => list[0].id)`);
  const paths = () => page.run<string>(`fetch('/api/v1/torrents/${id}').then((answer) => answer.json()).then((detail) => detail.files.map((file) => file.path).join('|'))`);
  assert.equal(await paths(), 'kept/greeting.txt');
  // The folder is renamed with what is in it; a path that leads out is refused, and the field stays.
  await page.run(`document.querySelector('aside .files .folder .rename-btn').click()`);
  await page.until('the field', `document.activeElement?.getAttribute('aria-label') === 'The new path of the folder'`);
  await page.run(`document.activeElement.select()`);
  await page.type('../outside');
  await page.key('Enter', 13);
  await page.until('the refusal', `/cannot be the path of a file/.test(document.body.innerText)`);
  assert.equal(await page.run(`document.querySelector('aside .rename input').value`), '../outside');
  await page.run(`document.querySelector('aside .rename input').select()`);
  await page.type('other');
  await page.key('Enter', 13);
  await page.until('the folder renamed', `['other/', 'greeting.txt'].every((part) => document.querySelector('aside .files')?.innerText.includes(part))`);
  assert.equal(await paths(), 'other/greeting.txt');
  const back = await page.run<number>(
    `fetch('/api/v1/torrents/${id}/rename', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ from: 'other/greeting.txt', to: 'hello' }) }).then((answer) => answer.status)`,
  );
  assert.equal(back, 204);
  await page.run(`document.querySelector('aside [aria-label="Close details"]').click()`);
});

test('the palette moves the selected torrent in the queue', options, async () => {
  const two = 'd4:infod5:filesld6:lengthi5e4:pathl1:aeed6:lengthi7e4:pathl1:beee4:name3:two12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee';
  const made = await page.run<string>(
    `fetch('/api/v1/torrents', { method: 'POST', body: ${JSON.stringify(two)} }).then((answer) => answer.json()).then((made) => made.id)`,
  );
  const places = () =>
    page.run<string>(
      `fetch('/api/v1/torrents').then((answer) => answer.json()).then((list) => list.sort((a, b) => a.queue_place - b.queue_place).map((torrent) => torrent.name + ':' + torrent.queue_place).join(' '))`,
    );
  await page.until('the row', `[...document.querySelectorAll('li.row')].some((row) => /\\btwo\\b/.test(row.innerText))`);
  assert.equal(await places(), 'hello:1 two:2');
  await page.run(`[...document.querySelectorAll('li.row')].find((row) => /\\btwo\\b/.test(row.innerText)).querySelector('.open').click()`);
  await page.until('its details', `document.querySelector('aside')?.innerText.includes('two')`);
  await page.key('k', 75, 2);
  await page.until('the palette', `document.querySelector('dialog[open] input')`);
  await page.type('queue front');
  await page.until('the command first', `document.querySelector('dialog[open] li')?.innerText.includes('Queue: move to the front')`);
  await page.key('Enter', 13);
  await page.until('the word of it', `/Moved to the front of the queue/.test(document.body.innerText)`);
  assert.equal(await places(), 'two:1 hello:2');
  const removed = await page.run<number>(`fetch('/api/v1/torrents/${made}?delete_data=true', { method: 'DELETE' }).then((answer) => answer.status)`);
  assert.equal(removed, 204);
  await page.until('the row gone', `![...document.querySelectorAll('li.row')].some((row) => /\\btwo\\b/.test(row.innerText))`);
});

test('the rates open their history, which reads out a moment under the pointer', options, async () => {
  await page.run(`document.querySelector('button.rates').click()`);
  await page.until('the totals', `document.querySelector('dialog[open] .totals')?.innerText.includes('DOWNLOADED')`);
  // Two readings make a line; they come a second apart.
  await page.until('the chart', `document.querySelector('dialog[open] svg polyline.down')`, 15);
  const figures = await page.run<string>(`document.querySelector('dialog[open] table').innerText`);
  for (const expected of ['Download', 'Upload', 'AVERAGE', 'PEAK']) assert.ok(figures.includes(expected), figures);
  const spot = await page.run<{ x: number; y: number }>(
    `(() => { const box = document.querySelector('dialog[open] svg').getBoundingClientRect(); return { x: box.x + box.width * 0.7, y: box.y + 50 }; })()`,
  );
  await page.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: spot.x, y: spot.y });
  await page.until('the readout', `/ago|now/.test(document.querySelector('dialog[open] .tip')?.innerText ?? '')`);
  await page.run(`[...document.querySelectorAll('dialog[open] .span')].find((button) => button.innerText.includes('24 hours')).click()`);
  await page.until('the day, which has no reading yet', `document.querySelector('dialog[open] .empty')`);
  await page.run(`document.querySelector('dialog[open] .actions button').click()`);
  await page.until('the dialog closed', `!document.querySelector('dialog[open]')`);
});

test('the log is shown from the settings', options, async () => {
  await page.run(`document.querySelector('button[aria-label="Settings"]').click()`);
  await page.until('the settings', `document.querySelector('dialog[open] .show-log')`);
  await page.run(`document.querySelector('dialog[open] .show-log').click()`);
  await page.until('the log', `document.querySelector('dialog[open] #log-title')`);
  // The daemon said at least that it listens.
  await page.until('its lines', `[...document.querySelectorAll('dialog[open] .lines li')].some((line) => line.innerText.includes('listening'))`);
  await page.run(`document.querySelector('dialog[open] .only input').click()`);
  await page.until('only what went wrong', `![...document.querySelectorAll('dialog[open] .lines li')].some((line) => line.classList.contains('info'))`);
  await page.run(`document.querySelector('dialog[open] .actions button').click()`);
  await page.until('the dialog closed', `!document.querySelector('dialog[open]')`);
});

test('the list fits a narrow window', options, async () => {
  await page.send('Emulation.setDeviceMetricsOverride', { width: 390, height: 800, deviceScaleFactor: 1, mobile: true });
  await wait(300);
  assert.equal(await page.run(`document.documentElement.scrollWidth > window.innerWidth`), false);
  await page.send('Emulation.setDeviceMetricsOverride', { width: 1440, height: 1000, deviceScaleFactor: 1, mobile: false });
});

test('logging out returns to the form, and nothing went wrong on the way', options, async () => {
  await page.run(`fetch('/api/v1/logout', { method: 'POST' }).then(() => location.reload())`).catch(() => null);
  await page.until('the login form again', `document.querySelector('#password') && !document.querySelector('.shell')`);
  assert.deepEqual(page.problems, []);
});
