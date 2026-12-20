// Keep even players waiting on metadata reachable for teardown: a replacement
// can rewrite the same cached WAVs before the previous load has finished.
export function preparePlayers(sources: string[]) {
  const players: HTMLAudioElement[] = [];
  let finish: () => void;
  const ready = new Promise<void>((resolve, reject) => {
    finish = resolve;
    let left = sources.length;
    if (!left) return resolve();
    for (const src of sources) {
      const audio = new Audio();
      players.push(audio);
      audio.onloadedmetadata = () => {
        audio.onloadedmetadata = null;
        audio.onerror = null;
        if (--left === 0) resolve();
      };
      audio.onerror = () => reject(audio.error?.message || "the webview can't play it");
      audio.preload = 'auto';
      audio.src = src;
    }
  });

  function release() {
    // Removing src can stop metadata from ever arriving. Wake the old load so
    // it checks its ticket and exits, even when no more media events fire.
    finish();
    for (const audio of players) {
      audio.onloadedmetadata = null;
      audio.onerror = null;
      audio.pause();
      audio.removeAttribute('src');
      audio.load();
    }
    players.length = 0;
  }
  return { players, ready, release };
}

// Re-anchor only a track that is joining the mix. A mute/solo click should not
// restart decoders for tracks that are already audible and in sync.
export function changeMix(
  lanes: readonly { audio: HTMLAudioElement }[],
  before: readonly number[],
  after: readonly number[],
  time: number,
  start: (audio: HTMLAudioElement, time: number) => void
) {
  for (const i of before) if (!after.includes(i)) lanes[i].audio.pause();
  for (const i of after) {
    const { audio } = lanes[i];
    if (time >= audio.duration) {
      if (!audio.paused) audio.pause();
    } else if (audio.paused || !before.includes(i)) {
      start(audio, time);
    }
  }
}

// Use the same half-open ranges as export: the frame just before an end is kept.
export function loopSeekTarget(parts: readonly (readonly [number, number])[], time: number) {
  const part = parts.find(([, end]) => time < end) ?? parts[0];
  return part && (time < part[0] || time >= part[1]) ? part[0] : undefined;
}

// Put the playhead just into the requested frame. Pointer events can report
// the same paused frame many times; don't queue another decoder seek for it.
export function seekPreview(video: HTMLVideoElement, time: number, fps: number, repeat: boolean) {
  const target = time + 0.25 / fps;
  if (!repeat || !video.paused || video.currentTime !== target) video.currentTime = target;
}
