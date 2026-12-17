<script lang="ts">
  import Clips from './Clips.svelte';
  import { keyFor, lastWeek, length, markWait, recentSummary, sentence, size, type Clip, type Status } from './types';

  let {
    clips,
    shown,
    status,
    grouped,
    buffer,
    onopen,
    onkeys
  }: {
    clips: readonly Clip[];
    shown: Clip[];
    status: Status;
    grouped: boolean;
    buffer: number;
    onopen: (clip: Clip, list: Clip[]) => void;
    onkeys: () => void;
  } = $props();
  const since = lastWeek();
  const recent = $derived(recentSummary(clips, since));
  const feed = $derived(shown.filter((clip) => clip.modified >= since));
</script>

<div class="view">
  {#if recent.hasClips}
    <h1 class="shelf">
      Last 7 days
      <span class="shelf-note">
        {recent.count} {recent.count === 1 ? 'clip' : 'clips'} in {recent.sessions}
        {recent.sessions === 1 ? 'session' : 'sessions'}, <span class="mono">{size(recent.bytes)}</span>
      </span>
    </h1>
    {#if recent.count === 0}
      <p class="empty">Nothing saved in the last 7 days. Older clips are in the Library.</p>
    {:else if feed.length === 0}
      <p class="empty">No clips match.</p>
    {:else}
      <Clips clips={feed} {grouped} {onopen} />
    {/if}
  {:else}
    <section class="welcome">
      <h1>Play something, then press <kbd>{keyFor(status, 'save') ?? 'Save clip'}</kbd></h1>
      <p>
        The last {length(buffer)} of the game in focus land here.
        {#if keyFor(status, 'mark')}<kbd>{keyFor(status, 'mark')}</kbd> marks a moment and saves it {markWait(buffer)} later, so the moment sits
          in the middle of the clip.{/if}
      </p>
      <p>Coming from Medal, the NVIDIA App, SteelSeries Moments or AMD? <button class="link" onclick={onkeys}>Use the keys you know</button></p>
      <p class="live" class:on={status.recording}>
        <span class="dot"></span>
        <span>{#if status.recording}Recording {status.app}{:else}{sentence(status.message)}{/if}</span>
      </p>
    </section>
  {/if}
</div>
