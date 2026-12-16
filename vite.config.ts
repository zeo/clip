import { svelte } from '@sveltejs/vite-plugin-svelte';
import { defineConfig } from 'vite';

export default defineConfig({
  root: 'web',
  plugins: [svelte({ configFile: false })],
  clearScreen: false,
  server: { port: 1420, strictPort: true },
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    target: 'es2022',
    // the pages loaded later need only the entry chunk, which is already running, so there's
    // nothing to preload; ceri has no relList, so vite's polyfill would watch every DOM insertion
    // in the document for the window's whole life, and its helper would add <link>s to the head
    modulePreload: false
  }
});
