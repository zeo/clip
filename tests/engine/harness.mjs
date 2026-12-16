// Copies a built web/dist into <out> with a stub host bridge in front of the real bundle that
// serves <clips> synthetic clips, counts MutationObserver work, and loads driver.js after it.
// With <stills> 1, the first 256 clips' 640 px stills are real pictures (still.jpg, one hard link
// each, so each is decoded as the different file it would be), served from the app's own origin.
// Only 256, as ceri-engine reads the whole asset root into memory, which would hide the stills.
// driver.js then also scrolls Home over them. With <all> 1, driver.js ends on Library, All clips.
// usage: node harness.mjs <dist> <out> <clips> [stills] [all]
import fs from 'node:fs';
import path from 'node:path';
const [dist, out, count, stills, all] = process.argv.slice(2);
fs.rmSync(out, { recursive: true, force: true });
fs.cpSync(dist, out, { recursive: true });
const n = Number(count);
const now = Date.UTC(2026, 11, 15, 12);
const clips = [];
for (let i = 0; i < n; i++) {
  const app = `Racing Game ${i % 16}`;
  clips.push({ path: `C:\\Clips\\${app}\\2026-12-1${i % 5} 13-15-${String(i % 60).padStart(2, '0')} #${i}.mp4`,
    kind: i % 11 === 0 ? 'image' : 'clip', source: null, app, name: `Ranked #${i}`, bytes: 25e6 + i * 1000,
    modified: now - i * 37 * 60 * 1000, seconds: 30, fps: 60, hdr: false, starred: i % 7 === 0,
    marks: i % 3 ? [] : [1.25, 12.5], session: Math.floor(i / 6), thumb: `C:\\cache\\thumbs\\${i}-640.jpg`, icon: null });
}
const settings = { buffer: 30, fps: 60, height: 1080, mbps: 20, hdr10: false, mic: false, apps: [], record: [],
  folder: 'C:\\Clips', sources: [], startWithWindows: false, cap: 0, hasSgdbKey: false,
  hotkeys: [{ action: 'save', mods: 1, key: 0x78, seconds: 0 }, { action: 'mark', mods: 1, key: 0x79, seconds: 0 }],
  volumes: {}, micDevice: '', pushToTalk: 0, sound: true, soundVolume: 100, notify: false, keepDays: 0,
  openOnStart: false, closeToTray: true, ignore: [], notice: true, noticeCorner: 'top-right', auto: [],
  autoBefore: 15, autoAfter: 5 };
const status = { recording: true, app: 'Racing Game 0', exe: 'racing.exe', message: 'recording', paused: false,
  hotkeys: settings.hotkeys.map((h) => ({ ...h, taken: false })), mic_muted: false, taping: 0, on_cpu: false,
  summary: 'H.264 1080p60' };
const answers = { clips, settings, status, first_run: false, damaged: [], disk: { free: 5e11, total: 1e12 },
  'window:state': { maximized: false }, game_art: null, mics: [] };
const stub = `<script>
(() => {
  // kept as text and parsed per call, as the host hands each call a fresh value
  const answers = ${JSON.stringify(Object.fromEntries(Object.entries(answers).map(([k, v]) => [k, JSON.stringify(v)])))};
  const calls = {};
  window.__calls = calls;
  const MO = window.MutationObserver; let records = 0, callbacks = 0;
  window.MutationObserver = class extends MO { constructor(cb) { super((r, o) => { records += r.length; callbacks++; return cb(r, o); }); } };
  window.__report = () => console.log('mutation records ' + records + ', observer callbacks ' + callbacks + ', nodes ' + document.getElementsByTagName('*').length);
  window.ceri = { windowLabel: 'main',
    invoke(command, args) { calls[command] = (calls[command] || 0) + 1;
      return command in answers ? Promise.resolve(JSON.parse(answers[command])) : Promise.resolve(null); },
    listen() { return Promise.resolve(() => {}); },
    emit() { return Promise.resolve(); } };
})();
</script>`;
const html = fs.readFileSync(path.join(dist, 'index.html'), 'utf8').replace('<head>', '<head>' + stub);
fs.writeFileSync(path.join(out, 'index.html'), html.replace('</body>', '<script src="/driver.js"></script></body>'));
fs.copyFileSync(new URL('driver.js', import.meta.url), path.join(out, 'driver.js'));
if (stills === '1') {
  // fileSrc('C:\\cache\\thumbs\\0-640.jpg') then reads /C/cache/thumbs/0-640.jpg
  const assets = path.join(out, 'assets');
  for (const name of fs.readdirSync(assets).filter((name) => name.endsWith('.js'))) {
    const file = path.join(assets, name);
    const code = fs.readFileSync(file, 'utf8');
    if (!code.includes('`https://files.ceri.invalid`')) continue;
    fs.writeFileSync(file, code.replace('`https://files.ceri.invalid`', '``'));
  }
  const thumbs = path.join(out, 'C', 'cache', 'thumbs');
  fs.mkdirSync(thumbs, { recursive: true });
  const still = new URL('still.jpg', import.meta.url);
  for (let i = 0; i < Math.min(n, 256); i++) fs.linkSync(still, path.join(thumbs, `${i}-640.jpg`));
  const page = path.join(out, 'index.html');
  fs.writeFileSync(page, fs.readFileSync(page, 'utf8').replace('<script src="/driver.js">', '<script>window.__stills = true;</script><script src="/driver.js">'));
}
if (all === '1') {
  const page = path.join(out, 'index.html');
  fs.writeFileSync(page, fs.readFileSync(page, 'utf8').replace('<script src="/driver.js">', '<script>window.__all = true;</script><script src="/driver.js">'));
}
