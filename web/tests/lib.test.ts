// Tests of the web UI's own logic, run by Node's built-in runner:
// `pnpm test`. No browser and no further package is involved.
import assert from 'node:assert/strict';
import { test } from 'node:test';

import type { Torrent } from '../src/lib/api.ts';
import { ago, bytes, duration, eta, fraction, percent, rate, ratio, stateLabel } from '../src/lib/format.ts';
import { ranked, scattered } from '../src/lib/match.ts';

/** A mock torrent: 1000 bytes, all wanted, none there yet. */
const torrent = (changes: Partial<Torrent> = {}): Torrent =>
  ({
    state: 'downloading',
    finished: false,
    size: 1000,
    wanted: 1000,
    left: 1000,
    pieces_total: 10,
    checked: 0,
    rate_down: 0,
    downloaded: 0,
    uploaded: 0,
    bytes_done: 0,
    ...changes,
  }) as Torrent;

test('sizes are given in binary units with three figures', () => {
  assert.equal(bytes(0), '0 B');
  assert.equal(bytes(1023), '1023 B');
  assert.equal(bytes(1024), '1.00 KiB');
  assert.equal(bytes(10 * 1024), '10.0 KiB');
  assert.equal(bytes(100 * 1024), '100 KiB');
  assert.equal(bytes(1.5 * 1024 ** 3), '1.50 GiB');
  assert.equal(bytes(1024 ** 6), '1024 PiB');
  assert.equal(rate(0), '—');
  assert.equal(rate(2048), '2.00 KiB/s');
});

test('progress reads 100 only when nothing is left', () => {
  assert.equal(percent(torrent()), '0.0');
  assert.equal(percent(torrent({ left: 950 })), '5.0');
  assert.equal(percent(torrent({ left: 500 })), '50');
  assert.equal(percent(torrent({ left: 1 })), '99.9');
  assert.equal(percent(torrent({ left: 4 })), '99.9');
  assert.equal(percent(torrent({ left: 6 })), '99');
  assert.equal(percent(torrent({ left: 901 })), '9.9');
  assert.equal(percent(torrent({ left: 0, state: 'seeding' })), '100');
  assert.equal(percent(torrent({ size: 0, wanted: 0, left: 0 })), '0.0');
});

test('progress counts the files selected, and the pieces read during a check', () => {
  assert.equal(fraction(torrent({ wanted: 400, left: 100 })), 0.75);
  assert.equal(fraction(torrent({ wanted: 0, left: 0 })), 1);
  assert.equal(fraction(torrent({ state: 'checking', checked: 3, left: 0 })), 0.3);
  assert.equal(percent(torrent({ state: 'checking', checked: 10, left: 0 })), '99.9');
  assert.equal(fraction(torrent({ state: 'checking', pieces_total: 0 })), 0);
});

test('durations are given in their two largest units', () => {
  assert.equal(duration(0), '0s');
  assert.equal(duration(59.4), '59s');
  assert.equal(duration(61), '1m 1s');
  assert.equal(duration(3600), '1h 0m');
  assert.equal(duration(90061), '1d 1h');
  assert.equal(duration(Infinity), '∞');
  assert.equal(duration(-1), '∞');
});

test('time left is given only while data arrives', () => {
  assert.equal(eta(torrent()), null);
  assert.equal(eta(torrent({ rate_down: 100, left: 1000 })), '10s');
  assert.equal(eta(torrent({ state: 'seeding', rate_down: 100 })), null);
});

test('the ratio counts data that was already there as downloaded', () => {
  assert.equal(ratio(torrent()), '—');
  assert.equal(ratio(torrent({ downloaded: 1000, uploaded: 500 })), '0.50');
  assert.equal(ratio(torrent({ downloaded: 0, bytes_done: 1000, uploaded: 2000 })), '2.00');
});

test('a torrent stopped by a seeding limit is finished, not paused', () => {
  assert.equal(stateLabel(torrent({ state: 'paused' })), 'Paused');
  assert.equal(stateLabel(torrent({ state: 'paused', finished: true })), 'Finished');
  assert.equal(stateLabel(torrent({ state: 'moving' })), 'Moving data');
});

test('recent times are given as how long ago', () => {
  const now = Date.now() / 1000;
  assert.equal(ago(now - 5), 'just now');
  assert.equal(ago(now - 125), '2 min ago');
  assert.equal(ago(now - 7300), '2 h ago');
  assert.equal(ago(now - 3 * 86400 - 60), '3 d ago');
});

const commands = [
  { label: 'Re-check', hint: 'mock torrent' },
  { label: 'Remove torrent', hint: 'mock torrent' },
  { label: 'Pause', hint: 'mock torrent' },
  { label: 'Set label…' },
  { label: 'Choose theme', hint: 'settings' },
];
const found = (query: string) => ranked(commands, query).map((command) => command.label);

test('the palette lists everything until something is typed', () => {
  assert.deepEqual(found(''), commands.map((command) => command.label));
  assert.deepEqual(found('   '), commands.map((command) => command.label));
});

test('the palette puts labels that start with the query first', () => {
  // "Pause" is found by its hint ("torrent"), after the two by their label.
  assert.deepEqual(found('re'), ['Re-check', 'Remove torrent', 'Pause']);
  assert.deepEqual(found('label'), ['Set label…']);
  assert.deepEqual(found('the'), ['Choose theme']);
  // Every word must occur, in the label or the hint.
  assert.deepEqual(found('mock pause'), ['Pause']);
  assert.deepEqual(found('settings pause'), []);
});

test('the palette finds a label by its letters in order, after the exact matches', () => {
  assert.equal(scattered('rchk', 're-check'), true);
  assert.equal(scattered('kchr', 're-check'), false);
  assert.deepEqual(found('rchk'), ['Re-check']);
  assert.deepEqual(found('rmv'), ['Remove torrent']);
  // Two letters are too few to go by.
  assert.deepEqual(found('pe'), []);
  // An exact match comes before a scattered one.
  assert.deepEqual(found('set'), ['Set label…', 'Choose theme', 'Re-check'].filter((label) => found('set').includes(label)));
  assert.equal(found('set')[0], 'Set label…');
});
