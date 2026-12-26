// Keep the cards in the layout for scrolling and keyboard navigation, but only
// mount their media near the viewport. One observer serves the entire window.
const cards = new Map<Element, (near: boolean) => void>();
let observer: IntersectionObserver | undefined;

function watch() {
  return new IntersectionObserver((entries, source) => {
    if (source !== observer) return; // a batch queued before the window was hidden
    for (const entry of entries) cards.get(entry.target)?.(entry.isIntersecting);
  }, { rootMargin: '200px', scrollMargin: '200px 0px' });
}

function visibility() {
  if (document.hidden) {
    observer?.disconnect();
    observer = undefined;
    for (const show of cards.values()) show(false);
  } else if (!observer && cards.size) {
    observer = watch();
    for (const node of cards.keys()) observer.observe(node);
  }
}

export function watchStill(node: Element, show: (near: boolean) => void) {
  if (!cards.size) document.addEventListener('visibilitychange', visibility);
  cards.set(node, show);
  if (!document.hidden) (observer ??= watch()).observe(node);
  return () => {
    cards.delete(node);
    observer?.unobserve(node);
    if (!cards.size) {
      document.removeEventListener('visibilitychange', visibility);
      observer?.disconnect();
      observer = undefined;
    }
  };
}

// A queued still belongs to the mounted card, not to the path. Another card
// can ask for the same file while the first is being removed.
const waiting = new Set<() => Promise<void>>();
let busy = false;

function next() {
  const [start] = waiting;
  if (!start) {
    busy = false;
    return;
  }
  waiting.delete(start);
  start().finally(next);
}

export type StillTask = { cancelled?: Error; interrupt?: (error: Error) => void };

export function queueStill(make: (task: StillTask) => Promise<string>, ready: (thumb: string) => void, failed: () => void) {
  let active: StillTask | undefined;
  async function start() {
    const task: StillTask = {};
    active = task;
    try {
      const thumb = await make(task);
      if (!task.cancelled) ready(thumb);
    } catch {
      if (!task.cancelled) failed();
    } finally {
      active = undefined;
    }
  }

  waiting.add(start);
  if (!busy) {
    busy = true;
    queueMicrotask(next);
  }
  return () => {
    waiting.delete(start);
    if (active && !active.cancelled) {
      active.cancelled = new Error('left card');
      active.interrupt?.(active.cancelled);
    }
  };
}

// A file the player never answers for mustn't hold up every still after it.
const PATIENCE = 15_000;

export function waitForVideo(video: HTMLVideoElement, event: 'loadeddata' | 'seeked', task: StillTask, start: () => void) {
  if (task.cancelled) throw task.cancelled;
  return new Promise<void>((done, fail) => {
    // A still owns its player and has at most one outstanding wait.
    const handler = event === 'loadeddata' ? 'onloadeddata' : 'onseeked';
    const late = setTimeout(() => reject(new Error(`${video.src} gave no ${event} in ${PATIENCE / 1000} s`)), PATIENCE);
    function release() {
      clearTimeout(late);
      video[handler] = null;
      video.onerror = null;
      task.interrupt = undefined;
    }
    function reject(error: unknown) {
      release();
      fail(error);
    }
    video[handler] = () => {
      release();
      done();
    };
    video.onerror = () => reject(new Error(`can't read ${video.src}`));
    task.interrupt = reject;
    try {
      start();
    } catch (error) {
      reject(error);
    }
  });
}

// Each window shares a bounded cache; each mounted card owns its displayed canvas.
// `fill` crops the picture to the box from its middle, as object-fit: cover does, where otherwise all
// of it is drawn as large as fits
export function canvasStills(bitmap: (path: string, cancelled: () => boolean) => Promise<ImageBitmap>, keep = 96, fill = false) {
  // a card's still is drawn into a canvas the size it shows at, whose pixels go with the card; an
  // <img> would leave it decoded at 640 px, with its mip chain, until the window closes. A drawing
  // is copied here once its card goes or draws over it and taken back out when a card shows it
  // again, so a card shown again draws without decoding and no still is held twice. These and the
  // drawings on show make up the last `keep`
  const drawn = new Map<string, ImageBitmap>();
  let showing = 0;
  const freshFit = keep === 0 && !fill; // the screenshot viewer keeps only its visible canvas

  function fitted(width: number, height: number, naturalWidth: number, naturalHeight: number) {
    const scale = Math.min(1, width / naturalWidth, height / naturalHeight);
    return [Math.max(1, Math.round(naturalWidth * scale)), Math.max(1, Math.round(naturalHeight * scale))];
  }

  function trim() {
    for (const [old, gone] of drawn) {
      if (drawn.size + showing <= keep) break;
      drawn.delete(old);
      gone.close();
    }
  }

  function keepDrawn(key: string, copy: ImageBitmap) {
    drawn.get(key)?.close();
    drawn.delete(key);
    drawn.set(key, copy);
    trim();
  }

  // halved while still twice the size it's drawn at, then drawn from there bilinear, as the page
  // shrinks an <img>, at half the cost of a smoothed draw's blend of two levels; the halves go in
  // two canvases emptied after, as a new canvas would keep its pixels until it's collected
  let halves: HTMLCanvasElement[] | undefined;

  function drawSmaller(node: HTMLCanvasElement, picture: ImageBitmap, [x, y, w, h]: number[]) {
    let source: CanvasImageSource = picture;
    let [width, height] = [picture.width, picture.height];
    const fits = () => (w * width) / picture.width >= node.width * 2 && (h * height) / picture.height >= node.height * 2;
    for (let i = 0; fits(); i++) {
      [width, height] = [Math.floor(width / 2), Math.floor(height / 2)];
      // An exact half-size screenshot needs the same bilinear draw, but
      // not a scratch canvas and an extra 1:1 copy of the finished pixels.
      if (freshFit && width === node.width && height === node.height) {
        node.getContext('2d')?.drawImage(source, 0, 0, width, height);
        if (halves) for (const half of halves) half.width = half.height = 0;
        return;
      }
      halves ??= [document.createElement('canvas'), document.createElement('canvas')];
      const half = halves[i % 2];
      [half.width, half.height] = [width, height];
      half.getContext('2d')?.drawImage(source, 0, 0, width, height);
      source = half;
    }
    const [across, down] = [width / picture.width, height / picture.height];
    node.getContext('2d')?.drawImage(source, x * across, y * down, w * across, h * down, 0, 0, node.width, node.height);
    if (halves) for (const half of halves) half.width = half.height = 0;
  }

  // the size each still's box is laid out at, from one observer, as reading it from a card would
  // lay out the whole page for every card. ceri works out the style of every observed box again for
  // each frame, so past their first size only one is watched, and the others again once it changes, as
  // the stills on show are cards of one grid
  const boxes = new Map<Element, (box: DOMRectReadOnly) => boolean>();
  let resizes: ResizeObserver | undefined;
  let watched: Element | undefined;

  function sized(entries: ResizeObserverEntry[]) {
    for (const { target, contentRect } of entries) {
      const changed = boxes.get(target)?.(contentRect);
      if (target !== watched) {
        if (contentRect.width && contentRect.height) resizes?.unobserve(target);
      } else if (changed) {
        for (const other of boxes.keys()) if (other !== target) resizes?.observe(other);
      }
    }
  }

  return function still(node: HTMLCanvasElement, path: string) {
    let box: DOMRectReadOnly | undefined;
    let turn = 0;
    let painted: string | undefined;
    let shot: { path: string; width: number; height: number } | undefined;
    let later: ReturnType<typeof setTimeout> | undefined;

    function show(key: string) {
      if (!painted) showing++;
      painted = key;
      trim();
    }

    // a canvas's pixels are copied when createImageBitmap is called, so it can be emptied or drawn
    // over straight after
    function stash() {
      if (!painted) return;
      const key = painted;
      painted = undefined;
      showing--;
      if (showing < keep && node.width && node.height) createImageBitmap(node).then((copy) => keepDrawn(key, copy));
    }

    async function draw() {
      if (!box?.width || !box.height) return;
      const mine = ++turn;
      const [width, height] = [box.width, box.height].map((side) => Math.max(1, Math.round(side * devicePixelRatio)));
      const key = `${width}x${height} ${path}`;
      // ResizeObserver reports CSS pixels, but two distinct boxes can have the same backing pixels.
      // Still advance the turn: a pending draw at a different size must not replace this one.
      if (painted === key) return;
      if (shot?.path === path) {
        const [fitWidth, fitHeight] = fitted(width, height, shot.width, shot.height);
        // Only the letterbox changed: the existing backing pixels are still exact.
        if (fitWidth === node.width && fitHeight === node.height) {
          show(key);
          return;
        }
      }
      const copy = drawn.get(key);
      if (copy) {
        stash();
        drawn.delete(key);
        node.width = copy.width;
        node.height = copy.height;
        node.getContext('2d')?.drawImage(copy, 0, 0);
        copy.close();
        show(key);
        return;
      }
      const picture = await bitmap(path, () => mine !== turn).catch(() => null);
      if (!picture) return;
      try {
        if (mine !== turn) return;
        stash();
        if (fill) {
          const scale = Math.max(width / picture.width, height / picture.height);
          const [w, h] = [Math.min(picture.width, width / scale), Math.min(picture.height, height / scale)];
          // a picture smaller than its box keeps its own pixels and the page stretches the canvas, as
          // it would an <img>, instead of drawing it larger
          [node.width, node.height] = scale > 1 ? [Math.max(1, Math.round(w)), Math.max(1, Math.round(h))] : [width, height];
          drawSmaller(node, picture, [(picture.width - w) / 2, (picture.height - h) / 2, w, h]);
        } else {
          [node.width, node.height] = fitted(width, height, picture.width, picture.height);
          drawSmaller(node, picture, [0, 0, picture.width, picture.height]);
          if (freshFit) shot = { path, width: picture.width, height: picture.height };
        }
        show(key);
      } finally {
        picture.close();
      }
    }
    boxes.set(node, (next) => {
      if (box?.width === next.width && box.height === next.height) return false;
      const drawing = !!box?.width && !!box.height;
      box = next;
      clearTimeout(later);
      // a box that grows or shrinks with the window is drawn again once it settles
      if (drawing) later = setTimeout(draw, 150);
      else draw();
      return drawing;
    });
    watched ??= node;
    resizes ??= new ResizeObserver(sized);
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
        if (watched === node) {
          [watched] = boxes.keys();
          if (watched) resizes?.observe(watched);
        }
        stash();
        node.width = node.height = 0;
      }
    };
  };
}

// A detached video can still hold its decoder and buffered frames. Reset
// the resource when the editor or hover card goes away, not at a later GC.
export function unloadVideo(node: HTMLVideoElement) {
  return {
    destroy() {
      node.removeAttribute('src');
      node.load();
    }
  };
}
