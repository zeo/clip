import assert from 'node:assert/strict';
import test from 'node:test';
import { createHash } from 'node:crypto';
import { gif } from '../web/src/gif.ts';

async function encodeGif(start, end, { fit = 0, still = false, width = 1, height = 1, pixels, onprogress } = {}) {
  let frame = 0;
  const video = {
    videoWidth: width,
    videoHeight: height,
    set src(_) { queueMicrotask(() => this.onloadeddata()); },
    set currentTime(_) { queueMicrotask(() => this.onseeked()); },
    removeAttribute() {},
    load() {}
  };
  const pen = {
    drawImage() {},
    getImageData: () => ({ data: pixels ? pixels(frame++) : [still ? 0 : (frame++ % 2) * 255, 0, 0, 255] })
  };
  globalThis.document = { createElement: (tag) => tag === 'video' ? video : { getContext: () => pen } };
  let progress;
  try {
    const report = (pct) => {
      progress = pct;
      onprogress?.(pct);
    };
    const bytes = await gif('clip.mp4', { start, end, middle: null, fit }, report, () => false);
    return { data: Buffer.from(bytes), progress };
  } finally {
    delete globalThis.document;
  }
}

// A one-pixel clip that alternates black and red, or stays still.
async function exportGif(start, end, options) {
  const { data, progress } = await encodeGif(start, end, options);
  // Each graphic control extension contains a little-endian delay in centiseconds.
  const control = Buffer.from([0x21, 0xf9, 4]);
  const delays = [];
  for (let i = data.indexOf(control); i >= 0; i = data.indexOf(control, i + 8)) delays.push(data.readUInt16LE(i + 4));
  return { delays, progress };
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

test('GIF preserves packed bytes through dictionary resets, sparse updates and repeated frames', async () => {
  const width = 257;
  const height = 129;
  const rgba = new Uint8ClampedArray(width * height * 4);
  let seed = 42;
  const pixels = (frame) => {
    if (frame === 0 || frame === 3) {
      // High entropy drives LZW to 12 bits and forces multiple clears and full sub-blocks.
      for (let i = 0; i < rgba.length; i += 4) {
        seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
        rgba[i] = seed >>> 24;
        rgba[i + 1] = (seed >>> 16) & 255;
        rgba[i + 2] = (seed >>> 8) & 255;
        rgba[i + 3] = 255;
      }
    } else if (frame === 1) {
      rgba[(73 * width + 6) * 4] ^= 255;
      rgba[(75 * width + 17) * 4 + 2] ^= 255;
    }
    return rgba;
  };
  const { data, progress } = await encodeGif(0, 4 / 15, { width, height, pixels });
  assert.equal(progress, 100);
  // Frozen output of the original encoder, including palette, delays and transparency.
  assert.equal(createHash('sha256').update(data).digest('hex'), 'd17aabdd04a9f9f829ec1cea0eef0e09c47ec809e18922baf1c645824d1f5b5c');
});

test('GIF skips still rows between overlays without losing a later change in the gap', async () => {
  const width = 64;
  const height = 48;
  const rgba = new Uint8ClampedArray(width * height * 4);
  const pixels = (frame) => {
    const paint = (x, y, value) => {
      const i = (y * width + x) * 4;
      rgba[i] = value;
      rgba[i + 3] = 255;
    };
    if (frame === 0) {
      for (let y = 0; y < height; y++) for (let x = 0; x < width; x++) paint(x, y, y * 4);
    } else if (frame !== 3 && frame !== 6) {
      paint(3, 0, frame % 2 ? 255 : 0);
      paint(56, height - 1, frame % 2 ? 0 : 255);
      if (frame === 2 || frame === 5) paint(17, 26, frame === 2 ? 255 : 104);
    }
    return rgba;
  };
  const { data, progress } = await encodeGif(0, 7 / 15, { width, height, pixels });
  assert.equal(progress, 100);
  // Frozen baseline covers palette, transparency, the middle edit and duplicate delays.
  assert.equal(createHash('sha256').update(data).digest('hex'), '97bb215ef201c1d5013189aade100b8e13ff685e6dacce6f4a3348356e1bcf94');
});

test('GIF preserves packed output for dense colors in a narrow green band', async () => {
  const width = 128, height = 48;
  const pixels = (frame) => {
    const rgba = new Uint8ClampedArray(width * height * 4);
    for (let p = 0; p < width * height; p++) {
      const t = (p * 15107 + frame * 1777) & 32767;
      rgba[4 * p] = ((t >> 10) << 3) + 4;
      rgba[4 * p + 1] = 100 + ((t >> 5) & 7) * 7;
      rgba[4 * p + 2] = ((t & 31) << 3) + 4;
      rgba[4 * p + 3] = 255;
    }
    return rgba;
  };
  const { data } = await encodeGif(0, 4 / 15, { width, height, pixels });
  assert.equal(createHash('sha256').update(data).digest('hex'), '6fb3403c041e276fe0eb6ef21ba0d5f538d26e076745582e69f9093c2901f6f9');
});

test('GIF keeps tied palette splits stable across all 32,768 colors', async () => {
  const width = 256;
  const height = 128;
  const rgba = new Uint8ClampedArray(width * height * 4);
  const pixels = (frame) => {
    // Shift each color through all four dither positions in its row.
    for (let p = 0; p < width * height; p++) {
      const key = (p & ~255) | ((p + frame) & 255);
      rgba[4 * p] = ((key >> 10) << 3) + 4;
      rgba[4 * p + 1] = (((key >> 5) & 31) << 3) + 4;
      rgba[4 * p + 2] = ((key & 31) << 3) + 4;
      rgba[4 * p + 3] = 255;
    }
    return rgba;
  };
  const { data } = await encodeGif(0, 4 / 15, { width, height, pixels });
  assert.equal(createHash('sha256').update(data).digest('hex'), '8d85dce344ccf5ec53e6426e82ebde2c7bce0efbe3b03a8b321bfdadbf059bd1');
});

test('GIF holds a large first frame across output growth and a multi-byte delay', async () => {
  const width = 320;
  const height = 240;
  const rgba = new Uint8ClampedArray(width * height * 4);
  let seed = 42;
  for (let i = 0; i < rgba.length; i += 4) {
    seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
    rgba[i] = seed >>> 24;
    rgba[i + 1] = (seed >>> 16) & 255;
    rgba[i + 2] = (seed >>> 8) & 255;
    rgba[i + 3] = 255;
  }
  const { data } = await encodeGif(0, 3.25, { width, height, pixels: () => rgba });
  assert.ok(data.length > 65536);
  const control = data.indexOf(Buffer.from([0x21, 0xf9, 4, 0x05]));
  assert.notEqual(control, -1);
  assert.equal(data.readUInt16LE(control + 4), 325);
});

// Count allocated 16-bit samples, not noisy process memory or wall time.
function sampleCounter(t) {
  const Original = globalThis.Uint16Array;
  let allocated = 0;
  t.after(() => { globalThis.Uint16Array = Original; });
  globalThis.Uint16Array = class extends Original {
    constructor(...args) {
      super(...args);
      if (!(args[0] instanceof ArrayBuffer)) allocated += this.length;
    }
  };
  return () => allocated;
}

test('GIF packs narrow row spans and preserves gaps, screen edges and duplicate delays', async (t) => {
  const width = 480;
  const height = 270;
  const rgba = new Uint8ClampedArray(width * height * 4);
  const pixels = (frame) => {
    if (frame === 0 || frame === 5) return rgba;
    for (let y = 0; y < height; y++) {
      const x = y % 2 ? width - 1 : 0;
      rgba[4 * (y * width + x)] ^= 255;
      if (frame === 2) rgba[4 * (y * width + 200)] = 128;
    }
    return rgba;
  };
  const samples = sampleCounter(t);
  const { data } = await encodeGif(0, 10 / 15, { width, height, pixels });
  assert.equal(createHash('sha256').update(data).digest('hex'), 'ee2057cbe43e5b9d30f9036b7c24b06627f866eb98ce8207ecc8867362ba05c7');
  // Room for the screen, first frame, wider second change and palette scratch.
  assert.ok(samples() < 4 * width * height, `allocated ${samples()} samples`);
});

test('GIF skips unchanged gaps within a row and keeps changes across stripes', async (t) => {
  const width = 480;
  const height = 64;
  const rgba = new Uint8ClampedArray(width * height * 4);
  const pixels = (frame) => {
    if (frame === 5) return rgba;
    for (let y = 0; y < height; y++) {
      const row = y * width;
      for (const x of [0, 130, 299, 440, 461, 479]) rgba[(row + x) * 4] ^= 255;
      if (frame === 2 || frame === 7) rgba[(row + 170) * 4 + 1] ^= 255;
    }
    return rgba;
  };
  const samples = sampleCounter(t);
  const { data } = await encodeGif(0, 10 / 15, { width, height, pixels });
  assert.equal(createHash('sha256').update(data).digest('hex'), 'e14dd35c71054215d22444aa28f585cbbacc0c829f3a5dffa361835cc7b315ea');
  assert.ok(samples() < 5 * width * height, `allocated ${samples()} samples`);
});

test('GIF fit stops doomed attempts but keeps the best fitting resolution and exact byte limits', async () => {
  const width = 480;
  const height = 16;
  const pixels = (frame) => {
    // Replay the same ten samples when the encoder retries at a smaller size.
    const data = new Uint8ClampedArray(width * height * 4);
    for (let i = 0; i < data.length; i += 4) {
      data[i] = (i / 4 + frame % 10) % 256;
      data[i + 3] = 255;
    }
    return data;
  };
  // Exact sizes and hashes of the complete attempts before early exit.
  for (const [fit, hash] of [
    [15524, 'e4e7eb0bc691542697f1f58d62726f22bef6398ed39fc21c25b44c4b19026f23'],
    [10195, '8444dcfea568b49c915d5821873e1313016923d3a6cdcbdd63fea49ab37c03fb'],
    [8773, '37532da6bf22b69d990ef16eb730bc861d8d300ea88b2db3d8e189fdffc2a526']
  ]) {
    const { data, progress } = await encodeGif(0, 1, { width, height, pixels, fit });
    assert.equal(progress, 100);
    assert.equal(data.length, fit);
    assert.equal(createHash('sha256').update(data).digest('hex'), hash);
  }
  // With no room even for a header, neither pass should encode a second frame.
  const reports = [];
  await assert.rejects(encodeGif(0, 1, { width, height, pixels, fit: 1, onprogress: (p) => reports.push(p) }), /trim it shorter/);
  assert.ok(Math.max(...reports) <= 80);
});
