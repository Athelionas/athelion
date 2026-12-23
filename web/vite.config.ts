import { svelte } from '@sveltejs/vite-plugin-svelte';
import { defineConfig } from 'vite';

export default defineConfig({
  plugins: [svelte()],
  // Nothing is inlined as a data: URI, so the strict content security policy holds.
  build: { target: 'es2022', sourcemap: false, assetsInlineLimit: 0 },
  server: {
    // During development the daemon serves the API; see the README.
    proxy: { '/api': { target: 'http://127.0.0.1:8080', ws: true } },
  },
});
