<script lang="ts">
  import { shutter } from '../lib/shut';
  import { api, ApiError, type ApiToken, type Ban, type DaemonStatus, type LoginSession, type LabelInfo, type Network } from '../lib/api';
  import * as fmt from '../lib/format';
  import { loadLabels, run } from '../lib/state.svelte';
  import DirPicker from './DirPicker.svelte';
  import Icon from './Icon.svelte';

  let { onclose, onlog }: { onclose: () => void; onlog: () => void } = $props();

  const KIB = 1024;
  const MIN_PASSWORD = 12;
  let dialog: HTMLDialogElement;

  // Limits are entered in KiB/s; an empty field means unlimited.
  let down = $state<number | null>(null);
  let up = $state<number | null>(null);
  // Seeding stops at a ratio or after a number of hours; empty means never.
  let seedRatio = $state<number | null>(null);
  let seedHours = $state<number | null>(null);
  let seedIdleHours = $state<number | null>(null);
  let seedAction = $state<'stop' | 'remove' | 'remove_with_data'>('stop');
  let maxDownloads = $state<number | null>(null);
  let stalledMinutes = $state<number | null>(null);
  let loaded = $state(false);
  let limitProblem = $state('');
  // Other rate limits for certain times, with the times as HH:MM.
  const DAYS = ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun'];
  let altDown = $state<number | null>(null);
  let altUp = $state<number | null>(null);
  let altEnabled = $state(false);
  let altScheduled = $state(false);
  /** The periods of the schedule as they are edited; there is always one. */
  type Span = { from: string; to: string; days: number };
  const MAX_PERIODS = 8;
  let periods = $state<Span[]>([{ from: '00:00', to: '00:00', days: 0b1111111 }]);
  let peerDown = $state<number | null>(null);
  let peerUp = $state<number | null>(null);
  let altActive = $state(false);
  let zone = $state('');

  const kib = (bytes: number) => (bytes ? Math.max(1, Math.round(bytes / KIB)) : null);
  const clock = (minute: number) => `${String(Math.floor(minute / 60)).padStart(2, '0')}:${String(minute % 60).padStart(2, '0')}`;
  const minutes = (time: string) => {
    const [hours, rest] = time.split(':').map(Number);
    return Number.isFinite(hours) && Number.isFinite(rest) ? hours * 60 + rest : 0;
  };

  // Labels: limits their torrents share, a colour, and a directory.
  type LabelDraft = { name: string; down: number | null; up: number | null; color: string; dir: string; torrents: number };
  let labelDrafts = $state<LabelDraft[]>([]);
  let places = $state<string[]>([]);
  let newLabel = $state('');
  /** Labels added in this dialog, which the daemon knows only once they are saved. */
  const added = new Set<string>();
  let labelProblem = $state('');
  const draftOf = (label: LabelInfo): LabelDraft => ({
    name: label.name,
    down: kib(label.limit_down),
    up: kib(label.limit_up),
    color: label.color ?? '',
    dir: label.download_dir ?? '',
    torrents: label.torrents,
  });

  async function loadLabelDrafts() {
    const stored = (await api.labels()).map(draftOf);
    // A label added here and not saved yet stays, whenever the list arrives.
    const unsaved = labelDrafts.filter((draft) => draft.torrents === 0 && !stored.some((label) => label.name === draft.name) && added.has(draft.name));
    labelDrafts = [...stored, ...unsaved];
    loadLabels();
  }

  async function saveLabel(event: SubmitEvent, draft: LabelDraft) {
    event.preventDefault();
    if (!valid(draft.down) || !valid(draft.up)) {
      labelProblem = 'A limit is a whole number of KiB/s up to 4000000, or empty for none.';
      return;
    }
    labelProblem = '';
    const settings = { limit_down: (draft.down ?? 0) * KIB, limit_up: (draft.up ?? 0) * KIB, color: draft.color || null, download_dir: draft.dir.trim() || null };
    // What was typed stays where it is if the daemon refuses it.
    const saved = await run(() => api.setLabelSettings(draft.name, settings), `Saved the settings of “${draft.name}”`);
    if (saved) await loadLabelDrafts().catch(() => {});
  }

  async function resetLabel(draft: LabelDraft) {
    added.delete(draft.name);
    await run(() => api.removeLabelSettings(draft.name), `“${draft.name}” has no settings of its own any more`);
    await loadLabelDrafts().catch(() => {});
  }

  function addLabel(event: SubmitEvent) {
    event.preventDefault();
    const name = newLabel.trim();
    if (!name) return;
    if (labelDrafts.some((draft) => draft.name === name)) {
      labelProblem = `There is a label “${name}” already.`;
      return;
    }
    labelProblem = '';
    added.add(name);
    labelDrafts = [...labelDrafts, { name, down: null, up: null, color: '', dir: '', torrents: 0 }];
    newLabel = '';
  }

  // The network side: most of it is read once by the daemon, so a change makes it start anew.
  let network = $state<Network | null>(null);
  let networkFile = $state<Network | null>(null);
  let networkChosen = $state(false);
  let networkProblem = $state('');
  let restarting = $state(false);
  const transport = (settings: Network) => (!settings.utp ? 'tcp' : settings.utp_first ? 'utp-first' : 'both');
  const ENCRYPTION = { allow: 'accepted', prefer: 'preferred', require: 'required', handshake: 'preferred, handshake only' };
  const TRANSPORT = { tcp: 'TCP alone', both: 'TCP, then uTP', 'utp-first': 'uTP, then TCP' };
  const differs = $derived(
    network && networkFile ? (Object.keys(network) as (keyof Network)[]).filter((key) => network![key] !== networkFile![key]) : [],
  );

  async function loadNetwork() {
    const loaded = await api.network();
    [network, networkFile, networkChosen] = [loaded.settings, loaded.file, loaded.chosen];
  }

  /** Waits for the daemon to answer again after it started anew. */
  async function comeBack() {
    restarting = true;
    for (let attempt = 0; attempt < 60; attempt++) {
      await new Promise((resolve) => setTimeout(resolve, 1000));
      try {
        const loaded = await api.network();
        if (!loaded.restarting) {
          [network, networkFile, networkChosen] = [loaded.settings, loaded.file, loaded.chosen];
          status = await api.status().catch(() => status);
          break;
        }
      } catch {
        // Not there yet.
      }
    }
    restarting = false;
  }

  async function saveNetwork(event: SubmitEvent) {
    event.preventDefault();
    if (!network) return;
    const most = network.max_connections;
    if (!Number.isInteger(most) || most < 10 || most > 10000) {
      networkProblem = 'Connections: a whole number from 10 to 10000.';
      return;
    }
    if (!Number.isInteger(network.port) || network.port < 1024 || network.port > 65535) {
      networkProblem = 'Peer port: a whole number from 1024 to 65535.';
      return;
    }
    if (network.failing === 'promote' && network.probe_longest_minutes < network.probe_first_minutes) {
      networkProblem = 'Failing trackers: the longest wait cannot be shorter than the first.';
      return;
    }
    networkProblem = '';
    const wanted = { ...network };
    let anew = false;
    const saved = await run(async () => {
      anew = (await api.setNetwork(wanted)).restarting;
    }, 'Saved the network settings');
    if (saved) networkChosen = true;
    if (anew) await comeBack();
  }

  async function resetNetwork() {
    let anew = false;
    await run(async () => {
      anew = (await api.resetNetwork()).restarting;
    }, 'Back to the configuration file');
    if (anew) await comeBack();
    else await loadNetwork().catch(() => {});
  }

  let current = $state('');
  let next = $state('');
  let repeat = $state('');
  let passwordProblem = $state('');

  let tokens = $state<ApiToken[]>([]);
  let tokenName = $state('');
  let tokenReadOnly = $state(false);
  // Days until a new token expires; zero for never.
  let tokenDays = $state(0);
  // The value of a token is available only right after it is created.
  let fresh = $state<{ name: string; token: string } | null>(null);
  let copied = $state(false);

  let sessions = $state<LoginSession[]>([]);
  let status = $state<DaemonStatus | null>(null);

  /** How long ago a peer on the Internet got through to the port. */
  function reachedAgo(secs: number | null): string {
    if (secs === null) return 'not yet';
    if (secs < 120) return `${secs} s ago`;
    if (secs < 7200) return `${Math.round(secs / 60)} min ago`;
    return `${Math.round(secs / 3600)} h ago`;
  }
  let bans = $state<Ban[]>([]);
  let banAddress = $state('');

  $effect(() => dialog.showModal());
  const shut = shutter(() => dialog, () => onclose());

  $effect(() => {
    api
      .settings()
      .then((limits) => {
        down = limits.limit_down ? Math.max(1, Math.round(limits.limit_down / KIB)) : null;
        up = limits.limit_up ? Math.max(1, Math.round(limits.limit_up / KIB)) : null;
        seedRatio = limits.seed_ratio_percent ? limits.seed_ratio_percent / 100 : null;
        seedHours = limits.seed_minutes ? Math.round((limits.seed_minutes / 60) * 100) / 100 : null;
        seedIdleHours = limits.seed_idle_minutes ? Math.round((limits.seed_idle_minutes / 60) * 100) / 100 : null;
        seedAction = limits.seed_action;
        maxDownloads = limits.max_downloads || null;
        stalledMinutes = limits.queue_stalled_minutes || null;
        const other = limits.alternative;
        [altDown, altUp, altEnabled, altScheduled] = [kib(other.limit_down), kib(other.limit_up), other.enabled, other.scheduled];
        // A schedule that was never set up starts with every day chosen.
        const first = { from: clock(other.from_minute), to: clock(other.to_minute), days: other.scheduled ? other.days : other.days || 127 };
        periods = [first, ...(other.more ?? []).map((period) => ({ from: clock(period.from_minute), to: clock(period.to_minute), days: period.days }))];
        [peerDown, peerUp] = [kib(limits.peer_limit_down ?? 0), kib(limits.peer_limit_up ?? 0)];
        [altActive, zone] = [limits.alternative_active, limits.time_zone];
        loaded = true;
      })
      .catch(() => (limitProblem = 'The current limits could not be loaded.'));
    loadNetwork().catch(() => (networkProblem = 'The network settings could not be loaded.'));
    loadLabelDrafts().catch(() => (labelProblem = 'The labels could not be loaded.'));
    api
      .locations()
      .then((loaded) => (places = [loaded.default, ...loaded.allowed]))
      .catch(() => {});
    api
      .tokens()
      .then((list) => (tokens = list))
      .catch(() => {});
    api
      .status()
      .then((loaded) => (status = loaded))
      .catch(() => {});
    api
      .bans()
      .then((list) => (bans = list))
      .catch(() => {});
    api
      .sessions()
      .then((list) => (sessions = list))
      .catch(() => {});
  });

  async function endSession(session: LoginSession) {
    await run(() => api.endSession(session.id), 'Signed that session out');
    sessions = await api.sessions().catch(() => sessions);
  }

  async function endOtherSessions() {
    await run(() => api.endOtherSessions(), 'Signed out everywhere else');
    sessions = await api.sessions().catch(() => sessions);
  }

  async function ban(event: SubmitEvent) {
    event.preventDefault();
    const address = banAddress.trim();
    if (!address) return;
    await run(async () => {
      await api.ban(address);
      banAddress = '';
    });
    bans = await api.bans().catch(() => bans);
  }

  async function unban(entry: Ban) {
    await run(() => api.unban(entry.address), `Lifted the ban of ${entry.address}`);
    bans = await api.bans().catch(() => bans);
  }

  const valid = (value: number | null) => value === null || (Number.isInteger(value) && value >= 0 && value <= 4_000_000);

  async function saveLimits(event: SubmitEvent) {
    event.preventDefault();
    if (!valid(down) || !valid(up) || !valid(altDown) || !valid(altUp) || !valid(peerDown) || !valid(peerUp)) {
      limitProblem = 'A limit is a whole number of KiB/s up to 4000000, or empty for none.';
      return;
    }
    const within = (value: number | null, most: number) => value === null || (value >= 0 && value <= most);
    if (!within(seedRatio, 10000) || !within(seedHours, 87840) || !within(seedIdleHours, 87840)) {
      limitProblem = 'The ratio is a number up to 10000 and the hours up to 87840, or empty for none.';
      return;
    }
    if (maxDownloads !== null && (!Number.isInteger(maxDownloads) || maxDownloads < 0 || maxDownloads > 10000)) {
      limitProblem = 'The number of downloads at once is a whole number up to 10000, or empty for any number.';
      return;
    }
    if (stalledMinutes !== null && (!Number.isInteger(stalledMinutes) || stalledMinutes < 0 || stalledMinutes > 5270400)) {
      limitProblem = 'The minutes without data are a whole number up to 5270400, or empty for never.';
      return;
    }
    limitProblem = '';
    const limits = {
      limit_down: (down ?? 0) * KIB,
      limit_up: (up ?? 0) * KIB,
      peer_limit_down: (peerDown ?? 0) * KIB,
      peer_limit_up: (peerUp ?? 0) * KIB,
      seed_ratio_percent: Math.round((seedRatio ?? 0) * 100),
      seed_minutes: Math.round((seedHours ?? 0) * 60),
      seed_idle_minutes: Math.round((seedIdleHours ?? 0) * 60),
      seed_action: seedAction,
      max_downloads: maxDownloads ?? 0,
      queue_stalled_minutes: stalledMinutes ?? 0,
      alternative: {
        limit_down: (altDown ?? 0) * KIB,
        limit_up: (altUp ?? 0) * KIB,
        enabled: altEnabled,
        scheduled: altScheduled,
        from_minute: minutes(periods[0].from),
        to_minute: minutes(periods[0].to),
        days: periods[0].days,
        more: periods.slice(1).map((period) => ({ from_minute: minutes(period.from), to_minute: minutes(period.to), days: period.days })),
      },
    };
    await run(() => api.setSettings(limits), 'Saved the limits');
    api
      .settings()
      .then((stored) => (altActive = stored.alternative_active))
      .catch(() => {});
  }

  async function changePassword(event: SubmitEvent) {
    event.preventDefault();
    if ([...next].length < MIN_PASSWORD) {
      passwordProblem = `The new password needs at least ${MIN_PASSWORD} characters.`;
    } else if (next !== repeat) {
      passwordProblem = 'The new password and its repetition differ.';
    } else {
      passwordProblem = '';
      // A wrong current password is a 401, which must not sign the user out.
      try {
        await api.changePassword(current, next);
        current = next = repeat = '';
        await run(async () => {}, 'Changed the password; other sessions were signed out');
        sessions = await api.sessions().catch(() => sessions);
      } catch (error) {
        passwordProblem =
          error instanceof ApiError && error.status === 401
            ? 'The current password is not correct.'
            : error instanceof Error
              ? error.message
              : 'The password could not be changed.';
      }
    }
  }

  async function createToken(event: SubmitEvent) {
    event.preventDefault();
    const name = tokenName.trim();
    if (!name) return;
    await run(async () => {
      const created = await api.createToken(name, tokenReadOnly, tokenDays || null);
      tokenReadOnly = false;
      fresh = { name: created.name, token: created.token };
      copied = false;
      tokenName = '';
      tokens = await api.tokens();
    });
  }

  async function revokeAll() {
    await run(() => api.revokeTokens(), 'Revoked every API token');
    tokens = await api.tokens().catch(() => tokens);
  }

  async function revoke(token: ApiToken) {
    await run(() => api.revokeToken(token.id), `Revoked the token “${token.name}”`);
    tokens = await api.tokens().catch(() => tokens);
  }

  async function copy() {
    if (!fresh) return;
    await navigator.clipboard.writeText(fresh.token);
    copied = true;
  }
</script>

<!-- Escape closes a dialog by itself in most browsers; said here too, for those where it does not. -->
<dialog bind:this={dialog} onkeydown={(event) => event.key === 'Escape' && !event.defaultPrevented && shut()} onclose={shut} aria-labelledby="settings-title">
  <header>
    <h2 id="settings-title">Settings</h2>
    <button class="icon-btn" onclick={() => shut()} aria-label="Close settings"><Icon name="close" /></button>
  </header>
  {#if status}
    <p class="status mono">
      Athelion {status.version} · peers on port {status.peer_port}{status.mapped_port ? ` (public ${status.mapped_port})` : ''} · {status.peers}
      {status.peers === 1 ? 'connection' : 'connections'} · DHT {status.dht_nodes === null
        ? 'off'
        : `${status.dht_nodes} nodes`}{status.local_discovery ? ' · local discovery' : ''}
    </p>
    <p class="status mono" title="A peer on the Internet that opened a connection to the port shows that it is open. No outside service is asked.">
      Reached from outside: IPv4 {reachedAgo(status.reached_ipv4_secs)} · IPv6 {reachedAgo(status.reached_ipv6_secs)}
    </p>
    <p class="status"><button class="text-btn show-log" onclick={onlog}>Show the log</button></p>
  {/if}

  <section>
    <h3 class="label">Limits</h3>
    <form onsubmit={saveLimits}>
      <div class="fields">
        <label>
          <span>Download</span>
          <span class="field">
            <input type="number" min="0" step="1" inputmode="numeric" placeholder="Unlimited" disabled={!loaded} bind:value={down} />
            <span class="mono">KiB/s</span>
          </span>
        </label>
        <label>
          <span>Upload</span>
          <span class="field">
            <input type="number" min="0" step="1" inputmode="numeric" placeholder="Unlimited" disabled={!loaded} bind:value={up} />
            <span class="mono">KiB/s</span>
          </span>
        </label>
        <label>
          <span>Download from each peer</span>
          <span class="field">
            <input type="number" min="0" step="1" inputmode="numeric" placeholder="Unlimited" disabled={!loaded} bind:value={peerDown} />
            <span class="mono">KiB/s</span>
          </span>
        </label>
        <label>
          <span>Upload to each peer</span>
          <span class="field">
            <input type="number" min="0" step="1" inputmode="numeric" placeholder="Unlimited" disabled={!loaded} bind:value={peerUp} />
            <span class="mono">KiB/s</span>
          </span>
        </label>
        <label>
          <span>Stop seeding at ratio</span>
          <span class="field">
            <input type="number" min="0" step="0.01" inputmode="decimal" placeholder="Never" disabled={!loaded} bind:value={seedRatio} />
          </span>
        </label>
        <label>
          <span>Stop seeding after</span>
          <span class="field">
            <input type="number" min="0" step="0.01" inputmode="decimal" placeholder="Never" disabled={!loaded} bind:value={seedHours} />
            <span class="mono">hours</span>
          </span>
        </label>
        <label>
          <span>Stop seeding when nothing was sent for</span>
          <span class="field">
            <input type="number" min="0" step="0.01" inputmode="decimal" placeholder="Never" disabled={!loaded} bind:value={seedIdleHours} />
            <span class="mono">hours</span>
          </span>
        </label>
        <label>
          <span>At a seeding limit</span>
          <span class="field">
            <select bind:value={seedAction} disabled={!loaded}>
              <option value="stop">Stop the torrent</option>
              <option value="remove">Remove it from the list, keep its data</option>
              <option value="remove_with_data">Remove it and delete its data</option>
            </select>
          </span>
        </label>
        {#if seedAction === 'remove_with_data'}
          <p class="hint problem" role="note">
            Data is then deleted without being asked for, for every torrent that reaches a limit, also one of its own.
          </p>
        {/if}
        <label>
          <span>Downloads at once</span>
          <span class="field">
            <input type="number" min="0" step="1" inputmode="numeric" placeholder="Any number" disabled={!loaded} bind:value={maxDownloads} />
            <span class="mono">torrents</span>
          </span>
        </label>
        <label title="A download that receives nothing for this long keeps running, but the next in line starts beside it. It has its place back when data comes.">
          <span>Give up a place after</span>
          <span class="field">
            <input type="number" min="0" step="1" inputmode="numeric" placeholder="Never" disabled={!loaded} bind:value={stalledMinutes} />
            <span class="mono">min without data</span>
          </span>
        </label>
      </div>
      <h4 class="label sub">
        Alternative rates
        {#if altActive}<span class="chip live">in use now</span>{/if}
      </h4>
      <div class="fields">
        <label>
          <span>Download</span>
          <span class="field">
            <input type="number" min="0" step="1" inputmode="numeric" placeholder="Unlimited" disabled={!loaded} bind:value={altDown} />
            <span class="mono">KiB/s</span>
          </span>
        </label>
        <label>
          <span>Upload</span>
          <span class="field">
            <input type="number" min="0" step="1" inputmode="numeric" placeholder="Unlimited" disabled={!loaded} bind:value={altUp} />
            <span class="mono">KiB/s</span>
          </span>
        </label>
      </div>
      <div class="row token-options">
        <label class="inline"><input type="checkbox" disabled={!loaded} bind:checked={altEnabled} /><span>Use them now</span></label>
        <label class="inline">
          <input type="checkbox" disabled={!loaded} bind:checked={altScheduled} /><span>Use them at set times</span>
        </label>
      </div>
      {#if altScheduled}
        {#each periods as period, at (period)}
          <div class="row schedule">
            <label class="inline"><span>From</span><input type="time" required bind:value={period.from} /></label>
            <label class="inline"><span>until</span><input type="time" required bind:value={period.to} /></label>
            <div class="days" role="group" aria-label="Days on which the period begins">
              {#each DAYS as day, index (day)}
                <button
                  type="button"
                  class="day"
                  aria-pressed={(period.days & (1 << index)) !== 0}
                  onclick={() => (period.days ^= 1 << index)}
                >
                  {day}
                </button>
              {/each}
            </div>
            {#if periods.length > 1}
              <button type="button" class="text-btn" aria-label="Remove period {at + 1}" onclick={() => (periods = periods.filter((other) => other !== period))}
                >Remove</button
              >
            {/if}
          </div>
        {/each}
        {#if periods.length < MAX_PERIODS}
          <button type="button" class="text-btn plain add-period" onclick={() => (periods = [...periods, { from: '00:00', to: '00:00', days: 0b1111111 }])}
            >Add a period</button
          >
        {/if}
        <p class="hint">
          {periods.some((period) => period.from === period.to) ? 'The same time twice means the whole day. ' : ''}{periods.some(
            (period) => minutes(period.to) < minutes(period.from),
          )
            ? 'A period that ends before it begins runs into the next day; its days are those it begins on. '
            : ''}Times are in the time zone of the daemon{zone ? ` (${zone})` : ''}.
        </p>
      {/if}
      {#if limitProblem}<p class="hint problem">{limitProblem}</p>{/if}
      <div class="row">
        <p class="hint">
          Rates are for all torrents together and effective at once; those for each peer hold for every connection
          by itself. A torrent stops seeding at whichever limit it
          reaches first, unless it has limits of its own. Empty means no limit.
        </p>
        <button class="btn primary" disabled={!loaded}>Save</button>
      </div>
    </form>
  </section>

  <section>
    <h3 class="label">Labels</h3>
    {#each labelDrafts as draft (draft.name)}
      <form class="label-form" onsubmit={(event) => saveLabel(event, draft)} aria-label="Settings of the label {draft.name}">
        <div class="label-head">
          <span class={['chip', { tinted: draft.color }]} style:--tint={draft.color || undefined}>{draft.name}</span>
          <span class="mono count">{draft.torrents} {draft.torrents === 1 ? 'torrent' : 'torrents'}</span>
          <label class="inline color">
            <span>Colour</span>
            <input
              type="color"
              aria-label="Colour of the label {draft.name}"
              value={draft.color || '#888888'}
              oninput={(event) => (draft.color = event.currentTarget.value)}
            />
            {#if draft.color}<button type="button" class="text-btn plain" onclick={() => (draft.color = '')}>None</button>{/if}
          </label>
        </div>
        <div class="fields">
          <label>
            <span>Download, together</span>
            <span class="field">
              <input type="number" min="0" step="1" inputmode="numeric" placeholder="Unlimited" bind:value={draft.down} />
              <span class="mono">KiB/s</span>
            </span>
          </label>
          <label>
            <span>Upload, together</span>
            <span class="field">
              <input type="number" min="0" step="1" inputmode="numeric" placeholder="Unlimited" bind:value={draft.up} />
              <span class="mono">KiB/s</span>
            </span>
          </label>
        </div>
        <label class="dir">
          <span>Save what is added under it to</span>
          <input class="mono" type="text" spellcheck="false" autocomplete="off" placeholder="The default directory" bind:value={draft.dir} />
        </label>
        <DirPicker bind:value={draft.dir} {places} />
        <div class="row">
          <button type="button" class="text-btn" onclick={() => resetLabel(draft)}>Clear these settings</button>
          <button class="btn">Save</button>
        </div>
      </form>
    {/each}
    <form class="row add-label" onsubmit={addLabel}>
      <input type="text" maxlength="32" autocomplete="off" placeholder="A label to give settings to" aria-label="A label to give settings to" bind:value={newLabel} />
      <button class="btn" disabled={!newLabel.trim()}>Add</button>
    </form>
    {#if labelProblem}<p class="hint problem">{labelProblem}</p>{/if}
    <p class="hint">
      The limits of a label are shared by its torrents, besides the general ones and a torrent's own. The directory is
      used for torrents added under the label from now on; those there are stay where they are.
    </p>
  </section>

  <section>
    <h3 class="label">
      Network
      {#if restarting}<span class="chip live">starting anew…</span>{/if}
    </h3>
    <form onsubmit={saveNetwork}>
      {#if network}
        <div class="fields">
          <label>
            <span>Encrypted connections</span>
            <span class="field">
              <select bind:value={network.encryption} disabled={restarting}>
                <option value="allow">Accepted</option>
                <option value="prefer">Preferred</option>
                <option value="handshake">Preferred, handshake only</option>
                <option value="require">Required</option>
              </select>
            </span>
          </label>
          <label>
            <span>Transport</span>
            <span class="field">
              <select
                value={transport(network)}
                disabled={restarting}
                onchange={(event) => {
                  const chosen = event.currentTarget.value;
                  if (network) [network.utp, network.utp_first] = [chosen !== 'tcp', chosen === 'utp-first'];
                }}
              >
                <option value="both">TCP, then uTP</option>
                <option value="utp-first">uTP, then TCP</option>
                <option value="tcp">TCP alone</option>
              </select>
            </span>
          </label>
          <label>
            <span>Connections at most</span>
            <span class="field">
              <input type="number" min="10" max="10000" step="1" inputmode="numeric" required disabled={restarting} bind:value={network.max_connections} />
            </span>
          </label>
          <label>
            <span>Peer port</span>
            <span class="field">
              <input type="number" min="1" max="65535" step="1" inputmode="numeric" required disabled={restarting} bind:value={network.port} />
            </span>
          </label>
          <label>
            <span>Trackers that keep failing</span>
            <span class="field">
              <select bind:value={network.failing} disabled={restarting}>
                <option value="promote">Move a tier later and back</option>
                <option value="demote">Move a tier later</option>
                <option value="off">Leave in their tier</option>
              </select>
            </span>
          </label>
          <label>
            <span>Asked again after, minutes</span>
            <span class="field">
              <input type="number" min="1" max="1440" step="1" inputmode="numeric" required disabled={restarting || network.failing !== 'promote'} bind:value={network.probe_first_minutes} />
            </span>
          </label>
          <label>
            <span>At the longest every, minutes</span>
            <span class="field">
              <input type="number" min="1" max="1440" step="1" inputmode="numeric" required disabled={restarting || network.failing !== 'promote'} bind:value={network.probe_longest_minutes} />
            </span>
          </label>
        </div>
        <div class="checks">
          <label class="inline">
            <input type="checkbox" disabled={restarting} bind:checked={network.dht} />
            <span>DHT <small>finds peers without a tracker; needed for most magnet links</small></span>
          </label>
          <label class="inline">
            <input type="checkbox" disabled={restarting} bind:checked={network.local_discovery} />
            <span>Local discovery <small>hosts on the local network see which torrents are here</small></span>
          </label>
          <label class="inline">
            <input type="checkbox" disabled={restarting} bind:checked={network.port_mapping} />
            <span>Port mapping <small>asks the router (NAT-PMP or UPnP) to pass the peer port on</small></span>
          </label>
          <label class="inline">
            <input type="checkbox" disabled={restarting} bind:checked={network.webrtc} />
            <span>WebRTC peers <small>meets browsers and other WebTorrent clients through the WebSocket trackers of a torrent</small></span>
          </label>
          <label class="inline">
            <input type="checkbox" disabled={restarting || network.failing === 'off'} bind:checked={network.probe_private} />
            <span>Second tracker for private torrents <small>a failing tracker is asked beside the one of its tier that answers; some private trackers forbid that</small></span>
          </label>
        </div>
        {#if networkFile && network.port !== networkFile.port}
          <p class="hint">Another peer port has to be opened in the firewall, and passed on by the router, like the one before.</p>
        {/if}
        {#if network.failing !== 'off'}
          <p class="hint">
            A tracker that fails three times in a row moves to the end of the next tier.
            {#if network.failing === 'promote'}
              There it is asked again after the first wait, then after twice as long each time it fails, and goes back
              to its tier after three answers in a row.
            {/if}
          </p>
        {/if}
        {#if network.encryption === 'handshake'}
          <p class="hint">Handshake only: which torrent a connection is for stays hidden, the data itself is sent in the clear where the peer agrees. This takes the least processor time.</p>
        {/if}
        {#if network.encryption === 'require'}
          <p class="hint">Required: peers that cannot encrypt are refused, which leaves fewer peers.</p>
        {/if}
      {/if}
      {#if networkProblem}<p class="hint problem">{networkProblem}</p>{/if}
      <div class="row">
        <p class="hint">
          A change of the encryption, the number of connections or the order of uTP and TCP holds for connections made
          from then on. Any other change makes the daemon start anew; transfers pause for a few seconds. Private torrents
          never use the DHT or local discovery.
          {#if networkChosen && networkFile}
            These go before the configuration file{differs.length
              ? `, which has encryption ${ENCRYPTION[networkFile.encryption]}, ${TRANSPORT[transport(networkFile)]}, ${networkFile.max_connections} connections, port ${networkFile.port}, DHT ${networkFile.dht ? 'on' : 'off'}`
              : ', and are the same'}.
            <button type="button" class="text-btn plain" disabled={restarting} onclick={resetNetwork}>Use the file's</button>
          {/if}
        </p>
        <button class="btn primary" disabled={!network || restarting}>Save</button>
      </div>
    </form>
  </section>

  <section>
    <h3 class="label">API tokens</h3>
    <p class="hint">
      A token lets a script use the API without the password: <code>Authorization: Bearer …</code>. It cannot change the
      password or manage tokens and sign-ins; a read-only token cannot change anything at all.
    </p>
    {#if fresh}
      <div class="fresh">
        <p>The token “{fresh.name}” is shown only now. Store it somewhere safe.</p>
        <div class="reveal">
          <input class="mono" readonly value={fresh.token} aria-label="The new token" onfocus={(event) => event.currentTarget.select()} />
          {#if navigator.clipboard}
            <button type="button" class="btn" onclick={copy}>{copied ? 'Copied' : 'Copy'}</button>
          {/if}
        </div>
      </div>
    {/if}
    {#if tokens.length > 0}
      <ul class="tokens">
        {#each tokens as token (token.id)}
          <li>
            <span class="name">{token.name}</span>
            <span class="when">
              {token.read_only ? 'read only · ' : ''}created {fmt.ago(token.created_at)}{token.expires_at
                ? token.expires_at * 1000 < Date.now()
                  ? ' · expired'
                  : ` · until ${new Date(token.expires_at * 1000).toLocaleDateString()}`
                : ''}
            </span>
            <button type="button" class="text-btn" onclick={() => revoke(token)}>Revoke</button>
          </li>
        {/each}
      </ul>
      {#if tokens.length > 1}
        <button type="button" class="text-btn" onclick={revokeAll}>Revoke all {tokens.length} tokens</button>
      {/if}
    {/if}
    <form class="row" onsubmit={createToken}>
      <span class="field grow">
        <input type="text" maxlength="64" placeholder="What the token is for" aria-label="Name of the new token" bind:value={tokenName} />
      </span>
      <button class="btn" disabled={!tokenName.trim()}>Create token</button>
    </form>
    <div class="row token-options">
      <label class="inline"><input type="checkbox" bind:checked={tokenReadOnly} /><span>Read only</span></label>
      <label class="inline">
        <span>Expires</span>
        <select bind:value={tokenDays} aria-label="When the new token expires">
          <option value={0}>never</option>
          <option value={30}>after 30 days</option>
          <option value={90}>after 90 days</option>
          <option value={365}>after a year</option>
        </select>
      </label>
    </div>
  </section>

  <section>
    <h3 class="label">Banned addresses</h3>
    <p class="hint">
      Connections from and to these addresses are refused. A peer that sends corrupt data is banned for an hour; a ban made
      here, or from a torrent's peer list, lasts until it is lifted. A range is written like <code>192.0.2.0/24</code>.
    </p>
    {#if bans.length > 0}
      <ul class="tokens">
        {#each bans as entry (entry.address)}
          <li>
            <span class="name mono">{entry.address}</span>
            <span class="when">
              {entry.permanent ? 'until lifted' : `corrupt data · ${fmt.duration(entry.expires_in ?? 0)} left`}
            </span>
            <button type="button" class="text-btn" onclick={() => unban(entry)}>Lift</button>
          </li>
        {/each}
      </ul>
    {/if}
    <form class="row" onsubmit={ban}>
      <span class="field grow">
        <input type="text" class="mono" spellcheck="false" placeholder="IP address or range" aria-label="Address or range to ban" bind:value={banAddress} />
      </span>
      <button class="btn" disabled={!banAddress.trim()}>Ban</button>
    </form>
  </section>

  <section>
    <h3 class="label">Sign-ins</h3>
    <p class="hint">
      A sign-in ends after an hour without use and after a day at the latest; with "Keep me signed in", after 30 days
      without use and 90 days at the latest. An open console counts as use. Only its times are kept, no address and no
      browser.
    </p>
    <ul class="tokens">
      {#each sessions as session (session.id)}
        <li>
          <span class="name">{session.current ? 'This browser' : 'Another sign-in'}</span>
          <span class="when"
            >since {fmt.date(session.created_at)}{session.remembered ? ' · kept signed in' : ''} · ends {fmt.date(
              session.ends_at,
            )} at the latest</span
          >
          {#if !session.current}
            <button type="button" class="text-btn" onclick={() => endSession(session)}>Sign out</button>
          {/if}
        </li>
      {/each}
    </ul>
    {#if sessions.some((session) => !session.current)}
      <div class="row end">
        <button type="button" class="btn" onclick={endOtherSessions}>Sign out everywhere else</button>
      </div>
    {/if}
  </section>

  <section>
    <h3 class="label">Password</h3>
    <form onsubmit={changePassword}>
      <label>
        <span>Current password</span>
        <span class="field"><input type="password" autocomplete="current-password" required bind:value={current} /></span>
      </label>
      <div class="fields">
        <label>
          <span>New password</span>
          <span class="field"><input type="password" autocomplete="new-password" required bind:value={next} /></span>
        </label>
        <label>
          <span>Repeat it</span>
          <span class="field"><input type="password" autocomplete="new-password" required bind:value={repeat} /></span>
        </label>
      </div>
      {#if passwordProblem}<p class="hint problem">{passwordProblem}</p>{/if}
      <div class="row">
        <p class="hint">At least {MIN_PASSWORD} characters. Other sessions are signed out; API tokens stay valid.</p>
        <button class="btn" disabled={!current || !next || !repeat}>Change password</button>
      </div>
    </form>
  </section>
</dialog>

<style>
  dialog {
    width: min(36rem, calc(100vw - 2rem));
    max-height: calc(100dvh - 2rem);
    padding: 1.5rem;
    border: 1px solid var(--line);
    border-radius: 16px;
    background: var(--bg-raised);
    color: var(--ink);
    box-shadow: 0 30px 80px rgb(0 0 0 / 0.5);
    animation: pop 0.22s var(--ease);
    overflow-y: auto;
    scroll-padding-top: 4rem;
  }

  dialog::backdrop {
    background: rgb(5 6 9 / 0.6);
    backdrop-filter: blur(3px);
  }

  /* The heading and the way out stay in view while the rest scrolls. */
  header {
    position: sticky;
    /* (At the edge of the dialog, over its padding.) */
    top: -1.5rem;
    z-index: 3;
    display: flex;
    align-items: center;
    justify-content: space-between;
    margin: -1.5rem -1.5rem 0;
    padding: 1.25rem 1.1rem 0.5rem 1.5rem;
    background: var(--bg-raised);
  }

  /* What cannot be changed for the moment looks it. */
  input:disabled,
  select:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  label:has(> input[type='checkbox']:disabled) {
    opacity: 0.6;
    cursor: not-allowed;
  }

  h2 {
    margin: 0;
    font: 400 1.5rem/1.2 var(--font-display);
    letter-spacing: -0.01em;
  }

  section {
    margin-top: 1.4rem;
    padding-top: 1.2rem;
    border-top: 1px solid var(--line-soft);
  }

  h3 {
    margin: 0 0 0.8rem;
  }

  form {
    display: grid;
    gap: 0.8rem;
  }

  .fields {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0.9rem;
  }

  label {
    display: grid;
    gap: 0.35rem;
    min-width: 0;
    color: var(--ink-dim);
    font-size: 12.5px;
  }

  .field {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0 0.85rem;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-sunk);
    color: var(--ink-faint);
    font-size: 12px;
  }

  .field.grow {
    flex: 1;
    min-width: 0;
  }

  .field:focus-within {
    border-color: var(--sun);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--sun) 22%, transparent);
  }

  input {
    flex: 1;
    width: 0;
    min-width: 0;
    height: 38px;
    padding: 0;
    border: 0;
    background: none;
    color: var(--ink);
    font: inherit;
    font-size: 14px;
  }

  input[type='number'] {
    font-family: var(--font-mono);
    appearance: textfield;
  }

  input::-webkit-inner-spin-button,
  input::-webkit-outer-spin-button {
    appearance: none;
  }

  input:focus {
    outline: none;
  }

  .row {
    display: flex;
    align-items: center;
    gap: 0.75rem;
  }

  .row .hint {
    flex: 1;
  }

  .status {
    margin: -0.6rem 0 1rem;
    color: var(--ink-dim);
    font-size: 11px;
  }

  .status + .status {
    margin-top: -0.75rem;
  }

  header + .status {
    margin-top: 0.3rem;
  }

  h4.sub {
    display: flex;
    align-items: center;
    gap: 0.6rem;
    margin: 1.1rem 0 0.6rem;
  }

  .chip.live {
    padding: 0.1rem 0.5rem;
    border-radius: 999px;
    background: color-mix(in srgb, var(--seed) 18%, transparent);
    color: var(--seed);
    font: 500 11px/1.5 var(--font-body, inherit);
    letter-spacing: 0;
    text-transform: none;
  }

  .label-form {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 0.6rem;
    margin-bottom: 0.9rem;
    padding: 0.8rem 0.9rem;
    border: 1px solid var(--line-soft);
    border-radius: 10px;
    min-width: 0;
  }

  .label-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.4rem 0.8rem;
    min-width: 0;
  }

  .label-head .color {
    flex: none;
  }

  .label-head .count {
    flex: none;
    white-space: nowrap;
    margin-right: auto;
    color: var(--ink-dim);
    font-size: 12px;
  }

  .label-head .chip {
    min-width: 0;
    max-width: 100%;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    padding: 0.05rem 0.6rem;
    border: 1px solid var(--line);
    border-radius: 999px;
    font-size: 12.5px;
  }

  .label-head .chip.tinted {
    border-color: color-mix(in srgb, var(--tint) 70%, var(--line));
    background: color-mix(in srgb, var(--tint) 20%, transparent);
  }

  .color input[type='color'] {
    width: 30px;
    height: 24px;
    padding: 0;
    border: 1px solid var(--line);
    border-radius: 6px;
    background: none;
    cursor: pointer;
  }

  .label-form .dir {
    display: grid;
    gap: 0.3rem;
    color: var(--ink-dim);
    font-size: 12.5px;
  }

  .label-form .dir input,
  .add-label input {
    height: 32px;
    padding: 0 0.6rem;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--bg-sunk);
    color: var(--ink);
    font-size: 12.5px;
    width: 100%;
    min-width: 0;
    box-sizing: border-box;
  }

  .label-form .row {
    justify-content: space-between;
  }

  .add-label input {
    flex: 1;
    font: inherit;
  }

  .add-period {
    margin-top: 0.5rem;
  }

  .schedule {
    flex-wrap: wrap;
    gap: 0.9rem;
    margin-top: 0.7rem;
  }

  .schedule input[type='time'] {
    width: auto;
    height: 30px;
    padding: 0 0.5rem;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--bg-sunk);
    color: var(--ink);
    font: inherit;
    accent-color: auto;
  }

  .days {
    display: flex;
    gap: 3px;
  }

  .day {
    height: 30px;
    padding: 0 0.55rem;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: transparent;
    color: var(--ink-dim);
    font-size: 12px;
    cursor: pointer;
  }

  .day[aria-pressed='true'] {
    border-color: color-mix(in srgb, var(--sun) 60%, transparent);
    background: color-mix(in srgb, var(--sun) 16%, transparent);
    color: var(--ink);
  }

  h3 {
    display: flex;
    align-items: center;
    gap: 0.6rem;
  }

  .field select {
    flex: 1;
    width: 0;
    min-width: 0;
    height: 38px;
    margin: 0 -0.35rem;
    border: 0;
    background: none;
    color: var(--ink);
    font: inherit;
    font-size: 14px;
  }

  .field select:focus {
    outline: none;
  }

  .checks {
    display: grid;
    gap: 0.55rem;
  }

  .checks small {
    margin-left: 0.4rem;
    color: var(--ink-faint);
    font-size: 12px;
  }

  .text-btn.plain {
    color: var(--sun);
  }

  .token-options {
    margin-top: 0.6rem;
    gap: 1.25rem;
  }

  label.inline {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    color: var(--ink-dim);
    font-size: 13px;
  }

  label.inline input {
    flex: none;
    width: 16px;
    height: 16px;
    accent-color: var(--sun);
  }

  label.inline select {
    height: 30px;
    padding: 0 0.5rem;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--bg-sunk);
    color: var(--ink);
    font: inherit;
  }

  .row.end {
    justify-content: flex-end;
    margin-top: 0.6rem;
  }

  .hint {
    margin: 0;
    color: var(--ink-faint);
    font-size: 12.5px;
  }

  section > .hint {
    margin-bottom: 0.8rem;
  }

  .hint.problem {
    color: var(--err);
  }

  code {
    font: 12px var(--font-mono);
    color: var(--ink-dim);
  }

  .fresh {
    margin-bottom: 0.8rem;
    padding: 0.8rem 0.9rem;
    border: 1px solid color-mix(in srgb, var(--sun) 45%, transparent);
    border-radius: 12px;
    background: color-mix(in srgb, var(--sun) 8%, transparent);
  }

  .fresh p {
    margin: 0 0 0.6rem;
    font-size: 13px;
  }

  .reveal {
    display: flex;
    gap: 0.5rem;
  }

  .reveal input {
    height: 36px;
    padding: 0 0.7rem;
    border: 1px solid var(--line);
    border-radius: 999px;
    background: var(--bg-sunk);
    font: 12px var(--font-mono);
  }

  .tokens {
    display: grid;
    margin: 0 0 0.8rem;
    padding: 0;
    list-style: none;
  }

  .tokens li {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 0.2rem 0.75rem;
    padding: 0.5rem 0;
    border-top: 1px solid var(--line-soft);
  }

  /* (Wide enough to be read, or on a line of its own.) */
  .name {
    flex: 1 1 9rem;
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .when {
    color: var(--ink-faint);
    font-size: 12px;
  }

  .text-btn {
    padding: 0;
    color: var(--err);
    font-size: 12.5px;
    font-weight: 550;
  }

  .text-btn:hover {
    text-decoration: underline;
  }

  @keyframes pop {
    from {
      opacity: 0;
      transform: translateY(8px) scale(0.98);
    }
  }

  @media (max-width: 480px) {
    .fields {
      grid-template-columns: minmax(0, 1fr);
    }

    .row {
      flex-wrap: wrap;
    }
  }
</style>
