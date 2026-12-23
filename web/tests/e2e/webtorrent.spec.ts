// Peers in browsers: a page of this Chromium takes part in a swarm as
// WebTorrent does, with the browser's own WebRTC, and meets the daemon
// through a WebSocket tracker that a small one here stands in for.
import { createHash } from 'node:crypto';
import { createServer, type Server } from 'node:http';
import type { Duplex } from 'node:stream';
import type { Browser, Page } from '@playwright/test';
import { Daemon, expect, pageOf, test } from './fixtures';

const PIECE = 16384;

interface Tracker {
  server: Server;
  url: string;
  /** What peers told it, in order. */
  told: any[];
}

/**
 * A WebSocket tracker as WebTorrent's: each offer of an announce goes to
 * another peer of the swarm, each answer to the peer it is for.
 */
async function tracker(): Promise<Tracker> {
  const told: any[] = [];
  const swarm = new Map<string, (message: unknown) => void>();
  const server = createServer();
  server.on('upgrade', (request, socket: Duplex) => {
    const accept = createHash('sha1').update(`${request.headers['sec-websocket-key']}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    const frame = (opcode: number, payload: Buffer) => {
      const head = payload.length < 126 ? Buffer.from([0x80 | opcode, payload.length]) : Buffer.from([0x80 | opcode, 126, payload.length >> 8, payload.length & 255]);
      socket.write(Buffer.concat([head, payload]));
    };
    const send = (message: unknown) => frame(1, Buffer.from(JSON.stringify(message)));
    const take = (message: any) => {
      told.push(message);
      const { peer_id: from, info_hash } = message;
      if (message.answer) return swarm.get(message.to_peer_id)?.({ action: 'announce', answer: message.answer, offer_id: message.offer_id, peer_id: from, info_hash });
      if (message.event === 'stopped') swarm.delete(from);
      else swarm.set(from, send);
      send({ action: 'announce', interval: 120, info_hash, complete: 1, incomplete: swarm.size - 1 });
      const others = [...swarm].filter(([peer]) => peer !== from);
      (message.offers ?? []).slice(0, others.length).forEach((offer: any, at: number) => {
        others[at][1]({ action: 'announce', offer: offer.offer, offer_id: offer.offer_id, peer_id: from, info_hash });
      });
    };
    let waiting = Buffer.alloc(0);
    socket.on('error', () => {});
    socket.on('data', (data: Buffer) => {
      waiting = Buffer.concat([waiting, data]);
      // Frames of a client: masked, and here never longer than 64 KiB.
      for (;;) {
        if (waiting.length < 2) return;
        const short = waiting[1] & 127;
        const [length, head] = short === 126 ? [waiting.length >= 4 ? waiting.readUInt16BE(2) : 0, 8] : [short, 6];
        if (waiting.length < head || waiting.length < head + length) return;
        const mask = waiting.subarray(head - 4, head);
        const payload = Buffer.from(waiting.subarray(head, head + length).map((byte, at) => byte ^ mask[at % 4]));
        const opcode = waiting[0] & 15;
        waiting = waiting.subarray(head + length);
        if (opcode === 1) take(JSON.parse(payload.toString()));
        else if (opcode === 9) frame(10, payload);
        else if (opcode === 8) return void socket.end();
      }
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  return { server, url: `ws://127.0.0.1:${(server.address() as { port: number }).port}/announce`, told };
}

/** What the page of a browser peer is given, and what it reports. */
interface Meeting {
  url: string;
  infoHash: string;
  /** Whether the page offers the connection, or waits for an offer to answer. */
  offering: boolean;
}

/**
 * Runs in the page: joins the swarm at the tracker, opens a data channel
 * with the peer met there, greets it and asks it for the first block.
 * Returns the peer's id and the block, if the peer gave one.
 */
async function meet({ url, infoHash, offering }: Meeting): Promise<{ client: string; block: number[]; candidates: string[] }> {
  const binary = (bytes: Uint8Array) => String.fromCharCode(...bytes);
  const hash = Uint8Array.from((infoHash.match(/../g) ?? []).map((pair) => parseInt(pair, 16)));
  const id = new TextEncoder().encode('-WW0001-mockbrowser0');
  const socket = new WebSocket(url);
  await new Promise((resolve, reject) => {
    socket.onopen = resolve;
    socket.onerror = reject;
  });
  const next = (wanted: string) =>
    new Promise<any>((resolve) => {
      const hear = (event: MessageEvent) => {
        const message = JSON.parse(event.data);
        if (message[wanted]) {
          socket.removeEventListener('message', hear);
          resolve(message);
        }
      };
      socket.addEventListener('message', hear);
    });
  const peer = new RTCPeerConnection();
  // (Kept from the collector for as long as the page is open.)
  Object.assign(window, { peer, socket });
  // As WebTorrent does: the description is sent whole, once every address is in it.
  const described = async (description: RTCSessionDescriptionInit) => {
    await peer.setLocalDescription(description);
    if (peer.iceGatheringState !== 'complete') await new Promise<void>((resolve) => peer.addEventListener('icegatheringstatechange', () => peer.iceGatheringState === 'complete' && resolve()));
    return { type: peer.localDescription!.type, sdp: peer.localDescription!.sdp };
  };
  const announce = { action: 'announce', info_hash: binary(hash), peer_id: binary(id), uploaded: 0, downloaded: 0, left: 1, event: 'started' };
  let channel: RTCDataChannel;
  if (offering) {
    channel = peer.createDataChannel('mock');
    const offer = await described(await peer.createOffer());
    const answered = next('answer');
    socket.send(JSON.stringify({ ...announce, numwant: 1, offers: [{ offer, offer_id: binary(crypto.getRandomValues(new Uint8Array(20))) }] }));
    await peer.setRemoteDescription((await answered).answer);
  } else {
    const offered = next('offer');
    const opened = new Promise<RTCDataChannel>((resolve) => peer.addEventListener('datachannel', (event) => resolve(event.channel)));
    socket.send(JSON.stringify({ ...announce, numwant: 0, offers: [] }));
    const offer = await offered;
    await peer.setRemoteDescription(offer.offer);
    const answer = await described(await peer.createAnswer());
    socket.send(JSON.stringify({ action: 'announce', info_hash: binary(hash), peer_id: binary(id), to_peer_id: offer.peer_id, answer, offer_id: offer.offer_id }));
    channel = await opened;
  }
  channel.binaryType = 'arraybuffer';
  let heard = new Uint8Array(0);
  let wake = () => {};
  channel.addEventListener('message', (event) => {
    const more = new Uint8Array(event.data as ArrayBuffer);
    const joined = new Uint8Array(heard.length + more.length);
    joined.set(heard);
    joined.set(more, heard.length);
    heard = joined;
    wake();
  });
  if (channel.readyState !== 'open') await new Promise((resolve) => channel.addEventListener('open', resolve));
  const read = async (length: number) => {
    while (heard.length < length) await new Promise<void>((resolve) => (wake = resolve));
    const taken = heard.slice(0, length);
    heard = heard.slice(length);
    return taken;
  };
  const message = (kind: number, ...numbers: number[]) => {
    const bytes = new DataView(new ArrayBuffer(5 + 4 * numbers.length));
    bytes.setUint32(0, 1 + 4 * numbers.length);
    bytes.setUint8(4, kind);
    numbers.forEach((number, at) => bytes.setUint32(5 + 4 * at, number));
    channel.send(bytes.buffer);
  };
  // The greeting of the peer protocol, without extensions.
  const greeting = new Uint8Array(68);
  greeting.set([19, ...new TextEncoder().encode('BitTorrent protocol')]);
  greeting.set(hash, 28);
  greeting.set(id, 48);
  channel.send(greeting);
  const theirs = await read(68);
  if (binary(theirs.slice(28, 48)) !== binary(hash)) throw new Error('the peer greeted for another torrent');
  const client = binary(theirs.slice(48, 56));
  const candidates = (peer.remoteDescription?.sdp ?? '').split('\r\n').filter((line) => line.startsWith('a=candidate:'));
  if (!offering) return { client, block: [], candidates };
  // Interested; then, once it lets us, the first block of the first piece.
  message(2);
  for (;;) {
    const length = new DataView((await read(4)).buffer).getUint32(0);
    const body = await read(length);
    if (body[0] === 1) message(6, 0, 0, 16384);
    if (body[0] === 7) return { client, block: [...body.slice(9)], candidates };
  }
}

/** A page that is not the daemon's, as that of any site would be. */
async function elsewhere(browser: Browser): Promise<Page> {
  const context = await browser.newContext();
  return context.newPage();
}

test('a browser fetches data from the daemon over WebRTC, and the daemon reaches a browser', async ({ browser }) => {
  test.setTimeout(120_000);
  const mock = await tracker();
  const daemon = new Daemon();
  try {
    await daemon.start({ privateAddresses: true, webrtc: true });
    const { page, problems } = await pageOf(browser, daemon);

    // The daemon has the data and announces it; the browser offers a connection, which the daemon takes.
    const seeded = await daemon.seed('mock-for-browsers', 3 * PIECE, { piece_length: PIECE, trackers: [[mock.url]] });
    await expect.poll(() => mock.told.length).toBeGreaterThan(0);
    expect(mock.told[0]).toMatchObject({ action: 'announce', event: 'started', numwant: 0, left: 0 });
    const fetching = await elsewhere(browser);
    const fetched = await fetching.evaluate(meet, { url: mock.url, infoHash: seeded, offering: true });
    expect(fetched.client).toBe('-AT0' + fetched.client.slice(4));
    const data = Array.from({ length: PIECE }, (_, at) => (at * 31 + 3 * PIECE) % 251);
    expect(fetched.block).toEqual(data);
    // It was told the daemon's address on the port peers connect to.
    expect(fetched.candidates.some((line) => line.includes(` ${daemon.peerPort} typ host`))).toBe(true);

    // The list of peers says how the browser is connected.
    const peers = await daemon.json<any[]>(`/torrents/${seeded}/peers`);
    expect(peers).toHaveLength(1);
    expect(peers[0]).toMatchObject({ webrtc: true, utp: false, outgoing: false, encrypted: false });
    await page.locator('li.row').filter({ has: page.locator('.title[title="mock-for-browsers"]') }).locator('.open').click();
    const shown = page.locator('ul.peers > li');
    await expect(shown).toHaveCount(1);
    await expect(shown).toHaveAttribute('title', /This peer connected to us · not obfuscated · over WebRTC/);
    await fetching.context().close();
    await expect.poll(async () => (await daemon.json<any[]>(`/torrents/${seeded}/peers`)).length, { timeout: 60_000 }).toBe(0);

    // The other way round: a browser waits in the swarm of a torrent the
    // daemon has nothing of; the daemon offers, and the browser answers.
    const info = `d6:lengthi5e4:name12:mock-wanted112:piece lengthi16384e6:pieces20:${'x'.repeat(20)}e`;
    const wanted = createHash('sha1').update(info).digest('hex');
    const waiting = await elsewhere(browser);
    const met = waiting.evaluate(meet, { url: mock.url, infoHash: wanted, offering: false });
    await expect.poll(() => mock.told.some((message) => message.numwant === 0 && message.left === 1)).toBe(true);
    const added = await daemon.add(`d8:announce${mock.url.length}:${mock.url}4:info${info}e`);
    expect((await met).client.startsWith('-AT0')).toBe(true);
    await expect.poll(async () => (await daemon.json<any[]>(`/torrents/${added}/peers`)).map((peer) => [peer.webrtc, peer.outgoing])).toEqual([[true, true]]);
    const offers = mock.told.find((message) => message.offers?.length > 0 && message.left === 5);
    expect(offers.offers.length).toBe(offers.numwant);
    await waiting.context().close();
    expect(problems).toEqual([]);
    await page.context().close();
  } finally {
    await daemon.stop();
    mock.server.closeAllConnections();
    mock.server.close();
  }
});
