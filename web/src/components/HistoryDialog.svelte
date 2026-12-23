<script lang="ts">
  import { shutter } from '../lib/shut';
  // The transfer rates of all torrents together over the last minutes and
  // the last day, and what was transferred since the count began.
  import { api, type History } from '../lib/api';
  import * as fmt from '../lib/format';
  import RateChart from './RateChart.svelte';

  let { onclose }: { onclose: () => void } = $props();

  let dialog: HTMLDialogElement;
  let history = $state<History | null>(null);
  let span = $state<'recent' | 'day'>('recent');
  let problem = $state('');

  $effect(() => dialog.showModal());
  const shut = shutter(() => dialog, () => onclose());
  $effect(() => {
    const load = () =>
      api
        .history()
        .then((loaded) => ([history, problem] = [loaded, '']))
        .catch(() => (problem = 'The history could not be loaded.'));
    load();
    // What is shown stays while the next reading is fetched.
    const timer = setInterval(load, 2000);
    return () => clearInterval(timer);
  });

  const ratio = $derived(history && history.total_downloaded > 0 ? (history.total_uploaded / history.total_downloaded).toFixed(2) : '—');
  const since = $derived(history ? new Date(history.totals_since * 1000).toLocaleDateString(undefined, { dateStyle: 'medium' }) : '');
</script>

<!-- Escape closes a dialog by itself in most browsers; said here too, for those where it does not. -->
<dialog bind:this={dialog} onkeydown={(event) => event.key === 'Escape' && !event.defaultPrevented && shut()} onclose={shut} aria-labelledby="history-title">
  <h2 id="history-title">Transfers</h2>
  <div class="spans" role="group" aria-label="The time shown">
    <button class="span" aria-pressed={span === 'recent'} onclick={() => (span = 'recent')}>Last 5 minutes</button>
    <button class="span" aria-pressed={span === 'day'} onclick={() => (span = 'day')}>Last 24 hours</button>
  </div>
  {#if history}
    <RateChart
      series={history[span]}
      height={190}
      label={span === 'recent' ? 'Download and upload rate over the last five minutes' : 'Download and upload rate over the last day'}
    />
    <dl class="totals">
      <div><dt>Downloaded</dt><dd class="mono">{fmt.bytes(history.total_downloaded)}</dd></div>
      <div><dt>Uploaded</dt><dd class="mono">{fmt.bytes(history.total_uploaded)}</dd></div>
      <div><dt>Ratio</dt><dd class="mono">{ratio}</dd></div>
    </dl>
    <p class="hint">
      Totals count from {since}. The rates are kept in the daemon's memory, so they begin anew when it starts; each
      reading of the last day is the average of a minute.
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
    width: min(40rem, calc(100vw - 2rem));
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
    margin: 0 0 1rem;
    font: 400 1.5rem/1.2 var(--font-display);
    letter-spacing: -0.01em;
  }

  .spans {
    display: flex;
    gap: 4px;
    margin-bottom: 1rem;
  }

  .span {
    height: 30px;
    padding: 0 0.8rem;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: transparent;
    color: var(--ink-dim);
    font-size: 12.5px;
    cursor: pointer;
  }

  .span[aria-pressed='true'] {
    border-color: color-mix(in srgb, var(--sun) 60%, transparent);
    background: color-mix(in srgb, var(--sun) 16%, transparent);
    color: var(--ink);
  }

  .totals {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    gap: 0.75rem;
    margin: 1.25rem 0 0;
  }

  .totals div {
    padding: 0.7rem 0.9rem;
    border: 1px solid var(--line-soft);
    border-radius: 10px;
  }

  dt {
    color: var(--ink-faint);
    font-size: 11px;
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }

  dd {
    margin: 0.2rem 0 0;
    font-size: 1.15rem;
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
</style>
