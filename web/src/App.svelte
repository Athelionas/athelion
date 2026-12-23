<script lang="ts">
  import { onMount } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { fade } from 'svelte/transition';

  import Detail from './components/Detail.svelte';
  import Icon from './components/Icon.svelte';
  import Login from './components/Login.svelte';
  import Logo from './components/Logo.svelte';
  import AddDialog from './components/AddDialog.svelte';
  import Palette, { type Command } from './components/Palette.svelte';
  import RemoveDialog from './components/RemoveDialog.svelte';
  import HistoryDialog from './components/HistoryDialog.svelte';
  import LogDialog from './components/LogDialog.svelte';
  import CreateDialog from './components/CreateDialog.svelte';
  import SettingsDialog from './components/SettingsDialog.svelte';
  import Row from './components/Row.svelte';
  import Spark from './components/Spark.svelte';
  import Toasts from './components/Toasts.svelte';
  import { api, type Torrent } from './lib/api';
  import * as fmt from './lib/format';
  import { addTorrents, app, boot, focus, isTorrentFile, run, runAll, signOut, startable, toast, toggle } from './lib/state.svelte';

  type Filter = 'all' | 'downloading' | 'seeding' | 'paused' | 'error';
  type SortKey = 'name' | 'size' | 'progress' | 'down' | 'up' | 'peers' | 'added';

  const FILTERS: { key: Filter; label: string }[] = [
    { key: 'all', label: 'All' },
    { key: 'downloading', label: 'Downloading' },
    { key: 'seeding', label: 'Seeding' },
    { key: 'paused', label: 'Paused' },
    { key: 'error', label: 'Errors' },
  ];
  const SORTERS: Record<SortKey, (t: Torrent) => number | string> = {
    name: (t) => t.name.toLowerCase(),
    size: (t) => t.size,
    progress: fmt.fraction,
    down: (t) => t.rate_down,
    up: (t) => t.rate_up,
    peers: (t) => t.peers,
    added: (t) => t.added_at,
  };

  let filter = $state<Filter>('all');
  let query = $state('');
  let sortKey = $state<SortKey>('added');
  let descending = $state(true);
  let removing = $state<Torrent[] | null>(null);
  // `null` shows every label; the empty text those torrents that have none.
  let labelFilter = $state<string | null>(null);
  // `null` shows every tag.
  let tagFilter = $state<string | null>(null);
  // Torrents picked for an action on several at once, and where a range starts.
  const marked = new SvelteSet<string>();
  let anchor: string | null = null;
  // The label typed for the picked torrents; `null` while the field is closed.
  let bulkLabel = $state<string | null>(null);
  // What the "Add a torrent" dialog starts with; `null` while it is closed.
  let adding = $state<{ files: File[]; link: string } | null>(null);
  let configuring = $state(false);
  let charting = $state(false);
  let reading = $state(false);
  let making = $state(false);
  let commanding = $state(false);
  let dragDepth = $state(0);
  let theme = $state<'dark' | 'light'>(
    (localStorage.getItem('athelion-theme') as 'dark' | 'light' | null) ??
      (matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark'),
  );
  let searchInput = $state<HTMLInputElement>();

  onMount(boot);

  $effect(() => {
    document.documentElement.dataset.theme = theme;
    localStorage.setItem('athelion-theme', theme);
  });

  // Torrents being checked or waiting for metadata are on their way to
  // downloading, so they share that filter.
  const bucket = (t: Torrent): Filter =>
    t.state === 'checking' || t.state === 'metadata' || t.state === 'queued' ? 'downloading' : t.state === 'moving' ? 'paused' : t.state;
  const counts = $derived.by(() => {
    const tally: Record<Filter, number> = { all: app.torrents.length, downloading: 0, seeding: 0, paused: 0, error: 0 };
    for (const torrent of app.torrents) tally[bucket(torrent)] += 1;
    return tally;
  });
  const visible = $derived.by(() => {
    const needle = query.trim().toLowerCase();
    const key = SORTERS[sortKey];
    return app.torrents
      .filter((t) => (filter === 'all' || bucket(t) === filter) && t.name.toLowerCase().includes(needle))
      .filter((t) => labelFilter === null || (t.label ?? '') === labelFilter)
      .filter((t) => tagFilter === null || t.tags.includes(tagFilter))
      .sort((a, b) => {
        const [x, y] = [key(a), key(b)];
        return (x < y ? -1 : x > y ? 1 : a.id < b.id ? -1 : 1) * (descending ? -1 : 1);
      });
  });
  const totalDown = $derived(app.torrents.reduce((sum, t) => sum + t.rate_down, 0));
  const totalUp = $derived(app.torrents.reduce((sum, t) => sum + t.rate_up, 0));
  const selected = $derived(app.torrents.find((t) => t.id === app.selected) ?? null);
  const labels = $derived.by(() => {
    const tally = new Map<string, number>();
    for (const torrent of app.torrents) if (torrent.label) tally.set(torrent.label, (tally.get(torrent.label) ?? 0) + 1);
    return [...tally].sort(([a], [b]) => a.localeCompare(b));
  });
  const tags = $derived.by(() => {
    const tally = new Map<string, number>();
    for (const torrent of app.torrents) for (const tag of torrent.tags) tally.set(tag, (tally.get(tag) ?? 0) + 1);
    return [...tally].sort(([a], [b]) => a.localeCompare(b));
  });
  // A bare number beside a filter says little when it is read out.
  const torrentUnit = (count: number) => (count === 1 ? ' torrent' : ' torrents');
  const unlabelled = $derived(app.torrents.filter((t) => !t.label).length);
  const picked = $derived(app.torrents.filter((t) => marked.has(t.id)));
  // A picked torrent that is gone, removed here or elsewhere, is picked no more.
  $effect(() => {
    const there = new Set(app.torrents.map((t) => t.id));
    for (const id of marked) if (!there.has(id)) marked.delete(id);
  });

  // A label that is no longer in use cannot stay the filter.
  $effect(() => {
    if (labelFilter && !labels.some(([label]) => label === labelFilter)) labelFilter = null;
    if (tagFilter && !tags.some(([tag]) => tag === tagFilter)) tagFilter = null;
  });

  function mark(torrent: Torrent, range: boolean) {
    const ids = visible.map((t) => t.id);
    const from = anchor ? ids.indexOf(anchor) : -1;
    if (range && from >= 0) {
      const to = ids.indexOf(torrent.id);
      for (const id of ids.slice(Math.min(from, to), Math.max(from, to) + 1)) marked.add(id);
    } else if (marked.has(torrent.id)) {
      marked.delete(torrent.id);
    } else {
      marked.add(torrent.id);
    }
    anchor = torrent.id;
  }

  function open(torrent: Torrent, event: MouseEvent) {
    if (event.ctrlKey || event.metaKey || event.shiftKey) mark(torrent, event.shiftKey);
    else app.selected = app.selected === torrent.id ? null : torrent.id;
  }

  function clearMarks() {
    marked.clear();
    bulkLabel = null;
  }

  async function labelPicked(event: SubmitEvent) {
    event.preventDefault();
    const label = bulkLabel?.trim() || null;
    bulkLabel = null;
    await runAll(picked, 'label', label ? `Labelled ${picked.length} torrents “${label}”` : 'Removed the labels', { label });
  }

  function sortBy(key: SortKey) {
    if (sortKey === key) descending = !descending;
    else [sortKey, descending] = [key, key !== 'name'];
  }

  function confirmRemove(deleteData: boolean) {
    const torrents = removing!;
    removing = null;
    if (torrents.some((t) => t.id === app.selected)) app.selected = null;
    for (const torrent of torrents) marked.delete(torrent.id);
    if (torrents.length === 1) run(() => api.remove(torrents[0].id, deleteData), `Removed ${torrents[0].name}`);
    else runAll(torrents, 'remove', `Removed ${torrents.length} torrents`, { delete_data: deleteData });
  }

  // What the command palette offers: built when it opens.
  /** Switches the alternative rate limits on or off by hand; a schedule stays as it is. */
  async function toggleAlternative() {
    try {
      const { alternative_active, effective_limit_down, effective_limit_up, time_zone, ...limits } = await api.settings();
      limits.alternative.enabled = !limits.alternative.enabled;
      await api.setSettings(limits);
      const now = await api.settings();
      const state = limits.alternative.enabled ? 'switched on' : 'switched off';
      toast('ok', `Alternative rates ${state}${now.alternative_active && !limits.alternative.enabled ? '; the schedule keeps them in use for now' : ''}`);
    } catch (error) {
      toast('error', error instanceof Error ? error.message : 'The limits could not be changed');
    }
  }

  /** Lifts the general rate limits; the alternative ones and their schedule stay. */
  async function liftLimits() {
    try {
      const { alternative_active, effective_limit_down, effective_limit_up, time_zone, ...limits } = await api.settings();
      if (limits.limit_down === 0 && limits.limit_up === 0) return toast('ok', 'There are no general rate limits');
      await api.setSettings({ ...limits, limit_down: 0, limit_up: 0 });
      toast('ok', `Rate limits lifted${alternative_active ? '; the alternative rates are in use for now' : ''}`);
    } catch (error) {
      toast('error', error instanceof Error ? error.message : 'The limits could not be changed');
    }
  }

  /** Changes the order in which torrents fetch their pieces; their other options stay. */
  const setOrder = (torrents: Torrent[], sequential: boolean) =>
    runAll(
      torrents,
      async (torrent) => api.setOptions(torrent.id, { ...(await api.detail(torrent.id)).options, sequential }),
      sequential ? 'Downloading in order' : 'Downloading the rarest pieces first',
    );

  /** Reads a rate typed in KiB/s; nothing or zero means no limit. */
  function typedRate(value: string): number | null {
    if (value === '') return 0;
    const rate = Number(value);
    if (!Number.isInteger(rate) || rate < 0 || rate > 4_000_000) {
      toast('error', 'A limit is a whole number of KiB/s up to 4000000, or empty for none.');
      return null;
    }
    return rate * 1024;
  }

  /** Sets one of a torrent's own rate limits; its other options stay. */
  function limitTorrents(torrents: Torrent[], which: 'limit_down' | 'limit_up', value: string) {
    const rate = typedRate(value);
    if (rate === null) return;
    const what = which === 'limit_down' ? 'Download' : 'Upload';
    runAll(
      torrents,
      async (torrent) => api.setOptions(torrent.id, { ...(await api.detail(torrent.id)).options, [which]: rate }),
      rate === 0 ? `${what} limit lifted` : `${what} limited to ${rate / 1024} KiB/s`,
    );
  }

  /** Sets one of the general rate limits; everything else in the settings stays. */
  async function limitAll(which: 'limit_down' | 'limit_up', value: string) {
    const rate = typedRate(value);
    if (rate === null) return;
    try {
      const { alternative_active, effective_limit_down, effective_limit_up, time_zone, ...limits } = await api.settings();
      await api.setSettings({ ...limits, [which]: rate });
      const what = which === 'limit_down' ? 'Downloads' : 'Uploads';
      toast('ok', `${what} ${rate === 0 ? 'no longer limited' : `limited to ${rate / 1024} KiB/s`}${alternative_active ? '; the alternative rates are in use for now' : ''}`);
    } catch (error) {
      toast('error', error instanceof Error ? error.message : 'The limits could not be changed');
    }
  }

  function commands(): Command[] {
    const list: Command[] = [
      { label: 'Add a torrent', hint: 'A', run: () => (adding = { files: [], link: '' }) },
      { label: 'Open the settings', run: () => (configuring = true) },
      { label: 'Show the transfer history', run: () => (charting = true) },
      { label: 'Show the log', run: () => (reading = true) },
      { label: 'Make a torrent of data on the server', run: () => (making = true) },
      { label: 'Alternative rates: switch on or off', run: toggleAlternative },
      { label: 'Lift the general rate limits', run: liftLimits },
      {
        label: 'Limit all downloads…',
        run: () => {},
        ask: { prompt: 'KiB/s for all downloads together; empty for no limit', run: (value) => limitAll('limit_down', value) },
      },
      {
        label: 'Limit all uploads…',
        run: () => {},
        ask: { prompt: 'KiB/s for all uploads together; empty for no limit', run: (value) => limitAll('limit_up', value) },
      },
      { label: 'Search the list', hint: '/', run: () => searchInput?.focus() },
    ];
    const target = picked.length > 0 ? picked : selected ? [selected] : [];
    if (target.length > 0) {
      const what = target.length === 1 ? 'Selected torrent' : `${target.length} picked torrents`;
      const [stopped, running] = [target.filter(startable), target.filter((t) => !startable(t))];
      if (running.length > 0) list.push({ label: 'Pause', hint: what, run: () => runAll(running, 'pause', 'Paused') });
      if (stopped.length > 0) list.push({ label: 'Resume', hint: what, run: () => runAll(stopped, 'resume', 'Resumed') });
      list.push({ label: 'Re-check the data', hint: what, run: () => runAll(target, 'recheck', 'Re-checking') });
      list.push({ label: 'Announce to the trackers now', hint: what, run: () => runAll(target, 'announce', 'Announcing') });
      if (target.some((t) => t.queue_place !== null)) {
        // Several go in the order they are listed, so that they keep it among themselves.
        const queued = target.filter((t) => t.queue_place !== null).sort((a, b) => a.queue_place! - b.queue_place!);
        const move = (to: 'top' | 'up' | 'down' | 'bottom', done: string) => () =>
          run(async () => {
            for (const torrent of to === 'top' || to === 'down' ? [...queued].reverse() : queued) await api.moveInQueue(torrent.id, to);
          }, done);
        list.push({ label: 'Queue: move to the front', hint: what, run: move('top', 'Moved to the front of the queue') });
        list.push({ label: 'Queue: move up', hint: what, run: move('up', 'Moved up in the queue') });
        list.push({ label: 'Queue: move down', hint: what, run: move('down', 'Moved down in the queue') });
        list.push({ label: 'Queue: move to the back', hint: what, run: move('bottom', 'Moved to the back of the queue') });
      }
      list.push({ label: 'Download in order', hint: what, run: () => setOrder(target, true) });
      list.push({ label: 'Download the rarest pieces first', hint: what, run: () => setOrder(target, false) });
      if (target.some((t) => t.label)) {
        list.push({ label: 'Remove the label', hint: what, run: () => runAll(target, 'label', 'Label removed', { label: null }) });
      }
      list.push({
        label: 'Add a tag…',
        hint: what,
        run: () => {},
        ask: { prompt: 'The tag to add', initial: '', run: (value) => (value.trim() ? runAll(target, 'tag', `Tagged “${value.trim()}”`, { tag: value }) : undefined) },
      });
      if (target.some((t) => t.tags.length > 0)) {
        list.push({
          label: 'Remove a tag…',
          hint: what,
          run: () => {},
          ask: { prompt: 'The tag to take away', initial: '', run: (value) => (value.trim() ? runAll(target, 'untag', `Removed the tag “${value.trim()}”`, { tag: value }) : undefined) },
        });
      }
      list.push({
        label: 'Set the label…',
        hint: what,
        run: () => {},
        ask: {
          prompt: 'The label; empty to remove it',
          initial: target.length === 1 ? (target[0].label ?? '') : '',
          run: (value) => runAll(target, 'label', value ? `Labelled “${value}”` : 'Label removed', { label: value || null }),
        },
      });
      list.push({
        label: 'Limit the download…',
        hint: what,
        run: () => {},
        ask: { prompt: 'KiB/s for the download of each; empty for no limit', run: (value) => limitTorrents(target, 'limit_down', value) },
      });
      list.push({
        label: 'Limit the upload…',
        hint: what,
        run: () => {},
        ask: { prompt: 'KiB/s for the upload of each; empty for no limit', run: (value) => limitTorrents(target, 'limit_up', value) },
      });
      list.push({
        label: 'Move the data…',
        hint: what,
        run: () => {},
        ask: {
          prompt: 'The directory to move the data to, one of the configured places or below one',
          run: (value) => {
            // For one torrent the daemon's own reason is shown if it refuses.
            if (value && target.length === 1) run(() => api.relocate(target[0].id, value), 'Moving the data');
            else if (value) runAll(target, (torrent) => api.relocate(torrent.id, value), 'Moving the data');
          },
        },
      });
      list.push({ label: 'Remove…', hint: what, run: () => (removing = target) });
    }
    const [stopped, running] = [app.torrents.filter(startable), app.torrents.filter((t) => !startable(t))];
    if (running.length > 0) {
      list.push({ label: 'Pause all torrents', hint: `${running.length}`, run: () => runAll(running, 'pause', 'Paused all torrents') });
    }
    if (stopped.length > 0) {
      list.push({ label: 'Resume all torrents', hint: `${stopped.length}`, run: () => runAll(stopped, 'resume', 'Resumed all torrents') });
    }
    for (const { key, label } of FILTERS) {
      if (key !== filter) list.push({ label: `Show: ${label}`, hint: `${counts[key]}`, run: () => (filter = key) });
    }
    for (const [label, count] of labels) {
      if (label !== labelFilter) list.push({ label: `Show label: ${label}`, hint: `${count}`, run: () => (labelFilter = label) });
    }
    if (labelFilter !== null) list.push({ label: 'Show every label', run: () => (labelFilter = null) });
    const other = theme === 'dark' ? 'light' : 'dark';
    list.push({ label: `Switch to the ${other} theme`, run: () => (theme = other) });
    list.push({ label: 'Sign out', run: signOut });
    for (const torrent of app.torrents) {
      list.push({ label: torrent.name, hint: fmt.stateLabel(torrent), run: () => (app.selected = torrent.id) });
    }
    return list;
  }

  const carriesFiles = (event: DragEvent) => event.dataTransfer?.types.includes('Files') ?? false;

  function onkeydown(event: KeyboardEvent) {
    if (app.auth !== 'in' || removing || adding || configuring || charting || reading || making || commanding || event.altKey) return;
    // A key that a dialog took, such as the Escape that closed it, is the dialog's alone.
    if (event.target instanceof Element && event.target.closest('dialog')) return;
    const field = event.target instanceof HTMLInputElement && event.target.type !== 'checkbox';
    const typing = field || event.target instanceof HTMLTextAreaElement;
    if (event.ctrlKey || event.metaKey) {
      if (event.key === 'k') {
        event.preventDefault();
        commanding = true;
        return;
      }
      // Everything in view is picked, as in a file manager.
      if (event.key === 'a' && !typing && visible.length > 0) {
        event.preventDefault();
        for (const torrent of visible) marked.add(torrent.id);
      }
      return;
    }
    if (event.key === 'Escape') {
      if (typing) (event.target as HTMLElement).blur();
      else if (marked.size > 0) clearMarks();
      else app.selected = null;
    } else if (typing) {
      return;
    } else if (event.key === 'Delete') {
      const targets = picked.length > 0 ? picked : selected ? [selected] : [];
      if (targets.length > 0) removing = targets;
    } else if (event.key === '/') {
      event.preventDefault();
      searchInput?.focus();
    } else if (event.key === 'a') {
      event.preventDefault();
      adding = { files: [], link: '' };
    }
  }

  // A magnet link pasted anywhere outside a text field is added directly.
  function onpaste(event: ClipboardEvent) {
    const target = event.target;
    if (app.auth !== 'in' || target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) return;
    const text = event.clipboardData?.getData('text').trim() ?? '';
    if (/^magnet:\?/i.test(text) && !adding && !removing && !configuring) {
      event.preventDefault();
      adding = { files: [], link: text };
    }
  }
</script>

<svelte:window
  {onkeydown}
  {onpaste}
  ondragenter={(e) => carriesFiles(e) && app.auth === 'in' && (dragDepth += 1)}
  ondragleave={(e) => carriesFiles(e) && (dragDepth = Math.max(0, dragDepth - 1))}
  ondragover={(e) => carriesFiles(e) && e.preventDefault()}
  ondrop={(e) => {
    if (!carriesFiles(e)) return;
    e.preventDefault();
    dragDepth = 0;
    if (app.auth !== 'in' || adding || removing || configuring) return;
    const files = [...(e.dataTransfer?.files ?? [])].filter(isTorrentFile);
    if (files.length > 0) adding = { files, link: '' };
  }}
/>

{#if app.auth === 'unknown'}
  <div class="boot"><Logo size={56} /></div>
{:else if app.auth !== 'in'}
  <Login />
{:else}
  <div class="shell">
    <nav>
      <div class="brand">
        <Logo />
        <span>Athelion</span>
      </div>

      <ul class="filters">
        {#each FILTERS as item (item.key)}
          <li>
            <button
              class={{ active: filter === item.key, alert: item.key === 'error' && counts.error > 0 }}
              aria-pressed={filter === item.key}
              onclick={() => (filter = item.key)}
            >
              <span>{item.label}</span>
              <span class="mono">{counts[item.key]}<span class="sr">{torrentUnit(counts[item.key])}</span></span>
            </button>
          </li>
        {/each}
      </ul>

      {#if labels.length > 0}
        <h2 class="label">Labels</h2>
        <ul class="filters labels">
          {#each labels as [label, count] (label)}
            <li>
              <button
                class={{ active: labelFilter === label }}
                aria-pressed={labelFilter === label}
                onclick={() => (labelFilter = labelFilter === label ? null : label)}
              >
                <span>
                  {#if app.labelColors[label]}<i class="dot" style:background={app.labelColors[label]}></i>{/if}{label}
                </span>
                <span class="mono">{count}<span class="sr">{torrentUnit(count)}</span></span>
              </button>
            </li>
          {/each}
          {#if unlabelled > 0}
            <li>
              <button
                class={{ active: labelFilter === '' }}
                aria-pressed={labelFilter === ''}
                onclick={() => (labelFilter = labelFilter === '' ? null : '')}
              >
                <span class="quiet">No label</span>
                <span class="mono">{unlabelled}<span class="sr">{torrentUnit(unlabelled)}</span></span>
              </button>
            </li>
          {/if}
        </ul>
      {/if}

      {#if tags.length > 0}
        <h2 class="label">Tags</h2>
        <ul class="filters labels tags">
          {#each tags as [tag, count] (tag)}
            <li>
              <button class={{ active: tagFilter === tag }} aria-pressed={tagFilter === tag} onclick={() => (tagFilter = tagFilter === tag ? null : tag)}>
                <span>{tag}</span>
                <span class="mono">{count}<span class="sr">{torrentUnit(count)}</span></span>
              </button>
            </li>
          {/each}
        </ul>
      {/if}

      <div class="foot">
        <span class={['link', { down: !app.live }]}>
          <i></i>{app.live ? 'Live' : 'Reconnecting…'}
        </span>
        <span class="spacer"></span>
        <button class="icon-btn" onclick={() => (commanding = true)} title="Commands (Ctrl+K)" aria-label="Commands">
          <Icon name="search" />
        </button>
        <button class="icon-btn" onclick={() => (making = true)} title="Make a torrent of data on the server" aria-label="Make a torrent">
          <Icon name="box" />
        </button>
        <button class="icon-btn" onclick={() => (configuring = true)} title="Settings" aria-label="Settings">
          <Icon name="sliders" />
        </button>
        <button
          class="icon-btn"
          onclick={() => (theme = theme === 'dark' ? 'light' : 'dark')}
          title="Switch to the {theme === 'dark' ? 'light' : 'dark'} theme"
          aria-label="Switch theme"
        >
          <Icon name={theme === 'dark' ? 'sun' : 'moon'} />
        </button>
        <button class="icon-btn" onclick={signOut} title="Sign out" aria-label="Sign out"><Icon name="logout" /></button>
      </div>
    </nav>

    <main>
      {#if picked.length > 0}
        <header class="top bulk" aria-label="Actions for the selected torrents">
          <button class="icon-btn" onclick={clearMarks} title="Clear the selection (Esc)" aria-label="Clear the selection">
            <Icon name="close" />
          </button>
          <strong>{picked.length} selected</strong>
          {#if app.busy > 0}<span class="working" role="status">Working on {app.busy}…</span>{/if}
          {#if bulkLabel === null}
            <button
              class="btn"
              disabled={app.busy > 0 || !picked.some(startable)}
              onclick={() => runAll(picked.filter(startable), 'resume', 'Resumed the selected torrents')}
            >
              <Icon name="play" />Resume
            </button>
            <button
              class="btn"
              disabled={app.busy > 0 || !picked.some((t) => t.state !== 'paused' && t.state !== 'moving')}
              onclick={() =>
                runAll(
                  picked.filter((t) => t.state !== 'paused' && t.state !== 'moving'),
                  'pause',
                  'Paused the selected torrents',
                )}
            >
              <Icon name="pause" />Pause
            </button>
            <button
              class="btn"
              disabled={app.busy > 0 || !picked.some((t) => t.size > 0)}
              onclick={() => runAll(picked.filter((t) => t.size > 0), 'recheck', 'Checking the data of the selected torrents')}
            >
              <Icon name="refresh" />Re-check
            </button>
            <button class="btn" disabled={app.busy > 0} onclick={() => (bulkLabel = '')}>Label…</button>
            <span class="spacer"></span>
            <button class="btn danger" disabled={app.busy > 0} onclick={() => (removing = picked)}><Icon name="trash" />Remove</button>
          {:else}
            <form class="bulk-label" onsubmit={labelPicked}>
              <input
                type="text"
                maxlength="32"
                autocomplete="off"
                {@attach focus}
                list="bulk-labels"
                placeholder="Label for the selection; empty removes it"
                aria-label="Label for the selected torrents"
                bind:value={bulkLabel}
              />
              <datalist id="bulk-labels">
                {#each labels as [label] (label)}<option value={label}></option>{/each}
              </datalist>
              <button class="btn primary" disabled={app.busy > 0}>Apply</button>
              <button type="button" class="btn" onclick={() => (bulkLabel = null)}>Cancel</button>
            </form>
          {/if}
        </header>
      {:else}
      <header class="top">
        <label class="search">
          <Icon name="search" />
          <input
            bind:this={searchInput}
            bind:value={query}
            type="search"
            placeholder="Search torrents"
            aria-label="Search torrents"
            onkeydown={(event) => event.key === 'Escape' && (query = '')}
          />
          <kbd>/</kbd>
        </label>
        <button class="rates" aria-label="Total transfer rates; show their history" title="Show the transfer history" onclick={() => (charting = true)}>
          <span class="rate">
            <Spark values={app.history.down} label="Download rate over the last minute" />
            <Icon name="down" size={14} /><span class="mono">{fmt.rate(totalDown)}</span>
          </span>
          <span class="rate up">
            <Spark values={app.history.up} label="Upload rate over the last minute" />
            <Icon name="up" size={14} /><span class="mono">{fmt.rate(totalUp)}</span>
          </span>
        </button>
        <button class="btn primary" onclick={() => (adding = { files: [], link: '' })}><Icon name="plus" />Add torrent</button>
      </header>
      {/if}

      {#if app.torrents.length === 0}
        <div class="empty">
          <div class="orbit"><Logo size={120} /></div>
          <h1>Nothing in orbit yet</h1>
          <p>
            Drop <code>.torrent</code> files or paste a magnet link anywhere on this page, or use
            <strong>Add torrent</strong>.
          </p>
        </div>
      {:else}
        <div class="table">
          <div class="order">
            <label>
              <span>Order</span>
              <select aria-label="Order of the list" value={sortKey} onchange={(event) => ([sortKey, descending] = [event.currentTarget.value as SortKey, event.currentTarget.value !== 'name'])}>
                <option value="added">Added</option>
                <option value="name">Name</option>
                <option value="size">Size</option>
                <option value="progress">Progress</option>
                <option value="down">Download rate</option>
                <option value="up">Upload rate</option>
                <option value="peers">Peers</option>
              </select>
            </label>
            <button class="icon-btn" aria-label={descending ? 'Largest or latest first; turn the order round' : 'Smallest or earliest first; turn the order round'} onclick={() => (descending = !descending)}>
              <Icon name={descending ? 'down' : 'up'} size={14} />
            </button>
          </div>
          <div class="head">
            {#snippet column(key: SortKey, label: string, cls = '')}
              <button class="{cls} {sortKey === key ? 'sorted' : ''}" onclick={() => sortBy(key)}>
                {label}{#if sortKey === key}<Icon name={descending ? 'down' : 'up'} size={11} />{/if}
              </button>
            {/snippet}
            {@render column('name', 'Name', 'name')}
            {@render column('size', 'Size', 'size')}
            {@render column('progress', 'Progress', 'progress')}
            {@render column('down', 'Down', 'down')}
            {@render column('up', 'Up', 'up')}
            {@render column('peers', 'Peers', 'peers')}
            {@render column('added', 'Added', 'added')}
          </div>
          {#if visible.length === 0}
            <p class="none">No torrent matches this view.</p>
          {:else}
            <ul>
              {#each visible as torrent (torrent.id)}
                <Row
                  {torrent}
                  selected={torrent.id === app.selected}
                  marked={marked.has(torrent.id)}
                  marking={marked.size > 0}
                  onselect={(event) => open(torrent, event)}
                  onmark={(event) => mark(torrent, event.shiftKey)}
                  ontoggle={() => toggle(torrent)}
                  onremove={() => (removing = [torrent])}
                />
              {/each}
            </ul>
          {/if}
        </div>
      {/if}
    </main>

    {#if selected}
      <Detail
        torrent={selected}
        labels={labels.map(([label]) => label)}
        onclose={() => (app.selected = null)}
        ontoggle={() => toggle(selected)}
        onremove={() => (removing = [selected])}
      />
    {/if}
  </div>

  {#if dragDepth > 0}
    <div class="drop" transition:fade={{ duration: 120 }}>
      <div><Logo size={96} /><p>Drop to add</p></div>
    </div>
  {/if}
  {#if configuring}
    <SettingsDialog onclose={() => (configuring = false)} onlog={() => ([configuring, reading] = [false, true])} />
  {/if}

  {#if adding}
    <AddDialog
      files={adding.files}
      link={adding.link}
      labels={labels.map(([label]) => label)}
      onclose={() => (adding = null)}
      onadd={(what) => {
        adding = null;
        addTorrents(what);
      }}
    />
  {/if}
  {#if commanding}
    <Palette commands={commands()} onclose={() => (commanding = false)} />
  {/if}
  {#if charting}
    <HistoryDialog onclose={() => (charting = false)} />
  {/if}
  {#if reading}
    <LogDialog onclose={() => (reading = false)} />
  {/if}
  {#if making}
    <CreateDialog labels={labels.map(([label]) => label)} onclose={() => (making = false)} />
  {/if}
  {#if removing}
    <RemoveDialog torrents={removing} onconfirm={confirmRemove} oncancel={() => (removing = null)} />
  {/if}
{/if}

<Toasts />

<style>
  .boot {
    display: grid;
    place-items: center;
    height: 100%;
    animation: pulse 1.6s ease-in-out infinite;
  }

  .shell {
    display: grid;
    grid-template-columns: 14.5rem minmax(0, 1fr) auto;
    /* One row pinned to the viewport: panels scroll inside it, never the page. */
    grid-template-rows: minmax(0, 1fr);
    height: 100%;
    overflow: hidden;
  }

  nav {
    display: flex;
    flex-direction: column;
    min-height: 0;
    padding: 1.4rem 0.9rem 0.9rem;
    border-right: 1px solid var(--line);
    animation: enter 0.5s var(--ease) both;
  }

  .brand {
    display: flex;
    align-items: center;
    gap: 0.7rem;
    padding: 0 0.6rem 1.75rem;
    font: 350 1.65rem/1 var(--font-display);
    letter-spacing: -0.03em;
  }

  .filters {
    display: grid;
    gap: 2px;
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .filters button {
    display: flex;
    justify-content: space-between;
    align-items: center;
    width: 100%;
    height: 36px;
    padding: 0 0.7rem;
    border-radius: 8px;
    color: var(--ink-dim);
    transition:
      background 0.15s,
      color 0.15s;
  }

  .filters .dot {
    display: inline-block;
    width: 8px;
    height: 8px;
    margin-right: 0.4rem;
    border-radius: 50%;
  }

  .filters button:hover {
    color: var(--ink);
    background: color-mix(in srgb, var(--ink) 6%, transparent);
  }

  .filters button.active {
    color: var(--ink);
    background: color-mix(in srgb, var(--sun) 14%, transparent);
    font-weight: 550;
  }

  .filters .mono {
    color: var(--ink-faint);
  }

  .filters .active .mono {
    color: var(--sun);
  }

  .filters .alert .mono {
    color: var(--err);
  }

  nav h2 {
    margin: 1.4rem 0 0.4rem;
    padding: 0 0.7rem;
  }

  .labels {
    min-height: 0;
    overflow-y: auto;
  }

  .labels button span:first-child {
    padding-right: 0.2em;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .quiet {
    font-style: italic;
  }

  .top.bulk {
    flex-wrap: wrap;
    gap: 0.5rem;
    background: color-mix(in srgb, var(--sun) 7%, transparent);
  }

  .bulk .working {
    color: var(--ink-dim);
    font-size: 0.85rem;
    margin-right: 0.5rem;
  }

  .bulk strong {
    margin-right: 0.5rem;
    font-weight: 550;
    white-space: nowrap;
  }

  .bulk-label {
    display: flex;
    flex: 1 1 16rem;
    min-width: 0;
    gap: 0.5rem;
  }

  .bulk-label input {
    flex: 1;
    min-width: 0;
    max-width: 24rem;
    height: 36px;
    padding: 0 0.9rem;
    border: 1px solid var(--line);
    border-radius: 999px;
    background: var(--bg-sunk);
    color: var(--ink);
  }

  .bulk-label input:focus {
    outline: none;
    border-color: var(--sun);
  }

  .foot {
    display: flex;
    align-items: center;
    gap: 0.15rem;
    margin-top: auto;
    padding-left: 0.6rem;
  }

  .spacer {
    flex: 1;
  }

  .link {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    color: var(--ink-dim);
    font-size: 12px;
  }

  .link i {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--seed);
    box-shadow: 0 0 8px var(--seed);
  }

  .link.down i {
    background: var(--err);
    box-shadow: none;
    animation: pulse 1s ease-in-out infinite;
  }

  main {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    container: main / inline-size;
    animation: enter 0.5s var(--ease) 0.08s both;
  }

  .top {
    display: flex;
    align-items: center;
    gap: 1rem;
    padding: 1.1rem 1.25rem;
  }

  .search {
    display: flex;
    flex: 1;
    align-items: center;
    gap: 0.6rem;
    max-width: 26rem;
    height: 36px;
    padding: 0 0.8rem;
    border: 1px solid var(--line);
    border-radius: 999px;
    background: color-mix(in srgb, var(--bg-sunk) 70%, transparent);
    color: var(--ink-dim);
    transition: border-color 0.15s;
  }

  .search:focus-within {
    border-color: var(--sun);
  }

  .search input {
    flex: 1;
    min-width: 0;
    border: 0;
    outline: 0;
    background: none;
    color: var(--ink);
  }

  .search input::placeholder {
    color: var(--ink-faint);
  }

  .search input::-webkit-search-cancel-button {
    display: none;
  }

  kbd {
    padding: 0 0.4rem;
    border: 1px solid var(--line);
    border-radius: 4px;
    font: 11px var(--font-mono);
    color: var(--ink-faint);
  }

  .search:focus-within kbd {
    display: none;
  }

  .rates {
    display: flex;
    gap: 1.1rem;
    margin-left: auto;
    padding: 0.3rem 0.5rem;
    border-radius: 8px;
    cursor: pointer;
  }

  .rates:hover {
    background: color-mix(in srgb, var(--ink) 6%, transparent);
  }

  .rate {
    display: flex;
    align-items: center;
    gap: 0.35rem;
    color: var(--sun);
  }

  .rate.up {
    color: var(--seed);
  }

  .rate .mono {
    color: var(--ink);
  }

  .table {
    --columns: minmax(0, 1fr) 5.5rem 11rem 6.5rem 6.5rem 3.5rem 5.5rem;
    display: flex;
    flex: 1;
    flex-direction: column;
    min-height: 0;
  }

  .head {
    display: grid;
    grid-template-columns: var(--columns);
    gap: 0 1rem;
    padding: 0 0.75rem 0.5rem 1rem;
    border-bottom: 1px solid var(--line);
  }

  .head button {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 0.25rem;
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.14em;
    text-transform: uppercase;
    color: var(--ink-faint);
  }

  .head button:hover,
  .head .sorted {
    color: var(--ink);
  }

  .head .name {
    justify-content: flex-start;
    padding-left: calc(34px + 0.85rem);
  }

  .head .progress {
    justify-content: flex-start;
  }

  .table ul {
    flex: 1;
    margin: 0;
    padding: 0;
    overflow-y: auto;
    list-style: none;
  }

  .none {
    padding: 3rem 1rem;
    color: var(--ink-dim);
    text-align: center;
  }

  .empty {
    display: grid;
    flex: 1;
    place-content: center;
    justify-items: center;
    padding: 2rem;
    text-align: center;
  }

  .orbit {
    animation: turn 40s linear infinite;
  }

  .empty h1 {
    margin: 1.5rem 0 0.4rem;
    font: 300 2.4rem/1.1 var(--font-display);
    letter-spacing: -0.03em;
  }

  .empty p {
    margin: 0;
    color: var(--ink-dim);
  }

  code {
    font: 0.85em var(--font-mono);
    color: var(--sun);
  }

  .drop {
    position: fixed;
    inset: 0;
    z-index: 40;
    display: grid;
    place-items: center;
    background: color-mix(in srgb, var(--bg) 82%, transparent);
    backdrop-filter: blur(6px);
    pointer-events: none;
  }

  .drop div {
    display: grid;
    justify-items: center;
    padding: 3rem 5rem;
    border: 1.5px dashed var(--sun);
    border-radius: 28px;
  }

  .drop p {
    margin: 1rem 0 0;
    font: 300 2rem/1 var(--font-display);
  }

  @keyframes enter {
    from {
      opacity: 0;
      transform: translateY(8px);
    }
  }

  @keyframes pulse {
    50% {
      opacity: 0.35;
    }
  }

  @keyframes turn {
    to {
      transform: rotate(360deg);
    }
  }

  @container main (max-width: 900px) {
    .table {
      --columns: minmax(0, 1fr) 5.5rem 9rem 6.5rem 5.5rem;
    }

    .head .up,
    .head .peers {
      display: none;
    }
  }

  /* The order of the list where its headings have no room. */
  .order {
    display: none;
    align-items: center;
    gap: 0.4rem;
    padding: 0.35rem 0.75rem;
    border-bottom: 1px solid var(--line-soft);
    color: var(--ink-dim);
    font-size: 12px;
  }

  .order label {
    display: flex;
    align-items: center;
    gap: 0.5rem;
  }

  .order select {
    height: 30px;
    padding: 0 0.5rem;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--bg-sunk);
    color: var(--ink);
    font: inherit;
  }

  @container main (max-width: 620px) {
    .table {
      --columns: minmax(0, 1fr) 5.5rem;
    }

    .head {
      display: none;
    }

    .order {
      display: flex;
    }

    /* The search on a row of its own; the rates and the button below it. */
    .top {
      flex-wrap: wrap;
      gap: 0.6rem;
      padding: 0.75rem;
    }

    .search {
      flex: 1 1 100%;
      max-width: none;
    }

    .rates {
      flex: 1;
      justify-content: flex-start;
      margin: 0;
    }
  }

  @media (max-width: 820px) {
    .shell {
      grid-template-columns: minmax(0, 1fr);
      grid-template-rows: auto minmax(0, 1fr);
    }

    /* Two rows: the mark and the tools, then the filters, which scroll sideways. */
    nav {
      flex-flow: row wrap;
      align-items: center;
      gap: 0.4rem 0.5rem;
      padding: 0.6rem 0.75rem;
      border-right: 0;
      border-bottom: 1px solid var(--line);
    }

    .brand {
      padding: 0;
    }

    .brand span {
      display: none;
    }

    /* The sign of the connection stays: its dot, and its word when it is down. */
    .link:not(.down) {
      font-size: 0;
      gap: 0;
    }

    .foot {
      order: 1;
      align-items: center;
      gap: 0.4rem;
      margin: 0 0 0 auto;
      padding: 0;
    }

    .filters {
      display: flex;
      flex: 1 1 100%;
      order: 2;
      min-width: 0;
      overflow-x: auto;
      scrollbar-width: none;
    }

    nav h2 {
      order: 2;
      margin: 0;
      padding: 0;
    }

    /* Each kind on a row of its own, after its heading. */
    nav h2 {
      flex: none;
      width: 3.2rem;
    }

    .filters.labels {
      flex: 1 1 calc(100% - 4.2rem);
    }

    .filters li {
      flex: none;
    }

    .filters button {
      gap: 0.45rem;
      height: 32px;
    }

    /* The search on a row of its own; the rates and the button below it. */
    .top {
      flex-wrap: wrap;
      gap: 0.6rem;
      padding: 0.75rem;
    }

    .search {
      flex: 1 1 100%;
      max-width: none;
    }

    .rates {
      flex: 1;
      justify-content: flex-start;
      margin: 0;
    }

  }
</style>
