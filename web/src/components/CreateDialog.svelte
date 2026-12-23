<script lang="ts">
  import { shutter } from '../lib/shut';
  // Makes a torrent of a file or directory that is on the server already,
  // in one of the places the daemon may save to. The daemon reads the data
  // once; what it made stays in its memory until it is fetched or dropped.
  import { api, ApiError, type Creation, type Directory, type Locations, type NewCreation } from '../lib/api';
  import * as fmt from '../lib/format';
  import Icon from './Icon.svelte';

  let { labels, onclose }: { labels: string[]; onclose: () => void } = $props();

  let dialog: HTMLDialogElement;
  let locations = $state<Locations | null>(null);
  let shown = $state<Directory | null>(null);
  let browsing = $state('');
  let busy = $state(false);

  let path = $state('');
  let trackers = $state('');
  let webSeeds = $state('');
  let format = $state<NewCreation['format']>('v1');
  let pieceLength = $state(0);
  let secret = $state(false);
  let comment = $state('');
  let source = $state('');
  let add = $state(true);
  let label = $state('');
  let problem = $state('');
  let sending = $state(false);

  let creations = $state<Creation[] | null>(null);

  const places = $derived(locations ? [locations.default, ...locations.allowed] : []);
  const join = (dir: string, name: string) => (dir.endsWith('/') ? dir + name : `${dir}/${name}`);
  const nameOf = (full: string) => full.slice(full.lastIndexOf('/') + 1);
  const PIECES = [16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384];
  const STAGES = { waiting: 'Waiting for its turn', hashing: 'Reading the data', done: 'Made', failed: 'Failed', stopped: 'Stopped' };

  async function show(where: string | undefined) {
    busy = true;
    browsing = '';
    try {
      shown = await api.directories(where, true);
    } catch (error) {
      browsing = error instanceof ApiError ? error.message : 'The server could not be reached.';
    } finally {
      busy = false;
    }
  }

  async function load() {
    try {
      creations = await api.creations();
    } catch {
      // Shown as it was; the next reading may succeed.
    }
  }

  $effect(() => dialog.showModal());
  const shut = shutter(() => dialog, () => onclose());
  $effect(() => {
    api
      .locations()
      .then((loaded) => (locations = loaded))
      .catch(() => {});
    void show(undefined);
    void load();
  });
  // Looked at often while something is read, seldom otherwise.
  const working = $derived((creations ?? []).some((one) => one.stage === 'waiting' || one.stage === 'hashing'));
  $effect(() => {
    const timer = setInterval(load, working ? 1000 : 5000);
    return () => clearInterval(timer);
  });

  // One address on a line; an empty line starts the next tier.
  const tiers = $derived(
    trackers
      .split(/\n\s*\n/)
      .map((tier) => tier.split('\n').map((line) => line.trim()).filter(Boolean))
      .filter((tier) => tier.length > 0),
  );
  const seeds = $derived(webSeeds.split('\n').map((line) => line.trim()).filter(Boolean));

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    if (!path || sending) return;
    sending = true;
    problem = '';
    try {
      await api.create({
        path,
        format,
        piece_length: pieceLength > 0 ? pieceLength * 1024 : undefined,
        trackers: tiers,
        web_seeds: seeds,
        private: secret,
        comment: comment.trim() || undefined,
        source: source.trim() || undefined,
        add,
        label: add && label.trim() ? label.trim() : undefined,
      });
      await load();
    } catch (error) {
      problem = error instanceof ApiError ? error.message : 'The server could not be reached.';
    } finally {
      sending = false;
    }
  }

  async function drop(id: number) {
    await api.dropCreation(id).catch(() => {});
    await load();
  }

  const share = (one: Creation) => (one.total > 0 ? Math.floor((one.done * 100) / one.total) : 0);
</script>

<dialog bind:this={dialog} onkeydown={(event) => event.key === 'Escape' && !event.defaultPrevented && shut()} onclose={shut} aria-labelledby="create-title">
  <h2 id="create-title">Make a torrent</h2>
  <form onsubmit={submit}>
    <span class="label" id="create-from">Of what</span>
    <div class="panel" aria-busy={busy}>
      {#if places.length > 1}
        <div class="places">
          {#each places as place (place)}
            <button type="button" class={['chip', shown?.path.startsWith(place) && 'on']} onclick={() => show(place)}>{place}</button>
          {/each}
        </div>
      {/if}
      {#if shown}
        <p class="where mono" title={shown.path}><bdi dir="ltr">{shown.path}</bdi></p>
        <ul aria-label="What is in {shown.path}">
          {#if shown.parent}
            <li>
              <button type="button" class="entry up" onclick={() => show(shown!.parent!)}><Icon name="up" size={14} /> Up one level</button>
            </li>
          {/if}
          {#each shown.directories as name (name)}
            <li class="pair">
              <button type="button" class="entry" title="Open {name}" onclick={() => show(join(shown!.path, name))}>{name}/</button>
              <button
                type="button"
                class={['pick', path === join(shown.path, name) && 'on']}
                aria-pressed={path === join(shown.path, name)}
                aria-label="Make the torrent of the directory {name}"
                onclick={() => (path = join(shown!.path, name))}>Choose</button
              >
            </li>
          {/each}
          {#each shown.files as file (file.name)}
            <li>
              <button
                type="button"
                class={['entry file', path === join(shown.path, file.name) && 'on']}
                aria-pressed={path === join(shown.path, file.name)}
                onclick={() => (path = join(shown!.path, file.name))}
              >
                <span class="name">{file.name}</span><span class="size">{fmt.bytes(file.size)}</span>
              </button>
            </li>
          {/each}
          {#if !shown.exists}
            <li class="note">This directory is not there yet.</li>
          {:else if shown.directories.length + shown.files.length === 0}
            <li class="note">Nothing in here.</li>
          {/if}
          {#if shown.truncated}<li class="note">Not everything is listed: there is too much in here.</li>{/if}
        </ul>
      {/if}
      {#if browsing}<p class="hint problem" role="alert">{browsing}</p>{/if}
    </div>
    <p class="chosen" aria-live="polite">
      {#if path}Chosen: <span class="mono">{path}</span>{:else}Choose a file, or a directory with <em>Choose</em>.{/if}
    </p>

    <label class="label" for="create-trackers">Trackers</label>
    <textarea
      id="create-trackers"
      rows="3"
      spellcheck="false"
      placeholder="One address on a line; an empty line starts the next tier"
      bind:value={trackers}></textarea>
    <label class="label" for="create-seeds">Web seeds</label>
    <textarea id="create-seeds" rows="2" spellcheck="false" placeholder="http or https addresses, one on a line" bind:value={webSeeds}></textarea>

    <div class="two">
      <div>
        <label class="label" for="create-format">Format</label>
        <select id="create-format" bind:value={format}>
          <option value="v1">Version 1: every client reads it</option>
          <option value="hybrid">Both: version 1 and 2 in one file</option>
          <option value="v2">Version 2 alone: newer clients only</option>
        </select>
      </div>
      <div>
        <label class="label" for="create-piece">Piece length</label>
        <select id="create-piece" bind:value={pieceLength}>
          <option value={0}>By the size of the data</option>
          {#each PIECES as kib (kib)}
            <option value={kib}>{kib >= 1024 ? `${kib / 1024} MiB` : `${kib} KiB`}</option>
          {/each}
        </select>
      </div>
    </div>
    <div class="two">
      <div>
        <label class="label" for="create-comment">Comment</label>
        <input id="create-comment" type="text" maxlength="1000" autocomplete="off" bind:value={comment} />
      </div>
      <div>
        <label class="label" for="create-source">Source tag</label>
        <input id="create-source" type="text" maxlength="100" autocomplete="off" placeholder="Some private trackers ask for one" bind:value={source} />
      </div>
    </div>
    <label class="check" title="Clients then find peers through the trackers alone: no DHT, peer exchange or local discovery">
      <input type="checkbox" bind:checked={secret} /> Private: peers through its trackers only
    </label>
    <label class="check"><input type="checkbox" bind:checked={add} /> Add it here once it is made, to seed the data where it is</label>
    {#if add}
      <label class="label" for="create-label">Label</label>
      <input id="create-label" type="text" maxlength="32" autocomplete="off" list="create-labels" placeholder="None" bind:value={label} />
      <datalist id="create-labels">
        {#each labels as known (known)}<option value={known}></option>{/each}
      </datalist>
    {/if}
    {#if problem}<p class="hint problem" role="alert">{problem}</p>{/if}
    <div class="actions">
      <button type="button" class="btn" onclick={() => shut()}>Close</button>
      <button class="btn primary" disabled={!path || sending}>Make the torrent</button>
    </div>
  </form>

  {#if creations && creations.length > 0}
    <h3>Made since the daemon started</h3>
    <ul class="made" aria-label="Torrents made and in the making">
      {#each [...creations].reverse() as one (one.id)}
        <li>
          <div class="head">
            <span class="name mono" title={one.path}>{nameOf(one.path)}</span>
            <span class={['stage', one.stage]}>
              {STAGES[one.stage]}{one.stage === 'hashing' ? `: ${share(one)} %` : ''}{one.added ? ', added' : ''}
            </span>
          </div>
          {#if one.stage === 'hashing' || one.stage === 'waiting'}
            <progress max="100" value={share(one)} aria-label="How much of {nameOf(one.path)} is read"></progress>
          {/if}
          {#if one.error}<p class="hint problem">{one.error}</p>{/if}
          <div class="row">
            {#if one.stage === 'done'}
              <a class="text-btn" href="/api/v1/creations/{one.id}/file" download="{nameOf(one.path)}.torrent">Download the torrent file</a>
            {/if}
            <span class="spacer"></span>
            <button type="button" class="text-btn" onclick={() => drop(one.id)}>
              {one.stage === 'hashing' || one.stage === 'waiting' ? 'Stop' : 'Forget'}
            </button>
          </div>
        </li>
      {/each}
    </ul>
  {/if}
  <p class="hint">
    The data is read once where it lies, and nothing is written to it. A torrent that was made is kept in the daemon's
    memory until the daemon stops: download its file, or have it added here.
  </p>
</dialog>

<style>
  dialog {
    width: min(40rem, calc(100vw - 2rem));
    max-height: calc(100vh - 2rem);
    padding: 1.5rem;
    border: 1px solid var(--line);
    border-radius: 16px;
    background: var(--bg-raised);
    color: var(--ink);
    box-shadow: 0 30px 80px rgb(0 0 0 / 0.5);
    overflow-y: auto;
  }

  dialog::backdrop {
    background: rgb(5 6 9 / 0.6);
    backdrop-filter: blur(3px);
  }

  h2 {
    margin: 0 0 1.1rem;
    font: 400 1.5rem/1.2 var(--font-display);
    letter-spacing: -0.01em;
  }

  h3 {
    margin: 1.5rem 0 0.6rem;
    color: var(--ink-dim);
    font-size: 12px;
    font-weight: 600;
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }

  form {
    display: grid;
    gap: 0.45rem;
  }

  .label {
    margin-top: 0.6rem;
    display: block;
  }

  form > .label:first-child {
    margin-top: 0;
  }

  textarea,
  input[type='text'],
  select {
    width: 100%;
    padding: 0 0.85rem;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-sunk);
    color: var(--ink);
    font-family: inherit;
    font-size: 12.5px;
  }

  input[type='text'],
  select {
    height: 38px;
  }

  input[type='checkbox'] {
    accent-color: var(--sun);
  }

  textarea {
    padding: 0.6rem 0.85rem;
    font: 12.5px/1.5 var(--font-mono);
    resize: vertical;
    overflow-wrap: anywhere;
  }

  textarea:focus,
  input[type='text']:focus,
  select:focus {
    outline: none;
    border-color: var(--sun);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--sun) 22%, transparent);
  }

  .two {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 0.75rem;
  }

  .two > div {
    display: grid;
    gap: 0.45rem;
    min-width: 0;
  }

  .check {
    display: flex;
    gap: 0.5rem;
    align-items: center;
    margin-top: 0.5rem;
    color: var(--ink-dim);
    font-size: 13px;
  }

  .panel {
    display: grid;
    gap: 0.5rem;
    padding: 0.6rem;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-sunk);
  }

  .places {
    display: flex;
    flex-wrap: wrap;
    gap: 0.35rem;
  }

  .chip {
    padding: 0.2rem 0.55rem;
    border: 1px solid var(--line);
    border-radius: 999px;
    background: none;
    color: var(--ink-dim);
    font: 0.72rem var(--font-mono);
    cursor: pointer;
  }

  .chip.on {
    border-color: var(--sun);
    color: var(--ink);
  }

  .where {
    margin: 0;
    overflow: hidden;
    color: var(--ink-dim);
    font-size: 12px;
    text-overflow: ellipsis;
    white-space: nowrap;
    /* Cut at the start, so that where one is stays in view. */
    direction: rtl;
    text-align: left;
  }

  .panel ul {
    max-height: 13rem;
    margin: 0;
    padding: 0;
    overflow-y: auto;
    list-style: none;
  }

  .pair {
    display: flex;
    gap: 0.5rem;
    align-items: center;
  }

  .entry {
    display: flex;
    flex: 1;
    gap: 0.5rem;
    align-items: center;
    width: 100%;
    min-width: 0;
    padding: 0.35rem 0.5rem;
    border: 0;
    border-radius: 7px;
    background: none;
    color: var(--ink);
    font: inherit;
    font-size: 13px;
    text-align: left;
    cursor: pointer;
  }

  .entry:hover,
  .entry.on {
    background: color-mix(in srgb, var(--sun) 14%, transparent);
  }

  .entry.up {
    color: var(--ink-dim);
  }

  .entry .name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .entry .size {
    flex: none;
    color: var(--ink-faint);
    font-size: 12px;
  }

  .pick {
    flex: none;
    padding: 0.2rem 0.6rem;
    border: 1px solid var(--line);
    border-radius: 7px;
    background: none;
    color: var(--ink-dim);
    font: inherit;
    font-size: 12px;
    cursor: pointer;
  }

  .pick:hover,
  .pick.on {
    border-color: var(--sun);
    color: var(--ink);
  }

  .note {
    padding: 0.35rem 0.5rem;
    color: var(--ink-faint);
    font-size: 12.5px;
  }

  .chosen {
    margin: 0;
    color: var(--ink-dim);
    font-size: 12.5px;
    overflow-wrap: anywhere;
  }

  .actions {
    display: flex;
    gap: 0.6rem;
    justify-content: flex-end;
    margin-top: 1rem;
  }

  .made {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 0.5rem;
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .made li {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 0.35rem;
    padding: 0.6rem 0.75rem;
    border: 1px solid var(--line-soft);
    border-radius: 10px;
    background: var(--bg-sunk);
  }

  .head,
  .row {
    display: flex;
    gap: 0.75rem;
    align-items: baseline;
  }

  .head .name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    font-size: 12.5px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .stage {
    flex: none;
    color: var(--ink-dim);
    font-size: 12.5px;
  }

  .stage.failed {
    color: var(--err);
  }

  progress {
    width: 100%;
    height: 6px;
    accent-color: var(--sun);
  }

  .spacer {
    flex: 1;
  }

  .text-btn {
    padding: 0;
    border: 0;
    background: none;
    color: var(--sun);
    font: inherit;
    font-size: 12px;
    text-decoration: none;
    cursor: pointer;
  }

  .text-btn:hover {
    color: var(--sun-hot);
  }

  .hint {
    margin: 1.1rem 0 0;
    color: var(--ink-faint);
    font-size: 12.5px;
  }

  .hint.problem {
    margin: 0;
    color: var(--err);
  }

  @media (max-width: 560px) {
    .two {
      grid-template-columns: 1fr;
    }
  }
</style>
