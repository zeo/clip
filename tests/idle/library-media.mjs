// Read and replace only generated recordings in the disposable Windows
// profile. The native app still answers its ordinary "clips" command.
import assert from 'node:assert/strict';
import { mkdirSync, readFileSync, renameSync, statSync, utimesSync, writeFileSync } from 'node:fs';
import { win32 } from 'node:path';

if (process.platform !== 'win32' || process.env.GITHUB_ACTIONS !== 'true' || process.env.RUNNER_ENVIRONMENT !== 'github-hosted') {
  throw new Error('The generated-media pilot requires the isolated Windows runner');
}
const [, , mode, root, portArg] = process.argv;
const temp = process.env.RUNNER_TEMP && win32.resolve(process.env.RUNNER_TEMP).toLowerCase();
if (!root || !temp || !win32.isAbsolute(root) || win32.dirname(win32.resolve(root)).toLowerCase() !== temp ||
    !/^clip-recorder-idle-[a-f0-9]{32}$/.test(win32.basename(root))) throw new Error('Invalid generated profile root');

const perRoot = 48;
const date = new Date('2020-06-01T12:00:00Z'); // stays off Home's recent shelf, so video previews do not interfere
const sample = readFileSync(new URL('./preview.mp4', import.meta.url));
if (sample.length * (perRoot * 2 + 1) > 1024 * 1024) throw new Error('Generated-media pilot exceeds one MiB');
const title = (side, i) => (side === 'owned' ? 'Owned' : 'External') + ' fixture ' + i;
const pathFor = (side, i, name = title(side, i)) => win32.join(root, side, 'Game ' + (i % 4), name + '.mp4');

function child(data, start, end, kind) {
  for (let at = start; at + 8 <= end;) {
    const bytes = data.readUInt32BE(at);
    if (bytes < 8 || at + bytes > end) throw new Error('Unexpected sample MP4 box');
    if (data.toString('ascii', at + 4, at + 8) === kind) return [at + 8, at + bytes];
    at += bytes;
  }
  throw new Error('Expected sample MP4 box is missing');
}

function slowerSample(data) {
  // Retiming this synthetic video changes its duration and FPS without
  // changing any sample bytes, file length, or box offsets.
  const result = Buffer.from(data);
  const movie = child(result, 0, result.length, 'moov');
  const track = child(result, ...movie, 'trak');
  const media = child(result, ...track, 'mdia');
  for (const [at, end] of [child(result, ...movie, 'mvhd'), child(result, ...media, 'mdhd')]) {
    const version = result[at];
    if (version !== 0 && version !== 1) throw new Error('Unexpected time header version');
    const scale = at + (version === 1 ? 20 : 12);
    if (scale + 4 > end) throw new Error('Short time header');
    const rate = result.readUInt32BE(scale);
    if (!rate || rate % 2) throw new Error('Sample timescale cannot be halved');
    result.writeUInt32BE(rate / 2, scale);
  }
  return result;
}

function seed() {
  for (const side of ['owned', 'external']) {
    mkdirSync(win32.join(root, side));
    for (let group = 0; group < 4; group++) mkdirSync(win32.join(root, side, 'Game ' + group));
    for (let i = 0; i < perRoot; i++) {
      const file = pathFor(side, i);
      writeFileSync(file, sample, { flag: 'wx' });
      utimesSync(file, date, date);
    }
  }
  // Existing library semantics keep the owned file when an external
  // recording has the exact same name and length.
  const duplicate = pathFor('external', 0, title('owned', 0));
  writeFileSync(duplicate, sample, { flag: 'wx' });
  utimesSync(duplicate, date, date);
}

const port = Number(portArg);
const timeout = 5000;
async function connect() {
  if (!Number.isInteger(port) || port < 1024 || port > 65535) throw new Error('Invalid fixture inspector port');
  const response = await fetch('http://127.0.0.1:' + port + '/json/list', {
    signal: AbortSignal.timeout(timeout), redirect: 'error'
  });
  const targets = await response.json();
  const pages = targets.filter((target) => target.type === 'page' && new URL(target.url).origin === 'https://app.ceri.invalid');
  if (pages.length !== 1) throw new Error('No single generated-profile window');
  const endpoint = new URL(pages[0].webSocketDebuggerUrl);
  if (endpoint.protocol !== 'ws:' || endpoint.hostname !== '127.0.0.1' || Number(endpoint.port) !== port ||
      !/^\/devtools\/page\/\d+$/.test(endpoint.pathname) || endpoint.username || endpoint.password || endpoint.search || endpoint.hash) {
    throw new Error('Unexpected fixture inspector endpoint');
  }
  const ws = new WebSocket(endpoint);
  await new Promise((resolve, reject) => {
    const late = setTimeout(() => reject(new Error('Fixture inspector timed out')), timeout);
    ws.addEventListener('open', () => { clearTimeout(late); resolve(); }, { once: true });
    ws.addEventListener('error', () => { clearTimeout(late); reject(new Error('Fixture inspector failed')); }, { once: true });
  });
  let next = 0;
  return {
    close: () => ws.close(),
    evaluate(expression) {
      return new Promise((resolve, reject) => {
        const id = ++next;
        function receive(event) {
          const message = JSON.parse(event.data);
          if (message.id !== id) return;
          clearTimeout(late);
          ws.removeEventListener('message', receive);
          if (message.error || message.result?.exceptionDetails) reject(new Error('Generated-profile clips command failed'));
          else resolve(message.result?.result?.value);
        }
        const late = setTimeout(() => {
          ws.removeEventListener('message', receive);
          reject(new Error('Generated-profile clips command timed out'));
        }, timeout);
        ws.addEventListener('message', receive);
        ws.send(JSON.stringify({
          id, method: 'Runtime.evaluate', params: { expression, returnByValue: true, awaitPromise: true }
        }));
      });
    }
  };
}

const list = '(async () => { const rows = await window.ceri.invoke("clips");' +
  'return rows.map(r => [r.name, r.source ?? null, r.kind, r.bytes, r.modified, r.seconds, r.fps]); })()';
function check(rows, changed = new Set()) {
  assert.equal(rows?.length, perRoot * 2, 'expected both roots with the external duplicate dropped');
  const found = new Map(rows.map(([name, ...values]) => [name, values]));
  assert.equal(found.size, rows.length, 'each fixture name should occur once');
  for (const side of ['owned', 'external']) {
    for (let i = 0; i < perRoot; i++) {
      const name = title(side, i);
      const row = found.get(name);
      assert.ok(row, 'a generated clip is missing');
      const [source, kind, size, modified, seconds, fps] = row;
      const slow = changed.has(name);
      assert.equal(source, side === 'owned' ? null : 'external');
      assert.equal(kind, 'clip');
      assert.equal(size, sample.length);
      assert.equal(modified, date.getTime());
      assert.ok(Math.abs(seconds - (slow ? 4 : 2)) < 0.0001, 'fixture duration is not fresh');
      assert.ok(Math.abs(fps - (slow ? 12 : 24)) < 0.0001, 'fixture frame rate is not fresh');
    }
  }
}

function replace(side, content, newFile) {
  const file = pathFor(side, 0);
  const before = statSync(file);
  const target = newFile ? file + '.replace' : file;
  writeFileSync(target, content, { flag: newFile ? 'wx' : 'r+' });
  utimesSync(target, date, date);
  if (newFile) renameSync(target, file);
  const after = statSync(file);
  assert.equal(after.size, before.size);
  assert.equal(after.mtimeMs, before.mtimeMs);
}

async function run() {
  if (mode === 'seed') return seed();
  if (mode !== 'baseline' && mode !== 'freshness') throw new Error('Unknown generated-media mode');
  const bridge = await connect();
  try {
    if (mode === 'baseline') {
      const elapsed = [];
      for (let i = 0; i < 7; i++) {
        const start = process.hrtime.bigint();
        const rows = await bridge.evaluate(list);
        elapsed.push(Number(process.hrtime.bigint() - start) / 1e6);
        check(rows);
      }
      console.log(JSON.stringify({
        phase: 'generated-mp4-warm-library-baseline', owned: perRoot, external: perRoot, excludedDuplicates: 1,
        fixtureBytes: sample.length * (perRoot * 2 + 1), requests: elapsed.length,
        inclusiveRoundTripMedianMs: Number(elapsed.sort((a, b) => a - b)[3].toFixed(2))
      }));
    } else {
      check(await bridge.evaluate(list));
      const slow = slowerSample(sample);
      replace('owned', slow, true);
      check(await bridge.evaluate(list), new Set([title('owned', 0)]));
      replace('external', slow, false);
      check(await bridge.evaluate(list), new Set([title('owned', 0), title('external', 0)]));
      console.log(JSON.stringify({
        phase: 'generated-mp4-library-freshness', unchangedFilenameSizeAndMtime: true,
        ownedFileReplacement: 'duration doubled, fps halved', externalInPlaceRewrite: 'duration doubled, fps halved'
      }));
    }
  } finally {
    bridge.close();
  }
}

try { await run(); }
catch (error) {
  // Win32 filesystem errors can contain absolute file names.
  if (error?.path) throw new Error('Generated-media fixture I/O failed: ' + (error.code ?? 'unknown'));
  throw error;
}
