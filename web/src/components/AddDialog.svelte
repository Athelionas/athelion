<script lang="ts">
  import { shutter } from '../lib/shut';
  import DirPicker from './DirPicker.svelte';
  import { api, type Inspected, type Locations } from '../lib/api';
  import * as fmt from '../lib/format';
  import Icon from './Icon.svelte';

  let {
    files: initialFiles,
    link: initialLink,
    labels,
    onadd,
    onclose,
  }: {
    /** Files dropped on the page, and a link pasted there, to start with. */
    files: File[];
    link: string;
    /** The labels in use, offered when one is typed. */
    labels: string[];
    onadd: (what: { files: File[]; uri: string; dir: string; label: string; paused: boolean; unwanted: number[] }) => void;
    onclose: () => void;
  } = $props();

  let dialog: HTMLDialogElement;
  let picker: HTMLInputElement;
  // svelte-ignore state_referenced_locally
  let files = $state<File[]>(initialFiles);
  // svelte-ignore state_referenced_locally
  let link = $state(initialLink);
  // Empty means the default directory.
  let dir = $state('');
  let label = $state('');
  let paused = $state(false);
  let locations = $state<Locations | null>(null);
  const valid = $derived(/^magnet:\?/i.test(link.trim()));

  // The files of the torrent, shown to choose from when one torrent file
  // is being added; `skipped` holds the numbers of those not wanted.
  let inside = $state<Inspected | null>(null);
  let skipped = $state<number[]>([]);
  const only = $derived(files.length === 1 ? files[0] : null);
  $effect(() => {
    const file = only;
    inside = null;
    skipped = [];
    if (!file) return;
    api
      .inspect(file)
      .then((loaded) => {
        if (file === only) inside = loaded;
      })
      .catch(() => {});
  });
  const wantedSize = $derived(inside ? inside.files.filter((file) => !skipped.includes(file.index)).reduce((sum, file) => sum + file.size, 0) : 0);

  const chosen = $derived(!inside || inside.files.length === 0 || skipped.length < inside.files.length);
  const ready = $derived((files.length > 0 || valid) && (!link.trim() || valid) && chosen);

  function toggleFile(index: number) {
    skipped = skipped.includes(index) ? skipped.filter((other) => other !== index) : [...skipped, index];
  }

  $effect(() => dialog.showModal());
  const shut = shutter(() => dialog, () => onclose());
  $effect(() => {
    api
      .locations()
      .then((loaded) => (locations = loaded))
      .catch(() => {});
  });

  function pick() {
    const known = new Set(files.map((file) => `${file.name}/${file.size}`));
    files = [...files, ...[...(picker.files ?? [])].filter((file) => !known.has(`${file.name}/${file.size}`))];
    picker.value = '';
  }

  function submit(event: SubmitEvent) {
    event.preventDefault();
    if (ready) onadd({ files, uri: valid ? link.trim() : '', dir: dir.trim(), label: label.trim(), paused, unwanted: inside ? skipped : [] });
  }
</script>

<!-- Escape closes a dialog by itself in most browsers; said here too, for those where it does not. -->
<dialog bind:this={dialog} onkeydown={(event) => event.key === 'Escape' && !event.defaultPrevented && shut()} onclose={shut} aria-labelledby="add-title">
  <h2 id="add-title">Add a torrent</h2>
  <form onsubmit={submit}>
    <span class="label">Torrent files</span>
    {#if files.length > 0}
      <ul class="files">
        {#each files as file, index (index)}
          <li>
            <span>{file.name}</span>
            <button
              type="button"
              class="icon-btn"
              aria-label="Do not add {file.name}"
              onclick={() => (files = files.filter((_, at) => at !== index))}
            >
              <Icon name="close" size={14} />
            </button>
          </li>
        {/each}
      </ul>
    {/if}
    {#if inside && inside.present}
      <p class="hint problem">This torrent is in the list already.</p>
    {:else if inside && inside.files.length > 1}
      <div class="inside">
        <div class="inside-head">
          <span class="label">Files to download</span>
          <span class="mono count">{inside.files.length - skipped.length} of {inside.files.length} · {fmt.bytes(wantedSize)}</span>
          <button type="button" class="text-btn" onclick={() => (skipped = [])}>All</button>
          <button type="button" class="text-btn" onclick={() => (skipped = inside ? inside.files.map((file) => file.index) : [])}>None</button>
        </div>
        <ul class="inside-files">
          {#each inside.files as file (file.index)}
            <li>
              <label>
                <input type="checkbox" checked={!skipped.includes(file.index)} onchange={() => toggleFile(file.index)} />
                <span class="mono path" title={file.path}>{file.path}</span>
                <span class="mono size">{fmt.bytes(file.size)}</span>
              </label>
            </li>
          {/each}
        </ul>
        {#if !chosen}<p class="hint problem">Choose at least one file.</p>{/if}
      </div>
    {:else if inside}
      <p class="hint">{inside.name} · {fmt.bytes(inside.size)}</p>
    {/if}
    <div>
      <button type="button" class="btn" onclick={() => picker.click()}>
        <Icon name="plus" />{files.length > 0 ? 'Choose more' : 'Choose .torrent files'}
      </button>
      <input bind:this={picker} type="file" accept=".torrent,application/x-bittorrent" multiple hidden onchange={pick} />
    </div>
    <label class="label" for="magnet">Magnet link</label>
    <!-- svelte-ignore a11y_autofocus -->
    <textarea id="magnet" rows="3" autofocus spellcheck="false" placeholder="magnet:?xt=urn:btih:…" bind:value={link}
    ></textarea>
    {#if link.trim() && !valid}<p class="hint problem">A magnet link starts with <code>magnet:?</code></p>{/if}
    <label class="label" for="save-to">Save to</label>
    <input
      id="save-to"
      class="mono"
      type="text"
      spellcheck="false"
      autocomplete="off"
      list="save-to-places"
      placeholder={locations?.default ?? 'The default directory'}
      bind:value={dir}
    />
    <datalist id="save-to-places">
      {#each locations ? [locations.default, ...locations.allowed] : [] as place (place)}
        <option value={place}></option>
      {/each}
    </datalist>
    <DirPicker bind:value={dir} places={locations ? [locations.default, ...locations.allowed] : []} />
    <label class="label" for="add-label">Label</label>
    <input id="add-label" type="text" maxlength="32" autocomplete="off" list="add-labels" placeholder="None" bind:value={label} />
    <datalist id="add-labels">
      {#each labels as known (known)}<option value={known}></option>{/each}
    </datalist>
    <div class="actions">
      <label class="paused" title="Nothing is downloaded until the torrent is resumed, so its files can be chosen first">
        <input type="checkbox" bind:checked={paused} />
        Start paused
      </label>
      <span class="spacer"></span>
      <button type="button" class="btn" onclick={() => shut()}>Cancel</button>
      <button class="btn primary" disabled={!ready}>
        {files.length + (valid ? 1 : 0) > 1 ? `Add ${files.length + (valid ? 1 : 0)} torrents` : 'Add'}
      </button>
    </div>
  </form>
  <p class="hint">
    Files dropped anywhere on the page and a magnet link pasted there open this dialog. Another directory must lie
    {locations && locations.allowed.length > 0 ? 'in one of the listed places' : 'inside the default one'}.
  </p>
</dialog>

<style>
  dialog {
    width: min(34rem, calc(100vw - 2rem));
    padding: 1.5rem;
    border: 1px solid var(--line);
    border-radius: 16px;
    background: var(--bg-raised);
    color: var(--ink);
    box-shadow: 0 30px 80px rgb(0 0 0 / 0.5);
    animation: pop 0.22s var(--ease);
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

  form {
    display: grid;
    gap: 0.45rem;
  }

  textarea {
    width: 100%;
    padding: 0.7rem 0.85rem;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-sunk);
    color: var(--ink);
    font: 12.5px/1.5 var(--font-mono);
    resize: vertical;
    overflow-wrap: anywhere;
  }

  input[type='checkbox'] {
    flex: none;
    width: 14px;
    height: 14px;
    margin: 0;
    accent-color: var(--sun);
    cursor: pointer;
  }

  input:not([type='checkbox']) {
    width: 100%;
    height: 38px;
    margin-bottom: 0.3rem;
    padding: 0 0.85rem;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-sunk);
    color: var(--ink);
    font-size: 12.5px;
  }

  label:not(:first-child) {
    margin-top: 0.6rem;
  }

  input:not([type='checkbox']):focus,
  textarea:focus {
    outline: none;
    border-color: var(--sun);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--sun) 22%, transparent);
  }

  .files {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 2px;
    max-height: 9rem;
    margin: 0 0 0.4rem;
    padding: 0;
    overflow-y: auto;
    list-style: none;
  }

  .files li {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding-left: 0.85rem;
    border-radius: 8px;
    background: color-mix(in srgb, var(--ink) 5%, transparent);
    font-size: 13px;
  }

  .files span {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
    margin-top: 0.75rem;
  }

  .inside {
    display: grid;
    gap: 6px;
    min-width: 0;
  }

  .inside-head {
    display: flex;
    align-items: baseline;
    gap: 10px;
  }

  .inside-head .count {
    margin-right: auto;
    color: var(--ink-dim);
    font-size: 12px;
  }

  .text-btn {
    padding: 0;
    border: 0;
    background: none;
    color: var(--sun);
    font: inherit;
    font-size: 12px;
    cursor: pointer;
  }

  .text-btn:hover {
    color: var(--sun-hot);
  }

  .inside-files {
    margin: 0;
    padding: 4px 0;
    list-style: none;
    max-height: 200px;
    overflow-y: auto;
    border: 1px solid var(--line);
    border-radius: 6px;
  }

  .inside-files label {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 3px 10px;
    font-size: 12px;
    cursor: pointer;
  }

  .inside-files label:hover {
    background: var(--bg-sunk);
  }

  .inside-files .path {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    direction: rtl;
    text-align: left;
  }

  .inside-files .size {
    color: var(--ink-dim);
  }

  .actions .paused {
    display: flex;
    gap: 0.5rem;
    align-items: center;
    margin: 0;
    color: var(--ink-dim);
    font-size: 13px;
    white-space: nowrap;
    cursor: pointer;
  }

  .actions .paused input {
    flex: none;
    width: 14px;
    height: 14px;
    margin: 0;
    padding: 0;
    accent-color: var(--sun);
    cursor: pointer;
  }

  .actions .paused input:focus {
    box-shadow: none;
    outline: 2px solid var(--sun);
    outline-offset: 2px;
  }

  .spacer {
    flex: 1;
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

  @keyframes pop {
    from {
      opacity: 0;
      transform: translateY(8px) scale(0.98);
    }
  }
</style>
