// Diagnostic for the existing disposable Windows screenshot fixture. It uses
// the pinned runtime's loopback inspector, not the user's Clip instance.
import { readFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import { win32 } from 'node:path';

if (process.platform !== 'win32' || process.env.GITHUB_ACTIONS !== 'true' || process.env.RUNNER_ENVIRONMENT !== 'github-hosted') {
  throw new Error('Screenshot stage probe needs the isolated Windows runner');
}

const [, , portArg, folder] = process.argv;
const port = Number(portArg);
const validFolder = folder && win32.isAbsolute(folder) &&
  win32.dirname(folder).toLowerCase() === process.env.RUNNER_TEMP?.toLowerCase() &&
  /^clip-recorder-idle-[a-f0-9]{32}$/.test(win32.basename(folder));
if (!validFolder || !Number.isInteger(port) || port < 1024 || port > 65535) throw new Error('Invalid screenshot fixture');
const paths = Array.from({ length: 6 }, (_, index) => {
  const name = win32.join(folder, 'Shot ' + index + '.png');
  const drive = /^([a-z]):[\\/]+(.*)$/i.exec(name);
  if (!drive) throw new Error('Fixture requires a Windows drive');
  return 'https://files.ceri.invalid/' + [drive[1], ...drive[2].split(/[\\/]/)].map(encodeURIComponent).join('/');
});

// Use the shipped cascade implementation, including its half-size scratch
// path and clears, rather than a similar one-pass benchmark renderer.
const stills = readFileSync(new URL('../../web/src/stills.ts', import.meta.url), 'utf8');
const draw = stripTypeScriptTypes(stills).match(/^  function drawSmaller\([\s\S]*?^  \}/m)?.[0];
if (!draw) throw new Error('Cannot locate the shipped screenshot draw cascade');

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const timeout = 5000;
async function getTarget() {
  for (let attempt = 0; attempt < 24; attempt++) {
    try {
      const response = await fetch('http://127.0.0.1:' + port + '/json/list', {
        signal: AbortSignal.timeout(600), redirect: 'error'
      });
      const targets = await response.json();
      const page = targets.filter((target) => target.type === 'page' && new URL(target.url).origin === 'https://app.ceri.invalid');
      if (page.length !== 1) throw new Error('No single fixture window');
      const socket = new URL(page[0].webSocketDebuggerUrl);
      if (socket.protocol === 'ws:' && socket.hostname === '127.0.0.1' && Number(socket.port) === port &&
          /^\/devtools\/page\/\d+$/.test(socket.pathname) && !socket.username && !socket.password && !socket.search && !socket.hash) {
        return socket;
      }
    } catch { /* the fixture window can open after the tray instance starts */ }
    await delay(50);
  }
  throw new Error('Fixture inspector did not become ready');
}

const ws = new WebSocket(await getTarget());
await new Promise((resolve, reject) => {
  const late = setTimeout(() => reject(new Error('Fixture inspector timed out')), timeout);
  ws.addEventListener('open', () => { clearTimeout(late); resolve(); }, { once: true });
  ws.addEventListener('error', () => { clearTimeout(late); reject(new Error('Fixture inspector refused the connection')); }, { once: true });
});
let counter = 0;
const waiting = new Map();
ws.addEventListener('message', (event) => {
  const reply = JSON.parse(event.data);
  waiting.get(reply.id)?.(reply);
});
function evaluate(expression) {
  return new Promise((resolve, reject) => {
    const id = ++counter;
    const late = setTimeout(() => { waiting.delete(id); reject(new Error('Fixture expression timed out')); }, timeout);
    waiting.set(id, (reply) => {
      clearTimeout(late);
      waiting.delete(id);
      if (reply.error || reply.result?.exceptionDetails) reject(new Error('Fixture expression failed'));
      else resolve(reply.result?.result?.value);
    });
    ws.send(JSON.stringify({
      id, method: 'Runtime.evaluate', params: { expression, returnByValue: true, awaitPromise: true }
    }));
  });
}
async function timed(expression, values) {
  const start = process.hrtime.bigint();
  const result = await evaluate(expression);
  values.push(Number(process.hrtime.bigint() - start) / 1e6);
  return result;
}
async function viewerSize() {
  for (let attempt = 0; attempt < 30; attempt++) {
    const size = await evaluate("(() => { const canvas = document.querySelector('.screen canvas');" +
      "const name = document.querySelector('.toolbar-title')?.textContent?.trim(); " +
      "return canvas && /^Shot [0-5]$/.test(name) ? [canvas.width, canvas.height] : null; })()");
    if (size?.length === 2 && size.every((n) => Number.isInteger(n) && n > 0) &&
        !(size[0] === 300 && size[1] === 150)) return size;
    await delay(40);
  }
  throw new Error('The confirmed screenshot viewer is not sized');
}

const key = '__clipFixtureStages';
const stages = { noop: [], read: [], decode: [], draw: [] };
const clear = '(() => { const p = globalThis.' + key + '; if (p) { p.picture?.close(); p.picture = null; p.blob = null; } })()';
function summary(samples) {
  const ordered = [...samples].sort((a, b) => a - b);
  return {
    median: Number(((ordered[2] + ordered[3]) / 2).toFixed(2)),
    sum: Number(samples.reduce((sum, n) => sum + n, 0).toFixed(2))
  };
}

try {
  const size = await viewerSize();
  await evaluate('globalThis.' + key + ' = Object.create(null); 1');
  for (const url of paths) {
    await timed('(async () => 1)()', stages.noop);
    const bytes = await timed('(async () => { const response = await fetch(' + JSON.stringify(url) +
      '); if (!response.ok) throw new Error("Cannot read fixture"); const blob = await response.blob(); ' +
      'globalThis.' + key + '.blob = blob; return blob.size; })()', stages.read);
    if (!Number.isInteger(bytes) || bytes <= 0) throw new Error('Empty fixture image');
    const decoded = await timed('(async () => { const p = globalThis.' + key +
      '; p.picture = await createImageBitmap(p.blob); return [p.picture.width, p.picture.height]; })()', stages.decode);
    if (decoded?.[0] !== 2560 || decoded?.[1] !== 1440) throw new Error('Wrong fixture image size');
    const painted = await timed('(() => { const freshFit = true; let halves; ' + draw +
      ' const picture = globalThis.' + key + '.picture; const out = document.createElement("canvas"); ' +
      'try { [out.width, out.height] = ' + JSON.stringify(size) +
      '; drawSmaller(out, picture, [0, 0, picture.width, picture.height]); ' +
      'return [out.width, out.height]; } finally { out.width = out.height = 0; } })()', stages.draw);
    if (painted?.[0] !== size[0] || painted?.[1] !== size[1]) throw new Error('Wrong fixture paint size');
    await evaluate(clear);
  }
  console.log(JSON.stringify({
    phase: 'screenshot-stage-roundtrips', images: paths.length, input: [2560, 1440], output: size,
    units: 'ms, inclusive inspector round trip (not exclusive process CPU)',
    readFetchAndBlob: summary(stages.read), bitmapDecodeAndCopy: summary(stages.decode),
    detachedCanvasCascade: summary(stages.draw), noopControl: summary(stages.noop)
  }));
} finally {
  try { await evaluate(clear); await evaluate('delete globalThis.' + key); }
  finally { ws.close(); }
}
