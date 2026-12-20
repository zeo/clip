<script lang="ts" module>
  import { bitmap } from './pictures';
  import { canvasStills } from './stills';

  // a cover is drawn at the size its card shows it, as an <img> would keep the 600x900 file decoded
  // until the window closes
  const still = canvasStills(bitmap, 24, true);
</script>

<script lang="ts">
  import { art } from './art.svelte';
  import Icon from './Icon.svelte';
  import Thumb from './Thumb.svelte';
  import { watchStill } from './stills';
  import { day, size, type Game } from './types';

  let { game, onopen }: { game: Game; onopen: () => void } = $props();
  const newest = $derived(game.clips[0]);
  // Keep the button and its dimensions for scrolling, keyboard and search.
  // Don't start an art lookup (or mount a fallback still) for distant games.
  let near = $state(false);
  const cover = $derived(near ? art(game.app)?.cover : null);

  function watch(node: HTMLElement) {
    return { destroy: watchStill(node, (visible) => (near = visible)) };
  }
</script>

<button class="cover" data-game={game.app} onclick={onopen}>
  <span class="cover-art" use:watch>
    {#if cover}
      <canvas use:still={cover}></canvas>
    {:else if near}
      {#key newest.path}<Thumb clip={newest} badge={false} cover={still} />{/key}
      <span class="cover-plain"><Icon app={game.app} icon={game.icon} size={40} /></span>
    {/if}
  </span>
  <span class="cover-name">{game.app}</span>
  <span class="cover-meta mono">
    {game.clips.length} {game.clips.length === 1 ? 'clip' : 'clips'}, {size(game.bytes)}, {day(newest.modified)}
  </span>
</button>
