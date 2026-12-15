<script lang="ts">
  import { madeSmaller, smaller } from './pictures';

  // an <img> of the picture at `path`, at most `width` device pixels wide
  let { path, width }: { path: string; width: number } = $props();
  let got = $state<{ path: string; width: number; src: string } | null>(null);
  const ready = $derived(madeSmaller(path, width));
  $effect(() => {
    if (ready) return;
    const asked = { path, width };
    let live = true;
    smaller(asked.path, asked.width).then((src) => live && (got = { ...asked, src }));
    return () => (live = false);
  });
  const src = $derived(ready ?? (got?.path === path && got.width === width ? got.src : null));
</script>

{#if src}<img {src} alt="" draggable="false" />{/if}
