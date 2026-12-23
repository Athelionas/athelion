// The distributed hash table among three daemons on loopback: the page
// says how many nodes are known, and a magnet link without a tracker
// finds its peer and its metadata through them. Each daemon has a
// loopback address of its own, as the table keeps one node of an address.
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { Daemon, expect, test } from './fixtures';

test('the nodes of the DHT are counted, and a magnet link is fetched through them', async ({ browser }) => {
  test.setTimeout(180_000);
  // The first waits to be asked; the second asks the first, and seeds;
  // the third, whose page is looked at, asks both.
  const [keeper, seeder, here] = [new Daemon(), new Daemon(), new Daemon()];
  try {
    await keeper.start({ privateAddresses: true, peerHost: '127.0.0.2', dht: [] });
    await seeder.start({ privateAddresses: true, peerHost: '127.0.0.3', dht: [`127.0.0.2:${keeper.peerPort}`] });
    await expect.poll(async () => (await seeder.json('/status')).dht_nodes, { timeout: 30_000 }).toBe(1);
    // It seeds, and says so to the table: the keeper notes it.
    const id = await seeder.seed('mock-found', 3 * 16384 + 5);

    await here.start({ privateAddresses: true, dht: [`127.0.0.2:${keeper.peerPort}`, `127.0.0.3:${seeder.peerPort}`] });
    const context = await browser.newContext({ baseURL: here.origin });
    const [name, value] = here.cookie.split('=');
    await context.addCookies([{ name, value, url: here.origin }]);
    const page = await context.newPage();
    const problems: string[] = [];
    page.on('pageerror', (error) => problems.push(String(error)));
    await page.goto('/');
    await expect(page.locator('.shell')).toBeVisible();

    // Both answered, and are counted.
    await page.getByRole('button', { name: 'Settings', exact: true }).click();
    const settings = page.locator('dialog[open]').filter({ has: page.locator('#settings-title') });
    await expect(settings.locator('p.status').first()).toContainText('DHT 2 nodes', { timeout: 30_000 });
    expect((await here.json('/status')).dht_nodes).toBe(2);
    await settings.getByRole('button', { name: 'Close settings' }).click();

    // Only the info-hash is given: no tracker, no peer, no name.
    await page.keyboard.press('a');
    const add = page.locator('dialog[open]').filter({ has: page.locator('#add-title') });
    await add.getByLabel('Magnet link').fill(`magnet:?xt=urn:btih:${id}`);
    await add.getByRole('button', { name: 'Add', exact: true }).click();
    await expect(page.locator('dialog')).toHaveCount(0);
    // The name comes with the metadata, from the peer the table named.
    const row = page.locator('li.row').filter({ has: page.locator('.title[title="mock-found"]') });
    await expect(row.locator('.state')).toHaveText('Seeding', { timeout: 120_000 });
    expect(readFileSync(join(here.downloads, 'mock-found')).equals(readFileSync(join(seeder.downloads, 'mock-found')))).toBe(true);
    // Every byte came over the wire, from the one that had them.
    expect((await here.json<any[]>('/torrents'))[0].downloaded).toBeGreaterThanOrEqual(3 * 16384 + 5);
    expect((await seeder.json<any[]>('/torrents'))[0].uploaded).toBeGreaterThanOrEqual(3 * 16384 + 5);
    expect(problems, 'errors in the page').toEqual([]);
    await context.close();
  } finally {
    await Promise.all([keeper.stop(), seeder.stop(), here.stop()]);
  }
});
