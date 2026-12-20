// animated gifs drawn from a clip in the webview, so nothing new ships in the binary

export const LONGEST = 15;
export const CANCELLED = 'the export was cancelled';

export type Cut = { start: number; end: number; middle: number | null; fit: number };

// biggest edge in px and frames a second, best first
const RUNGS = [
  { edge: 480, fps: 15 },
  { edge: 480, fps: 10 },
  { edge: 360, fps: 10 },
  { edge: 320, fps: 10 }
];
const CLEAR = 255;
// The LZW dictionary assigns at most 3838 phrases between clears. Keep the table under half full.
const TABLE_BITS = 13;
// 4x4 ordered dither, a fixed pattern keeps still areas the same from frame to frame
const BAYER = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5].map((v) => (v - 7.5) * 1.2);

class Bytes {
  data = new Uint8Array(1 << 16);
  length = 0;
  byte(b: number) {
    if (this.length === this.data.length) {
      // Cap spare capacity for large clips instead of doubling past tens of MiB.
      const grown = new Uint8Array(this.length + Math.min(this.length, 8 << 20));
      grown.set(this.data);
      this.data = grown;
    }
    this.data[this.length++] = b;
  }
  put(...bytes: number[]) {
    for (const b of bytes) this.byte(b);
  }
  word(n: number) {
    this.put(n & 255, n >> 8);
  }
  view = () => this.data.subarray(0, this.length);
}

export type GifTask = { cancelled: boolean; interrupt?: () => void };

// Each export owns its media element. A stalled load or seek must not need
// another media event before Cancel can release the player.
const tasks = new WeakMap<HTMLVideoElement, GifTask>();

export function cancelGif(task: GifTask) {
  task.cancelled = true;
  task.interrupt?.();
}

export async function gif(src: string, cut: Cut, progress: (pct: number) => void, control: (() => boolean) | GifTask) {
  const task = typeof control === 'function' ? undefined : control;
  const cancelled = typeof control === 'function' ? control : () => control.cancelled;
  const video = document.createElement('video');
  video.crossOrigin = 'anonymous';
  video.muted = true;
  video.preload = 'auto';
  if (task) tasks.set(video, task);
  try {
    if (cancelled()) throw CANCELLED;
    await new Promise<void>((done, fail) => {
      if (task) task.interrupt = () => fail(CANCELLED);
      video.onloadeddata = () => done();
      video.onerror = () => fail("couldn't open the clip");
      video.src = src;
    });
    const last = RUNGS.length - 1;
    const rate = (r: (typeof RUNGS)[number]) => r.fps * r.edge * r.edge;
    let rung = cut.fit ? 1 : 0;
    for (;;) {
      const { edge, fps } = RUNGS[rung];
      // Once even the second-smallest rung no longer fits the estimate,
      // more bytes cannot change which size to try next. On the final
      // two rungs there's at most one choice as soon as we exceed fit.
      const limit = rung >= last - 1 ? cut.fit : Math.ceil((rate(RUNGS[rung]) * cut.fit) / rate(RUNGS[last - 1]));
      const out = await encode(video, cut, edge, fps, limit, progress, cancelled);
      if (out && (!cut.fit || out.length <= cut.fit)) {
        progress(100);
        return out;
      }
      if (rung === last) {
        throw `couldn't get the gif under ${Math.round(cut.fit / 1e6)} MB, trim it shorter or pick a bigger size`;
      }
      const room = out ? (rate(RUNGS[rung]) * cut.fit) / out.length : 0;
      const smaller = RUNGS.findIndex((r, i) => i > rung && rate(r) <= room);
      rung = smaller === -1 ? last : smaller;
    }
  } finally {
    if (task) {
      task.interrupt = undefined;
      tasks.delete(video);
    }
    video.onloadeddata = video.onseeked = video.onerror = null;
    video.removeAttribute('src');
    video.load();
  }
}

async function encode(
  video: HTMLVideoElement,
  cut: Cut,
  edge: number,
  fps: number,
  limit: number,
  progress: (pct: number) => void,
  cancelled: () => boolean
) {
  const narrow = cut.middle === null ? 1 : Math.min(1, (video.videoHeight * 9) / 16 / video.videoWidth);
  const sw = video.videoWidth * narrow;
  const sx = cut.middle === null ? 0 : Math.min(video.videoWidth - sw, Math.max(0, (cut.middle - narrow / 2) * video.videoWidth));
  const scale = Math.min(1, edge / Math.max(sw, video.videoHeight));
  const width = Math.max(1, Math.round(sw * scale));
  const height = Math.max(1, Math.round(video.videoHeight * scale));
  const canvas = document.createElement('canvas');
  canvas.width = width;
  canvas.height = height;
  const pen = canvas.getContext('2d', { willReadFrequently: true })!;
  pen.imageSmoothingQuality = 'high';

  // Keep the cut's end in GIF centiseconds, even between sample times.
  const ticks = (frame: number) => Math.round((100 * frame) / fps);
  const duration = Math.max(2, Math.round(100 * (cut.end - cut.start)));
  let count = Math.max(1, Math.ceil((cut.end - cut.start) * fps));
  // Players often stretch 0 or 1 tick to 100 ms. Hold the previous frame for that tail instead.
  if (count > 1 && duration - ticks(count - 1) < 2) count--;
  // Keep separate spans for overlays far apart on the same row. Bound
  // the metadata even on noisy frames, with no gap checks per pixel.
  const frames: { top: number; spans: Uint16Array | null; keys: Uint16Array }[] = [];
  const stripe = 128;
  const spans = new Uint16Array(3 * Math.ceil(width / stripe) * height);
  const screen = new Uint16Array(width * height);
  // One lookup per channel for each of the 16 positions in the dither pattern.
  const quant = new Uint8Array(16 * 256);
  for (let i = 0; i < quant.length; i++) quant[i] = Math.min(31, Math.max(0, ((i & 255) + BAYER[i >> 8]) >> 3));
  // like ffmpeg's stats_mode=diff, the palette goes to what moves
  const counts = new Uint32Array(1 << 15);
  for (let i = 0; i < count; i++) {
    if (cancelled()) throw CANCELLED;
    await seek(video, Math.min(cut.start + i / fps, cut.end - 0.001));
    pen.drawImage(video, sx, 0, sw, video.videoHeight, 0, 0, width, height);
    const rgba = pen.getImageData(0, 0, width, height).data;
    let used = 0;
    let length = 0;
    for (let y = 0, p = 0; y < height; y++) {
      for (let x = 0; x < width;) {
        const stop = Math.min(x + stripe, width);
        let first = width;
        let end = 0;
        for (; x < stop; x++, p++) {
          const d = ((y & 3) << 10) | ((x & 3) << 8);
          const key = (quant[d | rgba[p * 4]] << 10) | (quant[d | rgba[p * 4 + 1]] << 5) | quant[d | rgba[p * 4 + 2]];
          if (i && screen[p] === key) continue;
          screen[p] = key;
          counts[key]++;
          if (x < first) first = x;
          end = x + 1;
        }
        if (end) {
          // Bridge gaps that cost no more than a new (row, first, end) triple.
          if (used && spans[used - 3] === y && first - spans[used - 1] <= 3) {
            length += end - spans[used - 1];
            spans[used - 1] = end;
          } else {
            spans[used++] = y;
            spans[used++] = first;
            spans[used++] = end;
            length += end - first;
          }
        }
      }
    }
    const top = used ? spans[0] : 0;
    const end = used ? spans[used - 3] + 1 : 0;
    // Keep a single slice unless packing halves storage, including span metadata.
    if (!used || (end - top) * width < 2 * (length + used)) {
      frames.push({ top, spans: null, keys: screen.slice(top * width, end * width) });
    } else {
      const keys = new Uint16Array(length);
      for (let j = 0, write = 0; j < used; j += 3) {
        const row = spans[j] * width;
        const first = spans[j + 1];
        const end = spans[j + 2];
        for (let x = first; x < end; x++) keys[write++] = screen[row + x];
      }
      frames.push({ top, spans: spans.slice(0, used), keys });
    }
    progress(Math.round((80 * (i + 1)) / count));
  }

  const palette = median(counts, CLEAR);
  const nearest = new Uint8Array(counts.length).fill(CLEAR);
  const lookup = paletteLookup(palette);

  const out = new Bytes();
  const codes = new Uint32Array(1 << TABLE_BITS);
  out.put(...[...'GIF89a'].map((c) => c.charCodeAt(0)));
  out.word(width);
  out.word(height);
  out.put(0xf7, 0, 0);
  for (let i = 0; i < 768; i++) out.byte(palette[i] ?? 0);
  out.put(0x21, 0xff, 11, ...[...'NETSCAPE2.0'].map((c) => c.charCodeAt(0)), 3, 1, 0, 0, 0);

  // Each sampled frame owns its keys. Reuse the 16-bit screen as two
  // 8-bit maps: the last displayed colors and the current changes.
  const shown = new Uint8Array(screen.buffer, 0, screen.length).fill(CLEAR);
  const pixels = new Uint8Array(screen.buffer, screen.length);
  // Encode changed pixels immediately, then patch the delay when we know
  // how many duplicate samples follow. Keep an offset: the output can grow.
  let delayAt = -1;
  let since = 0;
  const hold = (upto: number) => {
    if (delayAt < 0) return;
    const delay = (upto === count ? duration : ticks(upto)) - ticks(since);
    out.data[delayAt] = delay & 255;
    out.data[delayAt + 1] = delay >> 8;
  };
  for (let i = 0; i < frames.length; i++) {
    if (cancelled()) throw CANCELLED;
    const frame = frames[i];
    // Sparse frames skip pixels inside the rectangle. Clear their stale values.
    if (frame.spans) {
      const last = frame.spans[frame.spans.length - 3];
      pixels.fill(CLEAR, frame.top * width, (last + 1) * width);
    }
    let [left, top, right, bottom] = [width, height, -1, -1];
    for (let j = 0, read = 0; read < frame.keys.length; j++) {
      const y = frame.spans ? frame.spans[3 * j] : frame.top + j;
      const first = frame.spans ? frame.spans[3 * j + 1] : 0;
      const end = frame.spans ? frame.spans[3 * j + 2] : width;
      for (let x = first, p = y * width + first; x < end; x++, p++) {
        const key = frame.keys[read++];
        let k = nearest[key];
        if (k === CLEAR) k = nearest[key] = lookup(key);
        if (shown[p] === k) {
          pixels[p] = CLEAR;
          continue;
        }
        shown[p] = pixels[p] = k;
        if (x < left) left = x;
        if (x > right) right = x;
        if (y < top) top = y;
        bottom = y;
      }
    }
    // A 15 s, 480×270 export can hold 55 MiB in sampled frames. Release each as the output grows.
    frame.spans = null;
    const buffer = frame.keys.buffer;
    if ('transfer' in buffer && typeof buffer.transfer === 'function') buffer.transfer(0);
    else frame.keys = new Uint16Array(0);
    progress(80 + Math.floor((20 * i) / frames.length));
    if (right < 0) continue;
    const w = right - left + 1;
    const h = bottom - top + 1;
    hold(i);
    since = i;
    out.put(0x21, 0xf9, 4, 0x05);
    delayAt = out.length;
    out.word(0);
    out.put(CLEAR, 0, 0x2c);
    out.word(left);
    out.word(top);
    out.word(w);
    out.word(h);
    out.put(0);
    // Compact partial-width rows in place, always toward the start.
    const start = top * width + left;
    if (w !== width) {
      for (let y = 1; y < h; y++) {
        const row = start + y * width;
        pixels.copyWithin(start + y * w, row, row + w);
      }
    }
    lzw(pixels.subarray(start, start + w * h), out, codes);
    if (limit && out.length > limit) return null;
  }
  hold(frames.length);
  out.put(0x3b);
  return out.view();
}

function seek(video: HTMLVideoElement, t: number) {
  return new Promise<void>((done, fail) => {
    const task = tasks.get(video);
    if (task) task.interrupt = () => fail(CANCELLED);
    video.onseeked = () => done();
    video.onerror = () => fail("couldn't read the clip");
    video.currentTime = t;
  });
}

// Look up a color only on the first frame that needs it. Palette ties keep the
// earliest index, which matters to both displayed pixels and encoded deltas.
function paletteLookup(palette: number[]) {
  // Don't build an index for flat or tiny exports. Dense exports pay at most
  // 32 × 255 bytes of neighborhood entries, made only for green rows they use.
  const neighborhoods: Uint8Array[] = [];
  let misses = 0;
  return (key: number) => {
    const r = ((key >> 10) << 3) + 4;
    const g = (((key >> 5) & 31) << 3) + 4;
    const b = ((key & 31) << 3) + 4;
    let best = 0;
    let gap = Infinity;
    // For dense palettes, visit entries in increasing green distance. The green
    // term alone bounds the full distance, so later entries can no longer win.
    if (++misses > 512) {
      const row = (key >> 5) & 31;
      let order = neighborhoods[row];
      if (!order) {
        order = Uint8Array.from({ length: palette.length / 3 }, (_, k) => k);
        order.sort((a, b) => Math.abs(palette[a * 3 + 1] - g) - Math.abs(palette[b * 3 + 1] - g));
        neighborhoods[row] = order;
      }
      for (let j = 0; j < order.length; j++) {
        const k = order[j];
        const i = k * 3;
        const green = 4 * (palette[i + 1] - g) ** 2;
        if (green > gap) break;
        const d = green + 2 * (palette[i] - r) ** 2 + 3 * (palette[i + 2] - b) ** 2;
        if (d < gap || (d === gap && k < best)) {
          gap = d;
          best = k;
        }
      }
      return best;
    }
    for (let i = 0; i < palette.length; i += 3) {
      const d = 2 * (palette[i] - r) ** 2 + 4 * (palette[i + 1] - g) ** 2 + 3 * (palette[i + 2] - b) ** 2;
      if (d < gap) [gap, best] = [d, i / 3];
    }
    return best;
  };
}

// median cut over 5 bit a channel colors, weighted by how often each shows up
function median(counts: Uint32Array, size: number) {
  const channel = (key: number, c: number) => (key >> (10 - 5 * c)) & 31;
  // The 32,768 possible colors and their offsets fit in 16 bits. Split
  // ranges of this one list instead of copying both halves of every box.
  const keys = new Uint16Array(counts.length);
  let length = 0;
  for (let key = 0; key < counts.length; key++) if (counts[key]) keys[length++] = key;
  // A box's channel and score don't change until it splits. Compute them just once.
  const boxFor = (start: number, end: number) => {
    let weight = 0;
    let lowR = 31, lowG = 31, lowB = 31;
    let highR = 0, highG = 0, highB = 0;
    for (let i = start; i < end; i++) {
      const key = keys[i];
      weight += counts[key];
      const r = key >> 10, g = (key >> 5) & 31, b = key & 31;
      if (r < lowR) lowR = r;
      if (r > highR) highR = r;
      if (g < lowG) lowG = g;
      if (g > highG) highG = g;
      if (b < lowB) lowB = b;
      if (b > highB) highB = b;
    }
    // Visit channels in the original order, so equal ranges split on the
    // same channel and put the same colors on either side of the median.
    let c = 0, range = highR - lowR;
    if (highG - lowG > range) { c = 1; range = highG - lowG; }
    if (highB - lowB > range) { c = 2; range = highB - lowB; }
    return { start, end, weight, c, score: end - start > 1 ? weight * (range + 1) : 0 };
  };
  const boxes = [boxFor(0, length)];
  const offsets = new Uint16Array(33);
  const sorted = new Uint16Array(length);
  while (boxes.length < size) {
    let pick = -1;
    let score = 0;
    boxes.forEach((box, i) => {
      if (box.score > score) [score, pick] = [box.score, i];
    });
    if (pick < 0) break;
    const { c, start, end, weight } = boxes[pick];
    // Stable counting sort on a 5-bit channel. Preserving ties matters:
    // the same colors must land on each side of the weighted median.
    offsets.fill(0);
    for (let i = start; i < end; i++) offsets[channel(keys[i], c) + 1]++;
    for (let i = 1; i < offsets.length; i++) offsets[i] += offsets[i - 1];
    for (let i = start; i < end; i++) sorted[offsets[channel(keys[i], c)]++] = keys[i];
    keys.set(sorted.subarray(0, end - start), start);
    let half = 0;
    let cut = start;
    while (cut < end - 1 && half + counts[keys[cut]] <= weight / 2) half += counts[keys[cut++]];
    cut = Math.max(start + 1, cut);
    boxes.splice(pick, 1, boxFor(start, cut), boxFor(cut, end));
  }
  const palette: number[] = [];
  for (const box of boxes) {
    let r = 0, g = 0, b = 0;
    for (let i = box.start; i < box.end; i++) {
      const key = keys[i], weight = counts[key];
      r += (((key >> 10) << 3) + 4) * weight;
      g += ((((key >> 5) & 31) << 3) + 4) * weight;
      b += (((key & 31) << 3) + 4) * weight;
    }
    const weight = box.weight || 1;
    palette.push(Math.round(r / weight), Math.round(g / weight), Math.round(b / weight));
  }
  if (!palette.length) palette.push(0, 0, 0);
  return palette;
}

// gif's variable width lzw, codes grow to 12 bits and the table starts over when it fills
function lzw(pixels: Uint8Array, out: Bytes, codes: Uint32Array) {
  const clear = 256;
  codes.fill(0);
  // Write GIF data sub-blocks in place. Only the last one may have fewer than 255 bytes.
  out.byte(8);
  let block = out.length;
  out.byte(255);
  const write = (value: number) => {
    if (out.length - block === 256) {
      block = out.length;
      out.byte(255);
    }
    out.byte(value);
  };
  let size = 9;
  let next = 258;
  let bits = 0;
  let held = 0;
  const emit = (code: number) => {
    held |= code << bits;
    bits += size;
    while (bits >= 8) {
      write(held & 255);
      held >>>= 8;
      bits -= 8;
    }
  };
  emit(clear);
  let prefix = pixels[0];
  for (let i = 1; i < pixels.length; i++) {
    const k = pixels[i];
    const key = (prefix << 8) | k;
    // Pack the 20-bit key and 12-bit code. No assigned code is zero.
    let slot = Math.imul(key, 0x9e3779b1) >>> (32 - TABLE_BITS);
    while (codes[slot] && (codes[slot] >>> 12) !== key) slot = (slot + 1) & (codes.length - 1);
    if (codes[slot]) {
      prefix = codes[slot] & 4095;
      continue;
    }
    emit(prefix);
    if (next === 4096) {
      emit(clear);
      codes.fill(0);
      size = 9;
      next = 258;
    } else {
      if (next >= 1 << size) size++;
      codes[slot] = (key << 12) | next++;
    }
    prefix = k;
  }
  emit(prefix);
  emit(clear + 1);
  if (bits > 0) write(held & 255);
  out.data[block] = out.length - block - 1;
  out.byte(0);
}
