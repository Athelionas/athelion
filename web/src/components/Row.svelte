<script lang="ts">
  import type { Torrent } from '../lib/api';
  import * as fmt from '../lib/format';
  import { app } from '../lib/state.svelte';
  import Halo from './Halo.svelte';
  import Icon from './Icon.svelte';

  let {
    torrent,
    selected,
    marked,
    marking,
    onselect,
    onmark,
    ontoggle,
    onremove,
  }: {
    torrent: Torrent;
    selected: boolean;
    /** Whether the torrent is one of those picked for an action on several. */
    marked: boolean;
    /** Whether any torrent is picked, so the boxes stay visible. */
    marking: boolean;
    onselect: (event: MouseEvent) => void;
    onmark: (event: MouseEvent) => void;
    ontoggle: () => void;
    onremove: () => void;
  } = $props();

  const eta = $derived(fmt.eta(torrent));
  const action = $derived(torrent.state === 'paused' ? 'Resume' : torrent.state === 'error' ? 'Try again' : 'Pause');
</script>

<li class={['row', torrent.state, { selected, marked, marking }]}>
  <button class="open" onclick={onselect} aria-pressed={selected} aria-label="Show details of {torrent.name}"></button>
  <input class="mark" type="checkbox" checked={marked} onclick={onmark} aria-label="Select {torrent.name}" />
  <div class="name">
    <Halo progress={fmt.fraction(torrent)} state={torrent.state} />
    <div class="text">
      <span class="title" title={torrent.name}>{torrent.name}</span>
      <span class="sub">
        <span class="state">{fmt.stateLabel(torrent)}</span>
        <!-- (Where the list is too narrow for a column of its own.) -->
        {#if fmt.fraction(torrent) < 1}<span class="pct">· {fmt.percent(torrent)}%</span>{/if}
        {#if torrent.error}· {torrent.error}{:else if eta}· {eta} left{:else if torrent.state === 'queued' && torrent.queue_place}· place {torrent.queue_place}{/if}
        {#if torrent.private}<Icon name="lock" size={12} />{/if}
        {#if torrent.label}
          <span class={['chip', { tinted: app.labelColors[torrent.label] }]} style:--tint={app.labelColors[torrent.label]}>{torrent.label}</span>
        {/if}
        {#each torrent.tags as tag (tag)}<span class="chip tag">{tag}</span>{/each}
      </span>
    </div>
  </div>
  <span class="size mono">{torrent.size ? fmt.bytes(torrent.size) : '—'}</span>
  <div class="progress">
    <div class="bar"><i style:width="{fmt.fraction(torrent) * 100}%"></i></div>
    <span class="mono">{fmt.percent(torrent)}%</span>
  </div>
  <span class={['down mono', { idle: !torrent.rate_down }]}>{fmt.rate(torrent.rate_down)}</span>
  <span class={['up mono', { idle: !torrent.rate_up }]}>{fmt.rate(torrent.rate_up)}</span>
  <span class={['peers mono', { idle: !torrent.peers }]}>{torrent.peers}</span>
  <div class="end">
    <span class="when">{fmt.ago(torrent.added_at)}</span>
    <div class="actions">
      <button class="icon-btn" onclick={ontoggle} disabled={torrent.state === 'moving'} title={action} aria-label={action}>
      <Icon name={action === 'Pause' ? 'pause' : 'play'} />
    </button>
    <button class="icon-btn danger" onclick={onremove} title="Remove" aria-label="Remove">
      <Icon name="trash" />
    </button>
    </div>
  </div>
</li>

<style>
  .row {
    --tone: var(--sun);
    position: relative;
    display: grid;
    grid-template-columns: var(--columns);
    align-items: center;
    gap: 0 1rem;
    min-height: 62px;
    padding: 0 0.75rem 0 1rem;
    border-bottom: 1px solid var(--line-soft);
    transition: background 0.15s;
    /* Rows out of view are not laid out or painted, which keeps a list of
       thousands responsive. */
    content-visibility: auto;
    contain-intrinsic-size: auto 62px;
  }

  .row.seeding {
    --tone: var(--seed);
  }

  .row.paused {
    --tone: var(--ink-faint);
  }

  .row.error {
    --tone: var(--err);
  }

  .row.metadata,
  .row.checking {
    --tone: var(--check);
  }

  .row:hover {
    background: color-mix(in srgb, var(--ink) 4%, transparent);
  }

  .row.selected {
    background: color-mix(in srgb, var(--sun) 9%, transparent);
    box-shadow: inset 2px 0 0 var(--sun);
  }

  .row.marked {
    background: color-mix(in srgb, var(--sun) 6%, transparent);
  }

  /* The box for picking several torrents takes the place of the halo. */
  .mark {
    position: absolute;
    top: 50%;
    left: calc(1rem + 9px);
    z-index: 1;
    width: 16px;
    height: 16px;
    margin: -8px 0 0;
    accent-color: var(--sun);
    opacity: 0;
    cursor: pointer;
  }

  .row:hover .mark,
  .row.marking .mark,
  .mark:focus-visible {
    opacity: 1;
  }

  /* A finger gets 44 px around the box, which stays as large as drawn. */
  @media (any-pointer: coarse) {
    .mark {
      appearance: none;
      box-sizing: border-box;
      left: calc(1rem - 5px);
      width: 44px;
      height: 44px;
      margin: -22px 0 0;
      border: 14px solid transparent;
      border-radius: 17px;
      background: var(--bg) padding-box;
      box-shadow: inset 0 0 0 1.5px var(--ink-dim);
    }

    .mark:checked {
      background: var(--sun)
        url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'%3E%3Cpath d='M3.5 8.5l3 3 6-7' fill='none' stroke='%23111' stroke-width='2' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E")
        center / 12px no-repeat padding-box;
      box-shadow: none;
    }
  }

  .row:hover .name > :global(:first-child),
  .row.marking .name > :global(:first-child),
  .row:has(.mark:focus-visible) .name > :global(:first-child) {
    visibility: hidden;
  }

  .chip {
    flex: none;
    max-width: 12rem;
    margin-left: 0.25rem;
    padding: 0 0.45rem;
    border: 1px solid var(--line);
    border-radius: 999px;
    overflow: hidden;
    color: var(--ink-dim);
    font-size: 11px;
    line-height: 1.5;
    text-overflow: ellipsis;
  }

  /* A label with a colour of its own. */
  /* A tag: a mark without settings, told from a label by its outline. */
  .chip.tag {
    border-style: dashed;
  }

  .chip.tinted {
    border-color: color-mix(in srgb, var(--tint) 70%, var(--line));
    background: color-mix(in srgb, var(--tint) 20%, transparent);
    color: var(--ink);
  }

  /* The whole row opens the detail panel; the action buttons sit above it. */
  .open {
    position: absolute;
    inset: 0;
    border-radius: 0;
  }

  .open:focus-visible {
    outline-offset: -2px;
  }

  .name {
    display: flex;
    align-items: center;
    gap: 0.85rem;
    min-width: 0;
    pointer-events: none;
  }

  .text {
    display: grid;
    min-width: 0;
  }

  .title {
    overflow: hidden;
    font-weight: 550;
    font-size: 14.5px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .paused .title {
    color: var(--ink-dim);
  }

  /* One line of text, so that what has no room ends in an ellipsis. */
  .sub {
    display: block;
    overflow: hidden;
    color: var(--ink-dim);
    font-size: 12px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .sub > :global(*) {
    vertical-align: middle;
  }

  .sub .chip {
    display: inline-block;
    white-space: nowrap;
  }

  .state {
    color: var(--tone);
  }

  .size,
  .down,
  .up,
  .peers {
    text-align: right;
    pointer-events: none;
  }

  .idle {
    color: var(--ink-faint);
  }

  .pct {
    display: none;
    font-size: 11.5px;
  }

  .progress {
    display: flex;
    align-items: center;
    gap: 0.6rem;
    pointer-events: none;
  }

  .progress .mono {
    width: 3.2em;
    text-align: right;
  }

  .bar {
    flex: 1;
    height: 3px;
    border-radius: 2px;
    background: color-mix(in srgb, var(--tone) 18%, transparent);
    overflow: hidden;
  }

  .bar i {
    display: block;
    height: 100%;
    border-radius: 2px;
    background: var(--tone);
    transition: width 0.9s var(--ease);
  }

  /* The last cell shows when the torrent was added and swaps to the
     actions while the row is hovered, focused or selected. */
  .end {
    position: relative;
    display: grid;
    align-items: center;
    justify-items: end;
  }

  .when {
    color: var(--ink-faint);
    font-size: 12px;
    white-space: nowrap;
    pointer-events: none;
    transition: opacity 0.15s;
  }

  .actions {
    position: absolute;
    right: 0;
    display: flex;
    opacity: 0;
    transition: opacity 0.15s;
  }

  .row:hover .actions,
  .row:focus-within .actions,
  .row.selected .actions {
    opacity: 1;
  }

  .row:hover .when,
  .row:focus-within .when,
  .row.selected .when {
    opacity: 0;
  }

  @media (hover: none) {
    .actions {
      opacity: 1;
    }

    .when {
      opacity: 0;
    }
  }

  /* Columns follow the width of the list itself, which shrinks when the
     detail panel opens, rather than the width of the window. */
  @container main (max-width: 900px) {
    .up,
    .peers {
      display: none;
    }
  }

  @container main (max-width: 620px) {
    .size,
    .down,
    .progress {
      display: none;
    }

    .pct {
      display: inline;
    }
  }
</style>
