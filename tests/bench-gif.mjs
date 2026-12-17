// Run from the repository root with Node 24. Optionally compare a trusted older
// checkout: node tests/bench-gif.mjs ../old-clip/web/src/gif.ts
// The fixture supplies decoded pixels. No capture, codecs, disk I/O or GPU is timed.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { gif } from '../web/src/gif.ts';
import { encodeGif } from './fixtures/gif.mjs';

const args = process.argv.slice(2);
const usage = 'usage: node tests/bench-gif.mjs [older-gif.ts]';
if (args.length === 1 && (args[0] === '--help' || args[0] === '-h')) {
  console.log(usage);
  process.exit(0);
}
if (args.length > 1) throw new Error(usage);
const versions = [];
if (args[0]) versions.push(['before', (await import(pathToFileURL(resolve(args[0])).href)).gif]);
versions.push(['current', gif]);
console.log(`Node ${process.versions.node}, ${process.platform}/${process.arch}; 3 warm-ups and 9 timed exports per scene/version.`);

function frames(width, height, count, scene) {
  let seed = 41;
  const base = new Uint8ClampedArray(width * height * 4);
  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      const i = 4 * (y * width + x);
      base[i] = (x * 3 + y * 2 + (x >> 4) * 17) & 255;
      base[i + 1] = (x + y * 4 + (y >> 4) * 13) & 255;
      base[i + 2] = (x * 2 + y * 3 + ((x ^ y) >> 4) * 5) & 255;
      base[i + 3] = 255;
    }
  }
  return Array.from({ length: count }, (_, frame) => {
    if (scene === 'still') return base;
    const rgba = base.slice();
    if (scene === 'dense') {
      for (let i = 0; i < rgba.length; i += 4) {
        seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
        rgba[i] = seed >>> 24;
        rgba[i + 1] = (seed >>> 16) & 255;
        rgba[i + 2] = (seed >>> 8) & 255;
      }
    } else if (scene === 'cursor') {
      const left = 17 + (3 * frame) % (width - 40);
      const top = 15 + (frame >> 2) % (height - 22);
      for (let y = 0; y < 16; y++) for (let x = 0; x <= y / 2; x++) {
        const i = 4 * ((top + y) * width + left + x);
        rgba[i] = rgba[i + 1] = rgba[i + 2] = x === 0 || x === (y >> 1) ? 5 : 245;
      }
    } else {
      const offset = (3 * frame) % width;
      for (let y = 0; y < height; y++) {
        const row = y * width * 4;
        rgba.set(base.subarray(row + offset * 4, row + width * 4), row);
        rgba.set(base.subarray(row, row + offset * 4), row + (width - offset) * 4);
      }
    }
    return rgba;
  });
}

// Alternate revisions and compare the entire GIF on every run. Only report
// measurements; CPU scheduling and graphics backends vary too much for a timing gate.
for (const [scene, width, height, count] of [
  ['dense', 320, 180, 4], ['cursor', 320, 180, 90], ['pan', 320, 180, 45], ['still', 320, 180, 90]
]) {
  const input = frames(width, height, count, scene);
  const options = { width, height, pixels: (frame) => input[frame] };
  const measurements = new Map(versions.map(([name]) => [name, []]));
  let expected, bytes;
  for (let round = -3; round < 9; round++) {
    for (const [name, encode] of round % 2 ? [...versions].reverse() : versions) {
      const start = performance.now();
      const result = await encodeGif(encode, 0, count / 15, options);
      const elapsed = performance.now() - start;
      const hash = createHash('sha256').update(result.data).digest('hex');
      expected ??= hash;
      assert.equal(hash, expected, `${scene}: ${name} returned different encoded bytes`);
      assert.equal(result.progress, 100);
      bytes = result.data.length;
      if (round >= 0) measurements.get(name).push(elapsed);
    }
  }
  const times = [...measurements].map(([name, ms]) => `${name} ${ms.sort((a, b) => a - b)[4].toFixed(2)} ms`);
  console.log(`${scene} ${width}×${height} × ${count} frames: ${times.join(', ')}; ${bytes} bytes, sha256 ${expected}`);
}
