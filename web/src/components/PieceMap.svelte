<script lang="ts">
  // Which pieces of a torrent are there, drawn as a strip: each column
  // stands for a run of pieces and is as strong as the share that is done.
  // A column with a piece on its way has a line under it; one with a
  // piece that no connected peer has is hatched.
  let { total, have, fetching, absent, seeding }: { total: number; have: string; fetching: string; absent: string; seeding: boolean } = $props();

  let canvas = $state<HTMLCanvasElement>();
  let width = $state(0);

  /** A bitfield in hexadecimal, first piece in the highest bit, as one number a piece. */
  const bits = (field: string) => {
    const pieces = new Uint8Array(total);
    for (let index = 0; index < total; index += 1) {
      const nibble = parseInt(field[index >> 2] ?? '0', 16);
      pieces[index] = (nibble >> (3 - (index & 3))) & 1;
    }
    return pieces;
  };
  const done = $derived(bits(have));
  const underway = $derived(bits(fetching));
  const count = $derived(done.reduce((sum, bit) => sum + bit, 0));
  const nowhere = $derived(bits(absent));
  const coming = $derived(underway.reduce((sum, bit) => sum + bit, 0));
  const lacking = $derived(nowhere.reduce((sum, bit) => sum + bit, 0));

  $effect(() => {
    if (!canvas) return;
    const observer = new ResizeObserver(([entry]) => (width = Math.floor(entry.contentRect.width)));
    observer.observe(canvas);
    return () => observer.disconnect();
  });

  $effect(() => {
    if (!canvas || width === 0 || total === 0) return;
    const scale = devicePixelRatio || 1;
    const columns = Math.min(total, Math.max(1, Math.floor(width / 3)));
    canvas.width = Math.round(width * scale);
    canvas.height = Math.round(14 * scale);
    const context = canvas.getContext('2d');
    if (!context) return;
    const style = getComputedStyle(canvas);
    const colour = style.getPropertyValue(seeding ? '--seed' : '--sun').trim();
    const empty = style.getPropertyValue('--line').trim();
    const warning = style.getPropertyValue('--err').trim();
    const step = canvas.width / columns;
    context.clearRect(0, 0, canvas.width, canvas.height);
    for (let column = 0; column < columns; column += 1) {
      const from = Math.floor((column * total) / columns);
      const to = Math.max(from + 1, Math.floor(((column + 1) * total) / columns));
      let present = 0;
      let arriving = false;
      let missing = false;
      for (let index = from; index < to; index += 1) {
        present += done[index];
        arriving ||= underway[index] === 1;
        missing ||= nowhere[index] === 1;
      }
      const share = present / (to - from);
      const x = Math.round(column * step);
      const w = Math.max(1, Math.round((column + 1) * step) - x - Math.round(scale));
      context.globalAlpha = 1;
      context.fillStyle = empty;
      context.fillRect(x, 0, w, canvas.height);
      if (share > 0) {
        // Even one piece of a run must be visible.
        context.globalAlpha = 0.25 + 0.75 * share;
        context.fillStyle = colour;
        context.fillRect(x, 0, w, canvas.height);
      }
      if (missing) {
        // Two bars across the column, apart from the line of a piece
        // on its way, so that it does not rest on colour alone.
        const bar = Math.max(2, Math.round(2 * scale));
        context.globalAlpha = 1;
        context.fillStyle = warning;
        context.fillRect(x, 0, w, bar);
        context.fillRect(x, Math.round(canvas.height / 2) - bar, w, bar);
      }
      if (arriving) {
        const line = Math.max(2, Math.round(3 * scale));
        context.globalAlpha = 1;
        context.fillStyle = colour;
        context.fillRect(x, canvas.height - line, w, line);
      }
    }
  });
</script>

<div role="img" aria-label="Piece map: {count} of {total} pieces are there, {coming} on their way{lacking > 0 ? `, ${lacking} that no connected peer has` : ''}">
  <canvas bind:this={canvas} aria-hidden="true"></canvas>
</div>
{#if lacking > 0}
  <p class="lacking">{lacking} {lacking === 1 ? 'piece is' : 'pieces are'} with none of the connected peers.</p>
{/if}

<style>
  .lacking {
    margin: 0.35rem 0 0;
    font-size: 0.8rem;
    color: var(--err);
  }
  canvas {
    display: block;
    width: 100%;
    height: 14px;
    border-radius: 3px;
  }
</style>
