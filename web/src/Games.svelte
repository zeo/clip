<script lang="ts" module>
  import { bitmap } from './pictures';
  import { canvasStills } from './stills';

  // the hero is drawn at the size the banner shows it and goes with the page, as an <img> would
  // keep it decoded until the window closes
  const hero = canvasStills(bitmap, 0, true);
  // the logo's box is the largest it may show at, and scale-down puts the drawing in it at the size
  // an <img> would take from the file, which it would also keep decoded until the window closes
  const logo = canvasStills(bitmap, 0);
</script>

<script lang="ts">
  import { art } from './art.svelte';
  import Clips from './Clips.svelte';
  import Cover from './Cover.svelte';
  import Icon from './Icon.svelte';
  import Thumb from './Thumb.svelte';
  import { at, day, games, sessionCount, size, type Clip, type Game } from './types';

  let {
    all,
    total,
    shown,
    app,
    grouped,
    onpick,
    onopen
  }: {
    all: readonly Game[];
    total: number;
    shown: Clip[];
    app: string | null;
    grouped: boolean;
    onpick: (app: string) => void;
    onopen: (clip: Clip, list: Clip[]) => void;
  } = $props();
  const listed = $derived(games(shown));
  const game = $derived(all.find((game) => game.app === app));
  const found = $derived(game && art(game.app));
</script>

<div class="view">
  {#if game}
    {@const newest = game.clips[0]}
    {@const sessions = sessionCount(game.clips)}
    {@const list = shown.filter((clip) => clip.app === game.app)}
    <header class="banner">
      {#if found?.hero}
        <canvas use:hero={found.hero}></canvas>
      {:else}
        {#key newest.path}<Thumb clip={newest} badge={false} cover={hero} />{/key}
      {/if}
      {#if found?.logo}<canvas class="banner-logo" use:logo={found.logo}></canvas>{/if}
      <div class="banner-foot">
        {#if !found?.logo}<Icon app={game.app} icon={game.icon} size={52} />{/if}
        <h1 class="banner-name" class:spoken={found?.logo}>{game.app}</h1>
        <p class="banner-facts mono">
          {game.clips.length} {game.clips.length === 1 ? 'clip' : 'clips'} in {sessions} {sessions === 1 ? 'session' : 'sessions'},
          {size(game.bytes)}, newest {day(newest.modified)} {at(newest.modified)}
        </p>
      </div>
    </header>
    {#if list.length === 0}
      <p class="empty">No clips match.</p>
    {:else}
      <Clips clips={list} {onopen} {grouped} showApp={false} />
    {/if}
  {:else}
    <h1 class="shelf">
      Games
      <span class="shelf-note">{all.length} {all.length === 1 ? 'game' : 'games'}, {total} {total === 1 ? 'clip' : 'clips'}</span>
    </h1>
    {#if all.length === 0}
      <p class="empty">A game shows up here once a clip of it is saved.</p>
    {:else if listed.length === 0}
      <p class="empty">No games match.</p>
    {/if}
    <div class="covers">
      {#each listed as game (game.app)}
        <Cover {game} onopen={() => onpick(game.app)} />
      {/each}
    </div>
  {/if}
</div>
