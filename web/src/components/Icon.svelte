<script lang="ts">
  const PATHS = {
    plus: 'M8 3v10M3 8h10',
    box: 'M8 2 2.5 4.8v6.4L8 14l5.5-2.8V4.8L8 2ZM2.5 4.8 8 7.6l5.5-2.8M8 7.6V14',
    edit: 'M3 13h2.2l6.9-6.9-2.2-2.2L3 10.8V13ZM9.2 4.6l2.2 2.2M11 2.8l2.2 2.2-1.1 1.1-2.2-2.2L11 2.8Z',
    search: 'M7 12A5 5 0 1 0 7 2a5 5 0 0 0 0 10Zm3.5-1.5L14 14',
    pause: 'M5.5 3v10M10.5 3v10',
    play: 'M5 3l8 5-8 5V3Z',
    trash: 'M3 4.5h10M6.5 4.5V3h3v1.5M4.5 4.5l.6 8.5h5.8l.6-8.5M6.8 7v3.5M9.2 7v3.5',
    close: 'M4 4l8 8M12 4l-8 8',
    sun: 'M8 5.2a2.8 2.8 0 1 0 0 5.6 2.8 2.8 0 0 0 0-5.6ZM8 1.5v1.4M8 13.1v1.4M1.5 8h1.4M13.1 8h1.4M3.4 3.4l1 1M11.6 11.6l1 1M3.4 12.6l1-1M11.6 4.4l1-1',
    moon: 'M13 9.5A5.5 5.5 0 0 1 6.5 3a5.5 5.5 0 1 0 6.5 6.5Z',
    logout: 'M6.5 2.5h-3v11h3M10 5l3 3-3 3M13 8H6.5',
    down: 'M8 3v9M4.5 8.5 8 12l3.5-3.5',
    up: 'M8 13V4M4.5 7.5 8 4l3.5 3.5',
    sliders: 'M2.5 5h5.5M11.5 5h2M2.5 11h2M8 11h5.5M8 5a1.75 1.75 0 1 0 3.5 0A1.75 1.75 0 0 0 8 5ZM4.5 11A1.75 1.75 0 1 0 8 11a1.75 1.75 0 0 0-3.5 0Z',
    refresh: 'M13 8a5 5 0 1 1-1.6-3.7M13 2.5V5h-2.5',
    ban: 'M8 2.5a5.5 5.5 0 1 0 0 11 5.5 5.5 0 0 0 0-11ZM4.2 4.2l7.6 7.6',
    lock: 'M4.5 7.5h7v5.5h-7V7.5ZM6 7.5V5.5a2 2 0 0 1 4 0v2',
  } as const;

  let { name, size = 16 }: { name: keyof typeof PATHS; size?: number } = $props();
</script>

<svg
  width={size}
  height={size}
  viewBox="0 0 16 16"
  fill="none"
  stroke="currentColor"
  stroke-width="1.5"
  stroke-linecap="round"
  stroke-linejoin="round"
  aria-hidden="true"
>
  <path d={PATHS[name]} />
</svg>
