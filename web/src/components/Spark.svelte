<script lang="ts">
  // A small line of recent values, newest on the right, scaled to its own peak.
  let { values, label }: { values: number[]; label: string } = $props();

  const WIDTH = 56;
  const HEIGHT = 18;
  const SAMPLES = 60;

  const points = $derived.by(() => {
    const recent = values.slice(-SAMPLES);
    const peak = Math.max(1, ...recent);
    const step = WIDTH / (SAMPLES - 1);
    const start = SAMPLES - recent.length;
    return recent
      .map((value, index) => `${((start + index) * step).toFixed(1)},${(HEIGHT - 1 - (value / peak) * (HEIGHT - 2)).toFixed(1)}`)
      .join(' ');
  });
</script>

<svg width={WIDTH} height={HEIGHT} viewBox="0 0 {WIDTH} {HEIGHT}" role="img" aria-label={label}>
  <polyline {points} />
</svg>

<style>
  svg {
    flex: none;
    overflow: visible;
  }

  polyline {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.25;
    stroke-linecap: round;
    stroke-linejoin: round;
    opacity: 0.75;
  }
</style>
