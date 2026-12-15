// The host can finish a reading after Stop, navigation or a new test.
// Only the latest run may update the meter or request another reading.
export function microphoneTest(read: () => Promise<number>, show: (level: number | null) => void, fail: (e: unknown) => void) {
  let current = 0;

  function stop() {
    current++;
    show(null);
  }

  async function start() {
    const run = ++current;
    show(0);
    const until = Date.now() + 10_000;
    while (Date.now() < until) {
      try {
        const sample = await read();
        if (run !== current) return;
        show(sample);
      } catch (e) {
        if (run !== current) return;
        fail(e);
        break;
      }
    }
    show(null);
  }

  return { start, stop };
}
