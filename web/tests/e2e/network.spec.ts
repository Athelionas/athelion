// What reaches beyond the daemon itself: a port mapping asked of a
// router, which a small one here stands in for, and peers found by
// multicast on the local network.
import { createSocket, type Socket } from 'node:dgram';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import { Daemon, expect, pageOf, test } from './fixtures';

const settingsOf = async (page: Page): Promise<Locator> => {
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  const dialog = page.locator('dialog[open]').filter({ has: page.locator('#settings-title') });
  await expect(dialog).toBeVisible();
  return dialog;
};
const part = (dialog: Locator, title: string): Locator => dialog.locator('section').filter({ has: dialog.page().locator('h3', { hasText: title }) });

interface Asked {
  protocol: 'udp' | 'tcp';
  port: number;
  wanted: number;
  lifetime: number;
}

/** A router that speaks NAT-PMP on loopback: it grants what is asked at a public port of its own choosing. */
async function router(publicPort: number): Promise<{ socket: Socket; address: string; asked: Asked[] }> {
  const socket = createSocket('udp4');
  const asked: Asked[] = [];
  const started = Date.now();
  socket.on('message', (request, from) => {
    if (request.length < 12 || request[0] !== 0 || (request[1] !== 1 && request[1] !== 2)) return;
    const [port, wanted, lifetime] = [request.readUInt16BE(4), request.readUInt16BE(6), request.readUInt32BE(8)];
    asked.push({ protocol: request[1] === 1 ? 'udp' : 'tcp', port, wanted, lifetime });
    const answer = Buffer.alloc(16);
    answer[1] = 128 + request[1];
    answer.writeUInt32BE(Math.floor((Date.now() - started) / 1000), 4);
    answer.writeUInt16BE(port, 8);
    // (A mapping given up is confirmed with no port and no lifetime.)
    answer.writeUInt16BE(lifetime === 0 ? 0 : publicPort, 10);
    answer.writeUInt32BE(Math.min(lifetime, 600), 12);
    socket.send(answer, from.port, from.address);
  });
  await new Promise<void>((resolve) => socket.bind(0, '127.0.0.1', resolve));
  return { socket, address: `127.0.0.1:${socket.address().port}`, asked };
}

test('a port mapping granted by the router is shown, and given up when it is switched off', async ({ browser }) => {
  test.setTimeout(120_000);
  const PUBLIC = 40123;
  const mock = await router(PUBLIC);
  const daemon = new Daemon();
  try {
    await daemon.start({ portMapping: mock.address });
    const { page, problems } = await pageOf(browser, daemon);
    // Asked for both protocols, for the port peers connect to; the second at the port the first was given.
    await expect.poll(() => mock.asked.length, { timeout: 20_000 }).toBeGreaterThanOrEqual(2);
    expect(mock.asked.slice(0, 2)).toEqual([
      { protocol: 'tcp', port: daemon.peerPort, wanted: daemon.peerPort, lifetime: expect.any(Number) },
      { protocol: 'udp', port: daemon.peerPort, wanted: PUBLIC, lifetime: expect.any(Number) },
    ]);
    expect(mock.asked[0].lifetime).toBeGreaterThan(0);
    await expect.poll(async () => (await daemon.json('/status')).mapped_port, { timeout: 15_000 }).toBe(PUBLIC);

    let dialog = await settingsOf(page);
    await expect(dialog.locator('p.status').first()).toContainText(`peers on port ${daemon.peerPort} (public ${PUBLIC})`, { timeout: 15_000 });
    const box = part(dialog, 'Network').locator('label').filter({ hasText: /pass the peer port on/ }).locator('input[type=checkbox]');
    await expect(box).toBeChecked();

    // Switched off: the daemon starts its network side anew, and the router is told to end the mapping.
    const before = mock.asked.length;
    await box.uncheck();
    await part(dialog, 'Network').getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => mock.asked.slice(before).filter((one) => one.lifetime === 0).map((one) => one.protocol).sort(), { timeout: 30_000 }).toEqual(['tcp', 'udp']);
    expect(mock.asked.slice(before).every((one) => one.port === daemon.peerPort)).toBe(true);
    await expect.poll(async () => (await daemon.json('/status').catch(() => ({ mapped_port: -1 }))).mapped_port, { timeout: 30_000 }).toBeNull();
    await expect(dialog.locator('p.status').first()).toContainText(`peers on port ${daemon.peerPort} ·`, { timeout: 20_000 });
    await expect(dialog.locator('p.status').first()).not.toContainText('public');
    await expect(box).not.toBeChecked();

    // And on again from the page: asked anew, and shown again.
    const again = mock.asked.length;
    await expect(part(dialog, 'Network').getByRole('button', { name: 'Save' })).toBeEnabled({ timeout: 20_000 });
    await box.check();
    await part(dialog, 'Network').getByRole('button', { name: 'Save' }).click();
    await expect.poll(() => mock.asked.slice(again).filter((one) => one.lifetime > 0).length, { timeout: 30_000 }).toBeGreaterThanOrEqual(2);
    await expect(dialog.locator('p.status').first()).toContainText(`(public ${PUBLIC})`, { timeout: 20_000 });
    expect(problems, 'errors in the page').toEqual([]);
    await page.context().close();
  } finally {
    await daemon.stop();
    mock.socket.close();
  }
});

test('two daemons on one network find each other by multicast alone', async ({ browser }, info) => {
  test.setTimeout(120_000);
  const [seeder, here] = [new Daemon(), new Daemon()];
  try {
    // Reachable on the address the announcements come from, which is not loopback.
    await seeder.start({ privateAddresses: true, localDiscovery: true, peerHost: '0.0.0.0' });
    if (!(await seeder.json('/status')).local_discovery) {
      // (As the library's own test of it: nothing to send multicast on.)
      info.annotations.push({ type: 'note', description: 'this host has no network to send multicast on' });
      return;
    }
    const id = await seeder.seed('mock-nearby', 3 * 16384 + 9);
    const file = new Uint8Array(await (await seeder.request('GET', `/torrents/${id}/file`)).arrayBuffer());
    await here.start({ privateAddresses: true, localDiscovery: true, peerHost: '0.0.0.0' });
    const { page, problems } = await pageOf(browser, here);

    const dialog = await settingsOf(page);
    await expect(dialog.locator('p.status').first()).toContainText('· local discovery');
    await expect(part(dialog, 'Network').locator('label').filter({ hasText: /local network/ }).locator('input[type=checkbox]').first()).toBeChecked();
    await dialog.getByRole('button', { name: 'Close settings' }).click();

    // No tracker, no DHT, no peer named: the torrent alone.
    await here.add(file as unknown as string);
    const row = page.locator('li.row').filter({ has: page.locator('.title[title="mock-nearby"]') });
    await expect(row.locator('.state')).toHaveText('Seeding', { timeout: 60_000 });
    expect(readFileSync(join(here.downloads, 'mock-nearby')).equals(readFileSync(join(seeder.downloads, 'mock-nearby')))).toBe(true);
    expect((await here.json<any[]>('/torrents'))[0].downloaded).toBeGreaterThanOrEqual(3 * 16384 + 9);
    expect(problems, 'errors in the page').toEqual([]);
    await page.context().close();
  } finally {
    await Promise.all([seeder.stop(), here.stop()]);
  }
});
