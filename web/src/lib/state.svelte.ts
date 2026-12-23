import { ApiError, api, connectEvents, type BatchAction, type BatchExtra, type Torrent } from './api';

export interface Toast {
  id: number;
  kind: 'ok' | 'error';
  text: string;
}

export const app = $state({
  /** `offline` means the daemon could not be reached at start-up. */
  auth: 'unknown' as 'unknown' | 'in' | 'out' | 'offline',
  torrents: [] as Torrent[],
  /** Whether the event stream is connected. */
  live: false,
  selected: null as string | null,
  toasts: [] as Toast[],
  /** The colour of each label that has one, as `#rrggbb`. */
  labelColors: {} as Record<string, string>,
  /** Total transfer rates, one reading per update of the list, newest last. */
  history: { down: [] as number[], up: [] as number[] },
  /** How many torrents an action for several is being carried out on; 0 when none is. */
  busy: 0,
});

const HISTORY = 60;

function record(torrents: Torrent[]) {
  const sum = (rate: (torrent: Torrent) => number) => torrents.reduce((total, torrent) => total + rate(torrent), 0);
  app.history.down = [...app.history.down.slice(1 - HISTORY), sum((t) => t.rate_down)];
  app.history.up = [...app.history.up.slice(1 - HISTORY), sum((t) => t.rate_up)];
}

let stopEvents: (() => void) | null = null;
let nextToast = 0;

export function toast(kind: Toast['kind'], text: string) {
  const id = ++nextToast;
  app.toasts.push({ id, kind, text });
  setTimeout(() => (app.toasts = app.toasts.filter((t) => t.id !== id)), kind === 'error' ? 7000 : 3500);
}

/** Counts what the event stream has told, to tell a list that it has overtaken. */
let streamed = 0;
let recheck: ReturnType<typeof setTimeout> | undefined;

/**
 * Fetches the list so that the result of an action shows at once. If the
 * stream spoke while the answer was on its way the answer may be the older
 * of the two, a torrent removed since still in it, and is dropped: the
 * stream tells every change within a second anyway.
 */
async function refresh() {
  const before = streamed;
  const torrents = await api.list();
  if (streamed !== before) return;
  app.torrents = torrents;
  // The stream tells what changed between two of its looks, a second
  // apart, so a torrent that came and went between them is never
  // mentioned, and would stay here. If the stream stays silent, which it
  // does when nothing else changes, the list is asked for once more.
  clearTimeout(recheck);
  recheck = setTimeout(async () => {
    if (streamed !== before || app.auth !== 'in') return;
    const later = await api.list().catch(() => null);
    if (later && streamed === before) app.torrents = later;
  }, 2500);
}

function follow() {
  stopEvents?.();
  stopEvents = connectEvents({
    onTorrents: (torrents) => {
      streamed += 1;
      app.torrents = torrents;
      record(torrents);
    },
    onLive: (live) => (app.live = live),
    onUnauthorized: signedOut,
  });
}

function signedOut() {
  stopEvents?.();
  stopEvents = null;
  Object.assign(app, { auth: 'out', torrents: [], selected: null, live: false, history: { down: [], up: [] } });
}

/** Loads what is set for labels; the colours show in the list. */
export async function loadLabels() {
  const labels = await api.labels().catch(() => null);
  if (labels) app.labelColors = Object.fromEntries(labels.flatMap((label) => (label.color ? [[label.name, label.color]] : [])));
}

export async function boot() {
  try {
    app.auth = (await api.session()) ? 'in' : 'out';
  } catch {
    app.auth = 'offline';
    return;
  }
  if (app.auth === 'in') {
    follow();
    loadLabels();
  }
}

export async function signIn(password: string, remember = false) {
  await api.login(password, remember);
  app.auth = 'in';
  follow();
  loadLabels();
}

export async function signOut() {
  await api.logout().catch(() => {});
  signedOut();
}

/** Runs an API action, then refreshes the list so the result shows at once. */
/** Runs an action, reports its outcome and refreshes the list. Says whether it succeeded. */
/** What the daemon says begins in lower case; what is shown is a sentence. */
const sentence = (text: string) => text.charAt(0).toUpperCase() + text.slice(1);

export async function run(action: () => Promise<unknown>, done?: string): Promise<boolean> {
  try {
    await action();
    if (done) toast('ok', done);
    await refresh();
    return true;
  } catch (error) {
    if (error instanceof ApiError && error.status === 401) signedOut();
    else toast('error', error instanceof Error ? sentence(error.message) : 'The request failed.');
    return false;
  }
}

/** Whether a file looks like a torrent file; says so if not. */
export function isTorrentFile(file: File): boolean {
  const fits = file.name.toLowerCase().endsWith('.torrent');
  if (!fits) toast('error', `${file.name} is not a .torrent file.`);
  return fits;
}

/** Adds torrent files and a magnet link, to a directory and under a label if given. */
export async function addTorrents(what: { files: File[]; uri: string; dir: string; label: string; paused: boolean; unwanted?: number[] }) {
  const how = { dir: what.dir || undefined, label: what.label || undefined, paused: what.paused };
  const added: string[] = [];
  // Files chosen in the dialog, for the one torrent file it showed: the
  // torrent is added paused, told its files, and only then started.
  const unwanted = what.files.length === 1 ? (what.unwanted ?? []) : [];
  for (const file of what.files) {
    await run(async () => {
      const id = await api.add(file, unwanted.length > 0 ? { ...how, paused: true } : how);
      added.push(id);
      if (unwanted.length > 0) {
        await api.selectFiles(id, unwanted, []);
        if (!what.paused) await api.resume(id);
      }
    }, `Added ${file.name.replace(/\.torrent$/i, '')}`);
  }
  if (what.uri) await run(async () => added.push(await api.addMagnet(what.uri, how)), 'Added the magnet link');
  // One torrent added paused is opened, as its files are likely to be chosen next.
  if (what.paused && added.length === 1) app.selected = added[0];
}

/**
 * Runs one action for several torrents and reports once. An action the daemon knows by name goes in
 * one request, which does nothing at all if a torrent is gone meanwhile; another runs torrent by torrent.
 */
export async function runAll(
  torrents: Torrent[],
  action: BatchAction | ((torrent: Torrent) => Promise<unknown>),
  done: string,
  extra: BatchExtra = {},
) {
  // One at a time: a second action would be chosen from a list that the
  // first is still changing.
  if (app.busy > 0) {
    toast('error', 'The previous action is still being carried out.');
    return;
  }
  if (torrents.length === 0) return;
  app.busy = torrents.length;
  let failed = 0;
  let why = '';
  try {
    if (typeof action === 'string') {
      try {
        const result = await api.batch(torrents.map((torrent) => torrent.id), action, extra);
        failed = result.failed.length;
        why = result.failed[0]?.error ?? '';
      } catch (error) {
        if (error instanceof ApiError && error.status === 401) return signedOut();
        toast('error', error instanceof Error ? `Nothing was changed: ${error.message}` : 'Nothing was changed.');
        await refresh().catch(() => {});
        return;
      }
    } else {
      for (const torrent of torrents) {
        try {
          await action(torrent);
        } catch (error) {
          if (error instanceof ApiError && error.status === 401) return signedOut();
          failed += 1;
        }
      }
    }
    if (failed > 0) toast('error', `${failed} of ${torrents.length} torrents could not be changed${why ? `: ${why}` : '.'}`);
    else toast('ok', done);
    await refresh().catch(() => {});
  } finally {
    app.busy = 0;
  }
}

/** Whether the main action for a torrent starts it: resuming a paused one, or trying a failed one again. */
export const startable = (torrent: Torrent) => torrent.state === 'paused' || torrent.state === 'error';

export const toggle = (torrent: Torrent) =>
  run(() => (startable(torrent) ? api.resume(torrent.id) : api.pause(torrent.id)));

/** Moves the keyboard focus to a field when it appears; the `autofocus` attribute only works as a page loads. */
export function focus(node: HTMLElement) {
  node.focus();
  if (node instanceof HTMLInputElement) node.select();
}
