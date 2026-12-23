<script lang="ts">
  import { shutter } from '../lib/shut';
  import type { Torrent } from '../lib/api';

  let {
    torrents,
    onconfirm,
    oncancel,
  }: { torrents: Torrent[]; onconfirm: (deleteData: boolean) => void; oncancel: () => void } = $props();

  const SHOWN = 5;

  let dialog: HTMLDialogElement;
  let deleteData = $state(false);

  $effect(() => dialog.showModal());
  const shut = shutter(() => dialog, () => oncancel());
</script>

<!-- Escape closes a dialog by itself in most browsers; said here too, for those where it does not. -->
<dialog bind:this={dialog} onkeydown={(event) => event.key === 'Escape' && !event.defaultPrevented && shut()} onclose={shut} aria-labelledby="remove-title">
  <h2 id="remove-title">{torrents.length === 1 ? 'Remove this torrent?' : `Remove ${torrents.length} torrents?`}</h2>
  {#each torrents.slice(0, SHOWN) as torrent (torrent.id)}
    <p class="name">{torrent.name}</p>
  {/each}
  {#if torrents.length > SHOWN}<p class="name">and {torrents.length - SHOWN} more</p>{/if}
  <label>
    <input type="checkbox" bind:checked={deleteData} />
    <span>Also delete the downloaded files from disk</span>
  </label>
  <div class="actions">
    <!-- svelte-ignore a11y_autofocus -->
    <button class="btn" autofocus onclick={() => shut()}>Cancel</button>
    <button class="btn danger" onclick={() => onconfirm(deleteData)}>
      {deleteData ? 'Remove and delete files' : 'Remove'}
    </button>
  </div>
</dialog>

<style>
  dialog {
    width: min(26rem, calc(100vw - 2rem));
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
    margin: 0;
    font: 400 1.5rem/1.2 var(--font-display);
    letter-spacing: -0.01em;
  }

  .name {
    margin: 0.5rem 0 1.25rem;
    color: var(--ink-dim);
    overflow-wrap: anywhere;
  }

  label {
    display: flex;
    gap: 0.6rem;
    align-items: center;
    cursor: pointer;
  }

  input {
    width: 16px;
    height: 16px;
    accent-color: var(--err);
  }

  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 0.5rem;
    margin-top: 1.5rem;
  }

  @keyframes pop {
    from {
      opacity: 0;
      transform: translateY(8px) scale(0.98);
    }
  }
</style>
