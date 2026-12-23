<script lang="ts">
  import { shutter } from '../lib/shut';
  // A list of everything that can be done, filtered by typing: Ctrl+K.
  import { ranked } from '../lib/match';

  export interface Command {
    label: string;
    /** Shown dimmed after the label: a group, a state or a key. */
    hint?: string;
    run: () => void;
    /** A command that needs a value: it is asked for in the same field. */
    ask?: { prompt: string; initial?: string; run: (value: string) => void };
  }

  let { commands, onclose }: { commands: Command[]; onclose: () => void } = $props();

  const SHOWN = 12;
  let dialog: HTMLDialogElement;
  let list = $state<HTMLUListElement>();
  let query = $state('');
  let at = $state(0);

  const matches = $derived(ranked(commands, query));
  // The command whose value is being typed, if any.
  let asking = $state<Command | null>(null);
  const shown = $derived(asking ? [] : matches.slice(0, SHOWN));

  $effect(() => dialog.showModal());
  const shut = shutter(() => dialog, () => onclose());
  $effect(() => {
    void query;
    at = 0;
  });
  $effect(() => {
    list?.children[at]?.scrollIntoView({ block: 'nearest' });
  });

  function choose(command: Command | undefined) {
    if (!command) return;
    if (command.ask) {
      asking = command;
      query = command.ask.initial ?? '';
      return;
    }
    shut();
    command.run();
  }

  function answer() {
    const ask = asking?.ask;
    if (!ask) return;
    const value = query.trim();
    shut();
    ask.run(value);
  }

  function onkeydown(event: KeyboardEvent) {
    if (asking) {
      if (event.key === 'Enter') {
        event.preventDefault();
        answer();
      } else if (event.key === 'Backspace' && query === '') {
        // Back to the list of commands.
        event.preventDefault();
        asking = null;
      }
    } else if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const step = event.key === 'ArrowDown' ? 1 : -1;
      at = shown.length === 0 ? 0 : (at + step + shown.length) % shown.length;
    } else if (event.key === 'Enter') {
      event.preventDefault();
      choose(shown[at]);
    }
  }
</script>

<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
<!-- Escape closes a dialog by itself in most browsers; said here too, for those where it does not. -->
<dialog bind:this={dialog} onkeydown={(event) => event.key === 'Escape' && !event.defaultPrevented && shut()} onclose={shut} aria-label="Commands" onclick={(event) => event.target === dialog && shut()}>
  <!-- svelte-ignore a11y_autofocus -->
  <input
    type="text"
    role="combobox"
    aria-expanded={!asking}
    aria-controls="palette-list"
    aria-activedescendant={shown.length > 0 ? `palette-${at}` : undefined}
    aria-label={asking?.ask?.prompt ?? 'Type a command or the name of a torrent'}
    placeholder={asking?.ask?.prompt ?? 'Type a command or the name of a torrent'}
    autocomplete="off"
    spellcheck="false"
    autofocus
    bind:value={query}
    {onkeydown}
  />
  {#if asking}
    <p class="more asking">
      <strong>{asking.label.replace(/…$/, '')}</strong>{asking.hint ? ` · ${asking.hint}` : ''}. Enter applies it; Backspace in the empty field goes
      back, Escape closes.
    </p>
  {:else}
  <ul id="palette-list" role="listbox" bind:this={list}>
    {#each shown as command, index (index)}
      <!-- svelte-ignore a11y_click_events_have_key_events -->
      <li
        id="palette-{index}"
        role="option"
        aria-selected={index === at}
        class={{ at: index === at }}
        onclick={() => choose(command)}
        onpointermove={() => (at = index)}
      >
        <span class="what">{command.label}</span>
        {#if command.hint}<span class="hint">{command.hint}</span>{/if}
      </li>
    {:else}
      <li class="none" role="option" aria-selected="false" aria-disabled="true">Nothing matches.</li>
    {/each}
  </ul>
  {#if matches.length > SHOWN}
    <p class="more">{matches.length - SHOWN} more; keep typing to narrow them down.</p>
  {/if}
  {/if}
</dialog>

<style>
  dialog {
    width: min(36rem, calc(100vw - 2rem));
    margin-top: 12vh;
    padding: 0;
    border: 1px solid var(--line);
    border-radius: 14px;
    background: var(--bg-raised);
    color: var(--ink);
    box-shadow: 0 30px 80px rgb(0 0 0 / 0.5);
    overflow: hidden;
    animation: pop 0.18s var(--ease);
  }

  dialog::backdrop {
    background: rgb(5 6 9 / 0.5);
    backdrop-filter: blur(2px);
  }

  input {
    width: 100%;
    height: 52px;
    padding: 0 1.1rem;
    border: 0;
    border-bottom: 1px solid var(--line);
    background: transparent;
    color: var(--ink);
    font-size: 15px;
  }

  input:focus {
    outline: none;
  }

  input::placeholder {
    text-overflow: ellipsis;
  }

  input {
    text-overflow: ellipsis;
  }

  ul {
    max-height: min(31rem, 62vh);
    margin: 0;
    padding: 0.4rem;
    overflow-y: auto;
    list-style: none;
  }

  li {
    display: flex;
    align-items: baseline;
    gap: 0.75rem;
    padding: 0.5rem 0.7rem;
    border-radius: 8px;
    cursor: pointer;
    font-size: 14px;
  }

  li.at {
    background: color-mix(in srgb, var(--sun) 16%, transparent);
  }

  li.none {
    color: var(--ink-dim);
    cursor: default;
  }

  .what {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .hint {
    flex: none;
    color: var(--ink-dim);
    font-size: 12px;
  }

  .asking {
    border-top: 0;
  }

  .asking strong {
    color: var(--ink);
    font-weight: 600;
  }

  .more {
    margin: 0;
    padding: 0.5rem 1.1rem 0.7rem;
    border-top: 1px solid var(--line-soft);
    color: var(--ink-dim);
    font-size: 12px;
  }
</style>
