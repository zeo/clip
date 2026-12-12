import assert from 'node:assert/strict';
import test from 'node:test';
import { gif } from '../web/src/gif.ts';

// A one-pixel clip that alternates black and red, or stays still.
async function exportGif(start, end, { fit = 0, still = false } = {}) {
  let frame = 0;
  const video = {
    videoWidth: 1,
    videoHeight: 1,
    set src(_) { queueMicrotask(() => this.onloadeddata()); },
    set currentTime(_) { queueMicrotask(() => this.onseeked()); },
    removeAttribute() {},
    load() {}
  };
  const pen = {
    drawImage() {},
    getImageData: () => ({ data: [still ? 0 : (frame++ % 2) * 255, 0, 0, 255] })
  };
  globalThis.document = { createElement: (tag) => tag === 'video' ? video : { getContext: () => pen } };
  let progress;
  try {
    const bytes = await gif('clip.mp4', { start, end, middle: null, fit }, (pct) => (progress = pct), () => false);
    // Each graphic control extension contains a little-endian delay in centiseconds.
    const data = Buffer.from(bytes);
    const control = Buffer.from([0x21, 0xf9, 4]);
    const delays = [];
    for (let i = data.indexOf(control); i >= 0; i = data.indexOf(control, i + 8)) delays.push(data.readUInt16LE(i + 4));
    return { delays, progress };
  } finally {
    delete globalThis.document;
  }
}

test('GIF holds the last sample until the cut ends at both export rates', async () => {
  assert.deepEqual((await exportGif(5, 5.18)).delays, [7, 6, 5]);
  assert.deepEqual((await exportGif(5, 5.18, { fit: 20e6 })).delays, [10, 8]);
});

test('GIF folds a one-tick tail into the preceding frame and keeps very short cuts playable', async () => {
  assert.deepEqual((await exportGif(0, 0.21, { fit: 20e6 })).delays, [10, 11]);
  assert.deepEqual((await exportGif(0, 1 / 120)).delays, [2]);
  assert.deepEqual((await exportGif(1, 1.2)).delays, [7, 6, 7]);
});

test('GIF keeps the full duration and finishes progress when duplicate frames coalesce', async () => {
  assert.deepEqual(await exportGif(2, 3.25, { still: true }), { delays: [125], progress: 100 });
});
