<script lang="ts">
  import type { TorrentState } from '../lib/api';

  // The brand mark doubles as the progress indicator: the halo fills with
  // progress and the central disc brightens once the torrent is complete.
  let {
    progress,
    state,
    size = 34,
    dogs = false,
  }: { progress: number; state: TorrentState; size?: number; dogs?: boolean } = $props();

  const RADIUS = 42;
  const LENGTH = 2 * Math.PI * RADIUS;
  const shown = $derived(state === 'seeding' ? 1 : Math.max(0, Math.min(progress, 1)));
</script>

<svg class="halo {state}" width={size} height={size} viewBox="0 0 100 100" aria-hidden="true">
  <circle class="track" cx="50" cy="50" r={RADIUS} />
  <circle
    class="arc"
    cx="50"
    cy="50"
    r={RADIUS}
    stroke-dasharray="{LENGTH * shown} {LENGTH}"
    transform="rotate(-90 50 50)"
  />
  <circle class="disc" cx="50" cy="50" r={11 + 9 * shown} />
  {#if dogs}
    <circle class="dog" cx={50 - RADIUS} cy="50" r="5" />
    <circle class="dog" cx={50 + RADIUS} cy="50" r="5" />
  {/if}
</svg>

<style>
  .halo {
    --tone: var(--sun);
    flex: none;
    overflow: visible;
  }

  .seeding {
    --tone: var(--seed);
  }

  .paused {
    --tone: var(--ink-faint);
  }

  .error {
    --tone: var(--err);
  }

  .metadata,
  .checking {
    --tone: var(--check);
  }

  .track {
    fill: none;
    stroke: color-mix(in srgb, var(--tone) 22%, transparent);
    stroke-width: 7;
  }

  .arc {
    fill: none;
    stroke: var(--tone);
    stroke-width: 7;
    stroke-linecap: round;
    transition: stroke-dasharray 0.9s var(--ease);
  }

  .disc {
    fill: var(--tone);
    opacity: 0.85;
    transition: r 0.9s var(--ease);
  }

  .downloading .disc {
    animation: breathe 2.4s ease-in-out infinite;
  }

  .seeding .disc {
    opacity: 1;
    filter: drop-shadow(0 0 6px color-mix(in srgb, var(--tone) 70%, transparent));
  }

  .checking .track {
    stroke-dasharray: 9 9;
    transform-origin: 50px 50px;
    animation: spin 6s linear infinite;
  }

  .dog {
    fill: var(--sun-hot);
  }

  @keyframes breathe {
    50% {
      opacity: 0.45;
    }
  }

  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
</style>
