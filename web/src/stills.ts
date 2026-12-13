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
