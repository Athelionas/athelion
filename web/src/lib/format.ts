import type { Torrent } from './api';

const UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];

export function bytes(value: number): string {
  let unit = 0;
  while (value >= 1024 && unit < UNITS.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = unit === 0 || value >= 100 ? 0 : value >= 10 ? 1 : 2;
  return `${value.toFixed(digits)} ${UNITS[unit]}`;
}

export const rate = (value: number): string => (value > 0 ? `${bytes(value)}/s` : '—');

/** Progress towards the files selected for download. */
export const fraction = (torrent: Torrent): number =>
  torrent.state === 'checking'
    ? torrent.pieces_total > 0
      ? torrent.checked / torrent.pieces_total
      : 0
    : torrent.wanted > 0 ? (torrent.wanted - torrent.left) / torrent.wanted : torrent.size > 0 ? 1 : 0;

/** Progress as a percentage that only reads 100 when the torrent is truly complete. */
export function percent(torrent: Torrent): string {
  const value = fraction(torrent) * 100;
  if (torrent.size === 0) return '0.0';
  if (torrent.left === 0 && torrent.state !== 'checking') return '100';
  // Rounding must not get there either: the last half per cent is given
  // to a tenth.
  if (value >= 99.5) return '99.9';
  return value.toFixed(value < 9.95 ? 1 : 0);
}

export function duration(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return '∞';
  const s = Math.round(seconds);
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${s % 60}s`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
  return `${Math.floor(s / 86400)}d ${Math.floor((s % 86400) / 3600)}h`;
}

export function eta(torrent: Torrent): string | null {
  if (torrent.state !== 'downloading' || torrent.rate_down <= 0) return null;
  return duration(torrent.left / torrent.rate_down);
}

/** Uploaded relative to downloaded; data that was already on disk counts as downloaded. */
export function ratio(torrent: Torrent): string {
  const base = Math.max(torrent.downloaded, torrent.bytes_done);
  return base > 0 ? (torrent.uploaded / base).toFixed(2) : '—';
}

export function ago(unixSeconds: number): string {
  const seconds = Date.now() / 1000 - unixSeconds;
  if (seconds < 60) return 'just now';
  if (seconds < 3600) return `${Math.floor(seconds / 60)} min ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} h ago`;
  if (seconds < 86400 * 30) return `${Math.floor(seconds / 86400)} d ago`;
  return new Date(unixSeconds * 1000).toLocaleDateString();
}

export const date = (unixSeconds: number): string => new Date(unixSeconds * 1000).toLocaleString();

/** The state as shown: a torrent stopped by a seeding limit is finished, not merely paused. */
export const stateLabel = (torrent: Torrent): string => (torrent.finished ? 'Finished' : STATE_LABEL[torrent.state]);

const STATE_LABEL: Record<Torrent['state'], string> = {
  metadata: 'Fetching metadata',
  checking: 'Checking',
  downloading: 'Downloading',
  queued: 'Queued',
  seeding: 'Seeding',
  paused: 'Paused',
  moving: 'Moving data',
  error: 'Error',
};
