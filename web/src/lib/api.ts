export type TorrentState = 'metadata' | 'checking' | 'downloading' | 'queued' | 'seeding' | 'paused' | 'moving' | 'error';

export interface Torrent {
  id: string;
  name: string;
  state: TorrentState;
  error: string | null;
  size: number;
  /** Bytes in the pieces of the files selected for download, and how many of those are missing. */
  wanted: number;
  left: number;
  bytes_done: number;
  pieces_done: number;
  /** Pieces examined so far while the state is `checking`. */
  checked: number;
  pieces_total: number;
  /** Payload bytes sent and received since the torrent was added. */
  uploaded: number;
  downloaded: number;
  rate_down: number;
  rate_up: number;
  peers: number;
  added_at: number;
  private: boolean;
  /** The user's label for grouping torrents. */
  label: string | null;
  /** The user's tags, of which a torrent can have several. */
  tags: string[];
  /** Its place among the torrents that download or wait to, from 1; `null` for the others. */
  queue_place: number | null;
  /** Whether a seeding limit stopped the torrent. */
  finished: boolean;
}

/** What can be set for one torrent. */
export interface TorrentOptions {
  sequential: boolean;
  /** The first and the last piece of every file before the rest. */
  edges_first: boolean;
  /** Bytes per second; zero means unlimited. */
  limit_down: number;
  limit_up: number;
  /** `null` follows the general seeding limit; zero lifts it. */
  seed_ratio_percent: number | null;
  seed_minutes: number | null;
}

export interface Detail extends Torrent {
  download_dir: string;
  piece_length: number;
  /** Whether this is a BitTorrent v2 torrent. */
  v2: boolean;
  comment: string | null;
  created_by: string | null;
  creation_date: number | null;
  trackers: string[][];
  /** Addresses the torrent names as web seeds; the first few are used. */
  web_seeds: string[];
  files: TorrentFile[];
  options: TorrentOptions;
  /** Seconds spent seeding since the torrent was added. */
  seeded_secs: number;
}

export interface TorrentFile {
  /** The number by which the file is selected; not its place in the list. */
  index: number;
  path: string;
  size: number;
  /** Bytes of the file in verified pieces. */
  done: number;
  wanted: boolean;
  /** Downloaded before the other files. */
  high: boolean;
  /** Downloaded after the other files. */
  low: boolean;
}

export interface WebSeed {
  url: string;
  state: 'unused' | 'idle' | 'fetching' | 'failing' | 'resting' | 'dropped' | 'inactive';
  /** Pieces it delivered since the torrent started. */
  pieces: number;
  /** Bytes received from it since the torrent started. */
  bytes: number;
  /** Why its last request failed, until one succeeds. */
  error: string | null;
  /** Bytes per second, worked out in the browser from two readings. */
  rate?: number;
}

export interface Tracker {
  url: string;
  tier: number;
  state: 'idle' | 'announcing' | 'working' | 'failed' | 'inactive';
  error: string | null;
  peers: number | null;
  seeders: number | null;
  leechers: number | null;
  /** Downloads the tracker saw complete. */
  completed: number | null;
  /** Unix timestamps in seconds. */
  last_announce: number | null;
  next_announce: number | null;
  /** Moved here from an earlier tier because it kept failing. */
  moved: boolean;
}

export interface Peer {
  address: string;
  client: string;
  outgoing: boolean;
  /** Whether the connection is obfuscated. */
  encrypted: boolean;
  /** Whether the connection runs over uTP rather than TCP. */
  utp: boolean;
  /** Whether the connection is a WebRTC data channel, as a browser's is. */
  webrtc: boolean;
  /** Share of the torrent the peer has, from 0 to 1. */
  progress: number;
  downloaded: number;
  uploaded: number;
  choking_us: boolean;
  interested: boolean;
  choking_them: boolean;
  peer_interested: boolean;
  /** Of the other swarm of a torrent with both kinds of hashes. */
  other_swarm: boolean;
}

/** An API token for scripts, as listed; its value is shown only when it is created. */
export interface ApiToken {
  id: string;
  name: string;
  created_at: number;
  /** Whether it may only read. */
  read_only: boolean;
  /** Unix seconds after which it is refused; `null` for never. */
  expires_at: number | null;
}

/** A sign-in that is still valid. Only its times are known. */
export interface LoginSession {
  id: string;
  /** Whether it is the one this page uses. */
  current: boolean;
  created_at: number;
  /** When it lapses if it is not used again. */
  expires_at: number;
  /** When it ends whatever its use. */
  ends_at: number;
  /** Signed in with "keep me signed in". */
  remembered: boolean;
}

/** An address, or a range such as 192.0.2.0/24, whose connections are refused. */
export interface Ban {
  address: string;
  /** Made by hand, so it lasts until it is lifted. */
  permanent: boolean;
  /** Seconds until a ban for corrupt data ends. */
  expires_in: number | null;
}

/** One directory in the places torrents may be saved to, with the directories in it. */
export interface Directory {
  path: string;
  /** The directory above, unless that is outside those places. */
  parent: string | null;
  /** Whether it is there yet. */
  exists: boolean;
  directories: string[];
  /** The files in it, where they were asked for. */
  files: { name: string; size: number }[];
  /** Whether there are more than are listed. */
  truncated: boolean;
}

/** What a torrent is made of and with. */
export interface NewCreation {
  /** A file or directory in one of the places torrents may be saved to. */
  path: string;
  format: 'v1' | 'v2' | 'hybrid';
  /** Bytes per piece; chosen by the size if left out. */
  piece_length?: number;
  trackers: string[][];
  web_seeds: string[];
  private: boolean;
  comment?: string;
  source?: string;
  /** Add the torrent here once it is made, to seed the data where it is. */
  add: boolean;
  label?: string;
}

/** A torrent in the making, or made since the daemon started. */
export interface Creation {
  id: number;
  path: string;
  format: 'v1' | 'v2' | 'hybrid';
  stage: 'waiting' | 'hashing' | 'done' | 'failed' | 'stopped';
  done: number;
  total: number;
  /** Why it failed, or why the torrent made could not be added. */
  error: string | null;
  /** The info-hash of the torrent made. */
  torrent: string | null;
  added: boolean;
  started_at: number;
}

/** Where torrents may be saved: the default directory and further ones, including what is below them. */
export interface Locations {
  default: string;
  allowed: string[];
}

/** Transfer limits in bytes per second for all torrents together; zero means unlimited. */
/** The settings of the network side; a change of them makes the daemon start anew. */
export interface Network {
  encryption: 'allow' | 'prefer' | 'require' | 'handshake';
  utp: boolean;
  utp_first: boolean;
  max_connections: number;
  local_discovery: boolean;
  port_mapping: boolean;
  dht: boolean;
  /** Whether peers are met over WebRTC as well, through WebSocket trackers. */
  webrtc: boolean;
  /** The port peers connect to. */
  port: number;
  /** Trackers that keep failing: left in their tier, moved a tier later, or moved and back once they work. */
  failing: 'off' | 'demote' | 'promote';
  /** Minutes until a moved tracker is first asked again, and the longest wait between two such questions. */
  probe_first_minutes: number;
  probe_longest_minutes: number;
  /** Whether a second tracker of a tier is asked for private torrents as well. */
  probe_private: boolean;
}

export interface NetworkSettings {
  settings: Network;
  /** As the configuration file has them. */
  file: Network;
  /** Whether settings were chosen here, which go before the file's. */
  chosen: boolean;
  /** Whether the daemon runs with other settings than these, that is, is about to start anew. */
  restarting: boolean;
}

export interface Limits {
  limit_down: number;
  limit_up: number;
  /** Bytes per second for each single peer; zero means unlimited. */
  peer_limit_down?: number;
  peer_limit_up?: number;
  /** Seeding stops at this ratio, in percent, or after this many minutes; zero means no limit. */
  seed_ratio_percent: number;
  seed_minutes: number;
  /** Minutes of seeding without sending anything after which a torrent stops; zero for never. */
  seed_idle_minutes: number;
  /** What is done with a torrent at a seeding limit. */
  seed_action: 'stop' | 'remove' | 'remove_with_data';
  alternative: AlternativeLimits;
  /** How many torrents may download at once, the others waiting their turn; zero means any number. */
  max_downloads: number;
  /** Minutes without receiving anything after which a download gives up its place to the next; zero means never. */
  queue_stalled_minutes: number;
}

/** Other rate limits, in use when switched on or at the scheduled times. */
export interface AlternativeLimits {
  limit_down: number;
  limit_up: number;
  enabled: boolean;
  scheduled: boolean;
  /** Minutes after midnight in the daemon's time zone; a period that does not end after its start runs into the next day. */
  from_minute: number;
  to_minute: number;
  /** The days a period may begin on: bit 0 is Monday, bit 6 Sunday. */
  days: number;
  /** Further periods, at most seven, in use like the first. */
  more?: Period[];
}

/** A daily period of the alternative rates. */
export interface Period {
  from_minute: number;
  to_minute: number;
  days: number;
}

/** Rates over time, oldest first: one reading, in bytes per second, for every `step_secs` seconds. */
export interface RateSeries {
  step_secs: number;
  down: number[];
  up: number[];
}

/** The rates of all torrents together since the daemon started, and the totals over its restarts. */
/** One line of the daemon's log. */
export interface LogLine {
  /** When it was written, in seconds since 1970. */
  at: number;
  level: 'error' | 'warning' | 'info';
  text: string;
}

export interface History {
  recent: RateSeries;
  day: RateSeries;
  total_downloaded: number;
  total_uploaded: number;
  /** Unix seconds. */
  totals_since: number;
}

/** What is set for the torrents under one label. */
export interface LabelSettings {
  /** Bytes per second for the label's torrents together; zero means unlimited. */
  limit_down: number;
  limit_up: number;
  /** As `#rrggbb`. */
  color: string | null;
  /** Where a torrent added under the label is saved, unless a directory is named for it. */
  download_dir: string | null;
}

export interface LabelInfo extends LabelSettings {
  name: string;
  /** How many torrents carry the label. */
  torrents: number;
}

/** The limits as stored, and what is in effect. */
export interface Settings extends Limits {
  alternative_active: boolean;
  effective_limit_down: number;
  effective_limit_up: number;
  time_zone: string;
}

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

async function request(method: string, path: string, body?: BodyInit, type?: string): Promise<Response> {
  const response = await fetch(`/api/v1${path}`, {
    method,
    body,
    credentials: 'same-origin',
    headers: type ? { 'Content-Type': type } : undefined,
  });
  if (!response.ok) {
    const detail = await response.json().catch(() => null);
    throw new ApiError(response.status, detail?.error ?? `The server answered ${response.status}.`);
  }
  return response;
}

export const api = {
  /** Whether the browser holds a valid session. Throws only if the server is unreachable. */
  async session(): Promise<boolean> {
    try {
      await request('GET', '/session');
      return true;
    } catch (error) {
      if (error instanceof ApiError && error.status === 401) return false;
      throw error;
    }
  },
  login: (password: string, remember = false) => request('POST', '/login', JSON.stringify({ password, remember }), 'application/json'),
  logout: () => request('POST', '/logout'),
  list: async (): Promise<Torrent[]> => (await request('GET', '/torrents')).json(),
  detail: async (id: string): Promise<Detail> => (await request('GET', `/torrents/${id}`)).json(),
  /** Both return the identifier of the new torrent. */
  add: async (file: File, how: NewTorrent = {}): Promise<string> => {
    const query = new URLSearchParams();
    if (how.dir) query.set('download_dir', how.dir);
    if (how.label) query.set('label', how.label);
    if (how.paused) query.set('paused', 'true');
    const path = `/torrents${query.size > 0 ? `?${query}` : ''}`;
    return (await (await request('POST', path, file, 'application/x-bittorrent')).json()).id;
  },
  /** What a torrent file holds, without adding it. */
  inspect: async (file: File): Promise<Inspected> => (await request('POST', '/torrents/inspect', file, 'application/x-bittorrent')).json(),
  addMagnet: async (uri: string, how: NewTorrent = {}): Promise<string> => {
    const body = JSON.stringify({ uri, download_dir: how.dir || undefined, label: how.label || undefined, paused: how.paused ?? false });
    return (await (await request('POST', '/torrents/magnet', body, 'application/json')).json()).id;
  },
  /** The number of pieces and, in hexadecimal, the bitfield of those that are there. */
  pieces: async (id: string): Promise<{ total: number; have: string; fetching: string; absent: string }> => (await request('GET', `/torrents/${id}/pieces`)).json(),
  setOptions: (id: string, options: TorrentOptions) =>
    request('PUT', `/torrents/${id}/options`, JSON.stringify(options), 'application/json'),
  setLabel: (id: string, label: string | null) =>
    request('PUT', `/torrents/${id}/label`, JSON.stringify({ label }), 'application/json'),
  locations: async (): Promise<Locations> => (await request('GET', '/locations')).json(),
  history: async (): Promise<History> => (await request('GET', '/history')).json(),
  log: async (): Promise<LogLine[]> => (await request('GET', '/log')).json(),
  torrentHistory: async (id: string): Promise<RateSeries> => (await request('GET', `/torrents/${id}/history`)).json(),
  labels: async (): Promise<LabelInfo[]> => (await request('GET', '/labels')).json(),
  setLabelSettings: (name: string, settings: LabelSettings) =>
    request('PUT', `/labels/${encodeURIComponent(name)}`, JSON.stringify(settings), 'application/json'),
  /** Takes the settings from a label; the torrents keep it. */
  removeLabelSettings: (name: string) => request('DELETE', `/labels/${encodeURIComponent(name)}`),
  directories: async (path?: string, files = false): Promise<Directory> => {
    const query = [path ? `path=${encodeURIComponent(path)}` : '', files ? 'files=true' : ''].filter(Boolean).join('&');
    return (await request('GET', query ? `/directories?${query}` : '/directories')).json();
  },
  creations: async (): Promise<Creation[]> => (await request('GET', '/creations')).json(),
  /** Starts making a torrent of data that is on the server already. */
  create: async (what: NewCreation): Promise<{ id: number }> =>
    (await request('POST', '/creations', JSON.stringify(what), 'application/json')).json(),
  /** Forgets a torrent that was made; one in the making stops. */
  dropCreation: (id: number) => request('DELETE', `/creations/${id}`),
  status: async (): Promise<DaemonStatus> => (await request('GET', '/status')).json(),
  relocate: (id: string, dir: string) =>
    request('PUT', `/torrents/${id}/location`, JSON.stringify({ download_dir: dir }), 'application/json'),
  bans: async (): Promise<Ban[]> => (await request('GET', '/bans')).json(),
  /** Closes the connection to a peer, named as `address:port`, without banning it. */
  addPeers: (id: string, peers: string[]) => request('POST', `/torrents/${id}/peers`, JSON.stringify({ peers }), 'application/json'),
  /** Gives a file or a folder of a torrent another path below its download directory. */
  rename: (id: string, from: string, to: string) => request('POST', `/torrents/${id}/rename`, JSON.stringify({ from, to }), 'application/json'),
  moveInQueue: (id: string, to: 'top' | 'up' | 'down' | 'bottom') =>
    request('POST', `/torrents/${id}/queue`, JSON.stringify({ to }), 'application/json'),
  setTags: (id: string, tags: string[]) => request('PUT', `/torrents/${id}/tags`, JSON.stringify({ tags }), 'application/json'),
  disconnect: (id: string, address: string) => request('DELETE', `/torrents/${id}/peers/${encodeURIComponent(address)}`),
  ban: (address: string) => request('POST', '/bans', JSON.stringify({ address }), 'application/json'),
  unban: (address: string) => request('DELETE', `/bans/${encodeURIComponent(address)}`),
  /** One action for several torrents in one request; those it failed for come back with the reason. */
  batch: async (ids: string[], action: BatchAction, extra: BatchExtra = {}): Promise<{ done: number; failed: { id: string; error: string }[] }> =>
    (await request('POST', '/torrents/batch', JSON.stringify({ ids, action, ...extra }), 'application/json')).json(),
  pause: (id: string) => request('POST', `/torrents/${id}/pause`),
  resume: (id: string) => request('POST', `/torrents/${id}/resume`),
  selectFiles: (id: string, unwanted: number[], high: number[], low: number[] = []) =>
    request('PUT', `/torrents/${id}/files`, JSON.stringify({ unwanted, high, low }), 'application/json'),
  webSeeds: async (id: string): Promise<WebSeed[]> => (await request('GET', `/torrents/${id}/web-seeds`)).json(),
  /** Sets the web seeds in place of the torrent's own; `null` gives it back its own. */
  setWebSeeds: (id: string, seeds: string[] | null) =>
    request('PUT', `/torrents/${id}/web-seeds`, JSON.stringify({ web_seeds: seeds }), 'application/json'),
  trackers: async (id: string): Promise<Tracker[]> => (await request('GET', `/torrents/${id}/trackers`)).json(),
  setTrackers: (id: string, tiers: string[][]) =>
    request('PUT', `/torrents/${id}/trackers`, JSON.stringify({ tiers }), 'application/json'),
  announce: (id: string) => request('POST', `/torrents/${id}/announce`),
  recheck: (id: string) => request('POST', `/torrents/${id}/recheck`),
  peers: async (id: string): Promise<Peer[]> => (await request('GET', `/torrents/${id}/peers`)).json(),
  settings: async (): Promise<Settings> => (await request('GET', '/settings')).json(),
  setSettings: (limits: Limits) => request('PUT', '/settings', JSON.stringify(limits), 'application/json'),
  network: async (): Promise<NetworkSettings> => (await request('GET', '/settings/network')).json(),
  setNetwork: async (network: Network): Promise<{ restarting: boolean }> =>
    (await request('PUT', '/settings/network', JSON.stringify(network), 'application/json')).json(),
  resetNetwork: async (): Promise<{ restarting: boolean }> => (await request('DELETE', '/settings/network')).json(),
  tokens: async (): Promise<ApiToken[]> => (await request('GET', '/tokens')).json(),
  createToken: async (name: string, readOnly: boolean, days: number | null): Promise<ApiToken & { token: string }> => {
    const body = JSON.stringify({ name, read_only: readOnly, expires_in_days: days ?? undefined });
    return (await request('POST', '/tokens', body, 'application/json')).json();
  },
  revokeToken: (id: string) => request('DELETE', `/tokens/${id}`),
  revokeTokens: () => request('DELETE', '/tokens'),
  sessions: async (): Promise<LoginSession[]> => (await request('GET', '/sessions')).json(),
  endSession: (id: string) => request('DELETE', `/sessions/${id}`),
  endOtherSessions: () => request('DELETE', '/sessions'),
  changePassword: (current: string, next: string) =>
    request('PUT', '/password', JSON.stringify({ current, new: next }), 'application/json'),
  remove: (id: string, deleteData: boolean) => request('DELETE', `/torrents/${id}?delete_data=${deleteData}`),
};

export type BatchAction = 'pause' | 'resume' | 'recheck' | 'announce' | 'remove' | 'label' | 'tag' | 'untag';
export interface BatchExtra {
  /** For `tag` and `untag`: the tag to add or to take away. */
  tag?: string;
  delete_data?: boolean;
  label?: string | null;
}

/** How a torrent is added: where to, under which label, and whether it waits to be started. */
export interface Inspected {
  id: string;
  name: string;
  size: number;
  private: boolean;
  /** In the list already. */
  present: boolean;
  files: { index: number; path: string; size: number }[];
}

export interface NewTorrent {
  dir?: string;
  label?: string;
  paused?: boolean;
}

/** What the daemon is and how it is connected. */
export interface DaemonStatus {
  version: string;
  peer_port: number;
  /** DHT nodes known to answer; `null` if the DHT is switched off. */
  dht_nodes: number | null;
  local_discovery: boolean;
  /** The public port the router maps to ours; `null` without a mapping. */
  mapped_port: number | null;
  /** Seconds since a peer on the Internet last connected to the port over TCP; null if none has yet. */
  reached_ipv4_secs: number | null;
  reached_ipv6_secs: number | null;
  torrents: number;
  peers: number;
}

export interface EventHandlers {
  onTorrents(torrents: Torrent[]): void;
  onLive(live: boolean): void;
  onUnauthorized(): void;
}

/** Follows the daemon's event stream, reconnecting with back-off. Returns a function that stops it. */
export function connectEvents(handlers: EventHandlers): () => void {
  let socket: WebSocket | null = null;
  let stopped = false;
  let delay = 500;
  let timer: ReturnType<typeof setTimeout> | undefined;
  // The list as the stream has described it so far: whole at first, then by its changes.
  const known = new Map<string, Torrent>();

  const open = () => {
    const scheme = location.protocol === 'https:' ? 'wss' : 'ws';
    socket = new WebSocket(`${scheme}://${location.host}/api/v1/events`);
    socket.onopen = () => {
      delay = 500;
      handlers.onLive(true);
    };
    socket.onmessage = (event) => {
      const message = JSON.parse(event.data);
      if (message.type === 'torrents') {
        known.clear();
        for (const torrent of message.torrents as Torrent[]) known.set(torrent.id, torrent);
      } else if (message.type === 'changes') {
        for (const torrent of message.changed as Torrent[]) known.set(torrent.id, torrent);
        for (const id of message.removed as string[]) known.delete(id);
      } else {
        return;
      }
      handlers.onTorrents([...known.values()]);
    };
    socket.onclose = async () => {
      if (stopped) return;
      handlers.onLive(false);
      // A closed stream may mean the session ended; if the server cannot be reached, keep trying.
      const signedIn = await api.session().catch(() => true);
      if (stopped) return;
      if (!signedIn) return handlers.onUnauthorized();
      timer = setTimeout(open, delay);
      delay = Math.min(delay * 2, 8000);
    };
  };
  open();

  return () => {
    stopped = true;
    clearTimeout(timer);
    socket?.close();
  };
}
