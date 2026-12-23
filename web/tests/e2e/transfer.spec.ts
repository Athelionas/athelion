// What only shows while data moves or is worked on: a transfer between
// two daemons on loopback, with its peers and rates, the stop at a
// seeding limit, and the states of a check and of a move.
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import { Daemon, expect, inspect, test } from './fixtures';

const PANE = 'aside[aria-label="Torrent details"]';
const MIB = 1024 * 1024;
const SIZE = 24 * MIB;

// Peers on loopback are refused unless the settings file allows them.
test.use({ daemonOptions: { privateAddresses: true } });

const rowOf = (page: Page, name: string) => page.locator('li.row').filter({ has: page.locator(`.title[title="${name}"]`) });
const toast = (page: Page, text: string | RegExp) => page.locator('.toast').filter({ hasText: text }).last();
const section = (pane: Locator, title: string) => pane.locator('section').filter({ has: pane.page().locator('h3').filter({ hasText: new RegExp(`^\\s*${title}`) }) });
const figure = (pane: Locator, name: string) => pane.locator('dl.figures div').filter({ has: pane.page().locator('dt', { hasText: new RegExp(`^${name}$`) }) }).locator('dd');
const limits = (daemon: Daemon, down: number) => daemon.request('PUT', '/settings', { limit_down: down, limit_up: 0, seed_ratio_percent: 0, seed_minutes: 0 });

/**
 * Looks at the list beside the open pane, and at the pane at every
 * width: on a narrow screen the pane lies over the list.
 */
async function look(page: Page, name: string): Promise<void> {
  for (const [part, options] of [
    ['list', { sizes: ['wide', 'medium'] as ('wide' | 'medium')[] }],
    ['pane', { within: PANE }],
  ] as const) {
    const fault = await inspect(page, `transfer-${name}-${part}`, options).then(
      () => '',
      (error: Error) => error.message,
    );
    expect.soft(fault, `the look of ${name}, ${part}`).toBe('');
  }
}

test.afterEach(async ({ daemon }) => {
  await limits(daemon, 0);
  await daemon.clear();
});

test('a torrent is downloaded from another daemon, seeded back to it, and stops at its limit', async ({ app, daemon }) => {
  test.setTimeout(150_000);
  const other = new Daemon();
  await other.start({ privateAddresses: true });
  try {
    const there = await other.seed('mock-transfer', SIZE);
    const file = new Uint8Array(await (await other.request('GET', `/torrents/${there}/file`)).arrayBuffer());

    // Slowly at first, so that there is something to look at.
    expect((await limits(daemon, MIB)).status).toBe(204);
    const id = await daemon.add(file as unknown as string);
    expect(id).toBe(there);
    const row = rowOf(app, 'mock-transfer');
    await expect(row.locator('.state')).toHaveText('Downloading');
    await expect(row.locator('.peers')).toHaveText('0');

    // The other daemon is named by hand: there is no tracker and no DHT.
    await row.locator('.open').click();
    const pane = app.locator(PANE);
    const peers = section(pane, 'Peers');
    await expect(peers.locator('p.more')).toHaveText('No peer is connected at the moment.');
    const address = `127.0.0.1:${other.peerPort}`;
    await peers.getByLabel('Address and port of a peer to call on').fill(address);
    await peers.getByRole('button', { name: 'Add peer' }).click();
    await expect(toast(app, 'Calling on the peer')).toBeVisible();

    // The peer: what it runs, where it is, that it has everything, and what comes from it.
    const peer = peers.locator('ul.peers > li');
    await expect(peer).toHaveCount(1);
    await expect(peers.locator('h3 .mono')).toHaveText('1');
    await expect(peer.locator('.client')).toHaveText(/^Athelion \d+\.\d+\.\d+/);
    await expect(peer.locator('.address')).toHaveText(address);
    await expect(peer.locator('.share')).toHaveText('Seed');
    await expect(peer.locator('.flow span').first()).toHaveText(/[\d.]+ (KiB|MiB)\/s/, { timeout: 15_000 });
    await expect(peer.locator('.flow span').nth(1)).toHaveText('—');
    await expect(peer.getByRole('button', { name: `Disconnect ${address}` })).toBeVisible();
    await expect(peer.getByRole('button', { name: `Ban ${address}` })).toBeVisible();
    expect((await daemon.json(`/torrents/${id}/peers`)).map((one: any) => [one.address, one.outgoing, one.progress])).toEqual([[address, true, 1]]);

    // The row and the figures follow the transfer, held to its limit.
    await expect(row.locator('.peers')).toHaveText('1');
    await expect(row.locator('.down')).toHaveText(/[\d.]+ (KiB|MiB)\/s/);
    await expect(row.locator('.sub')).toContainText(/· \d+s left/);
    await expect(row.locator('.progress .mono')).toHaveText(/^\d+(\.\d)?%$/);
    await expect(figure(pane, 'Peers')).toHaveText('1');
    await expect(figure(pane, 'Down')).toHaveText(/[\d.]+ (KiB|MiB)\/s/);
    await expect(app.locator('button.rates')).toContainText(/[\d.]+ (KiB|MiB)\/s/);
    const rate = (await daemon.json<any[]>('/torrents'))[0].rate_down;
    expect(rate).toBeGreaterThan(0);
    expect(rate).toBeLessThan(2 * MIB);
    await look(app, 'downloading');

    // Without the limit it is soon whole, and the same as what was seeded.
    await limits(daemon, 0);
    await expect(row.locator('.state')).toHaveText('Seeding', { timeout: 30_000 });
    await expect(row.locator('.progress .mono')).toHaveText('100%');
    await expect(figure(pane, 'Have')).toHaveText('24.0 MiB');
    expect(readFileSync(join(daemon.downloads, 'mock-transfer')).equals(readFileSync(join(other.downloads, 'mock-transfer')))).toBe(true);

    // A limit of its own: it stops once half of it has been given on.
    const options = (await daemon.json(`/torrents/${id}`)).options;
    expect((await daemon.request('PUT', `/torrents/${id}/options`, { ...options, seed_ratio_percent: 50, seed_minutes: 0 })).status).toBe(204);
    // The other daemon loses the data and fetches it again, from here.
    await other.request('DELETE', `/torrents/${there}?delete_data=true`);
    await expect.poll(async () => (await other.json<any[]>('/torrents')).length).toBe(0);
    await other.add(file as unknown as string);
    expect((await other.request('POST', `/torrents/${there}/peers`, { peers: [`127.0.0.1:${daemon.peerPort}`] })).status).toBe(204);
    await expect(row.locator('.state')).toHaveText('Finished', { timeout: 40_000 });
    await expect(pane.locator('.status')).toContainText('Finished');
    const done = (await daemon.json<any[]>('/torrents'))[0];
    expect([done.state, done.finished]).toEqual(['paused', true]);
    expect(done.uploaded).toBeGreaterThanOrEqual(SIZE / 2);
    await expect(figure(pane, 'Uploaded')).toHaveText(/[\d.]+ MiB/);
    await expect(figure(pane, 'Ratio')).toHaveText(/^(0\.[5-9]\d|1\.\d\d)$/);
    await expect(peers.locator('p.more')).toHaveText('A paused torrent has no connections.');
    await look(app, 'finished');

    // Started again by hand, it seeds on.
    await row.hover();
    await row.getByRole('button', { name: 'Resume' }).click();
    await expect(row.locator('.state')).toHaveText('Seeding');
  } finally {
    await other.stop();
  }
});

// A check and a move are over in an instant with data of a test's size.
// The states are therefore put into what the daemon sends to the page;
// that they are entered at all is tested with the daemon itself.
for (const [state, label] of [
  ['checking', 'Checking'],
  ['moving', 'Moving data'],
] as const) {
  test(`a torrent in the state "${label}" says so in its row and its pane`, async ({ app, daemon }) => {
    await daemon.seed(`mock-${state}`, 10 * 16384);
    const as = (torrent: any) => (torrent.name === `mock-${state}` ? { ...torrent, state, checked: Math.floor(torrent.pieces_total * 0.4), rate_up: 0 } : torrent);
    await app.routeWebSocket(/\/api\/v1\/events$/, (socket) => {
      const server = socket.connectToServer();
      server.onMessage((message) => {
        const sent = JSON.parse(String(message));
        if (sent.torrents) sent.torrents = sent.torrents.map(as);
        if (sent.changed) sent.changed = sent.changed.map(as);
        socket.send(JSON.stringify(sent));
      });
    });
    await app.reload();
    const row = rowOf(app, `mock-${state}`);
    await expect(row.locator('.state')).toHaveText(label);
    await expect(row).toHaveClass(new RegExp(`\\b${state}\\b`));
    // A check counts the pieces looked at, not those there.
    await expect(row.locator('.progress .mono')).toHaveText(state === 'checking' ? '40%' : '100%');
    // Data that is being moved is left alone.
    await row.hover();
    const toggle = row.locator('.actions button').first();
    if (state === 'moving') await expect(toggle).toBeDisabled();
    else await expect(toggle).toBeEnabled();
    await row.locator('.open').click();
    await expect(app.locator(`${PANE} .status`)).toContainText(label);
    await look(app, state);
  });
}
