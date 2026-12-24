<script lang="ts">
  import DirPicker from './DirPicker.svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { fly } from 'svelte/transition';

  import { api, type Detail, type Peer, type RateSeries, type Torrent, type TorrentFile, type Tracker, type WebSeed } from '../lib/api';
  import { app, focus, run, startable } from '../lib/state.svelte';
  import * as fmt from '../lib/format';
  import Halo from './Halo.svelte';
  import Icon from './Icon.svelte';
  import RateChart from './RateChart.svelte';
  import PieceMap from './PieceMap.svelte';
  import TorrentOptions from './TorrentOptions.svelte';

  const FILES_PAGE = 300;
  const PEERS_PAGE = 100;
  let peersShown = $state(PEERS_PAGE);
  const REFRESH_MS = 2000;

  let {
    torrent,
    labels,
    onclose,
    ontoggle,
    onremove,
  }: {
    torrent: Torrent;
    /** The labels in use, offered when one is typed. */
    labels: string[];
    onclose: () => void;
    ontoggle: () => void;
    onremove: () => void;
  } = $props();

  // Headline figures come from the `torrent` prop, which the event stream
  // refreshes; files and peers are asked for while the panel is open.
  const id = $derived(torrent.id);
  let detail = $state<Detail | null>(null);
  let peers = $state<(Peer & { rate_down: number; rate_up: number })[]>([]);
  let trackers = $state<Tracker[]>([]);
  let webSeeds = $state<WebSeed[]>([]);
  let rates = $state<RateSeries | null>(null);
  let newTracker = $state('');
  // The whole tracker list as text while it is edited that way; `null` otherwise.
  let trackerText = $state<string | null>(null);
  // The directory typed into the form for moving the data; `null` while it is closed.
  let moveTo = $state<string | null>(null);
  let places = $state<string[]>([]);
  // The label being typed; `null` while it is not being edited.
  let labelDraft = $state<string | null>(null);
  // The tags being typed, with commas between them; `null` while they are not being edited.
  let tagsDraft = $state<string | null>(null);
  let filesShown = $state(FILES_PAGE);
  let fileFilter = $state('');
  let pieceMap = $state<{ total: number; have: string; fetching: string; absent: string } | null>(null);
  // Selections being saved; refreshes are held back so they cannot undo them.
  let saving = 0;

  // A magnet link gains its files once the metadata arrives.
  const known = $derived(torrent.state !== 'metadata' && torrent.size > 0);

  $effect(() => {
    const wanted = id;
    void known;
    detail = null;
    peers = [];
    trackers = [];
    webSeeds = [];
    rates = null;
    moveTo = null;
    labelDraft = null;
    tagsDraft = null;
    trackerText = null;
    filesShown = FILES_PAGE;
    fileFilter = '';
    renaming = null;
    collapsed.clear();
    folded = false;
    pieceMap = null;
    // Peers report totals; rates are worked out between two readings.
    let before = new Map<string, Peer>();
    let beforeAt = 0;
    let seedsBefore = new Map<string, number>();
    let seedsAt = 0;
    const load = () => {
      if (document.hidden) return;
      api
        .detail(wanted)
        .then((loaded) => {
          if (wanted !== id || saving !== 0) return;
          detail = loaded;
          // A long list starts with its folders closed.
          if (!folded && loaded.files.length > FILES_PAGE) {
            for (const file of loaded.files) {
              // Every folder on the way down to the file.
              const parts = dirOf(file.path).split('/').filter(Boolean);
              for (let depth = 1; depth <= parts.length; depth++) collapsed.add(parts.slice(0, depth).join('/'));
            }
          }
          folded = true;
        })
        .catch(() => {});
      api
        .pieces(wanted)
        .then((loaded) => {
          if (wanted === id) pieceMap = loaded;
        })
        .catch(() => {});
      api
        .trackers(wanted)
        .then((loaded) => {
          if (wanted === id) trackers = loaded;
        })
        .catch(() => {});
      api
        .torrentHistory(wanted)
        .then((loaded) => {
          if (wanted === id) rates = loaded;
        })
        .catch(() => {});
      api
        .webSeeds(wanted)
        .then((loaded) => {
          if (wanted !== id) return;
          const now = performance.now();
          const seconds = (now - seedsAt) / 1000;
          webSeeds = loaded.map((seed) => {
            const earlier = seedsBefore.get(seed.url);
            return { ...seed, rate: earlier === undefined || seconds <= 0 ? 0 : Math.max(0, seed.bytes - earlier) / seconds };
          });
          seedsBefore = new Map(loaded.map((seed) => [seed.url, seed.bytes]));
          seedsAt = now;
        })
        .catch(() => {});
      api
        .peers(wanted)
        .then((loaded) => {
          if (wanted !== id) return;
          const now = performance.now();
          const seconds = (now - beforeAt) / 1000;
          peers = loaded.map((peer) => {
            const old = before.get(peer.address);
            const per = (current: number, earlier?: number) =>
              earlier === undefined || seconds <= 0 ? 0 : Math.max(0, current - earlier) / seconds;
            return { ...peer, rate_down: per(peer.downloaded, old?.downloaded), rate_up: per(peer.uploaded, old?.uploaded) };
          });
          before = new Map(loaded.map((peer) => [peer.address, peer]));
          beforeAt = now;
        })
        .catch(() => {});
    };
    load();
    const timer = setInterval(load, REFRESH_MS);
    return () => clearInterval(timer);
  });

  const selected = $derived(detail ? detail.files.filter((file) => file.wanted).length : 0);

  /** When a file is downloaded among the others. */
  type Turn = 'first' | 'normal' | 'last';
  const turnOf = (file: TorrentFile): Turn => (file.high ? 'first' : file.low ? 'last' : 'normal');
  /** A click on the mark goes round: normal, first, last. */
  const nextTurn = (turn: Turn): Turn => (turn === 'normal' ? 'first' : turn === 'first' ? 'last' : 'normal');
  const turnTitle = (turn: Turn, what: string) =>
    turn === 'first'
      ? `Downloaded first; click to download ${what} last`
      : turn === 'last'
        ? `Downloaded last; click for the usual order`
        : `Download ${what} first`;

  /** Saves which files to download; `wanted` decides for each file index, `turn` when each comes. */
  async function select(
    wanted: (index: number, current: boolean) => boolean,
    turn: (index: number, current: Turn) => Turn = (_, current) => current,
  ) {
    if (!detail) return;
    detail.files.forEach((file) => {
      file.wanted = wanted(file.index, file.wanted);
      const next = turn(file.index, turnOf(file));
      file.high = file.wanted && next === 'first';
      file.low = file.wanted && next === 'last';
    });
    const unwanted = detail.files.flatMap((file) => (file.wanted ? [] : [file.index]));
    const first = detail.files.flatMap((file) => (file.high ? [file.index] : []));
    const last = detail.files.flatMap((file) => (file.low ? [file.index] : []));
    const target = id;
    saving += 1;
    await run(() => api.selectFiles(target, unwanted, first, last));
    saving -= 1;
    if (saving === 0 && target === id) detail = await api.detail(target).catch(() => detail);
  }

  /** What a web seed is doing, in words. */
  function webSeedNote(seed: WebSeed): string {
    const delivered = seed.pieces > 0 ? ` · ${seed.pieces} ${seed.pieces === 1 ? 'piece' : 'pieces'} delivered` : '';
    const why = seed.error ? `: ${seed.error}` : '';
    switch (seed.state) {
      case 'fetching':
        return `fetching a piece${seed.rate ? ` at ${fmt.rate(seed.rate)}` : ''}${delivered}`;
      case 'idle':
        return `in use, nothing asked of it now${delivered}`;
      case 'failing':
        return `the last request failed${why}; it is asked again shortly${delivered}`;
      case 'resting':
        return `failed repeatedly${why}; left alone for ten minutes${delivered}`;
      case 'dropped':
        return `sent a piece that failed its check; not asked again${delivered}`;
      case 'unused':
        return 'not in use: a torrent uses three web seeds';
      default:
        return 'not in use while the torrent is stopped or being checked';
    }
  }

  /** Saves a changed tracker list: `change` receives the tiers as they are. */
  async function editTrackers(change: (tiers: string[][]) => string[][], done: string) {
    const tiers: string[][] = [];
    for (const tracker of trackers) (tiers[tracker.tier] ??= []).push(tracker.url);
    const target = id;
    await run(() => api.setTrackers(target, change(tiers.filter(Boolean))), done);
    if (target === id) trackers = await api.trackers(target).catch(() => trackers);
  }

  /**
   * Moves a tracker one step earlier or later: out of a tier it shares into one of its own beside it, and from a
   * tier of its own into the next one that way, at its end. So every arrangement can be reached with the arrows.
   */
  function shiftTracker(url: string, by: -1 | 1) {
    editTrackers((tiers) => {
      const from = tiers.findIndex((tier) => tier.includes(url));
      if (from < 0) return tiers;
      if (tiers[from].length > 1) {
        // Out of a shared tier: a tier of its own, before or after it.
        tiers[from] = tiers[from].filter((other) => other !== url);
        tiers.splice(by < 0 ? from : from + 1, 0, [url]);
      } else if (tiers[from + by]) {
        tiers[from + by].push(url);
        tiers.splice(from, 1);
      }
      return tiers;
    }, by < 0 ? 'Moved the tracker earlier' : 'Moved the tracker later');
  }

  /** Whether a tracker can move that way: not the only one of the first or last tier. */
  function canShift(tracker: Tracker, by: -1 | 1): boolean {
    const shared = trackers.some((other) => other.tier === tracker.tier && other.url !== tracker.url);
    return shared || trackers.some((other) => (by < 0 ? other.tier < tracker.tier : other.tier > tracker.tier));
  }

  let newPeer = $state('');

  /** The path of the file or folder that is being renamed, and what is typed for it. */
  let renaming = $state<string | null>(null);
  let renameTo = $state('');
  const startRename = (path: string) => {
    renaming = path;
    renameTo = path;
  };
  /** The path of a folder as the daemon knows it: with the torrent's own folder, which the list leaves out. */
  const folderPath = (row: { dir: string; files: TorrentFile[] }) => {
    const inside = row.files[0]?.path ?? row.dir;
    return inside.slice(0, inside.length - shortPath(inside).length) + row.dir;
  };

  /** Gives a file or a folder another path; the data goes along on disk. */
  async function rename(event: SubmitEvent) {
    event.preventDefault();
    const [from, to] = [renaming, renameTo.trim()];
    if (from === null || !to || to === from) {
      renaming = null;
      return;
    }
    if (!(await run(() => api.rename(id, from, to), 'Renamed'))) return;
    // Shown at once; the next reading of the details says the same.
    if (detail) {
      for (const file of detail.files) {
        if (file.path === from) file.path = to;
        else if (file.path.startsWith(`${from}/`)) file.path = to + file.path.slice(from.length);
      }
    }
    renaming = null;
  }

  /** Has the torrent call on a peer named by address and port. */
  async function addPeer(event: SubmitEvent) {
    event.preventDefault();
    const peer = newPeer.trim();
    if (!peer) return;
    if (await run(() => api.addPeers(id, [peer]), 'Calling on the peer')) newPeer = '';
  }

  let newSeed = $state('');

  async function editSeeds(seeds: string[] | null, done: string) {
    const target = id;
    await run(() => api.setWebSeeds(target, seeds), done);
    if (target === id) webSeeds = (await api.webSeeds(target).catch(() => webSeeds)).map((seed) => ({ ...seed, rate: 0 }));
  }

  async function addSeed(event: SubmitEvent) {
    event.preventDefault();
    const url = newSeed.trim();
    if (!url) return;
    await editSeeds([...webSeeds.map((seed) => seed.url), url], 'Added the web seed');
    if (webSeeds.some((seed) => seed.url === url)) newSeed = '';
  }

  async function addTracker(event: SubmitEvent) {
    event.preventDefault();
    const url = newTracker.trim();
    if (!url) return;
    await editTrackers((tiers) => [...tiers, [url]], 'Added the tracker');
    if (trackers.some((tracker) => tracker.url === url)) newTracker = '';
  }

  /** The tracker list as text: one address a line, a blank line between tiers. */
  function trackersAsText(): string {
    const tiers: string[][] = [];
    for (const tracker of trackers) (tiers[tracker.tier] ??= []).push(tracker.url);
    return tiers.filter(Boolean).map((tier) => tier.join('\n')).join('\n\n');
  }

  async function saveTrackerText(event: SubmitEvent) {
    event.preventDefault();
    const tiers = (trackerText ?? '')
      .split(/\n\s*\n/)
      .map((tier) => tier.split('\n').map((line) => line.trim()).filter(Boolean))
      .filter((tier) => tier.length > 0);
    const target = id;
    const saved = await run(() => api.setTrackers(target, tiers), 'Saved the trackers');
    if (target !== id) return;
    trackers = await api.trackers(target).catch(() => trackers);
    if (saved) trackerText = null;
  }

  const removeTracker = (url: string) =>
    editTrackers((tiers) => tiers.map((tier) => tier.filter((other) => other !== url)), 'Removed the tracker');

  function trackerNote(tracker: Tracker): string {
    const next = tracker.next_announce ? ` · next in ${fmt.duration(Math.max(0, tracker.next_announce - Date.now() / 1000))}` : '';
    switch (tracker.state) {
      case 'working': {
        const swarm =
          tracker.seeders !== null && tracker.leechers !== null
            ? ` · ${tracker.seeders} seeds, ${tracker.leechers} leechers`
            : '';
        const completed = tracker.completed !== null ? ` · completed ${tracker.completed} times` : '';
        return `Working · ${tracker.peers ?? 0} peers received${swarm}${completed}${next}`;
      }
      case 'failed':
        return `${tracker.error ? tracker.error[0].toUpperCase() + tracker.error.slice(1) : 'The announce failed'}${next}`;
      case 'announcing':
        return 'Announcing…';
      case 'inactive': {
        // What it said when the torrent last ran, if that is known.
        const swarm =
          tracker.seeders !== null && tracker.leechers !== null
            ? ` · when it last ran: ${tracker.seeders} seeds, ${tracker.leechers} leechers`
            : '';
        return `Not in use while the torrent is stopped${swarm}`;
      }
      default:
        return tracker.next_announce ? `Standby${next}` : 'Waiting for the first announce';
    }
  }

  const activity = (peer: Peer) =>
    [
      peer.outgoing ? 'We connected to this peer' : 'This peer connected to us',
      peer.encrypted ? 'obfuscated' : 'not obfuscated',
      peer.webrtc ? 'over WebRTC' : peer.utp ? 'over uTP' : 'over TCP',
      peer.choking_us ? 'not sending to us' : 'ready to send to us',
      peer.interested ? 'has pieces we need' : 'has nothing we need',
      peer.choking_them ? 'not served by us' : 'served by us',
      peer.peer_interested ? 'wants our pieces' : 'wants nothing from us',
      ...(peer.other_swarm ? ["of the torrent's other swarm (its second info-hash)"] : []),
    ].join(' · ');

  // Multi-file torrents keep everything under a directory named after the
  // torrent; repeating it on every line is noise.
  const shortPath = (path: string) => (path.startsWith(`${torrent.name}/`) ? path.slice(torrent.name.length + 1) : path);
  /** The folder of a file within the torrent, empty at the top, and its name there. */
  const dirOf = (path: string) => shortPath(path).split('/').slice(0, -1).join('/');
  const baseOf = (path: string) => shortPath(path).split('/').at(-1) ?? path;

  // Folders shown closed, and whether a long list was closed once already.
  const collapsed = new SvelteSet<string>();
  let folded = false;

  type FileRow =
    | {
        dir: string;
        name: string;
        depth: number;
        files: TorrentFile[];
        wanted: number;
        open: boolean;
        /** Bytes below the folder, and those of them that are there. */
        size: number;
        done: number;
        /** Whether every selected file below it is downloaded first. */
        turn: Turn;
        file?: undefined;
      }
    | { file: TorrentFile; depth: number; dir?: undefined };
  /** A folder of the torrent: what lies directly in it, in the torrent's order, and every file below it. */
  type Folder = { dir: string; name: string; entries: (Folder | TorrentFile)[]; files: TorrentFile[]; below: Map<string, Folder> };
  const folder = (dir: string, name: string): Folder => ({ dir, name, entries: [], files: [], below: new Map() });
  /** The files as shown: a tree of folders, each with a heading and, unless it is closed, what is in it. */
  const fileRows = $derived.by(() => {
    const top = folder('', '');
    for (const file of shownFiles) {
      let at = top;
      for (const name of dirOf(file.path).split('/').filter(Boolean)) {
        let next = at.below.get(name);
        if (!next) {
          next = folder(at.dir ? `${at.dir}/${name}` : name, name);
          at.below.set(name, next);
          at.entries.push(next);
        }
        next.files.push(file);
        at = next;
      }
      at.entries.push(file);
    }
    // A filter is there to find files: they are shown whatever is closed.
    const filtering = fileFilter.trim() !== '';
    const rows: FileRow[] = [];
    const walk = (from: Folder, depth: number) => {
      for (const entry of from.entries) {
        if ('entries' in entry) {
          const open = filtering || !collapsed.has(entry.dir);
          const chosen = entry.files.filter((file) => file.wanted);
          const size = entry.files.reduce((sum, file) => sum + file.size, 0);
          const done = entry.files.reduce((sum, file) => sum + file.done, 0);
          const turn: Turn =
            chosen.length > 0 && chosen.every((file) => file.high) ? 'first' : chosen.length > 0 && chosen.every((file) => file.low) ? 'last' : 'normal';
          rows.push({ dir: entry.dir, name: entry.name, depth, files: entry.files, wanted: chosen.length, open, size, done, turn });
          if (open) walk(entry, depth + 1);
        } else {
          rows.push({ file: entry, depth });
        }
      }
    };
    walk(top, 0);
    return rows;
  });
  /** Selects or deselects some files and leaves the others as they are. */
  const selectThese = (files: TorrentFile[], wanted: boolean) => {
    const these = new Set(files.map((file) => file.index));
    return select((index, current) => (these.has(index) ? wanted : current));
  };

  const paused = $derived(torrent.state === 'paused');
  const eta = $derived(fmt.eta(torrent));

  // A magnet link for a public torrent: its hash, name and trackers. A
  // private torrent has none here, because its tracker addresses are keys.
  let magnetCopied = $state(false);
  let magnetShown = $state(false);

  function magnetLink(): string {
    const parts = [`xt=urn:btih:${torrent.id}`, `dn=${encodeURIComponent(torrent.name)}`];
    for (const tracker of trackers) parts.push(`tr=${encodeURIComponent(tracker.url)}`);
    return `magnet:?${parts.join('&')}`;
  }

  async function copyMagnet() {
    try {
      await navigator.clipboard.writeText(magnetLink());
      magnetCopied = true;
      setTimeout(() => (magnetCopied = false), 2000);
    } catch {
      // Without a clipboard (a page not served over HTTPS) the link is shown to be copied by hand.
      magnetShown = true;
    }
  }
  const action = $derived(paused ? 'Resume' : torrent.state === 'error' ? 'Try again' : 'Pause');

  async function openMove() {
    moveTo = detail?.download_dir ?? '';
    const locations = await api.locations().catch(() => null);
    places = locations ? [locations.default, ...locations.allowed] : [];
  }

  async function move(event: SubmitEvent) {
    event.preventDefault();
    const target = moveTo?.trim();
    if (!target) return;
    const wanted = id;
    if (!(await run(() => api.relocate(wanted, target), 'Moved the data'))) return;
    if (wanted === id) moveTo = null;
    if (wanted === id) detail = await api.detail(wanted).catch(() => detail);
  }

  const shownFiles = $derived.by(() => {
    const needle = fileFilter.trim().toLowerCase();
    const files = detail?.files ?? [];
    return needle ? files.filter((file) => file.path.toLowerCase().includes(needle)) : files;
  });

  async function saveLabel(event: SubmitEvent) {
    event.preventDefault();
    const label = labelDraft?.trim() ?? '';
    labelDraft = null;
    if (label !== (torrent.label ?? '')) await run(() => api.setLabel(id, label || null));
  }

  async function saveTags(event: SubmitEvent) {
    event.preventDefault();
    const tags = (tagsDraft ?? '').split(',').map((tag) => tag.trim()).filter(Boolean);
    if (await run(() => api.setTags(id, tags))) tagsDraft = null;
  }

  const ban = (peer: Peer) =>
    run(() => api.ban(peer.address), `Banned ${peer.address.replace(/:\d+$/, '')}; the ban can be lifted in the settings`);
</script>

<aside transition:fly={{ x: 40, duration: 260 }} aria-label="Torrent details">
  <header>
    <span class="label">Details</span>
    <button class="icon-btn" onclick={onclose} aria-label="Close details"><Icon name="close" /></button>
  </header>

  <div class="scroll">
    <div class="hero">
      <div class="dial">
        <Halo progress={fmt.fraction(torrent)} state={torrent.state} size={148} dogs />
        <div class="reading">
          <strong>{fmt.percent(torrent)}<small>%</small></strong>
        </div>
      </div>
      <h2>{torrent.name}</h2>
      <p class="status {torrent.state}">
        {fmt.stateLabel(torrent)}{#if eta}<span> · {eta} left</span>{/if}
      </p>
      {#if torrent.error}<p class="error-text">{torrent.error}</p>{/if}
      <div class="buttons">
        <button class="btn" onclick={ontoggle} disabled={torrent.state === 'moving'}>
          <Icon name={startable(torrent) ? 'play' : 'pause'} />{action}
        </button>
        <button
          class="btn"
          disabled={!known}
          title="Verify every piece on disk again"
          onclick={() =>
            run(() => api.recheck(id), paused ? 'The data will be checked when the torrent is resumed' : 'Checking the data')}
        >
          <Icon name="refresh" />Re-check
        </button>
        <button class="btn" onclick={onremove}><Icon name="trash" />Remove</button>
      </div>
    </div>

    <dl class="figures">
      <div><dt class="label">Down</dt><dd class="mono">{fmt.rate(torrent.rate_down)}</dd></div>
      <div><dt class="label">Up</dt><dd class="mono">{fmt.rate(torrent.rate_up)}</dd></div>
      <div><dt class="label">Peers</dt><dd class="mono">{torrent.peers}</dd></div>
      <div><dt class="label">Have</dt><dd class="mono">{fmt.bytes(torrent.bytes_done)}</dd></div>
      <div><dt class="label">Uploaded</dt><dd class="mono">{fmt.bytes(torrent.uploaded)}</dd></div>
      <div>
        <dt class="label">Ratio</dt>
        <dd class="mono" title="Uploaded relative to downloaded, since the torrent was added">{fmt.ratio(torrent)}</dd>
      </div>
    </dl>

    <section>
      <h3 class="label">About</h3>
      {#if pieceMap && pieceMap.total > 0}
        <div class="map"><PieceMap total={pieceMap.total} have={pieceMap.have} fetching={pieceMap.fetching} absent={pieceMap.absent} seeding={torrent.state === 'seeding'} /></div>
      {/if}
      <dl class="about">
        <dt>Pieces</dt>
        <dd class="mono">
          {#if !known && torrent.pieces_total === 0}Not known yet{:else}{torrent.pieces_done} / {torrent.pieces_total}{#if detail}&nbsp;× {fmt.bytes(detail.piece_length)}{#if detail.v2}&nbsp;· BitTorrent v2{/if}{/if}{/if}
        </dd>
        <dt>Label</dt>
        <dd>
          {#if labelDraft === null}
            {#if torrent.label}
              <span class={['chip', { tinted: app.labelColors[torrent.label] }]} style:--tint={app.labelColors[torrent.label]}>{torrent.label}</span>
            {/if}
            <button class="text-btn" onclick={() => (labelDraft = torrent.label ?? '')}>{torrent.label ? 'Change' : 'Add a label'}</button>
          {:else}
            <form class="add-tracker move-form" onsubmit={saveLabel}>
              <input
                type="text"
                maxlength="32"
                autocomplete="off"
                {@attach focus}
                list="known-labels"
                placeholder="Empty removes the label"
                aria-label="Label of this torrent"
                bind:value={labelDraft}
              />
              <datalist id="known-labels">
                {#each labels as known (known)}<option value={known}></option>{/each}
              </datalist>
              <button class="btn">Save</button>
              <button type="button" class="btn" onclick={() => (labelDraft = null)}>Cancel</button>
            </form>
          {/if}
        </dd>
        <dt>Tags</dt>
        <dd>
          {#if tagsDraft === null}
            {#each torrent.tags as tag (tag)}<span class="chip tag">{tag}</span>{/each}
            <button class="text-btn" onclick={() => (tagsDraft = torrent.tags.join(', '))}>{torrent.tags.length > 0 ? 'Change' : 'Add tags'}</button>
          {:else}
            <form class="add-tracker move-form" onsubmit={saveTags}>
              <input type="text" autocomplete="off" {@attach focus} placeholder="With commas between them; empty removes them" aria-label="Tags of this torrent" bind:value={tagsDraft} />
              <button class="btn">Save</button>
              <button type="button" class="btn" onclick={() => (tagsDraft = null)}>Cancel</button>
            </form>
          {/if}
        </dd>
        <dt>Size</dt>
        <dd class="mono">{known || torrent.size > 0 ? fmt.bytes(torrent.size) : 'Not known yet'}</dd>
        <dt>Downloaded</dt>
        <dd class="mono">{fmt.bytes(torrent.downloaded)}</dd>
        <dt>Added</dt>
        <dd>{fmt.date(torrent.added_at)}</dd>
        {#if detail}
          <dt>Saved in</dt>
          <dd class="wrap">
            {#if moveTo === null}
              <span class="mono">{detail.download_dir}</span>
              <button class="text-btn move" disabled={torrent.state === 'moving'} onclick={openMove}>Move…</button>
            {:else}
              <form class="add-tracker move-form" onsubmit={move}>
                <input
                  class="mono"
                  type="text"
                  spellcheck="false"
                  autocomplete="off"
                  {@attach focus}
                  list="move-places"
                  aria-label="Directory to move the data to"
                  bind:value={moveTo}
                />
                <datalist id="move-places">
                  {#each places as place (place)}<option value={place}></option>{/each}
                </datalist>
                <button class="btn" disabled={!moveTo.trim() || moveTo.trim() === detail.download_dir}>Move</button>
                <button type="button" class="btn" onclick={() => (moveTo = null)}>Cancel</button>
                <div class="browse"><DirPicker bind:value={moveTo} {places} /></div>
              </form>
            {/if}
          </dd>
          {#if detail.creation_date}<dt>Created</dt><dd>{fmt.date(detail.creation_date)}</dd>{/if}
          {#if detail.created_by}<dt>Created by</dt><dd class="wrap">{detail.created_by}</dd>{/if}
          {#if detail.comment}<dt>Comment</dt><dd class="wrap">{detail.comment}</dd>{/if}
        {/if}
        {#if detail && detail.seeded_secs > 0}
          <dt>Seeded for</dt>
          <dd class="mono">{fmt.duration(detail.seeded_secs)}</dd>
        {/if}
        <dt>Privacy</dt>
        <dd>{torrent.private ? 'Private torrent' : 'Public torrent'}</dd>
        <dt>Info-hash</dt>
        <dd class="mono wrap">{torrent.id}</dd>
        {#if !torrent.private}
          <dt>Magnet link</dt>
          <dd>
            {#if magnetShown}
              <input class="magnet" readonly value={magnetLink()} aria-label="Magnet link" onfocus={(e) => e.currentTarget.select()} />
            {:else}
              <button class="text-btn" onclick={copyMagnet}>{magnetCopied ? 'Copied' : 'Copy with the current trackers'}</button>
            {/if}
          </dd>
        {/if}
        {#if detail && torrent.state !== 'metadata'}
          <dt>Torrent file</dt>
          <dd>
            <a class="text-btn" href={`/api/v1/torrents/${torrent.id}/file`} download={`${torrent.name}.torrent`}>Save with the current trackers</a>
          </dd>
        {/if}
      </dl>
    </section>

    {#if detail}
      {#if rates && rates.down.length > 1}
        <section>
          <h3 class="label">Rates <span class="mono">last half hour</span></h3>
          <RateChart series={rates} height={120} label="Download and upload rate of this torrent over the last half hour it ran" />
        </section>
      {/if}

      <section>
        <h3 class="label">Options</h3>
        <TorrentOptions
          {id}
          options={detail.options}
          onsaved={() =>
            api
              .detail(id)
              .then((loaded) => (detail = loaded))
              .catch(() => {})}
        />
      </section>
    {/if}

    {#if detail}
      <section>
        <div class="heading">
          <h3 class="label">
            Files
            <span class="mono">{selected === detail.files.length ? selected : `${selected} of ${detail.files.length}`}</span>
          </h3>
          {#if detail.files.length > 1}
            <button
              class="text-btn"
              title={fileFilter.trim() ? 'Select the files shown' : 'Select every file'}
              onclick={() => selectThese(shownFiles, true)}
              disabled={shownFiles.every((file) => file.wanted)}>All</button
            >
            <button
              class="text-btn"
              title={fileFilter.trim() ? 'Deselect the files shown' : 'Deselect every file'}
              onclick={() => selectThese(shownFiles, false)}
              disabled={!shownFiles.some((file) => file.wanted)}>None</button
            >
          {/if}
        </div>
        {#if detail.files.length > 12}
          <input
            class="file-filter"
            type="search"
            placeholder="Filter files"
            aria-label="Filter the files of this torrent"
            bind:value={fileFilter}
          />
        {/if}
        {#snippet renameForm(what: string)}
          <form class="rename" onsubmit={rename}>
            <input
              class="mono"
              type="text"
              spellcheck="false"
              autocomplete="off"
              {@attach focus}
              aria-label="The new path of the {what}"
              bind:value={renameTo}
              onkeydown={(event) => {
                if (event.key === 'Escape') {
                  event.stopPropagation();
                  renaming = null;
                }
              }}
            />
            <button class="btn" disabled={!renameTo.trim()}>Rename</button>
            <button class="btn" type="button" onclick={() => (renaming = null)}>Cancel</button>
          </form>
        {/snippet}
        {#snippet fileRow(file: TorrentFile, depth: number)}
            <li class={{ skipped: !file.wanted }} style:padding-left="{depth * 1.1}rem">
              <label>
                <input
                  type="checkbox"
                  checked={file.wanted}
                  onchange={() => select((other, current) => (other === file.index ? !current : current))}
                />
                <span class="wrap">{baseOf(file.path)}</span>
                <span class="mono">{fmt.bytes(file.size)}</span>
                <button
                  class={['first', { on: file.high, last: file.low }]}
                  disabled={!file.wanted}
                  aria-label="{shortPath(file.path)}: {file.high ? 'downloaded first' : file.low ? 'downloaded last' : 'in the usual order'}"
                  title={turnTitle(turnOf(file), 'this file')}
                  onclick={(event) => {
                    event.preventDefault();
                    select(
                      (_, current) => current,
                      (other, current) => (other === file.index ? nextTurn(current) : current),
                    );
                  }}
                >
                  <Icon name={file.low ? 'down' : 'up'} size={12} />
                </button>
                <button
                  class="first rename-btn"
                  aria-label="Rename {shortPath(file.path)}"
                  title="Rename or move this file within the download directory"
                  onclick={(event) => {
                    event.preventDefault();
                    startRename(file.path);
                  }}
                >
                  <Icon name="edit" size={12} />
                </button>
              </label>
              {#if renaming === file.path}
                {@render renameForm('file')}
              {/if}
              <div class="meter" title="{fmt.bytes(file.done)} of {fmt.bytes(file.size)}">
                <i style:width="{file.size > 0 ? (file.done / file.size) * 100 : 100}%"></i>
              </div>
            </li>
        {/snippet}
        <ul class="files">
          {#each fileRows.slice(0, filesShown) as row (row.file ? row.file.index : `dir:${row.dir}`)}
            {#if !row.file}
              <li class={['folder', { skipped: row.wanted === 0 }]} style:padding-left="{row.depth * 1.1}rem">
                <div class="folder-head">
                <input
                  type="checkbox"
                  checked={row.wanted === row.files.length}
                  indeterminate={row.wanted > 0 && row.wanted < row.files.length}
                  aria-label="Download the folder {row.dir}"
                  onchange={() => selectThese(row.files, row.wanted < row.files.length)}
                />
                <button
                  class="fold"
                  aria-expanded={row.open}
                  disabled={fileFilter.trim() !== ''}
                  onclick={() => (collapsed.has(row.dir) ? collapsed.delete(row.dir) : collapsed.add(row.dir))}
                >
                  <span class={['twist', { open: row.open }]}><Icon name="down" size={12} /></span>
                  <span class="wrap" title={row.dir}>{row.name}/</span>
                </button>
                <span class="mono">
                  {row.files.length} · {fmt.bytes(row.size)}
                </span>
                <button
                  class={['first', { on: row.turn === 'first', last: row.turn === 'last' }]}
                  disabled={row.wanted === 0}
                  aria-label="The folder {row.dir}: {row.turn === 'first' ? 'downloaded first' : row.turn === 'last' ? 'downloaded last' : 'in the usual order'}"
                  title={turnTitle(row.turn, 'this folder')}
                  onclick={() => {
                    const these = new Set(row.files.filter((file) => file.wanted).map((file) => file.index));
                    const next = nextTurn(row.turn);
                    select(
                      (_, current) => current,
                      (index, current) => (these.has(index) ? next : current),
                    );
                  }}
                >
                  <Icon name={row.turn === 'last' ? 'down' : 'up'} size={12} />
                </button>
                <button
                  class="first rename-btn"
                  aria-label="Rename the folder {row.dir}"
                  title="Rename this folder, with everything in it"
                  onclick={() => startRename(folderPath(row))}
                >
                  <Icon name="edit" size={12} />
                </button>
                </div>
                {#if renaming === folderPath(row)}
                  {@render renameForm('folder')}
                {/if}
                <div class="meter" title="{fmt.bytes(row.done)} of {fmt.bytes(row.size)}">
                  <i style:width="{row.size > 0 ? (row.done / row.size) * 100 : 100}%"></i>
                </div>
              </li>
            {:else}
              {@render fileRow(row.file, row.depth)}
            {/if}
          {/each}
        </ul>
        {#if detail.files.length === 0}
          <p class="more">{torrent.state === 'metadata' ? 'The files are known once the metadata has been fetched.' : 'This torrent has no files.'}</p>
        {:else if shownFiles.length === 0}
          <p class="more">No file matches.</p>
        {/if}
        {#if fileRows.length > filesShown}
          <p class="more">
            and {fileRows.length - filesShown} more rows
            <button class="text-btn" onclick={() => (filesShown += FILES_PAGE)}>Show more</button>
          </p>
        {/if}
      </section>

      <section>
        <h3 class="label">Peers <span class="mono">{peers.length}</span></h3>
        {#if peers.length === 0}
          <p class="more">{paused ? 'A paused torrent has no connections.' : 'No peer is connected at the moment.'}</p>
        {:else}
          <ul class="peers">
            {#each peers.slice(0, peersShown) as peer (peer.address)}
              <li title={activity(peer)}>
                <div class="who">
                  <span class="client">
                    {peer.client}{#if peer.encrypted}<span class="lock" title="Obfuscated connection"><Icon name="lock" size={11} /></span>{/if}
                  </span>
                  <span class="mono address">{peer.address}</span>
                </div>
                <span class={['mono share', { seed: peer.progress >= 1 }]}>
                  {peer.progress >= 1 ? 'Seed' : `${Math.floor(peer.progress * 100)}%`}
                </span>
                <div class="flow mono">
                  <span class={{ on: peer.rate_down > 0 }}><Icon name="down" size={12} />{fmt.rate(peer.rate_down)}</span>
                  <span class={{ on: peer.rate_up > 0 }}><Icon name="up" size={12} />{fmt.rate(peer.rate_up)}</span>
                </div>
                <button
                  class="icon-btn drop"
                  title="Disconnect this peer and keep it away from this torrent for ten minutes"
                  aria-label="Disconnect {peer.address}"
                  onclick={() => run(() => api.disconnect(torrent.id, peer.address), 'Disconnected the peer')}
                >
                  <Icon name="close" size={12} />
                </button>
                <button
                  class="icon-btn danger drop"
                  title="Ban this address: disconnect it and refuse it from now on"
                  aria-label="Ban {peer.address}"
                  onclick={() => ban(peer)}
                >
                  <Icon name="ban" size={12} />
                </button>
              </li>
            {/each}
          </ul>
          {#if peers.length > peersShown}
            <p class="more">
              and {peers.length - peersShown} more peers
              <button class="text-btn" onclick={() => (peersShown += PEERS_PAGE)}>Show more</button>
            </p>
          {/if}
        {/if}
        {#if !paused}
          <form class="add-tracker add-peer" onsubmit={addPeer}>
            <input
              class="mono"
              type="text"
              spellcheck="false"
              autocomplete="off"
              placeholder="192.0.2.7:6881"
              aria-label="Address and port of a peer to call on"
              bind:value={newPeer}
            />
            <button class="btn" disabled={!newPeer.trim()}>Add peer</button>
          </form>
        {/if}
      </section>

      <section>
        <div class="heading">
          <h3 class="label">Trackers <span class="mono">{trackers.length}</span></h3>
          {#if detail && trackerText === null}
            <button
              class="text-btn"
              title="Edit the whole list as text, to reorder tiers or put several trackers into one"
              onclick={() => (trackerText = trackersAsText())}
            >
              Edit list
            </button>
          {/if}
          {#if trackers.length > 0 && !paused}
            <button
              class="text-btn"
              title="Trackers contacted within the last minute are left alone"
              onclick={() => run(() => api.announce(id), 'Asked the trackers for peers')}
            >
              Announce now
            </button>
          {/if}
        </div>
        {#if trackerText !== null}
          <form class="tracker-text" onsubmit={saveTrackerText}>
            <textarea
              class="mono"
              rows={Math.min(14, Math.max(4, trackerText.split('\n').length + 1))}
              spellcheck="false"
              aria-label="Trackers, one address a line, tiers separated by a blank line"
              {@attach focus}
              bind:value={trackerText}
            ></textarea>
            <p class="more">
              One address a line. A blank line starts the next tier; the trackers of a tier are tried in turn until one
              answers. One that keeps failing is moved a tier later, and back once it works again, unless the
              configuration says otherwise.
            </p>
            <div class="add-tracker">
              <span class="spacer"></span>
              <button type="button" class="btn" onclick={() => (trackerText = null)}>Cancel</button>
              <button class="btn primary">Save</button>
            </div>
          </form>
        {:else if trackers.length === 0}
          <p class="more">This torrent has no tracker.</p>
        {:else}
          <ol class="trackers">
            {#each trackers as tracker (tracker.url)}
              <li>
                <span class="tier mono" title="Tier {tracker.tier + 1}">T{tracker.tier + 1}</span>
                <div class="who">
                  <span class="mono address" title={tracker.url}>{tracker.url}</span>
                  <span class={['note', tracker.state]}>{trackerNote(tracker)}</span>
                  {#if tracker.moved}
                    <span class="note moved">Moved here from an earlier tier because it kept failing</span>
                  {/if}
                </div>
                {#if detail}
                  <button
                    class="icon-btn drop"
                    title="Ask this tracker earlier: into the tier before, or out of a shared tier into one of its own before it"
                    aria-label="Move the tracker {tracker.url} one tier earlier"
                    disabled={!canShift(tracker, -1)}
                    onclick={() => shiftTracker(tracker.url, -1)}
                  >
                    <Icon name="up" size={12} />
                  </button>
                  <button
                    class="icon-btn drop"
                    title="Ask this tracker later: into the tier after, or out of a shared tier into one of its own after it"
                    aria-label="Move the tracker {tracker.url} one tier later"
                    disabled={!canShift(tracker, 1)}
                    onclick={() => shiftTracker(tracker.url, 1)}
                  >
                    <Icon name="down" size={12} />
                  </button>
                  <button
                    class="icon-btn danger drop"
                    title="Remove this tracker"
                    aria-label="Remove the tracker {tracker.url}"
                    onclick={() => removeTracker(tracker.url)}
                  >
                    <Icon name="close" size={12} />
                  </button>
                {/if}
              </li>
            {/each}
          </ol>
        {/if}
        {#if detail && trackerText === null}
          <form class="add-tracker" onsubmit={addTracker}>
            <input
              class="mono"
              type="text"
              spellcheck="false"
              autocomplete="off"
              placeholder="https://tracker.example/announce"
              aria-label="Address of a tracker to add"
              bind:value={newTracker}
            />
            <button class="btn" disabled={!newTracker.trim()}>Add</button>
          </form>
        {/if}
      </section>

      {#if detail}
        <section>
          <h3 class="label">Web seeds <span class="mono">{webSeeds.length}</span></h3>
          <ol class="trackers">
            {#each webSeeds as seed (seed.url)}
              <li>
                <div class="who">
                  <span class="mono address" title={seed.url}>{seed.url}</span>
                  <span class={['note', seed.state === 'fetching' || seed.state === 'idle' ? 'working' : '', seed.state === 'dropped' || seed.state === 'failing' ? 'failed' : '']}>{webSeedNote(seed)}</span>
                </div>
                <button
                  class="icon-btn danger drop"
                  title="Remove this web seed"
                  aria-label="Remove the web seed {seed.url}"
                  onclick={() => editSeeds(webSeeds.filter((other) => other.url !== seed.url).map((other) => other.url), 'Removed the web seed')}
                >
                  <Icon name="close" size={12} />
                </button>
              </li>
            {/each}
          </ol>
          <form class="add-tracker" onsubmit={addSeed}>
            <input
              class="mono"
              type="text"
              spellcheck="false"
              autocomplete="off"
              placeholder="https://mirror.example/pub/"
              aria-label="Address of a web seed to add"
              bind:value={newSeed}
            />
            <button class="btn" disabled={!newSeed.trim()}>Add</button>
          </form>
          <p class="more">
            Servers that hold the torrent's data over HTTP. Up to three are used at a time, besides the peers. A change
            starts the torrent anew.
            <button class="text-btn" onclick={() => editSeeds(null, 'The web seeds are the torrent\'s own again')}>Use the torrent's own</button>
          </p>
        </section>
      {/if}
    {/if}
  </div>
</aside>

<style>
  .browse {
    flex-basis: 100%;
    min-width: 0;
  }

  aside {
    display: flex;
    flex-direction: column;
    width: 25rem;
    max-width: 100vw;
    min-height: 0;
    border-left: 1px solid var(--line);
    background: color-mix(in srgb, var(--bg-raised) 88%, transparent);
    backdrop-filter: blur(14px);
  }

  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 0.9rem 0.9rem 0 1.5rem;
  }

  .scroll {
    flex: 1;
    min-height: 0;
    padding: 0 1.5rem 2rem;
    overflow-y: auto;
  }

  .hero {
    display: grid;
    justify-items: center;
    padding: 0.5rem 0 1.5rem;
    text-align: center;
  }

  .dial {
    position: relative;
    display: grid;
    place-items: center;
    margin-bottom: 1.1rem;
  }

  .reading {
    position: absolute;
    display: grid;
    place-items: center;
    width: 46%;
    aspect-ratio: 1;
    border-radius: 50%;
    background: var(--bg-raised);
  }

  .reading strong {
    font: 400 1.75rem/1 var(--font-display);
    letter-spacing: -0.03em;
  }

  .reading small {
    font-size: 0.55em;
    color: var(--ink-dim);
  }

  h2 {
    margin: 0;
    font: 400 1.4rem/1.25 var(--font-display);
    letter-spacing: -0.01em;
    overflow-wrap: anywhere;
  }

  .status {
    margin: 0.35rem 0 0;
    color: var(--sun);
    font-weight: 550;
  }

  .status span {
    color: var(--ink-dim);
    font-weight: 400;
  }

  .status.seeding {
    color: var(--seed);
  }

  .status.paused {
    color: var(--ink-dim);
  }

  .status.error,
  .error-text {
    color: var(--err);
  }

  .status.checking {
    color: var(--check);
  }

  .error-text {
    margin: 0.3rem 0 0;
  }

  .buttons {
    display: flex;
    flex-wrap: wrap;
    justify-content: center;
    gap: 0.5rem;
    max-width: 100%;
    margin-top: 1.1rem;
  }

  .figures {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    gap: 1px;
    margin: 0;
    border: 1px solid var(--line);
    border-radius: 12px;
    background: var(--line);
    overflow: hidden;
  }

  .figures div {
    padding: 0.7rem 0.8rem;
    background: var(--bg-raised);
  }

  .figures dd {
    margin: 0.2rem 0 0;
    font-size: 12.5px;
  }

  section {
    margin-top: 1.75rem;
  }

  h3 {
    display: flex;
    gap: 0.5rem;
    align-items: baseline;
    margin: 0 0 0.6rem;
  }

  .about {
    display: grid;
    grid-template-columns: 6.5rem 1fr;
    gap: 0.45rem 0.75rem;
    margin: 0;
  }

  .about dt {
    color: var(--ink-dim);
  }

  .about dd {
    margin: 0;
    min-width: 0;
  }

  .wrap {
    overflow-wrap: anywhere;
  }

  .files,
  .trackers {
    display: grid;
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .trackers li,
  .files label,
  .peers li {
    display: flex;
    gap: 0.75rem;
    justify-content: space-between;
  }

  .files li,
  .trackers li,
  .peers li {
    padding: 0.45rem 0;
    border-top: 1px solid var(--line-soft);
  }

  .heading {
    display: flex;
    align-items: baseline;
    gap: 0.75rem;
  }

  .heading h3 {
    flex: 1;
  }

  .text-btn {
    padding: 0;
    color: var(--sun);
    font-size: 12.5px;
    font-weight: 550;
    text-decoration: none;
  }

  .text-btn:hover:not(:disabled) {
    text-decoration: underline;
  }

  .text-btn:disabled {
    color: var(--ink-faint);
    cursor: default;
  }

  .files label {
    align-items: baseline;
    cursor: pointer;
  }

  .files input {
    flex: none;
    width: 14px;
    height: 14px;
    margin: 0;
    translate: 0 2px;
    accent-color: var(--sun);
    cursor: pointer;
  }

  .files .wrap {
    flex: 1;
    min-width: 0;
    transition: color 0.15s;
  }

  .files .skipped .wrap {
    color: var(--ink-faint);
  }

  .folder-head {
    display: flex;
    gap: 0.75rem;
    align-items: baseline;
  }

  .fold {
    display: flex;
    flex: 1;
    gap: 0.4rem;
    align-items: baseline;
    min-width: 0;
    padding: 0;
    border: 0;
    background: none;
    color: var(--ink);
    font: inherit;
    font-weight: 500;
    text-align: left;
    cursor: pointer;
  }

  .fold:disabled {
    cursor: default;
  }

  .twist {
    flex: none;
    color: var(--ink-dim);
    rotate: -90deg;
    transition: rotate 0.15s var(--ease);
  }

  .twist.open {
    rotate: 0deg;
  }

  .meter {
    height: 2px;
    margin: 0.4rem 0 0 calc(14px + 0.75rem);
    border-radius: 2px;
    background: var(--line-soft);
    overflow: hidden;
  }

  .meter i {
    display: block;
    height: 100%;
    border-radius: 2px;
    background: var(--sun);
    transition: width 0.4s var(--ease);
  }

  .skipped .meter i {
    background: var(--ink-faint);
  }

  .peers {
    display: grid;
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .peers li {
    align-items: center;
  }

  .who {
    display: grid;
    flex: 1;
    min-width: 0;
  }

  .client,
  .address {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .address {
    color: var(--ink-faint);
    font-size: 11.5px;
  }

  .lock {
    display: inline-block;
    margin-left: 0.35rem;
    color: var(--ink-faint);
    vertical-align: -1px;
  }

  .share {
    flex: none;
    color: var(--ink-dim);
  }

  .share.seed {
    color: var(--sun);
  }

  .flow {
    display: grid;
    flex: none;
    min-width: 6.5rem;
    justify-items: end;
    color: var(--ink-faint);
    font-size: 11.5px;
  }

  .flow span {
    display: inline-flex;
    align-items: center;
    gap: 0.25rem;
  }

  .flow .on {
    color: var(--ink);
  }

  .files .mono {
    flex: none;
    color: var(--ink-dim);
  }

  .trackers li {
    align-items: center;
    justify-content: flex-start;
    gap: 0.25rem;
  }

  .trackers .tier,
  .trackers .who {
    margin-right: 0.4rem;
  }

  /* An address is read whole: it breaks rather than being cut. */
  .trackers .address {
    color: var(--ink);
    font-size: 12px;
    white-space: normal;
    overflow-wrap: anywhere;
  }

  .note {
    color: var(--ink-faint);
    font-size: 11.5px;
    overflow-wrap: anywhere;
  }

  .note.working {
    color: var(--ink-dim);
  }

  .note.failed {
    color: var(--err);
  }

  /* Dim until wanted, but there: a finger has no way to hover. */
  .drop {
    flex: none;
    width: 24px;
    height: 24px;
    opacity: 0.45;
  }

  .drop:disabled {
    opacity: 0.2;
  }

  .trackers li:focus-within .drop,
  .trackers li:hover .drop,
  .peers li:hover .drop,
  .drop:focus-visible {
    opacity: 1;
  }

  .move {
    margin-left: 0.5rem;
  }

  .map {
    margin-bottom: 0.9rem;
  }

  .file-filter {
    width: 100%;
    height: 32px;
    margin-bottom: 0.4rem;
    padding: 0 0.75rem;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--bg-sunk);
    color: var(--ink);
    font-size: 13px;
  }

  .file-filter:focus {
    outline: none;
    border-color: var(--sun);
  }

  .chip {
    display: inline-block;
    margin-right: 0.5rem;
    padding: 0 0.5rem;
    border: 1px solid var(--line);
    border-radius: 999px;
    color: var(--ink-dim);
    font-size: 12px;
  }

  /* A label with a colour of its own. */
  .chip.tag {
    margin-right: 0.3rem;
    border-style: dashed;
  }

  .chip.tinted {
    border-color: color-mix(in srgb, var(--tint) 70%, var(--line));
    background: color-mix(in srgb, var(--tint) 20%, transparent);
    color: var(--ink);
  }

  .move-form {
    flex-wrap: wrap;
    margin-top: 0;
  }

  .add-tracker.move-form input {
    flex: 1 1 100%;
  }

  .add-tracker {
    display: flex;
    gap: 0.5rem;
    margin-top: 0.6rem;
  }

  .add-tracker input {
    flex: 1;
    min-width: 0;
    height: 32px;
    padding: 0 0.7rem;
    border: 1px solid var(--line);
    border-radius: 999px;
    background: var(--bg-sunk);
    color: var(--ink);
    font-size: 12px;
  }

  .add-tracker input:focus,
  .tracker-text textarea:focus {
    outline: none;
    border-color: var(--sun);
  }

  .tracker-text textarea {
    width: 100%;
    padding: 0.6rem 0.7rem;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-sunk);
    color: var(--ink);
    font-size: 12px;
    line-height: 1.6;
    resize: vertical;
    white-space: pre;
  }

  .tracker-text .spacer {
    flex: 1;
  }

  .add-tracker .btn {
    height: 32px;
  }

  .first {
    display: inline-grid;
    flex: none;
    place-items: center;
    align-self: center;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    color: var(--ink-faint);
    opacity: 0.45;
    transition:
      background 0.15s,
      color 0.15s,
      opacity 0.15s;
  }

  .files li:hover .first:not(:disabled),
  .first:focus-visible {
    opacity: 1;
  }

  .first.on {
    background: color-mix(in srgb, var(--sun) 20%, transparent);
    color: var(--sun);
    opacity: 1;
  }

  .first.last {
    background: color-mix(in srgb, var(--check) 20%, transparent);
    color: var(--check);
    opacity: 1;
  }

  .first:disabled {
    visibility: hidden;
  }

  .rename {
    display: flex;
    gap: 0.5rem;
    margin: 0.4rem 0 0.2rem;
  }

  .files .rename input {
    flex: 1;
    width: auto;
    min-width: 0;
    height: 32px;
    padding: 0 0.7rem;
    border: 1px solid var(--line);
    border-radius: 999px;
    background: var(--bg-sunk);
    color: var(--ink);
    font-size: 12px;
    translate: none;
    cursor: text;
  }

  .files .rename input:focus {
    outline: none;
    border-color: var(--sun);
  }

  .rename {
    flex-wrap: wrap;
  }

  .tier {
    flex: none;
    color: var(--sun);
  }

  .more {
    margin: 0.5rem 0 0;
    color: var(--ink-dim);
  }

  /* Between a phone and a wide window the list keeps what it needs. */
  @media (max-width: 1180px) {
    aside {
      width: 21rem;
    }
  }

  @media (max-width: 820px) {
    aside {
      position: fixed;
      inset: 0;
      z-index: 20;
      width: auto;
      border-left: 0;
      background: var(--bg);
    }
  }

  .magnet {
    width: 100%;
    padding: 0.3rem 0.5rem;
    font: inherit;
    font-family: var(--font-mono);
    font-size: 0.75rem;
    color: var(--ink);
    background: var(--bg);
    border: 1px solid var(--line);
    border-radius: 6px;
  }
</style>
