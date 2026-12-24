// What the tests of the screens share: a daemon per worker, a page that
// is signed in, data to make torrents of, and a look at the layout.
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { test as base, expect, type Browser, type Page } from '@playwright/test';

export const PASSWORD = 'screen-test-password-1';
/** A single-file torrent named `hello` whose piece hash matches no data: it stays downloading. */
export const HELLO = 'd4:infod6:lengthi5e4:name5:hello12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee';
/** Two files, `two/a` and `two/b`, of no data that exists. */
export const TWO = 'd4:infod5:filesld6:lengthi5e4:pathl1:aeed6:lengthi7e4:pathl1:beee4:name3:two12:piece lengthi16384e6:pieces20:xxxxxxxxxxxxxxxxxxxxee';
/** A magnet link of documentation data; nothing answers for it. */
export const MAGNET = 'magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=mock-link';

const daemonPath = process.env.ATHELION_DAEMON ?? join(import.meta.dirname, '../../../target/release/athelion-daemon');

const freePort = (): Promise<number> =>
  new Promise((resolve) => {
    const server = createServer();
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address() as { port: number };
      server.close(() => resolve(port));
    });
  });
const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/** A daemon with a state directory of its own, and the API as a signed-in client. */
export class Daemon {
  process: ChildProcess | undefined;
  dir = '';
  origin = '';
  cookie = '';
  /** Where it listens for peers, on loopback. */
  peerPort = 0;

  get downloads(): string {
    return join(this.dir, 'downloads');
  }

  get elsewhere(): string {
    return join(this.dir, 'elsewhere');
  }

  /** `privateAddresses`: peers and trackers on loopback are allowed, for transfers between two daemons. */
  async start(options: DaemonOptions = {}): Promise<void> {
    if (!existsSync(daemonPath)) throw new Error(`no daemon at ${daemonPath}: build it with the web UI first`);
    this.dir = mkdtempSync(join(tmpdir(), 'athelion-e2e-'));
    mkdirSync(this.downloads);
    mkdirSync(this.elsewhere);
    // A port found free may be taken by the daemon of another worker
    // before this one listens on it: that daemon would then answer here,
    // with the same password. So the one that answers is asked who it is,
    // and with other ports it is tried again.
    for (let attempt = 0; attempt < 6; attempt += 1) {
      const [apiPort, peerPort] = [await freePort(), await freePort()];
      this.origin = `http://127.0.0.1:${apiPort}`;
      this.peerPort = peerPort;
      const config = join(this.dir, 'config.toml');
      writeFileSync(
        config,
        `state_dir = "${this.dir}/state"\ndownload_dir = "${this.downloads}"\nallowed_dirs = ["${this.elsewhere}"]\n\n` +
          `[api]\nlisten = "127.0.0.1:${apiPort}"\n\n[peers]\nlisten = "${options.peerHost ?? '127.0.0.1'}:${peerPort}"${options.localDiscovery ? '\nlocal_discovery = true' : ''}${options.webrtc ? '\nwebrtc = true' : ''}${options.portMapping ? `\nport_mapping = true\nport_mapping_gateway = "${options.portMapping}"` : ''}\n\n[dht]\n${options.dht ? `enabled = true\nbootstrap = ${JSON.stringify(options.dht)}` : 'enabled = false'}\n` +
          (options.privateAddresses ? '\n[trackers]\nallow_private_addresses = true\n' : ''),
      );
      if (attempt === 0) {
        const set = spawnSync(daemonPath, ['--config', config, 'set-password'], { input: `${PASSWORD}\n` });
        if (set.status !== 0) throw new Error(`the password could not be set: ${set.stderr}`);
      }
      const child = spawn(daemonPath, ['--config', config], { stdio: 'ignore' });
      this.process = child;
      let own = false;
      for (let tries = 0; tries < 200 && child.exitCode === null && !own; tries += 1) {
        await wait(50);
        if (!(await fetch(`${this.origin}/api/v1/session`).then(() => true, () => false))) continue;
        // (A moment for a daemon that could not listen to give up.)
        await wait(150);
        if (child.exitCode !== null) break;
        this.cookie = await this.login().catch(() => '');
        own = this.cookie !== '' && (await this.json('/locations').catch(() => null))?.default === this.downloads;
        if (!own) break;
      }
      if (own) return;
      if (child.exitCode === null) {
        const gone = new Promise((resolve) => child.once('exit', resolve));
        child.kill();
        await gone;
      }
    }
    throw new Error('the daemon did not start on ports of its own');
  }

  /** Signs in and returns the session cookie, as `name=value`. */
  async login(password = PASSWORD): Promise<string> {
    const answer = await fetch(`${this.origin}/api/v1/login`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ password }),
    });
    if (!answer.ok) throw new Error(`login refused: ${answer.status}`);
    return (answer.headers.get('set-cookie') ?? '').split(';')[0];
  }

  async stop(): Promise<void> {
    const child = this.process;
    if (child && child.exitCode === null) {
      const gone = new Promise((resolve) => child.once('exit', resolve));
      child.kill();
      await gone;
    }
    if (this.dir) rmSync(this.dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }

  /** A request to the API as the signed-in client. */
  async request(method: string, path: string, body?: unknown): Promise<Response> {
    const raw = typeof body === 'string' || body instanceof Uint8Array;
    return fetch(`${this.origin}/api/v1${path}`, {
      method,
      headers: { Cookie: this.cookie, Origin: this.origin, ...(body !== undefined && !raw ? { 'Content-Type': 'application/json' } : {}) },
      body: body === undefined ? undefined : raw ? (body as BodyInit) : JSON.stringify(body),
    });
  }

  async json<T = any>(path: string): Promise<T> {
    return (await this.request('GET', path)).json() as Promise<T>;
  }

  /** Writes mock data below the download directory (or another location). */
  write(path: string, size: number, root = this.downloads): string {
    const full = join(root, path);
    mkdirSync(dirname(full), { recursive: true });
    const data = Buffer.alloc(size);
    for (let at = 0; at < size; at += 1) data[at] = (at * 31 + size) % 251;
    writeFileSync(full, data);
    return full;
  }

  /** Adds a torrent file's content; returns the torrent's id. */
  async add(torrent: string, query = ''): Promise<string> {
    const answer = await this.request('POST', `/torrents${query}`, torrent);
    if (!answer.ok) throw new Error(`not added: ${answer.status} ${await answer.text()}`);
    return ((await answer.json()) as { id: string }).id;
  }

  /**
   * Makes a torrent of data written here and adds it, so that it seeds:
   * `files` are paths below `name` with their sizes, or one size for a
   * torrent of a single file. Returns the torrent's id.
   */
  async seed(name: string, files: Record<string, number> | number, more: Record<string, unknown> = {}): Promise<string> {
    if (typeof files === 'number') this.write(name, files);
    else for (const [path, size] of Object.entries(files)) this.write(join(name, path), size);
    const answer = await this.request('POST', '/creations', { path: join(this.downloads, name), add: true, ...more });
    if (!answer.ok) throw new Error(`not made: ${answer.status} ${await answer.text()}`);
    const { id } = (await answer.json()) as { id: number };
    for (let tries = 0; tries < 400; tries += 1) {
      const one = (await this.json<any[]>('/creations')).find((creation) => creation.id === id);
      if (one?.stage === 'done' && one.added) {
        await this.until(one.torrent, (torrent) => torrent.state === 'seeding');
        return one.torrent;
      }
      if (one?.stage === 'failed' || one?.error) throw new Error(`not made: ${one.error}`);
      await wait(50);
    }
    throw new Error('the torrent was not made in time');
  }

  /** Waits until the torrent's entry in the list is as asked. */
  async until(id: string, good: (torrent: any) => boolean, seconds = 20): Promise<any> {
    const end = Date.now() + seconds * 1000;
    let last: any;
    while (Date.now() < end) {
      last = (await this.json<any[]>('/torrents')).find((one) => one.id === id);
      if (last && good(last)) return last;
      await wait(100);
    }
    // What it is instead says most about what went wrong.
    throw new Error(`torrent ${id} did not come to the state waited for: it is ${JSON.stringify(last)}`);
  }

  /** Removes every torrent, keeping the data. */
  async clear(): Promise<void> {
    for (const torrent of await this.json<any[]>('/torrents')) await this.request('DELETE', `/torrents/${torrent.id}`);
  }
}

export interface DaemonOptions {
  privateAddresses?: boolean;
  /** The DHT is on, and first asks the nodes at these addresses (none: it waits to be asked). */
  dht?: string[];
  /** The loopback address the peer port listens on: the DHT keeps one node of an address. */
  peerHost?: string;
  /** Peers are looked for by multicast, on the network of the default route. */
  localDiscovery?: boolean;
  /** A port mapping is asked for, by NAT-PMP, of the router at this address and port. */
  portMapping?: string;
  /** Peers are met over WebRTC as well, through WebSocket trackers. */
  webrtc?: boolean;
}

/** A page of a daemon other than the worker's, signed in, with its errors gathered. */
export async function pageOf(browser: Browser, daemon: Daemon): Promise<{ page: Page; problems: string[] }> {
  const context = await browser.newContext({ baseURL: daemon.origin });
  const [name, value] = daemon.cookie.split('=');
  await context.addCookies([{ name, value, url: daemon.origin }]);
  const page = await context.newPage();
  const problems: string[] = [];
  page.on('pageerror', (error) => problems.push(String(error)));
  await page.goto('/');
  await expect(page.locator('.shell')).toBeVisible();
  return { page, problems };
}

export type Theme = 'dark' | 'light';

interface Fixtures {
  /** The page with the list of torrents open, signed in. */
  app: Page;
  /** Errors the page threw; a test fails if there are any at its end. */
  problems: string[];
}

export const test = base.extend<Fixtures, { daemon: Daemon; daemonOptions: DaemonOptions }>({
  daemonOptions: [{}, { option: true, scope: 'worker' }],
  daemon: [
    async ({ daemonOptions }, use) => {
      const daemon = new Daemon();
      await daemon.start(daemonOptions);
      await use(daemon);
      await daemon.stop();
    },
    { scope: 'worker' },
  ],
  baseURL: async ({ daemon }, use) => use(daemon.origin),
  problems: async ({ page }, use) => {
    const problems: string[] = [];
    page.on('pageerror', (error) => problems.push(String(error)));
    page.on('console', (message) => {
      // A refused request is logged by the browser itself; the tests ask for some on purpose.
      if (message.type() === 'error' && !message.text().startsWith('Failed to load resource')) problems.push(message.text());
    });
    await use(problems);
    expect(problems, 'errors in the page').toEqual([]);
  },
  app: async ({ page, daemon, problems }, use) => {
    void problems;
    const [name, value] = daemon.cookie.split('=');
    await page.context().addCookies([{ name, value, url: daemon.origin }]);
    await page.goto('/');
    await expect(page.locator('.shell')).toBeVisible();
    await use(page);
  },
});

export { expect };

/** Sets the theme as the page's own switch would, without a reload. */
export async function setTheme(page: Page, theme: Theme): Promise<void> {
  const now = await page.evaluate(() => document.documentElement.dataset.theme);
  if (now !== theme) await page.getByRole('button', { name: /theme/i }).click();
  await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
}

export const SIZES = { wide: { width: 1440, height: 1000 }, medium: { width: 900, height: 800 }, narrow: { width: 390, height: 800 } } as const;

/**
 * Looks at what is on the screen for faults of layout: a page wider than
 * the window, text cut off without an ellipsis, controls that lie over one
 * another or outside the window or their dialog, and text too faint to
 * read. Returns what it found, each with the element it is about.
 */
export async function faults(page: Page, within = 'body'): Promise<string[]> {
  return page.evaluate((within) => {
    const found: string[] = [];
    const root = document.querySelector(within) ?? document.body;
    const say = (element: Element) => {
      const text = (element as HTMLElement).innerText?.trim().replace(/\s+/g, ' ').slice(0, 40) ?? '';
      const label = element.getAttribute('aria-label') ?? '';
      return `<${element.tagName.toLowerCase()}${element.id ? `#${element.id}` : ''}${element.className && typeof element.className === 'string' ? `.${element.className.trim().split(/\s+/).join('.')}` : ''}> "${text || label}"`;
    };
    const visible = (element: Element) => {
      const style = getComputedStyle(element);
      const box = element.getBoundingClientRect();
      // What is there for screen readers alone is a pixel wide.
      return style.visibility !== 'hidden' && style.display !== 'none' && Number(style.opacity) > 0.05 && box.width > 2 && box.height > 2;
    };
    // Whether an ancestor hides what lies outside it, at this box.
    const clippedAway = (element: Element) => {
      const box = element.getBoundingClientRect();
      for (let up = element.parentElement; up; up = up.parentElement) {
        const style = getComputedStyle(up);
        if (/(auto|scroll|hidden|clip)/.test(style.overflowX + style.overflowY)) {
          const outer = up.getBoundingClientRect();
          if (box.right <= outer.left || box.left >= outer.right || box.bottom <= outer.top || box.top >= outer.bottom) return true;
        }
      }
      return false;
    };
    // Whether it can be scrolled to sideways, inside something smaller
    // than a dialog: a dialog that scrolls sideways is itself a fault.
    const scrolls = (element: Element) => {
      for (let up: Element | null = element; up && up.tagName !== 'DIALOG'; up = up.parentElement) {
        const style = getComputedStyle(up);
        if (/(auto|scroll)/.test(style.overflowX) && up.scrollWidth > up.clientWidth) return true;
      }
      return false;
    };
    // Whether it is laid out against the window, whatever it is inside of.
    const pinned = (element: Element) => {
      for (let up: Element | null = element; up && up.tagName !== 'DIALOG'; up = up.parentElement) {
        if (getComputedStyle(up).position === 'fixed') return true;
      }
      return false;
    };
    // The part of its box that the ancestors which cut or scroll let through.
    const seen = (element: Element) => {
      let { left, right, top, bottom } = element.getBoundingClientRect();
      for (let up = element.parentElement; up; up = up.parentElement) {
        // A heading that stays at the top of what scrolls covers what passes under it.
        for (const child of up.children) {
          if (child.contains(element) || getComputedStyle(child).position !== 'sticky') continue;
          const [stuck, outer] = [child.getBoundingClientRect(), up.getBoundingClientRect()];
          if (stuck.top <= outer.top + 4) top = Math.max(top, Math.min(stuck.bottom, bottom));
        }
        if (getComputedStyle(up).position === 'fixed' && up !== element.parentElement) break;
        const style = getComputedStyle(up);
        if (!/(auto|scroll|hidden|clip)/.test(style.overflowX + style.overflowY)) continue;
        const outer = up.getBoundingClientRect();
        [left, right, top, bottom] = [Math.max(left, outer.left), Math.min(right, outer.right), Math.max(top, outer.top), Math.min(bottom, outer.bottom)];
      }
      return { left, right, top, bottom, width: right - left, height: bottom - top };
    };

    const page = document.documentElement;
    if (page.scrollWidth > page.clientWidth + 1) found.push(`the page is wider than the window: ${page.scrollWidth} > ${page.clientWidth}`);

    // Under a modal dialog nothing else can be reached: it alone is looked at.
    const dialog = [...document.querySelectorAll('dialog[open]')].filter((one) => one.matches(':modal')).at(-1) ?? document.querySelector('dialog[open]');
    const inside = dialog && root.contains(dialog) ? dialog : root;
    const all = [...inside.querySelectorAll('*')].filter((element) => visible(element) && !clippedAway(element));
    if (dialog && dialog.scrollWidth > dialog.clientWidth + 1) found.push(`the dialog scrolls sideways: ${dialog.scrollWidth} > ${dialog.clientWidth}`);
    for (const element of all) {
      const style = getComputedStyle(element);
      const box = seen(element);
      const own = [...element.childNodes].some((node) => node.nodeType === Node.TEXT_NODE && node.textContent!.trim().length > 0);
      // Text cut off without saying so.
      if (own && element.scrollWidth > element.clientWidth + 1 && /(hidden|clip)/.test(style.overflowX) && style.textOverflow !== 'ellipsis') {
        found.push(`text is cut off: ${say(element)}`);
      }
      // Text that runs out of its own box, over what is beside it.
      if (own && style.overflowX === 'visible' && element.scrollWidth > element.clientWidth + 2 && style.display !== 'inline' && !scrolls(element)) {
        found.push(`text runs out of its box: ${say(element)} (${element.scrollWidth} > ${element.clientWidth})`);
      }
      // Outside the window, with no way to scroll there.
      const control = element.matches('button, a[href], input, select, textarea');
      if ((own || control) && (box.right > window.innerWidth + 1 || box.left < -1) && !scrolls(element)) {
        found.push(`outside the window: ${say(element)} (${Math.round(box.left)}…${Math.round(box.right)} of ${window.innerWidth})`);
      }
      // Words squeezed into a column a letter or two wide.
      const size = parseFloat(style.fontSize);
      const words = [...element.childNodes].filter((node) => node.nodeType === Node.TEXT_NODE).map((node) => node.textContent!.trim()).join(' ');
      if (own && words.length >= 6 && style.display !== 'inline' && element.clientWidth < size * 2.5 && element.clientHeight > size * 4) {
        found.push(`text is squeezed into ${element.clientWidth} px: ${say(element)}`);
      }
      // A box to tick that is drawn as a field.
      if (element.matches('input[type=checkbox], input[type=radio]') && (box.width > 40 || box.height > 40)) {
        found.push(`a box to tick of ${Math.round(box.width)}×${Math.round(box.height)}: ${say(element)}`);
      }
      if (dialog && dialog.contains(element) && element !== dialog && !pinned(element)) {
        const outer = dialog.getBoundingClientRect();
        if ((box.right > outer.right + 1 || box.left < outer.left - 1) && !scrolls(element)) found.push(`outside its dialog: ${say(element)}`);
      }
    }

    // Controls that lie over one another.
    const controls = all.filter((element) => element.matches('button, a[href], input, select, textarea, [role=button], [role=tab]'));
    for (let a = 0; a < controls.length; a += 1) {
      for (let b = a + 1; b < controls.length; b += 1) {
        const [one, other] = [controls[a], controls[b]];
        if (one.contains(other) || other.contains(one)) continue;
        // A label's hidden field under its styled stand-in is meant to overlap.
        if (one.closest('label') && one.closest('label') === other.closest('label')) continue;
        // So is a control that covers its whole row, with the others above it.
        const covers = (under: Element, over: Element) => getComputedStyle(under).position === 'absolute' && Boolean(under.parentElement?.contains(over));
        if (covers(one, other) || covers(other, one)) continue;
        const [x, y] = [seen(one), seen(other)];
        const width = Math.min(x.right, y.right) - Math.max(x.left, y.left);
        const height = Math.min(x.bottom, y.bottom) - Math.max(x.top, y.top);
        if (width > 3 && height > 3) found.push(`controls overlap: ${say(one)} and ${say(other)}`);
      }
    }

    // Text too faint against what is behind it (WCAG contrast below 3).
    const channel = (value: number) => (value / 255 <= 0.03928 ? value / 255 / 12.92 : ((value / 255 + 0.055) / 1.055) ** 2.4);
    const parse = (color: string) => {
      const probe = document.createElement('canvas').getContext('2d')!;
      probe.fillStyle = color;
      probe.fillRect(0, 0, 1, 1);
      const [r, g, b, alpha] = probe.getImageData(0, 0, 1, 1).data;
      return { r, g, b, alpha: alpha / 255 };
    };
    const behind = (element: Element) => {
      let [r, g, b, cover] = [0, 0, 0, 0];
      const layers: { r: number; g: number; b: number; alpha: number }[] = [];
      for (let up: Element | null = element; up; up = up.parentElement) {
        const style = getComputedStyle(up);
        if (style.backgroundImage !== 'none') return null;
        const color = parse(style.backgroundColor);
        if (color.alpha > 0) layers.push(color);
        if (color.alpha >= 1) break;
      }
      const base = getComputedStyle(document.documentElement).colorScheme.includes('dark') ? 0 : 255;
      [r, g, b] = [base, base, base];
      for (const layer of layers.reverse()) {
        r = layer.r * layer.alpha + r * (1 - layer.alpha);
        g = layer.g * layer.alpha + g * (1 - layer.alpha);
        b = layer.b * layer.alpha + b * (1 - layer.alpha);
        cover = 1;
      }
      return cover ? { r, g, b } : null;
    };
    const luminance = (color: { r: number; g: number; b: number }) => 0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b);
    for (const element of all) {
      const own = [...element.childNodes].some((node) => node.nodeType === Node.TEXT_NODE && node.textContent!.trim().length > 0);
      if (!own || (element as HTMLButtonElement).disabled || element.closest('[disabled], [aria-disabled=true]')) continue;
      const back = behind(element);
      if (!back) continue;
      const ink = parse(getComputedStyle(element).color);
      const mixed = { r: ink.r * ink.alpha + back.r * (1 - ink.alpha), g: ink.g * ink.alpha + back.g * (1 - ink.alpha), b: ink.b * ink.alpha + back.b * (1 - ink.alpha) };
      const [light, dark] = [luminance(mixed), luminance(back)].sort((x, y) => y - x);
      const ratio = (light + 0.05) / (dark + 0.05);
      if (ratio < 3) found.push(`text is too faint (${ratio.toFixed(2)}): ${say(element)}`);
    }
    return [...new Set(found)];
  }, within);
}

/**
 * Looks at the current screen in both themes and three widths: no fault
 * of layout in any, and a picture of each kept under `test-shots`.
 * `ready` is waited for after each change, for screens that rearrange.
 */
export async function inspect(page: Page, name: string, options: { within?: string; sizes?: (keyof typeof SIZES)[]; ready?: () => Promise<void> } = {}): Promise<void> {
  const found: string[] = [];
  const before = page.viewportSize()!;
  const theme = (await page.evaluate(() => document.documentElement.dataset.theme)) as Theme;
  for (const size of options.sizes ?? (['wide', 'medium', 'narrow'] as const)) {
    await page.setViewportSize(SIZES[size]);
    for (const tone of ['dark', 'light'] as const) {
      await page.evaluate((tone) => (document.documentElement.dataset.theme = tone), tone);
      await options.ready?.();
      // Transitions of colour are let to finish.
      await page.waitForTimeout(250);
      await page.screenshot({ path: `test-shots/${name}-${size}-${tone}.png` });
      for (const fault of await faults(page, options.within)) found.push(`${size}, ${tone}: ${fault}`);
    }
  }
  await page.evaluate((theme) => (document.documentElement.dataset.theme = theme), theme);
  await page.setViewportSize(before);
  expect(found, `faults of layout in ${name}`).toEqual([]);
}
