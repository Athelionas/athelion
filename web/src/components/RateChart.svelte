<script lang="ts">
  // The download and upload rate over time, as two lines on one scale. A
  // hairline follows the pointer (or the arrow keys) and names both rates
  // at that moment; the figures below say the same without hovering.
  import type { RateSeries } from '../lib/api';
  import * as fmt from '../lib/format';

  let { series, height = 150, label }: { series: RateSeries; height?: number; label: string } = $props();

  const PAD = { top: 8, right: 8, bottom: 20, left: 78 };
  let width = $state(480);
  let at = $state<number | null>(null);

  const count = $derived(Math.max(series.down.length, series.up.length));
  // A round number of KiB/s, MiB/s and so on above the highest reading.
  const top = $derived.by(() => {
    const peak = Math.max(1024, ...series.down, ...series.up);
    const unit = 1024 ** Math.floor(Math.log(peak) / Math.log(1024));
    const steps = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 1024];
    return unit * (steps.find((step) => step * unit >= peak) ?? 1024);
  });
  const plot = $derived({ width: Math.max(40, width - PAD.left - PAD.right), height: height - PAD.top - PAD.bottom });
  const x = (index: number) => PAD.left + (count > 1 ? (index / (count - 1)) * plot.width : plot.width);
  const y = (value: number) => PAD.top + plot.height - (Math.min(value, top) / top) * plot.height;
  const line = (values: number[]) => values.map((value, index) => `${x(index).toFixed(1)},${y(value).toFixed(1)}`).join(' ');
  const ticks = $derived([0, top / 2, top]);

  /** How long before the newest reading the one at `index` was taken. */
  function ago(index: number): string {
    const seconds = (count - 1 - index) * series.step_secs;
    if (seconds === 0) return 'now';
    if (seconds < 120) return `${seconds} s ago`;
    if (seconds < 7200) return `${Math.round(seconds / 60)} min ago`;
    return `${(seconds / 3600).toFixed(1)} h ago`;
  }

  const summary = (values: number[]) => ({
    latest: values.at(-1) ?? 0,
    average: values.length > 0 ? values.reduce((sum, value) => sum + value, 0) / values.length : 0,
    peak: Math.max(0, ...values),
  });
  const rows = $derived([
    { name: 'Download', key: 'down', ...summary(series.down) },
    { name: 'Upload', key: 'up', ...summary(series.up) },
  ]);

  function point(event: PointerEvent) {
    const box = (event.currentTarget as SVGElement).getBoundingClientRect();
    const share = (event.clientX - box.left - PAD.left) / plot.width;
    at = count > 0 ? Math.max(0, Math.min(count - 1, Math.round(share * (count - 1)))) : null;
  }

  function step(event: KeyboardEvent) {
    if (count === 0) return;
    const by = { ArrowLeft: -1, ArrowRight: 1, Home: -count, End: count }[event.key];
    if (by === undefined) return;
    event.preventDefault();
    at = Math.max(0, Math.min(count - 1, (at ?? count - 1) + by));
  }
</script>

<figure>
  <div class="frame" bind:clientWidth={width}>
    {#if count < 2}
      <p class="empty" style:height="{height}px">Nothing to draw yet: the readings begin when the daemon starts.</p>
    {:else}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
      <svg
        {width}
        {height}
        role="img"
        aria-label="{label}. Arrow keys read out single moments."
        tabindex="0"
        onpointermove={point}
        onpointerleave={() => (at = null)}
        onkeydown={step}
        onblur={() => (at = null)}
      >
        {#each ticks as tick (tick)}
          <line class="grid" x1={PAD.left} x2={PAD.left + plot.width} y1={y(tick)} y2={y(tick)} />
          <text class="axis" x={PAD.left - 8} y={y(tick)} text-anchor="end" dominant-baseline="middle">{tick === 0 ? '0' : `${fmt.bytes(tick)}/s`}</text>
        {/each}
        <text class="axis" x={PAD.left} y={height - 4}>{ago(0)}</text>
        <text class="axis" x={PAD.left + plot.width} y={height - 4} text-anchor="end">now</text>
        <polyline class="up" points={line(series.up)} />
        <polyline class="down" points={line(series.down)} />
        {#if at !== null}
          <line class="hair" x1={x(at)} x2={x(at)} y1={PAD.top} y2={PAD.top + plot.height} />
          <circle class="dot up" cx={x(at)} cy={y(series.up[at] ?? 0)} r="4" />
          <circle class="dot down" cx={x(at)} cy={y(series.down[at] ?? 0)} r="4" />
        {/if}
      </svg>
      {#if at !== null}
        <div class={['tip', { left: x(at) > width / 2 }]} style:left="{x(at)}px" aria-live="polite">
          <span class="when">{ago(at)}</span>
          <span class="value"><i class="key down"></i><strong class="mono">{fmt.rate(series.down[at] ?? 0)}</strong> down</span>
          <span class="value"><i class="key up"></i><strong class="mono">{fmt.rate(series.up[at] ?? 0)}</strong> up</span>
        </div>
      {/if}
    {/if}
  </div>
  <table>
    <thead>
      <tr><th scope="col"><span class="sr">Direction</span></th><th scope="col">Now</th><th scope="col">Average</th><th scope="col">Peak</th></tr>
    </thead>
    <tbody>
      {#each rows as row (row.key)}
        <tr>
          <th scope="row"><i class="key {row.key}"></i>{row.name}</th>
          <td class="mono">{fmt.rate(row.latest)}</td>
          <td class="mono">{fmt.rate(row.average)}</td>
          <td class="mono">{fmt.rate(row.peak)}</td>
        </tr>
      {/each}
    </tbody>
  </table>
</figure>

<style>
  figure {
    margin: 0;
    min-width: 0;
  }

  .frame {
    position: relative;
    min-width: 0;
  }

  svg {
    display: block;
    border-radius: 6px;
    touch-action: pan-y;
  }

  svg:focus-visible {
    outline: 2px solid var(--sun);
    outline-offset: 2px;
  }

  .empty {
    display: grid;
    place-items: center;
    margin: 0;
    color: var(--ink-dim);
    font-size: 12.5px;
    text-align: center;
  }

  .grid {
    stroke: var(--line-soft);
    stroke-width: 1;
  }

  .axis {
    fill: var(--ink-dim);
    font: 10.5px var(--font-mono);
  }

  polyline {
    fill: none;
    stroke-width: 2;
    stroke-linecap: round;
    stroke-linejoin: round;
  }

  polyline.down,
  .dot.down {
    stroke: var(--plot-down);
  }

  polyline.up,
  .dot.up {
    stroke: var(--plot-up);
  }

  .hair {
    stroke: var(--ink-faint);
    stroke-width: 1;
  }

  /* A ring of the surface keeps the marker apart from the lines it sits on. */
  .dot {
    fill: var(--bg-raised);
    stroke-width: 2;
  }

  .tip {
    position: absolute;
    top: 4px;
    display: grid;
    gap: 2px;
    margin-left: 10px;
    padding: 0.4rem 0.6rem;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--bg);
    color: var(--ink-dim);
    font-size: 12px;
    white-space: nowrap;
    pointer-events: none;
  }

  .tip.left {
    margin-left: -10px;
    transform: translateX(-100%);
  }

  .tip .when {
    font-size: 11px;
  }

  .tip strong {
    color: var(--ink);
    font-weight: 600;
  }

  /* A short stroke in the line's colour; the text beside it keeps its own. */
  .key {
    display: inline-block;
    width: 12px;
    height: 2px;
    margin-right: 0.45rem;
    border-radius: 1px;
    vertical-align: middle;
  }

  .key.down {
    background: var(--plot-down);
  }

  .key.up {
    background: var(--plot-up);
  }

  table {
    width: 100%;
    margin-top: 0.5rem;
    border-collapse: collapse;
    font-size: 12.5px;
  }

  th,
  td {
    padding: 0.2rem 0;
    text-align: right;
    font-weight: 400;
  }

  thead th {
    color: var(--ink-faint);
    font-size: 11px;
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }

  tbody th {
    color: var(--ink-dim);
    text-align: left;
  }

  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
  }
</style>
