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

// Each resource commits or reports only its own latest response. A slow or
// failed read should not hold another resource's successful snapshot back.
export function refreshReader<T>(
  read: () => Promise<T>,
  show: (value: T, current: () => boolean) => void,
  fail: (reason: unknown) => void
) {
  return libraryRefresh(async (current) => {
    let value: T;
    try {
      value = await read();
    } catch (reason) {
      if (current()) fail(reason);
      return;
    }
    if (current()) show(value, current);
  });
}
