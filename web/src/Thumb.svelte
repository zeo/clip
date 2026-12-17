<script lang="ts" module>
  import { fileSrc, invoke } from './host';
  import { bitmap } from './pictures';
  import { queueStill, waitForVideo, watchStill, type StillTask } from './stills';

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

  // a card's still is drawn into a canvas the size it shows at, whose pixels go with the card; an
  // <img> would leave it decoded at 640 px, with its mip chain, until the window closes. The last
  // few drawn are kept at that size, so a card shown again draws without decoding
  const drawn = new Map<string, ImageBitmap>();
  const KEEP = 96;

  function keepDrawn(key: string, copy: ImageBitmap) {
    drawn.delete(key);
    drawn.set(key, copy);
    for (const [old, gone] of drawn) {
      if (drawn.size <= KEEP) break;
      drawn.delete(old);
      gone.close();
    }
  }

  // halved while still twice the size it's drawn at, then drawn from there bilinear, as the page
  // shrinks an <img>, at half the cost of a smoothed draw's blend of two levels; the halves go in
  // two canvases emptied after, as a new canvas would keep its pixels until it's collected
  let halves: HTMLCanvasElement[] | undefined;

  function drawSmaller(node: HTMLCanvasElement, picture: ImageBitmap) {
    let source: CanvasImageSource = picture;
    let [width, height] = [picture.width, picture.height];
    halves ??= [document.createElement('canvas'), document.createElement('canvas')];
    for (let i = 0; width >= node.width * 2 && height >= node.height * 2; i++) {
      const half = halves[i % 2];
      [width, height] = [Math.floor(width / 2), Math.floor(height / 2)];
      [half.width, half.height] = [width, height];
      half.getContext('2d')?.drawImage(source, 0, 0, width, height);
      source = half;
    }
    node.getContext('2d')?.drawImage(source, 0, 0, node.width, node.height);
    for (const half of halves) half.width = half.height = 0;
  }

  // the size each still's box is laid out at, from one observer, as reading it from a card would
  // lay out the whole page for every card
  const boxes = new Map<Element, (box: DOMRectReadOnly) => void>();
  let resizes: ResizeObserver | undefined;

  function still(node: HTMLCanvasElement, path: string) {
    let box: DOMRectReadOnly | undefined;
    let turn = 0;
    let later: ReturnType<typeof setTimeout> | undefined;
    async function draw() {
      if (!box?.width || !box.height) return;
      const mine = ++turn;
      const [width, height] = [box.width, box.height].map((side) => Math.round(side * devicePixelRatio));
      const key = `${width}x${height} ${path}`;
      const copy = drawn.get(key);
      if (copy) {
        keepDrawn(key, copy);
        node.width = copy.width;
        node.height = copy.height;
        node.getContext('2d')?.drawImage(copy, 0, 0);
        return;
      }
      const picture = await bitmap(path).catch(() => null);
      if (!picture) return;
      try {
        if (mine !== turn) return;
        const scale = Math.min(1, width / picture.width, height / picture.height);
        node.width = Math.max(1, Math.round(picture.width * scale));
        node.height = Math.max(1, Math.round(picture.height * scale));
        drawSmaller(node, picture);
      } finally {
        picture.close();
      }
      keepDrawn(key, await createImageBitmap(node));
    }
    boxes.set(node, (next) => {
      const drawing = box?.width && box.height;
      box = next;
      clearTimeout(later);
      // a box that grows or shrinks with the window is drawn again once it settles
      if (drawing) later = setTimeout(draw, 150);
      else draw();
    });
    resizes ??= new ResizeObserver((entries) => {
      for (const entry of entries) boxes.get(entry.target)?.(entry.contentRect);
    });
    resizes.observe(node);
    return {
      update(next: string) {
        path = next;
        draw();
      },
      destroy() {
        turn++;
        clearTimeout(later);
        boxes.delete(node);
        resizes?.unobserve(node);
        node.width = node.height = 0;
      }
    };
  }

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
