<script lang="ts" module>
  import { fileSrc, invoke } from './host';
  import { bitmap } from './pictures';
  import { canvasStills, queueStill, waitForVideo, watchStill, type StillTask } from './stills';

  const LONG_SIDE = 640;

  // decoded without new Image(), whose full-size pixels ceri would keep until the window closes
  async function picture(path: string, task: StillTask): Promise<string> {
    const image = await bitmap(path);
    const release = once(() => image.close());
    try {
      return await keep(path, image, image.width, image.height, task, release);
    } finally {
      release();
    }
  }

  function once(run: () => void): () => void {
    let released = false;
    return () => {
      if (released) return;
      released = true;
      run();
    };
  }

  async function keep(
    path: string, from: CanvasImageSource, width: number, height: number, task: StillTask, release: () => void
  ): Promise<string> {
    if (task.cancelled) throw task.cancelled;
    const scale = Math.min(1, LONG_SIDE / Math.max(width, height));
    const canvas = document.createElement('canvas');
    canvas.width = Math.max(1, Math.round(width * scale));
    canvas.height = Math.max(1, Math.round(height * scale));
    canvas.getContext('2d')?.drawImage(from, 0, 0, canvas.width, canvas.height);
    const blob = await new Promise<Blob | null>((done) => canvas.toBlob(done, 'image/jpeg', 0.82));
    if (task.cancelled) throw task.cancelled;
    if (!blob) throw new Error('no still');
    const jpeg = new Uint8Array(await blob.arrayBuffer());
    // Once submitted, let the cache write finish before the next still starts.
    if (task.cancelled) throw task.cancelled;
    const saving = invoke<string>('save_thumb', jpeg, { headers: { clip: encodeURIComponent(path) } });
    // The request only needs the JPEG, so its detached pixel source can go while it saves.
    try {
      release();
    } catch (error) {
      // A failure in cleanup still waits for the submitted write before the next still starts.
      await saving.catch(() => {});
      throw error;
    }
    return await saving;
  }

  const still = canvasStills(bitmap);

  // A detached hover player can hold its decoder until garbage collection.
  // Stop loading and discard its buffered frames as soon as the preview ends.
  function preview(node: HTMLVideoElement) {
    return {
      destroy() {
        node.removeAttribute('src');
        node.load();
      }
    };
  }

  async function grab(path: string, task: StillTask): Promise<string> {
    const video = document.createElement('video');
    // the asset protocol answers with this window's origin, so the canvas stays readable
    video.crossOrigin = 'anonymous';
    video.muted = true;
    const release = once(() => {
      video.removeAttribute('src');
      video.load();
    });
    try {
      await waitForVideo(video, 'loadeddata', task, () => {
        video.src = fileSrc(path);
      });
      await waitForVideo(video, 'seeked', task, () => {
        video.currentTime = Math.min(1, video.duration / 2);
      });
      return await keep(path, video, video.videoWidth, video.videoHeight, task, release);
    } finally {
      release();
    }
  }
</script>

<script lang="ts">
  import { clock, type Clip } from './types';

  // a game's cover or banner crops the still to a shape of its own, and there's one per game, so
  // it stays an <img>
  let {
    clip,
    live = false,
    badge = true,
    cover = false
  }: { clip: Clip; live?: boolean; badge?: boolean; cover?: boolean } = $props();
  let made = $state<string | null>(null);
  let failed = $state(false);
  const shown = $derived(clip.thumb ?? made);

  let near = $state(false);

  let modified: number | undefined;
  let bytes: number | undefined;
  let cancel: (() => void) | undefined;

  function stopStill() {
    cancel?.();
    cancel = undefined;
  }

  // The card is keyed by path; a replacement at that path may need a new still.
  $effect.pre(() => {
    if (!near) return;
    if (modified !== clip.modified || bytes !== clip.bytes) {
      stopStill();
      modified = clip.modified;
      bytes = clip.bytes;
      made = null;
      failed = false;
    }
    if (clip.thumb) {
      stopStill();
    } else if (!made && !failed && !cancel) {
      const { path, kind } = clip;
      cancel = queueStill(
        (task) => (kind === 'image' ? picture(path, task) : grab(path, task)),
        (thumb) => (made = thumb),
        () => (failed = true)
      );
    }
  });

  function watch(node: HTMLElement) {
    const stop = watchStill(node, (visible) => {
      near = visible;
      if (!visible) stopStill();
    });
    return {
      destroy() {
        stop();
        stopStill();
      }
    };
  }
</script>

<div class="thumb" use:watch>
  {#if near && shown && cover}<img src={fileSrc(shown)} alt="" draggable="false" />{:else if near && shown}<canvas use:still={shown}></canvas>{:else if failed}<span class="thumb-none">No preview</span>{/if}
  {#if near && live && clip.kind === 'clip'}
    <!-- svelte-ignore a11y_media_has_caption -->
    <video use:preview src={fileSrc(clip.path)} autoplay muted loop></video>
  {/if}
  {#if badge && clip.seconds > 0}<span class="duration mono">{clock(clip.seconds)}</span>{:else if badge && clip.path.toLowerCase().endsWith('.gif')}<span class="duration mono">GIF</span>{/if}
</div>
