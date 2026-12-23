<script lang="ts">
  import { fly } from 'svelte/transition';

  import { app } from '../lib/state.svelte';
</script>

<div class="toasts" aria-live="polite">
  {#each app.toasts as toast (toast.id)}
    <div class="toast {toast.kind}" role={toast.kind === 'error' ? 'alert' : 'status'} transition:fly={{ y: 12, duration: 220 }}>
      {toast.text}
    </div>
  {/each}
</div>

<style>
  .toasts {
    position: fixed;
    left: 50%;
    bottom: 1.5rem;
    z-index: 50;
    display: grid;
    gap: 0.5rem;
    justify-items: center;
    transform: translateX(-50%);
    pointer-events: none;
  }

  .toast {
    max-width: min(32rem, 90vw);
    padding: 0.6rem 1rem;
    border: 1px solid var(--line);
    border-left: 3px solid var(--seed);
    border-radius: 8px;
    background: var(--bg-raised);
    box-shadow: 0 12px 32px rgb(0 0 0 / 0.35);
  }

  .toast.error {
    border-left-color: var(--err);
  }
</style>
