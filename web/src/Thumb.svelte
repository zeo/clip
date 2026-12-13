<script lang="ts" module>
  import { fileSrc, invoke } from './host';
  import { queueStill, waitForVideo, type StillTask } from './stills';

  const LONG_SIDE = 640;

  async function picture(path: string, task: StillTask): Promise<string> {
    const img = new Image();
    img.crossOrigin = 'anonymous';
    img.src = fileSrc(path);
    await new Promise<void>((done, fail) => {
      task.interrupt = (error) => {
        img.removeAttribute('src');
        fail(error);
      };
      img.decode().then(done, fail);
    }).finally(() => {
      task.interrupt = undefined;
    });
    return keep(path, img, img.naturalWidth, img.naturalHeight, task);
  }

  async function keep(path: string, from: CanvasImageSource, width: number, height: number, task: StillTask): Promise<string> {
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
    return await invoke<string>('save_thumb', jpeg, { headers: { clip: encodeURIComponent(path) } });
  }

  async function grab(path: string, task: StillTask): Promise<string> {
    const video = document.createElement('video');
    // the asset protocol answers with this window's origin, so the canvas stays readable
    video.crossOrigin = 'anonymous';
    video.muted = true;
    try {
      await waitForVideo(video, 'loadeddata', task, () => {
        video.src = fileSrc(path);
      });
      await waitForVideo(video, 'seeked', task, () => {
        video.currentTime = Math.min(1, video.duration / 2);
      });
      return await keep(path, video, video.videoWidth, video.videoHeight, task);
    } finally {
      video.removeAttribute('src');
      video.load();
    }
  }
</script>

<script lang="ts">
  import { clock, type Clip } from './types';

  let { clip, live = false, badge = true }: { clip: Clip; live?: boolean; badge?: boolean } = $props();
  let made = $state<string | null>(null);
  let failed = $state(false);
  const shown = $derived(clip.thumb ?? made);

  function watch(node: HTMLElement) {
    if (clip.thumb) return;
    let destroyed = false;
    let cancel: (() => void) | undefined;
    const io = new IntersectionObserver(
      ([entry]) => {
        if (destroyed || cancel || !entry.isIntersecting) return;
        io.disconnect();
        const { path, kind } = clip;
        cancel = queueStill(
          (task) => (kind === 'image' ? picture(path, task) : grab(path, task)),
          (thumb) => (made = thumb),
          () => (failed = true)
        );
      },
      { rootMargin: '200px' }
    );
    io.observe(node);
    return {
      destroy() {
        destroyed = true;
        io.disconnect();
        cancel?.();
      }
    };
  }
</script>

<div class="thumb" use:watch>
  {#if shown}<img src={fileSrc(shown)} alt="" draggable="false" />{:else if failed}<span class="thumb-none">No preview</span>{/if}
  {#if live && clip.kind === 'clip'}
    <!-- svelte-ignore a11y_media_has_caption -->
    <video src={fileSrc(clip.path)} autoplay muted loop></video>
  {/if}
  {#if badge && clip.seconds > 0}<span class="duration mono">{clock(clip.seconds)}</span>{:else if badge && clip.path.toLowerCase().endsWith('.gif')}<span class="duration mono">GIF</span>{/if}
</div>
