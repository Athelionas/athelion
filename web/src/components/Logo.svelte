<script lang="ts">
  let { size = 36 }: { size?: number } = $props();
</script>

<svg width={size} height={size} viewBox="0 0 64 64" aria-hidden="true">
  <circle cx="32" cy="32" r="24" fill="none" stroke="var(--sun)" stroke-opacity="0.45" stroke-width="2" />
  <circle cx="32" cy="32" r="11" fill="var(--sun)" />
  <circle cx="8" cy="32" r="4" fill="var(--sun-hot)" />
  <circle cx="56" cy="32" r="4" fill="var(--sun-hot)" />
</svg>
