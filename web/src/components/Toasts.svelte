<script lang="ts">
  import { fly } from 'svelte/transition';

  import { app } from '../lib/state.svelte';

  // A modal dialog lies above everything outside it and makes the rest
  // of the page inert: a word said while one is open must be said
  // inside it, or nobody sees or hears it. The toasts therefore live in
  // the dialog opened last, and in the page when there is none.
  let node: HTMLDivElement;

  function settle() {
    const dialogs = [...document.querySelectorAll<HTMLDialogElement>('dialog[open]')].filter((dialog) => dialog.matches(':modal'));
    const home = dialogs.at(-1) ?? document.body;
    if (node.parentElement !== home) home.append(node);
  }

  $effect(() => {
    void app.toasts.length;
    settle();
  });

  $effect(() => {
    // Dialogs open and go while a toast is shown; one that goes takes
    // what is inside it out of the page.
    const watcher = new MutationObserver(() => {
      if (!node.isConnected || app.toasts.length > 0) settle();
    });
    watcher.observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['open'] });
    return () => watcher.disconnect();
  });
</script>

<div class="toasts" aria-live="polite" bind:this={node}>
  {#each app.toasts as toast (toast.id)}
    <div class="toast {toast.kind}" role={toast.kind === 'error' ? 'alert' : 'status'} transition:fly={{ y: 12, duration: 220 }}>
      {toast.text}
    </div>
  {/each}
</div>

<style>
  .toasts {
    position: fixed;
    left: 0;
    right: 0;
    bottom: 1.5rem;
    z-index: 50;
    display: grid;
    gap: 0.5rem;
    justify-items: center;
    padding: 0 1rem;
    pointer-events: none;
  }

  .toast {
    pointer-events: auto;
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
