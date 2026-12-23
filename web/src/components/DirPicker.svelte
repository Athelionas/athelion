<script lang="ts">
  import { api, ApiError, type Directory } from '../lib/api';
  import Icon from './Icon.svelte';

  // A browser for the directories the daemon may save to. `value` is the
  // text field's directory; choosing one here writes it there.
  let { value = $bindable(''), places = [] }: { value: string; places: string[] } = $props();

  let open = $state(false);
  let shown = $state<Directory | null>(null);
  let problem = $state('');
  let busy = $state(false);

  async function show(path: string | undefined) {
    busy = true;
    problem = '';
    try {
      shown = await api.directories(path);
    } catch (error) {
      problem = error instanceof ApiError ? error.message : 'The server could not be reached.';
    } finally {
      busy = false;
    }
  }

  function toggle() {
    open = !open;
    // Starts where the field points, if that is a place the daemon knows.
    if (open) void start();
  }

  async function start() {
    shown = null;
    await show(value.trim() || undefined);
    if (!shown) await show(undefined);
  }

  function choose() {
    if (shown) value = shown.path;
    open = false;
  }

  const join = (dir: string, name: string) => (dir.endsWith('/') ? dir + name : `${dir}/${name}`);
</script>

<div class="picker">
  <button type="button" class="text-btn" aria-expanded={open} onclick={toggle}>{open ? 'Close the browser' : 'Browse…'}</button>
  {#if open}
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
        <ul aria-label="Directories in {shown.path}">
          {#if shown.parent}
            <li>
              <button type="button" class="entry up" onclick={() => show(shown!.parent!)}><Icon name="up" size={14} /> Up one level</button>
            </li>
          {/if}
          {#each shown.directories as name (name)}
            <li><button type="button" class="entry" onclick={() => show(join(shown!.path, name))}>{name}</button></li>
          {/each}
          {#if !shown.exists}
            <li class="note">Not there yet; it is made when something is saved to it.</li>
          {:else if shown.directories.length === 0}
            <li class="note">No directories in here.</li>
          {/if}
          {#if shown.truncated}<li class="note">Only the first {shown.directories.length} are listed.</li>{/if}
        </ul>
        <div class="actions">
          <button type="button" class="btn" onclick={choose}>Use this directory</button>
        </div>
      {/if}
      {#if problem}<p class="hint problem" role="alert">{problem}</p>{/if}
    </div>
  {/if}
</div>

<style>
  .picker {
    display: grid;
    gap: 0.4rem;
    justify-items: start;
  }

  /* (Drawn here: the styles of the form around it do not reach in.) */
  .text-btn {
    padding: 0;
    border: 0;
    background: none;
    color: var(--sun);
    font: inherit;
    font-size: 12.5px;
    font-weight: 600;
    cursor: pointer;
  }

  .text-btn:hover,
  .text-btn:focus-visible {
    text-decoration: underline;
  }

  .panel {
    width: 100%;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-sunk);
    padding: 0.6rem;
    display: grid;
    gap: 0.5rem;
  }

  .places {
    display: flex;
    flex-wrap: wrap;
    gap: 0.35rem;
  }

  .chip {
    font: inherit;
    font-family: var(--font-mono);
    font-size: 0.72rem;
    color: var(--ink-dim);
    background: none;
    border: 1px solid var(--line);
    border-radius: 999px;
    padding: 0.15rem 0.6rem;
    cursor: pointer;
  }

  .chip.on {
    color: var(--sun);
    border-color: var(--sun);
  }

  .where {
    margin: 0;
    font-size: 0.78rem;
    color: var(--ink);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    direction: rtl;
    text-align: left;
  }

  ul {
    list-style: none;
    margin: 0;
    padding: 0;
    max-height: 11.5rem;
    overflow-y: auto;
    border-top: 1px solid var(--line-soft);
    border-bottom: 1px solid var(--line-soft);
  }

  .entry {
    display: flex;
    align-items: center;
    gap: 0.4rem;
    width: 100%;
    font: inherit;
    font-size: 0.88rem;
    text-align: left;
    color: var(--ink);
    background: none;
    border: 0;
    border-radius: 6px;
    padding: 0.32rem 0.5rem;
    cursor: pointer;
  }

  .entry:hover,
  .entry:focus-visible {
    background: var(--bg-raised);
    color: var(--sun);
  }

  .entry.up {
    color: var(--ink-dim);
  }

  /* (The dialogs' own styles do not reach in here.) */
  .problem {
    margin: 0;
    font-size: 0.8rem;
    color: var(--err);
  }

  .note {
    padding: 0.4rem 0.5rem;
    font-size: 0.8rem;
    color: var(--ink-dim);
  }

  .actions {
    display: flex;
    justify-content: flex-end;
  }

  @media (any-pointer: coarse) {
    .entry {
      padding: 0.65rem 0.5rem;
    }
    .chip {
      padding: 0.45rem 0.8rem;
    }
  }
</style>
