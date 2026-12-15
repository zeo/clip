// Every notification invalidates the snapshot, including one still being read.
// Fold bursts into one trailing scan. Callers that await a refresh (e.g. after
// a rename) must wait for that scan too, not the superseded one.
export function libraryRefresh(scan: (current: () => boolean) => Promise<void>) {
  let version = 0;
  let active: Promise<void> | undefined;

  async function drain() {
    try {
      for (;;) {
        const requested = version;
        await scan(() => requested === version);
        if (requested === version) return;
      }
    } finally {
      active = undefined;
    }
  }

  return () => {
    version++;
    // A group of synchronous edits needs just one read from the start.
    return (active ??= Promise.resolve().then(drain));
  };
}
