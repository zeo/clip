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
