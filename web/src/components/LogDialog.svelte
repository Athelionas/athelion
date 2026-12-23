<script lang="ts">
  import { shutter } from '../lib/shut';
  // The last lines of the daemon's log, newest first. The journal on the
  // host stays the log of record; this is what the daemon kept in memory.
  import { api, type LogLine } from '../lib/api';

  let { onclose }: { onclose: () => void } = $props();

  let dialog: HTMLDialogElement;
  let lines = $state<LogLine[] | null>(null);
  let problem = $state('');
  // Only warnings and errors, for the question "what went wrong".
  let onlyProblems = $state(false);

  $effect(() => dialog.showModal());
  const shut = shutter(() => dialog, () => onclose());
  $effect(() => {
    const load = () =>
      api
        .log()
        .then((loaded) => ([lines, problem] = [loaded.reverse(), '']))
        .catch(() => (problem = 'The log could not be loaded.'));
    load();
    const timer = setInterval(load, 5000);
    return () => clearInterval(timer);
  });

  const shown = $derived((lines ?? []).filter((line) => !onlyProblems || line.level !== 'info'));
  const when = (at: number) => new Date(at * 1000).toLocaleString(undefined, { dateStyle: 'short', timeStyle: 'medium' });
  const LEVELS = { error: 'Error', warning: 'Warning', info: 'Note' };
</script>

<!-- Escape closes a dialog by itself in most browsers; said here too, for those where it does not. -->
<dialog bind:this={dialog} onkeydown={(event) => event.key === 'Escape' && !event.defaultPrevented && shut()} onclose={shut} aria-labelledby="log-title">
  <h2 id="log-title">Log</h2>
  <label class="only"><input type="checkbox" bind:checked={onlyProblems} /> Warnings and errors only</label>
  {#if lines}
    {#if shown.length > 0}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <ol class="lines" tabindex="0" aria-label="Lines of the log, newest first">
        {#each shown as line, index (index)}
          <li class={line.level}>
            <span class="mono when">{when(line.at)}</span>
            <span class="level">{LEVELS[line.level]}</span>
            <span class="text">{line.text}</span>
          </li>
        {/each}
      </ol>
    {:else}
      <p class="hint">{onlyProblems ? 'No warnings or errors since the daemon started.' : 'Nothing has been logged yet.'}</p>
    {/if}
    <p class="hint">
      The last lines since the daemon started, newest first; they name peers by address. They are kept in its memory
      only. The complete log is the journal on the host.
    </p>
  {:else}
    <p class="hint">{problem || 'Loading…'}</p>
  {/if}
  <div class="actions">
    <!-- svelte-ignore a11y_autofocus -->
    <button class="btn" autofocus onclick={() => shut()}>Close</button>
  </div>
</dialog>

<style>
  dialog {
    width: min(52rem, calc(100vw - 2rem));
    padding: 1.5rem;
    border: 1px solid var(--line);
    border-radius: 16px;
    background: var(--bg-raised);
    color: var(--ink);
    box-shadow: 0 30px 80px rgb(0 0 0 / 0.5);
  }

  dialog::backdrop {
    background: rgb(5 6 9 / 0.6);
    backdrop-filter: blur(3px);
  }

  h2 {
    margin: 0 0 0.75rem;
    font: 400 1.5rem/1.2 var(--font-display);
    letter-spacing: -0.01em;
  }

  .only {
    display: inline-flex;
    gap: 0.45rem;
    align-items: center;
    margin-bottom: 0.75rem;
    color: var(--ink-dim);
    font-size: 13px;
  }

  .lines {
    max-height: min(26rem, 55vh);
    margin: 0;
    padding: 0;
    overflow-y: auto;
    border: 1px solid var(--line-soft);
    border-radius: 10px;
    background: var(--bg-sunk);
    list-style: none;
  }

  li {
    display: grid;
    grid-template-columns: 10.5rem 4.5rem 1fr;
    gap: 0.75rem;
    padding: 0.4rem 0.75rem;
    border-bottom: 1px solid var(--line-soft);
    font-size: 12.5px;
  }

  li:last-child {
    border-bottom: 0;
  }

  .when {
    color: var(--ink-faint);
  }

  .level {
    color: var(--ink-dim);
  }

  /* The level is said in words; the colour only repeats it. */
  li.warning .level {
    color: var(--sun);
  }

  li.error .level {
    color: var(--err);
  }

  .text {
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .hint {
    margin: 0.9rem 0 0;
    color: var(--ink-dim);
    font-size: 12.5px;
  }

  .actions {
    display: flex;
    justify-content: flex-end;
    margin-top: 1.25rem;
  }

  @media (max-width: 640px) {
    li {
      grid-template-columns: 1fr auto;
    }

    .text {
      grid-column: 1 / -1;
    }
  }
</style>
