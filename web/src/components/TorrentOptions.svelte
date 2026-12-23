<script lang="ts">
  import { api, type TorrentOptions } from '../lib/api';
  import { run } from '../lib/state.svelte';

  let { id, options, onsaved }: { id: string; options: TorrentOptions; onsaved: () => void } = $props();

  const KIB = 1024;
  type Seeding = 'general' | 'own' | 'none';

  // Limits are entered in KiB/s, the ratio as a number and the time in
  // hours; an empty field means none.
  let sequential = $state(false);
  let edgesFirst = $state(false);
  let down = $state<number | null>(null);
  let up = $state<number | null>(null);
  let seeding = $state<Seeding>('general');
  let ratio = $state<number | null>(null);
  let hours = $state<number | null>(null);
  let problem = $state('');
  // What the fields were filled from, so that a save by someone else shows
  // up but typing is not overwritten by every refresh.
  let shown = '';

  $effect(() => {
    const key = `${id} ${JSON.stringify(options)}`;
    if (key === shown) return;
    shown = key;
    sequential = options.sequential;
    edgesFirst = options.edges_first;
    down = options.limit_down ? Math.max(1, Math.round(options.limit_down / KIB)) : null;
    up = options.limit_up ? Math.max(1, Math.round(options.limit_up / KIB)) : null;
    const [percent, minutes] = [options.seed_ratio_percent, options.seed_minutes];
    seeding = percent === null && minutes === null ? 'general' : !percent && !minutes ? 'none' : 'own';
    ratio = percent ? percent / 100 : null;
    hours = minutes ? Math.round((minutes / 60) * 100) / 100 : null;
    problem = '';
  });

  const rate = (value: number | null) => value === null || (Number.isInteger(value) && value >= 0 && value <= 4_000_000);
  const amount = (value: number | null, most: number) => value === null || (value >= 0 && value <= most);

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (!rate(down) || !rate(up)) {
      problem = 'A limit is a whole number of KiB/s up to 4000000, or empty for none.';
      return;
    }
    if (seeding === 'own' && (!amount(ratio, 10000) || !amount(hours, 87840))) {
      problem = 'The ratio is a number up to 10000 and the hours up to 87840, or empty for none.';
      return;
    }
    if (seeding === 'own' && !ratio && !hours) {
      problem = 'Enter a ratio or a number of hours, or choose another way of seeding.';
      return;
    }
    problem = '';
    const own = seeding === 'own';
    const next: TorrentOptions = {
      sequential,
      edges_first: edgesFirst,
      limit_down: (down ?? 0) * KIB,
      limit_up: (up ?? 0) * KIB,
      // Without a limit of its own a torrent follows the general one; zero lifts it.
      seed_ratio_percent: seeding === 'general' ? null : own ? Math.round((ratio ?? 0) * 100) : 0,
      seed_minutes: seeding === 'general' ? null : own ? Math.round((hours ?? 0) * 60) : 0,
    };
    await run(() => api.setOptions(id, next), 'Saved the options of this torrent');
    onsaved();
  }
</script>

<form onsubmit={save}>
  <label class="check">
    <input type="checkbox" bind:checked={sequential} />
    <span>Download in order <small>to play it while it downloads</small></span>
  </label>
  <label class="check">
    <input type="checkbox" bind:checked={edgesFirst} />
    <span>First and last piece of each file first <small>so that a player can tell what it is</small></span>
  </label>

  <div class="fields">
    <label>
      <span>Download limit</span>
      <span class="field">
        <input type="number" min="0" step="1" inputmode="numeric" placeholder="None" bind:value={down} />
        <span class="mono">KiB/s</span>
      </span>
    </label>
    <label>
      <span>Upload limit</span>
      <span class="field">
        <input type="number" min="0" step="1" inputmode="numeric" placeholder="None" bind:value={up} />
        <span class="mono">KiB/s</span>
      </span>
    </label>
  </div>

  <label>
    <span>Seeding</span>
    <span class="field">
      <select bind:value={seeding}>
        <option value="general">Stop at the general limits</option>
        <option value="own">Stop at limits of its own</option>
        <option value="none">Seed without limit</option>
      </select>
    </span>
  </label>
  {#if seeding === 'own'}
    <div class="fields">
      <label>
        <span>Stop at ratio</span>
        <span class="field">
          <input type="number" min="0" step="0.01" inputmode="decimal" placeholder="None" bind:value={ratio} />
        </span>
      </label>
      <label>
        <span>Stop after</span>
        <span class="field">
          <input type="number" min="0" step="0.01" inputmode="decimal" placeholder="None" bind:value={hours} />
          <span class="mono">hours</span>
        </span>
      </label>
    </div>
  {/if}

  {#if problem}<p class="problem">{problem}</p>{/if}
  <div class="end"><button class="btn">Save</button></div>
</form>

<style>
  form {
    display: grid;
    gap: 0.8rem;
  }

  .fields {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0.8rem;
  }

  label {
    display: grid;
    gap: 0.3rem;
    color: var(--ink-dim);
    font-size: 12px;
  }

  .check {
    display: flex;
    align-items: center;
    gap: 0.6rem;
    color: var(--ink);
    font-size: 13.5px;
    cursor: pointer;
  }

  .check input {
    flex: none;
    width: 16px;
    height: 16px;
    accent-color: var(--sun);
  }

  small {
    color: var(--ink-faint);
    font-size: 12px;
  }

  .field {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0 0.75rem;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--bg-sunk);
    color: var(--ink-faint);
  }

  .field:focus-within {
    border-color: var(--sun);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--sun) 22%, transparent);
  }

  .field input,
  select {
    flex: 1;
    width: 0;
    min-width: 0;
    height: 34px;
    padding: 0;
    border: 0;
    outline: none;
    background: none;
    color: var(--ink);
    font: inherit;
    font-size: 13.5px;
  }

  .field input {
    font-family: var(--font-mono);
    appearance: textfield;
  }

  .field input::-webkit-inner-spin-button,
  .field input::-webkit-outer-spin-button {
    appearance: none;
  }

  select option {
    background: var(--bg-raised);
    color: var(--ink);
  }

  .problem {
    margin: 0;
    color: var(--err);
    font-size: 12.5px;
  }

  .end {
    display: flex;
    justify-content: flex-end;
  }
</style>
