import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import test from 'node:test';
import { editorNeighbors, followEditorMove, libraryRows, pickRange, previewSession, rangePicker } from '../web/src/navigation.ts';
import { microphoneTest } from '../web/src/meter.ts';
import { libraryRefresh, refreshReader } from '../web/src/refresh.ts';
import { leftOut, rowsBetween, stack, verticalStep } from '../web/src/rows.ts';
import { changeMix, loopSeekTarget, preparePlayers, seekPreview } from '../web/src/players.ts';
import { canvasStills, queueStill, unloadVideo, waitForVideo, watchStill } from '../web/src/stills.ts';

// The keyboard map is the only UI dependency in types.ts; don't start the desktop host.
const hooks = registerHooks({
  resolve(specifier, context, next) {
    if (specifier === './host') return { shortCircuit: true, url: 'data:text/javascript,export const fileSrc=p=>"asset:"+p' };
    return specifier === './view.svelte' ? { shortCircuit: true, url: 'data:text/javascript,export const keys={}' } : next(specifier, context);
  }
});
const { afterRemoval, choose, day, games, librarySearch, libraryUpdate, recentSummary, reconcile, recordingStorage, shelfCounts, size, title, trimBounds, trimGaps, withEdits } = await import('../web/src/types.ts');
const { bitmap, saveCapturedImage } = await import('../web/src/pictures.ts');
hooks.deregister();

const names = { show: 'all', search: '', sort: 'name' };
const clip = (name, modified = 1) => ({ kind: 'clip', name, modified, app: 'Game' });
const reference = (clips) => [...clips].sort((a, b) => title(a).localeCompare(title(b), undefined, { numeric: true }));

test('Saved time labels share a modern minute without caching historical offsets', async (t) => {
  const Formatter = Intl.DateTimeFormat;
  const expected = new Formatter(undefined, { hour: '2-digit', minute: '2-digit' });
  let calls = 0;
  class CountedFormatter extends Formatter {
    get format() {
      const format = super.format;
      return (ms) => {
        calls++;
        return format(ms);
      };
    }
  }
  t.mock.method(Intl, 'DateTimeFormat', function (...args) { return new CountedFormatter(...args); });
  const hook = registerHooks({
    resolve(specifier, context, next) {
      return specifier === './view.svelte' ? { shortCircuit: true, url: 'data:text/javascript,export const keys={}' } : next(specifier, context);
    }
  });
  try {
    const { at, title } = await import('../web/src/types.ts?time-label-test');
    const minute = Date.UTC(2026, 9, 25, 1);
    const saved = [minute, minute + 59_999, minute + 1, minute + 60_000, minute + 119_999, minute + 60_001];
    for (const modified of saved) {
      assert.equal(title(clip('2026-10-25 01-00-00 Play 2', modified)), expected.format(modified) + ' Play 2');
    }
    assert.equal(calls, 2);
    assert.equal(title(clip('Victory', minute)), 'Victory');
    assert.equal(calls, 2);
    for (const historical of [Date.UTC(1972, 0, 7, 0, 44), Date.UTC(2100, 0, 1)]) {
      assert.equal(at(historical), expected.format(historical));
      assert.equal(at(historical + 59_999), expected.format(historical + 59_999));
    }
    assert.equal(calls, 6);
  } finally {
    hook.deregister();
  }
});

test('Saved day labels use local calendar days through both DST changes', (t) => {
  const originalZone = process.env.TZ;
  process.env.TZ = 'America/New_York';
  try {
    // The local day before March 9 has 23 hours, and the one before November 2 has 25.
    t.mock.timers.enable({ apis: ['Date'], now: Date.parse('2026-03-09T12:00:00-04:00') });
    assert.notEqual(day(Date.parse('2026-03-07T23:59:59-05:00')), 'Yesterday');
    assert.equal(day(Date.parse('2026-03-08T00:00:00-05:00')), 'Yesterday');
    assert.equal(day(Date.parse('2026-03-09T00:00:00-04:00')), 'Today');
    assert.notEqual(day(Date.parse('2026-03-10T00:00:00-04:00')), 'Today');

    t.mock.timers.setTime(Date.parse('2026-11-02T12:00:00-05:00'));
    assert.notEqual(day(Date.parse('2026-10-31T23:59:59-04:00')), 'Yesterday');
    assert.equal(day(Date.parse('2026-11-01T00:00:00-04:00')), 'Yesterday');
    assert.equal(day(Date.parse('2026-11-01T23:59:59-05:00')), 'Yesterday');
    assert.equal(day(Date.parse('2026-11-02T00:00:00-05:00')), 'Today');
  } finally {
    if (originalZone === undefined) delete process.env.TZ;
    else process.env.TZ = originalZone;
  }
});

test('Home weekly totals count recordings, including other folders, without counting screenshots', () => {
  const row = (kind, modified, bytes, session, source = null) => ({ kind, modified, bytes, session, source });
  const image = row('image', 110, 128, 10);
  const old = row('clip', 99, 50, 1);
  assert.deepEqual(recentSummary([image], 100), { hasClips: false, count: 0, bytes: 0, sessions: 0 });
  assert.deepEqual(recentSummary([old, image], 100), { hasClips: true, count: 0, bytes: 0, sessions: 0 });
  const rows = [old, row('clip', 100, 25, 2), image, row('clip', 104, 35, 3, 'Other'), row('clip', 102, 80, 2)];
  assert.deepEqual(recentSummary(rows, 100), { hasClips: true, count: 3, bytes: 140, sessions: 2 });
});

test('A hovered clip follows its session after a filter, reorder or grouping change', () => {
  const a = { path: 'a', session: 31 };
  const b = { path: 'b', session: 42 };
  const c = { path: 'c', session: 42 };
  const get = (clips, grouped) => previewSession(libraryRows(clips, grouped).sessions, b.path);
  assert.equal(get([a, b, c], true), 1);
  assert.equal(get([c, a, b], true), 0);
  assert.equal(get([b, a, c], false), 0);
  assert.equal(get([a, c], true), -1);
  assert.equal(get([], true), -1);
  assert.equal(get([a, c, { ...b, session: 67 }], true), 2);
});

test('Library session rows keep displayed order for ranges and editor siblings', () => {
  for (const keys of [[], [9], [9, 9], [9, 9, 4, 7, 7], [9, 4, 9, 7, 4], [4, 9, 7, 9]]) {
    const listed = keys.map((session, i) => ({ session, path: `clip-${i}` }));
    const distinct = [...new Set(keys)];
    const expected = distinct.map((key) => listed.filter((clip) => clip.session === key));
    for (const grouped of [false, true]) {
      const result = libraryRows(listed, grouped);
      const displayed = grouped ? expected : listed.length ? [listed] : [];
      assert.deepEqual(result.sessions, displayed);
      const flat = displayed.flat();
      assert.deepEqual(result.clips, flat);
      result.clips.forEach((clip, i) => assert.equal(clip, flat[i]));
      if (result.clips.every((clip, i) => clip === listed[i])) assert.equal(result.clips, listed);
    }
  }
});

test('Sessions that hold the same clips keep their rows', () => {
  const [a, b, c, d] = [[1, 'a'], [1, 'b'], [0, 'c'], [2, 'd']].map(([session, path]) => ({ session, path }));
  const before = libraryRows([c, a, b, d], true).sessions;
  const starred = { ...b, starred: true };
  const after = libraryRows([c, a, starred, d], true, before).sessions;
  assert.deepEqual(after, [[c], [a, starred], [d]]);
  assert.deepEqual(after.map((session, i) => session === before[i]), [true, false, true]);
  const shorter = libraryRows([a, d], true, before).sessions;
  assert.deepEqual(shorter, [[a], [d]]);
  assert.equal(shorter[1], before[2]);
});

function pendingEditorMove() {
  const visit = { path: 'rewind.mp4' };
  const state = { editor: visit, siblings: ['before.mp4', visit.path, 'after.mp4'], library: [] };
  const saved = Promise.withResolvers();
  const reading = Promise.withResolvers();
  const readStarted = Promise.withResolvers();
  const moved = saved.promise.then((to) => followEditorMove(
    visit,
    async () => {
      readStarted.resolve();
      await reading.promise;
      state.library.push(to);
    },
    () => state.editor,
    () => {
      state.siblings = state.siblings.map((path) => path === visit.path ? to : path);
      state.editor = { path: to };
    }
  ));
  return { state, saved, reading, readStarted, moved };
}

test('A late rewind save refreshes the library without following a closed or reopened editor', async () => {
  for (const other of [null, { path: 'elsewhere.mp4' }, { path: 'rewind.mp4' }]) {
    const { state, saved, reading, moved } = pendingEditorMove();
    state.editor = other;
    const siblings = state.siblings = ['new-first.mp4', other?.path ?? 'new-last.mp4'];
    saved.resolve('saved.mp4');
    reading.resolve();
    await moved;
    assert.equal(state.editor, other);
    assert.equal(state.siblings, siblings);
    assert.deepEqual(state.library, ['saved.mp4']);
  }
});

test('Rename follows its original editor after the library read, unless navigation moves it on', async () => {
  for (const leaveDuringRefresh of [false, true]) {
    const { state, saved, reading, readStarted, moved } = pendingEditorMove();
    const other = { path: 'next.mp4' };
    saved.resolve('renamed.mp4');
    await readStarted.promise;
    if (leaveDuringRefresh) state.editor = other;
    reading.resolve();
    await moved;
    assert.deepEqual(state.editor, leaveDuringRefresh ? other : { path: 'renamed.mp4' });
    assert.deepEqual(state.siblings, ['before.mp4', leaveDuringRefresh ? 'rewind.mp4' : 'renamed.mp4', 'after.mp4']);
    assert.deepEqual(state.library, ['renamed.mp4']);
  }
});

test('Editor navigation skips missing neighbors without following a refreshed shelf’s order', () => {
  const [a, b, c, d, e, f, incoming] = ['a', 'b', 'c', 'd', 'e', 'f', 'new'].map((path) => ({ path }));
  const original = [a, b, c, d, e, f];
  const siblings = original.map((item) => item.path);
  assert.deepEqual(editorNeighbors(siblings, c.path, original), { prev: b, next: d });

  const refreshed = [f, incoming, c, a];
  assert.deepEqual(editorNeighbors(siblings, c.path, refreshed), { prev: a, next: f });
  assert.deepEqual(editorNeighbors(siblings, f.path, refreshed), { prev: c, next: undefined });
  assert.deepEqual(editorNeighbors(siblings, a.path, refreshed), { prev: undefined, next: c });
  assert.deepEqual(editorNeighbors(siblings, c.path, [incoming, c]), { prev: undefined, next: undefined });
  assert.deepEqual(editorNeighbors(siblings, incoming.path, refreshed), {});
  assert.deepEqual(editorNeighbors(siblings, null, refreshed), {});
});

test('Pending still and GIF encodes keep their source and time after seeking or leaving', async () => {
  const path = 'C:\\Clips\\Old & bright.mp4';
  const picture = { path, at: 3.25 };
  const editor = { path, start: 1.5 };
  const png = Promise.withResolvers();
  const gif = Promise.withResolvers();
  const writes = [];
  const save = async (bytes, headers) => {
    writes.push({ bytes, headers });
    return `saved-${bytes[0]}`;
  };

  const still = saveCapturedImage(picture.path, picture.at, () => png.promise, save);
  const animation = saveCapturedImage(editor.path, editor.start, () => gif.promise, save);
  Object.assign(picture, { path: 'a different clip.mp4', at: 18 });
  Object.assign(editor, { path: '', start: 9 });
  assert.deepEqual(writes, []);

  const pngBytes = Uint8Array.of(137);
  const gifBytes = Uint8Array.of(71);
  gif.resolve(gifBytes);
  assert.equal(await animation, 'saved-71');
  png.resolve(pngBytes);
  assert.equal(await still, 'saved-137');
  const clip = encodeURIComponent(path);
  assert.deepEqual(writes, [
    { bytes: gifBytes, headers: { clip, at: '1.5' } },
    { bytes: pngBytes, headers: { clip, at: '3.25' } }
  ]);
});

test("Recording storage counts only owned clips, but includes owned images in the meter", () => {
  const local = { source: null, kind: 'clip', bytes: 800 };
  const blank = { source: '', kind: 'clip', bytes: 0 };
  const image = { source: null, kind: 'image', bytes: 15 };
  const external = { source: 'D:/Imports', kind: 'clip', bytes: 9999 };
  assert.deepEqual(recordingStorage([]), { bytes: 0, recordings: 0 });
  assert.deepEqual(recordingStorage([external]), { bytes: 0, recordings: 0 });
  assert.deepEqual(recordingStorage([external, local, image, blank]), { bytes: 815, recordings: 2 });
  assert.deepEqual(recordingStorage([image, image]), { bytes: 30, recordings: 0 });
});

test('Shift selection changes only the moved end and preserves independent picks', () => {
  const clips = Array.from({ length: 1200 }, (_, i) => ({ path: String(i) }));
  const writes = [];
  class Tracked extends Set {
    add(path) {
      writes.push('+' + path);
      return super.add(path);
    }
    delete(path) {
      writes.push('-' + path);
      return super.delete(path);
    }
  }
  const picked = new Tracked(['7', '700']);
  let range = pickRange(clips, 20, 1099, picked, new Set());
  writes.length = 0;
  range = pickRange(clips, 20, 1100, picked, range);
  assert.deepEqual(writes, ['+1100']);
  range = pickRange(clips, 20, 1099, picked, range);
  assert.deepEqual(writes, ['+1100', '-1100']);
  range = pickRange(clips, 20, 18, picked, range);
  assert.deepEqual(new Set(picked), new Set(['7', '700', '18', '19', '20']));

  // Escape clears selection without forgetting the anchor.
  picked.clear();
  range = pickRange(clips, 20, 19, picked, range);
  assert.deepEqual(new Set(picked), new Set(['19', '20']));
  pickRange([...clips].reverse(), 1179, 1178, picked, range);
  assert.deepEqual(new Set(picked), new Set(['20', '21']));
});

test('Repeating a long Shift selection only visits a moved edge', () => {
  let reads = 0;
  const rows = Array.from({ length: 10_000 }, (_, i) => ({ get path() { reads++; return String(i); } }));
  const selected = new Set(['500', '9000']);
  const range = rangePicker(selected);
  range.pick(rows, 20, 8000);
  reads = 0;
  range.pick(rows, 20, 8001);
  assert.equal(reads, 1);
  assert.ok(selected.has('8001'));
  range.pick(rows, 20, 8000);
  assert.equal(reads, 2);
  assert.ok(!selected.has('8001'));
  range.pick(rows, 20, 21);
  assert.deepEqual(selected, new Set(['20', '21', '500', '9000']));
});

test('Fast Shift ranges rebuild after clearing, select-all, deletion or a reordered shelf', () => {
  const rows = Array.from({ length: 30 }, (_, i) => ({ path: String(i) }));
  const selected = new Set(['5', '20']), baseline = new Set(selected);
  let picked = new Set();
  const range = rangePicker(selected);
  const step = (from, to, list = rows) => {
    range.pick(list, from, to);
    picked = pickRange(list, from, to, baseline, picked);
    assert.deepEqual(selected, baseline);
  };
  step(10, 4);
  step(10, 13);
  step(10, 12);
  for (const row of rows) { selected.add(row.path); baseline.add(row.path); }
  range.invalidate();
  step(10, 3);
  selected.clear();
  baseline.clear();
  range.invalidate();
  step(10, 6);
  selected.delete('7');
  baseline.delete('7');
  range.invalidate();
  step(10, 5);
  step(26, 13, [...rows].reverse());
  step(15, 21);
  range.reset();
  picked.clear();
  step(3, 5);
});

test('Boxes stacked with a gap start below the ones before, with a place for one more', () => {
  assert.deepEqual(stack([], 26), [0]);
  assert.deepEqual(stack([10, 0, 30.5], 26), [0, 36, 62, 118.5]);
});

test('The rows near the viewport and the padding for the others take the height of all of them', () => {
  for (const count of [1, 3, 4, 5, 23, 24]) {
    for (const columns of [1, 4]) {
      for (const gap of [0, 14]) {
        const rows = { columns, step: 100 + gap, gap, width: 90 };
        const lines = Math.ceil(count / columns);
        const height = lines * rows.step - gap;
        assert.deepEqual(leftOut(count, rows, 0, 0), [height, 0]);
        assert.deepEqual(leftOut(count, rows, 24, 28), [height, 0], 'rows a session no longer has');
        for (let from = -900; from < 3000; from += 37) {
          const to = from + 500;
          const [first, last] = rowsBetween(count, rows, from, to);
          const reached = Array.from({ length: count }, (_, i) => i).filter((i) => {
            const top = Math.floor(i / columns) * rows.step;
            return top + rows.step > from && top < to;
          });
          assert.deepEqual([first, last], reached.length ? [reached[0], reached.at(-1) + 1] : [0, 0]);
          if (first === last) continue;
          const [above, below] = leftOut(count, rows, first, last);
          assert.equal(above, Math.floor(first / columns) * rows.step);
          assert.equal(above + Math.ceil((last - first) / columns) * rows.step - gap + below, height);
        }
      }
    }
  }
});

test('Vertical and page keys take the closest card of the row they reach, across sessions', () => {
  const counts = [5, 2, 1, 7, 4, 3, 5, 3, 1];
  for (const columns of [1, 3, 4]) {
    const rows = { columns, step: 114, gap: 14, width: 100 };
    const tops = [];
    const cards = [];
    let top = 0.25;
    for (const [session, count] of counts.entries()) {
      tops.push(top);
      for (let i = 0; i < count; i++) cards.push({ top: top + Math.floor(i / columns) * rows.step, left: (i % columns) * rows.step });
      top += Math.ceil(count / columns) * rows.step + (session % 2 ? 45.5 : 28.25);
    }
    const scan = (from, dir, far) => {
      const distance = (card) => dir * (Math.round(card.top) - from.top);
      const beyond = cards.filter((card) => distance(card) > 1);
      if (!beyond.length) return from;
      const away = beyond.map(distance).sort((a, b) => a - b);
      const row = away.find((px) => px >= far) ?? away.at(-1);
      const line = beyond.filter((card) => distance(card) === row);
      return line.reduce((best, card) => (Math.abs(card.left - from.left) < Math.abs(best.left - from.left) ? card : best));
    };
    for (const [i, from] of cards.entries()) {
      for (const dir of [-1, 1]) {
        for (const far of [0, 114, 312, 9999]) {
          assert.equal(cards[verticalStep(counts, rows, i, dir, far, (session) => tops[session])], scan(from, dir, far));
        }
      }
    }
  }
});

test('A thumbnail retired while reading bytes is not decoded; an active one stays unchanged', async (t) => {
  const blob = new Blob(['jpeg data']);
  const replacements = { fetch: async () => ({ ok: true, blob: () => wait.promise }), createImageBitmap: async (bytes) => {
    decodes++;
    assert.equal(bytes, blob);
    return { width: 640 };
  } };
  let wait = Promise.withResolvers(), decodes = 0, gone = false;
  for (const [name, value] of Object.entries(replacements)) {
    const old = Object.getOwnPropertyDescriptor(globalThis, name);
    Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
    t.after(() => old ? Object.defineProperty(globalThis, name, old) : delete globalThis[name]);
  }
  const first = bitmap('old.jpg', () => gone);
  await Promise.resolve();
  gone = true;
  wait.resolve(blob);
  await assert.rejects(first, /left card/);
  assert.equal(decodes, 0);
  wait = Promise.withResolvers();
  const next = bitmap('visible.jpg', () => false);
  wait.resolve(blob);
  assert.deepEqual(await next, { width: 640 });
  assert.equal(decodes, 1);
});

test('Screenshot canvas skips an exact half-size copy and margin-only redecodes', async (t) => {
  const timers = new Map(), sides = [];
  let tick = 0, observe, decodes = 0, closes = 0;
  const replace = (key, value) => {
    const old = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    t.after(() => old ? Object.defineProperty(globalThis, key, old) : delete globalThis[key]);
  };
  function canvas() {
    return { width: 0, height: 0, strokes: [], getContext() {
      return { drawImage: (...args) => { this.strokes.push(args.slice(1)); } };
    } };
  }
  replace('setTimeout', (cb) => { const id = ++tick; timers.set(id, cb); return id; });
  replace('clearTimeout', (id) => timers.delete(id));
  replace('devicePixelRatio', 1);
  replace('document', { createElement: () => { const c = canvas(); sides.push(c); return c; } });
  replace('ResizeObserver', class {
    constructor(cb) { observe = cb; }
    observe() {}
    unobserve() {}
  });
  const action = canvasStills(async () => {
    decodes++;
    return { width: 2560, height: 1440, close() { closes++; } };
  }, 0);
  const c = canvas(), view = action(c, 'shot.png');
  async function box(width, height) {
    observe([{ target: c, contentRect: { width, height } }]);
    for (const [id, cb] of timers) { timers.delete(id); cb(); }
    await new Promise(setImmediate);
  }
  await box(1280, 780);
  assert.deepEqual([c.width, c.height, decodes, closes, sides.length], [1280, 720, 1, 1, 0]);
  assert.deepEqual(c.strokes, [[0, 0, 1280, 720]]);
  await box(1280, 830);
  assert.deepEqual([c.width, c.height, decodes, c.strokes.length], [1280, 720, 1, 1]);
  await box(960, 720);
  assert.deepEqual([c.width, c.height, decodes, closes], [960, 540, 2, 2]);
  assert.ok(sides.every((c) => c.width === 0 && c.height === 0));
  view.update('other.png');
  await new Promise(setImmediate);
  assert.equal(decodes, 3); // same dimensions, new screenshot
  view.destroy();
  assert.deepEqual([c.width, c.height, closes], [0, 0, 3]);
});

test('Card canvases reuse equal backing sizes, supersede stale draws and keep a copy only of drawings off show', async (t) => {
  const timers = new Map(), pending = [], guards = [], snaps = [], sources = [], observed = new Set();
  let tick = 0, observer;
  const replace = (key, value) => {
    const old = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    t.after(() => old ? Object.defineProperty(globalThis, key, old) : delete globalThis[key]);
  };
  function image(path, w, h) {
    return { path, width: w, height: h, closed: 0, close() { this.closed++; } };
  }
  function canvas() {
    return { width: 0, height: 0, draws: [], getContext() {
      return { drawImage: (src) => { assert.ok(!src.closed); this.path = src.path; this.draws.push(src.path); } };
    } };
  }
  replace('setTimeout', (cb) => { const id = ++tick; timers.set(id, cb); return id; });
  replace('clearTimeout', (id) => timers.delete(id));
  replace('devicePixelRatio', 1);
  replace('document', { createElement: canvas });
  replace('ResizeObserver', class {
    constructor(cb) { observer = cb; }
    observe(el) { observed.add(el); }
    unobserve(el) { observed.delete(el); }
  });
  replace('createImageBitmap', async (c) => {
    const b = image(c.path, c.width, c.height); snaps.push(b); return b;
  });
  const action = canvasStills((path, cancelled) => {
    guards.push(cancelled);
    const job = Promise.withResolvers();
    pending.push(() => {
      const b = image(path, 640, 360); sources.push(b); job.resolve(b);
    });
    return job.promise;
  });
  function resize(node, width, height) {
    observer([{ target: node, contentRect: { width, height } }]);
    for (const [id, cb] of timers) { timers.delete(id); cb(); }
  }
  const done = () => new Promise(setImmediate);
  const a = canvas(), b = canvas();
  const first = action(a, 'A'), second = action(b, 'A');
  resize(a, 200, 125); resize(b, 200, 125);
  assert.equal(pending.length, 2);
  assert.deepEqual(guards.map((cancelled) => cancelled()), [false, false]);
  pending.shift()(); pending.shift()(); await done();
  assert.deepEqual([a.path, b.path, a.width, a.height], ['A', 'A', 200, 113]);
  assert.deepEqual(sources.map((i) => i.closed), [1, 1]);
  assert.equal(snaps.length, 0); // a drawing on show is not copied
  for (const offset of [0.1, 0.2, 0.49]) resize(a, 200 + offset, 125 + offset);
  assert.equal(a.draws.length, 1);
  first.update('missing'); // now return to the already painted key before the decode resolves
  first.update('A');
  assert.equal(guards.at(-1)(), true);
  pending.shift()(); await done();
  assert.equal(a.path, 'A'); assert.equal(a.draws.length, 1);
  assert.equal(sources.at(-1).closed, 1);
  resize(a, 201, 125); pending.shift()(); await done();
  assert.equal(a.width, 201); assert.equal(a.draws.length, 2);
  assert.deepEqual(snaps.map((i) => [i.width, i.closed]), [[200, 0]]); // copied as it was drawn over
  resize(a, 200, 125); await done();
  assert.equal(a.width, 200); assert.equal(a.draws.length, 3);
  assert.equal(pending.length, 0);
  assert.deepEqual(snaps.map((i) => [i.width, i.closed]), [[200, 1], [201, 0]]); // taken back out, closed
  second.update('retired'); second.destroy();
  assert.equal(guards.at(-1)(), true);
  pending.shift()(); await done();
  assert.deepEqual([b.width, b.height, observed.has(b), sources.at(-1).closed], [0, 0, false, 1]);
  assert.deepEqual(snaps.map((i) => [i.path, i.width, i.closed]).at(-1), ['A', 200, 0]);
  first.destroy();
  assert.equal(observed.size, 0);
  assert.equal(snaps.length, 4);
});

test('Card drawings on show count toward the cached ones kept', async (t) => {
  const snaps = [];
  let observer, decodes = 0;
  const replace = (key, value) => {
    const old = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    t.after(() => old ? Object.defineProperty(globalThis, key, old) : delete globalThis[key]);
  };
  function canvas() {
    return { width: 0, height: 0, getContext() {
      return { drawImage: (src) => { assert.ok(!src.closed); this.path = src.path; } };
    } };
  }
  replace('devicePixelRatio', 1);
  replace('document', { createElement: canvas });
  replace('ResizeObserver', class { constructor(cb) { observer = cb; } observe() {} unobserve() {} });
  replace('createImageBitmap', async (c) => {
    const b = { path: c.path, width: c.width, height: c.height, closed: false, close() { this.closed = true; } };
    snaps.push(b);
    return b;
  });
  const action = canvasStills(async (path) => {
    decodes++;
    return { path, width: 640, height: 360, close() {} };
  }, 1);
  async function card(path) {
    const node = canvas(), view = action(node, path);
    observer([{ target: node, contentRect: { width: 200, height: 125 } }]);
    await new Promise(setImmediate);
    return { node, view };
  }
  const x = await card('X'), y = await card('Y');
  x.view.destroy();
  assert.equal(snaps.length, 0); // Y on show fills the one kept
  y.view.destroy();
  await new Promise(setImmediate);
  assert.deepEqual(snaps.map((i) => i.path), ['Y']);
  const again = await card('Y');
  assert.deepEqual([again.node.path, decodes, snaps[0].closed], ['Y', 2, true]);
  const other = await card('X');
  assert.deepEqual([other.node.path, decodes], ['X', 3]);
  again.view.destroy(); // X still on show leaves no room for a copy of Y
  other.view.destroy();
  await new Promise(setImmediate);
  assert.deepEqual(snaps.map((i) => i.path), ['Y', 'X']);
});

test('A filled canvas is the size of its box and crops the picture from its middle as cover does', async (t) => {
  const replace = (key, value) => {
    const old = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    t.after(() => old ? Object.defineProperty(globalThis, key, old) : delete globalThis[key]);
  };
  let observer;
  function canvas() {
    return { width: 0, height: 0, draws: [], getContext() { return { drawImage: (...args) => this.draws.push(args) }; } };
  }
  replace('devicePixelRatio', 1);
  replace('document', { createElement: canvas });
  replace('ResizeObserver', class { constructor(cb) { observer = cb; } observe() {} unobserve() {} });
  const hero = { width: 3840, height: 1240, closed: 0, close() { this.closed++; } };
  const node = canvas();
  const still = canvasStills(async () => hero, 0, true)(node, 'hero.jpg');
  observer([{ target: node, contentRect: { width: 1304, height: 379 } }]);
  await new Promise(setImmediate);
  assert.deepEqual([node.width, node.height, hero.closed], [1304, 379, 1]);
  // halved once to 1920x620, then the middle 1920x558 of that, as 1304/3840 is the larger scale
  const [[half, ...rect]] = node.draws;
  assert.deepEqual([half.width, half.height], [0, 0]);
  assert.deepEqual(rect.map((v) => Math.round(v)), [0, 31, 1920, 558, 0, 0, 1304, 379]);
  still.destroy();
  assert.deepEqual([node.width, node.height], [0, 0]);
});

test('One canvas is watched for the size of all of a set, and the others again once it changes', (t) => {
  const watched = new Set();
  const drawn = [];
  let observer;
  const replace = (key, value) => {
    const old = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    t.after(() => old ? Object.defineProperty(globalThis, key, old) : delete globalThis[key]);
  };
  replace('devicePixelRatio', 1);
  replace('setTimeout', (run) => { run(); });
  replace('clearTimeout', () => {});
  replace('ResizeObserver', class {
    constructor(cb) { observer = cb; }
    observe(node) { watched.add(node); }
    unobserve(node) { watched.delete(node); }
  });
  const action = canvasStills((path) => { drawn.push(path); return new Promise(() => {}); });
  const report = (width, height) => observer([...watched].map((target) => ({ target, contentRect: { width, height } })));
  const nodes = [{}, {}, {}];
  const views = nodes.map((node, i) => action(node, String(i)));
  assert.deepEqual([...watched], nodes);
  report(0, 0); // not laid out yet
  assert.deepEqual([...watched], nodes);
  report(200, 113);
  assert.deepEqual([[...watched], drawn.splice(0)], [[nodes[0]], ['0', '1', '2']]);
  report(240, 135);
  assert.deepEqual([[...watched], drawn.splice(0)], [nodes, ['0']]);
  report(240, 135);
  assert.deepEqual([[...watched], drawn.splice(0)], [[nodes[0]], ['1', '2']]);
  views[0].destroy();
  assert.deepEqual([...watched], [nodes[1]]);
  report(240, 135);
  assert.deepEqual([[...watched], drawn.splice(0)], [[nodes[1]], []]);
  // resized in the same frame as the one watched left
  views[1].destroy();
  const late = {};
  const last = action(late, 'late');
  report(200, 113);
  assert.deepEqual(drawn.splice(0), ['2', 'late']);
  report(200, 113);
  assert.deepEqual([[...watched], drawn.splice(0)], [[nodes[2]], []]);
  views[2].destroy();
  last.destroy();
  assert.equal(watched.size, 0);
});

test('Closing the editor or hover preview clears the video source before releasing its decoder', () => {
  const events = [];
  const video = {
    src: 'file:generated.mp4',
    removeAttribute(name) { assert.equal(name, 'src'); events.push('clear'); delete this[name]; },
    load() { assert.equal(this.src, undefined); events.push('release'); }
  };
  const action = unloadVideo(video);
  assert.deepEqual(events, []); // an active or scrubbing player stays loaded
  assert.ok(video.src);
  action.destroy();
  assert.deepEqual(events, ['clear', 'release']);
});

test('Leaving a card skips its pending still, cancels an active one and keeps the new queue in order', async () => {
  const events = [];
  const first = Promise.withResolvers();
  let owner;
  const add = (name, make) => queueStill(
    (task) => { events.push(name); return make(task); },
    (thumb) => events.push(thumb),
    () => events.push('failed')
  );
  const leave = add('old', (task) => { owner = task; return first.promise; });
  const skip = add('pending', () => Promise.resolve('hidden.jpg'));
  add('broken', () => Promise.reject(new Error('save')));
  const fresh = Promise.withResolvers();
  add('same path', () => fresh.promise);
  await Promise.resolve();
  skip();
  leave();
  assert.ok(owner.cancelled);
  assert.deepEqual(events, ['old']);
  first.resolve('old.jpg'); // a submitted write still finishes before the next one
  await new Promise(setImmediate);
  assert.deepEqual(events, ['old', 'broken', 'failed', 'same path']);
  leave();
  fresh.resolve('fresh.jpg');
  await new Promise(setImmediate);
  assert.deepEqual(events, ['old', 'broken', 'failed', 'same path', 'fresh.jpg']);
});

test('Video waits detach on cancellation, load failure and success', async () => {
  for (const event of ['loadeddata', 'seeked']) {
    const video = {};
    const owner = {};
    const handler = 'on' + event;
    const waiting = waitForVideo(video, event, owner, () => {});
    owner.interrupt(new Error('cancelled'));
    await assert.rejects(waiting, /cancelled/);
    assert.equal(video[handler], null);
    assert.equal(video.onerror, null);
    assert.equal(owner.interrupt, undefined);
    await assert.rejects(waitForVideo(video, event, {}, () => { throw new Error('load'); }), /load/);
    await assert.rejects(waitForVideo(video, event, {}, () => video.onerror()), /can't read/);
    await waitForVideo(video, event, {}, () => video[handler]());
    assert.equal(video[handler], null);
    assert.equal(video.onerror, null);
  }
});

test('Mute and solo keep unaffected audio running while joining tracks align to the video', () => {
  const calls = [];
  const lanes = [15, 15, 3, 15].map((duration, i) => ({
    audio: { i, duration, paused: i > 1, pause() { this.paused = true; calls.push(['pause', i]); } }
  }));
  function start(audio, time) { audio.paused = false; calls.push(['start', audio.i, time]); }
  changeMix(lanes, [0, 1], [1, 2, 3], 8, start);
  assert.deepEqual(calls, [['pause', 0], ['start', 3, 8]]);
  assert.deepEqual(lanes.map((x) => x.audio.paused), [true, false, true, false]);
  calls.length = 0;
  lanes[1].audio.paused = true; // Retry a selected track that failed to start before.
  changeMix(lanes, [1, 2, 3], [1, 2, 3], 9, start);
  assert.deepEqual(calls, [['start', 1, 9]]);
  calls.length = 0;
  changeMix(lanes, [1, 2, 3], [1, 3], 15, start);
  assert.deepEqual(calls, [['pause', 2], ['pause', 1], ['pause', 3]]);
});

test('Trim limits respect the nearest untouched parts; shaded gaps preserve range boundaries', () => {
  const others = Object.freeze([[7, 8], [0, 3], [9, 10], [2, 4], [6, 6.5]]);
  assert.deepEqual(trimBounds(others, 4, 6, 11), { lo: 4, hi: 6 });
  assert.deepEqual(trimBounds(others, 0, 0, 11), { lo: 0, hi: 0 });
  assert.deepEqual(trimBounds(others, 8, 11, 11), { lo: 8, hi: 11 });
  assert.deepEqual(trimBounds([], 0, 5, 5), { lo: 0, hi: 5 });
  assert.deepEqual(trimGaps([[1, 2], [2, 4], [4.5, 7]], 11), [[0, 1], [4, 4.5], [7, 11]]);
  assert.deepEqual(trimGaps([], 7), [[0, 7]]);
  assert.deepEqual(trimGaps([[0, 4]], 4), []);
});

test('Loop keeps the same ordinary frames as MP4 export, including a one-frame part', () => {
  const ticks = (time) => Math.trunc(time * 10_000_000);
  for (const fps of [24, 30, 60, 120]) {
    const frame = (i) => i / fps;
    const parts = [[frame(fps), frame(fps + 1)], [frame(2 * fps), frame(2 * fps + 4)]];
    for (let i = 0; i <= 3 * fps; i++) {
      const sample = Math.floor(i * 10_000_000 / fps);
      const exported = parts.some(([start, end]) => ticks(start) <= sample && sample < ticks(end));
      // seekPreview lands one quarter of a frame into the same sample.
      const currentTime = frame(i) + 0.25 / fps;
      assert.equal(loopSeekTarget(parts, currentTime) === undefined, exported, `${fps} fps, frame ${i}`);
    }
  }
});

test('Loop seeks across a gap and wraps to zero without seeking between touching parts', () => {
  const parts = [[0, 1], [1, 2], [3, 4]];
  assert.equal(loopSeekTarget(parts, 1), undefined);
  assert.equal(loopSeekTarget(parts, 2), 3);
  assert.equal(loopSeekTarget(parts, 3), undefined);
  assert.equal(loopSeekTarget(parts, 4), 0);
});

test('Scrubbing skips only repeated paused-frame requests; other seeks still run', () => {
  const requests = [];
  let current = 0;
  const video = { paused: true, get currentTime() { return current; }, set currentTime(t) { current = t; requests.push(t); } };
  seekPreview(video, 2, 60, true);
  seekPreview(video, 2, 60, true);
  seekPreview(video, 2 + 1 / 60, 60, true);
  assert.deepEqual(requests, [2 + 0.25 / 60, 2 + 1.25 / 60]);
  seekPreview(video, 2 + 1 / 60, 60, false); // keyboard, mark, or loop seek
  video.paused = false;
  seekPreview(video, 2 + 1 / 60, 60, true);
  video.paused = true;
  current = 0; // the decoder hasn't accepted the old target
  seekPreview(video, 2 + 1 / 60, 60, true);
  assert.equal(requests.length, 5);
});

test('Stepping away releases pending track players without touching the next load', async (t) => {
  const previous = globalThis.Audio;
  t.after(() => { if (previous === undefined) delete globalThis.Audio; else globalThis.Audio = previous; });
  globalThis.Audio = class {
    calls = [];
    pause() { this.calls.push('pause'); }
    removeAttribute(key) { this.calls.push(key); delete this[key]; }
    load() { this.calls.push('load'); }
  };

  const old = preparePlayers(['game', 'mic']);
  const [game, mic] = old.players;
  game.onloadedmetadata();
  old.release();
  const next = preparePlayers(['game']);
  const [fresh] = next.players;
  await old.ready;
  old.release();
  for (const player of [game, mic]) {
    assert.equal(player.onloadedmetadata, null);
    assert.equal(player.onerror, null);
    assert.deepEqual(player.calls, ['pause', 'src', 'load']);
  }
  assert.equal(fresh.src, 'game');
  assert.equal(fresh.preload, 'auto');
  assert.deepEqual(fresh.calls, []);
  fresh.onloadedmetadata();
  await next.ready;
  assert.equal(fresh.onerror, null);
  next.release();
  assert.deepEqual(fresh.calls, ['pause', 'src', 'load']);

  const bad = preparePlayers(['game', 'mic']);
  const [broken] = bad.players;
  broken.error = { message: 'bad file' };
  broken.onerror();
  await assert.rejects(bad.ready, (e) => e === 'bad file');
  bad.release();
});

test('Library edits share untouched snapshots and only replace the rows with changed stars', () => {
  const found = Object.freeze([
    Object.freeze({ path: 'a', starred: true }),
    Object.freeze({ path: 'b', starred: false }),
    Object.freeze({ path: 'a', starred: false })
  ]);
  const gone = new Set();
  const stars = new Map();
  assert.equal(withEdits(found, gone, stars), found);
  gone.add('b');
  stars.set('a', false);
  const hidden = withEdits(found, gone, stars);
  assert.deepEqual(hidden, [found[2], found[2]]);
  assert.notEqual(hidden[0], found[0]);
  assert.equal(hidden[1], found[2]);
  stars.set('a', true);
  gone.clear();
  const visible = withEdits(found, gone, stars);
  assert.equal(visible[0], found[0]);
  assert.equal(visible[1], found[1]);
  assert.equal(visible[2].starred, true);
  assert.equal(found[2].starred, false);
  stars.clear();
  assert.equal(withEdits(found, gone, stars), found);
});

test('A single pending star reuses an unchanged snapshot and changes all matching rows', () => {
  const first = Object.freeze({ ...clip('one'), path: 'same', starred: true });
  const twin = Object.freeze({ ...first, name: 'another visible entry' });
  const other = Object.freeze({ ...clip('two'), path: 'other', starred: false });
  const found = [first, twin, other];
  let reads = 0;
  class PendingStars extends Map {
    get(path) { reads++; return super.get(path); }
  }
  assert.equal(withEdits(found, new Set(), new PendingStars([['same', true]])), found);
  assert.equal(withEdits(found, new Set(), new PendingStars([['gone', true]])), found);
  const readonly = Object.freeze(found);
  const changed = withEdits(readonly, new Set(), new PendingStars([['same', false]]));
  assert.deepEqual(changed.map((row) => row.starred), [false, false, false]);
  assert.equal(changed[2], other);
  assert.deepEqual(readonly.map((row) => row.starred), [true, true, false]);
  const kept = withEdits(readonly, new Set(['other']), new PendingStars([['same', false]]));
  assert.deepEqual(kept, changed.slice(0, 2));
  assert.equal(reads, 0);
});

test('Refresh keeps pending removals and conflicting stars until the first matching clip catches up', () => {
  const clips = Object.freeze([
    { path: 'a', starred: true }, { path: 'b', starred: false },
    { path: 'b', starred: true }, { path: 'c', starred: false }
  ]);
  const gone = new Set(['a', 'missing', 'b']);
  const stars = new Map([['a', true], ['b', true], ['c', false], ['missing', false]]);
  reconcile(clips, gone, stars);
  assert.deepEqual([...gone], ['a', 'b']);
  assert.deepEqual([...stars], [['b', true]]);
  reconcile(clips.slice(2), gone, stars);
  assert.deepEqual([...gone], ['b']);
  assert.equal(stars.size, 0);
  reconcile([], gone, stars);
  assert.equal(gone.size, 0);
});

test('Bulk refresh scans the snapshot once, not once per pending path', () => {
  let reads = 0;
  const clips = Array.from({ length: 256 }, (_, i) => ({
    get path() { reads++; return String(i); },
    starred: true
  }));
  const stars = new Map(Array.from({ length: 64 }, (_, i) => [String(i * 4), true]));
  const gone = new Set(['missing']);
  reconcile(clips, gone, stars);
  assert.equal(stars.size, 0);
  assert.equal(gone.size, 0);
  assert.ok(reads <= clips.length * 2);
});

test('Removal moves focus in display order, then wraps past the removed prefix', () => {
  const [a, b, c, d, e] = Array.from({ length: 5 }, () => clip('Same label'));
  const listed = Object.freeze([a, b, c, d, e]);
  assert.equal(afterRemoval(listed, [c]), d);
  assert.equal(afterRemoval(listed, [a, c]), d);
  assert.equal(afterRemoval(listed, [e]), a);
  assert.equal(afterRemoval(listed, [a, b, d, e]), c);
  assert.equal(afterRemoval(listed, listed), undefined);
  assert.equal(afterRemoval([a], [a]), undefined);
});

test('Sidebar counts match unsearched shelves at local midnight and the rolling week boundary', (t) => {
  const now = new Date(2026, 2, 29, 12, 34, 56).getTime();
  t.mock.timers.enable({ apis: ['Date'], now });
  const midnight = new Date(now).setHours(0, 0, 0, 0);
  const week = now - 7 * 864e5;
  const clips = Object.freeze([
    { kind: 'clip', modified: midnight - 1, starred: true },
    { kind: 'clip', modified: midnight },
    { kind: 'clip', modified: week - 1, starred: true },
    { kind: 'clip', modified: week },
    { kind: 'clip', modified: 0 },
    { kind: 'clip', modified: now + 1, starred: true },
    { kind: 'clip', modified: -1, starred: true },
    { kind: 'image', modified: now, starred: true },
    { kind: 'image', modified: -1 }
  ]);
  const counts = shelfCounts(clips);
  assert.deepEqual(counts, { all: 6, starred: 3, today: 2, week: 4, images: 1 });
  for (const [show, count] of Object.entries(counts)) {
    assert.equal(choose(clips, { show, search: '', sort: 'newest' }).length, count);
  }
  t.mock.timers.tick(1);
  assert.equal(shelfCounts(clips).week, 3);
});

test('A listing keeps the clips that read the same and the list when nothing changed', (t) => {
  const now = new Date(2026, 5, 10, 12).getTime();
  t.mock.timers.enable({ apis: ['Date'], now });
  const listing = (edit = {}) => ['a', 'b', 'c', 'd'].map((path, i) => ({
    path, kind: 'clip', source: null, app: 'Game', name: path, bytes: 1, modified: now - (i >> 1) * 1000,
    seconds: 1, fps: 60, hdr: false, starred: false, marks: [1.5], session: i, thumb: null, icon: null, ...edit[path]
  }));
  const kept = (next, shown) => next.map((clip) => shown.includes(clip));
  const update = libraryUpdate();
  const first = update([], listing());
  assert.equal(update(first, listing()), first);
  for (const edit of [{ starred: true }, { marks: [1.5, 2] }, { marks: [] }, { bytes: 2 }, { thumb: 'still' }, { icon: 'icon' }, { app: 'Other' }]) {
    const items = listing({ a: edit });
    const next = update(first, items);
    assert.deepEqual(next, items);
    assert.deepEqual(kept(next, first), [false, true, true, true]);
  }

  const added = [{ ...first[0], path: 'new', modified: now + 1 }, ...listing().map((clip) => ({ ...clip, session: clip.session + 1 }))];
  const grown = update(first, structuredClone(added));
  assert.deepEqual(grown, added);
  assert.deepEqual(kept(grown, first), [false, true, true, true, true]);
  const fewer = update(grown, listing().filter((clip) => clip.path !== 'a'));
  assert.deepEqual(fewer, listing().filter((clip) => clip.path !== 'a'));
  assert.equal(fewer[2], first[3]);

  // with b gone from the middle of a session, what's left of it comes apart
  const joined = [0, 0, 0, 1].map((session, i) => ({ ...listing()[i], session }));
  const hidden = withEdits(update([], joined), new Set(['b']), new Map());
  const apart = [0, 1, 2].map((session, i) => ({ ...hidden[i], session }));
  const split = update(hidden, structuredClone(apart));
  assert.deepEqual(split, apart);
  assert.notEqual(split, hidden);

  const pending = withEdits(update([], listing()), new Set(), new Map([['b', true]]));
  assert.equal(update(pending, listing({ b: { starred: true } })), pending);
  assert.deepEqual(update(pending, listing()), listing());
  assert.deepEqual(update(first, []), []);
});

test('A listing on another day or past the 7 day shelf starts the labels and counts over', (t) => {
  const now = new Date(2026, 5, 10, 12).getTime();
  t.mock.timers.enable({ apis: ['Date'], now });
  const listing = () => [clip('new', now), clip('old', now - 7 * 864e5)].map((clip) => ({ ...clip, path: clip.name }));
  const update = libraryUpdate();
  const first = update([], listing());
  assert.equal(update(first, listing()), first);
  t.mock.timers.tick(1);
  const week = update(first, listing());
  assert.notEqual(week, first);
  assert.deepEqual(week.map((clip, i) => clip === first[i]), [true, true]);
  assert.equal(update(week, listing()), week);
  t.mock.timers.setTime(now);
  assert.notEqual(update(week, listing()), week);
  t.mock.timers.setTime(now + 864e5);
  const tomorrow = listing();
  assert.equal(update(week, tomorrow), tomorrow);
});

test('Counting shelves visits each timestamp once', () => {
  let reads = 0;
  const clips = Array.from({ length: 256 }, () => ({
    kind: 'clip',
    get modified() { reads++; return 0; }
  }));
  assert.equal(shelfCounts(clips).all, clips.length);
  assert.equal(reads, clips.length);
});

test('Narrowed search preserves each shelf and sort across typing, backspacing and pastes', () => {
  const now = Date.now();
  const clips = ['Round 10', 'Round 2', 'Round 2', '2026-07-14 08-03-19 Goal', 'İstanbul', 'Again'].map((name, i) => ({
    ...clip(name, now - 1000 * i),
    starred: i % 2 === 0, seconds: i % 3, bytes: 6 - i, kind: i === 5 ? 'image' : 'clip'
  }));
  for (const show of ['all', 'images', 'week', 'starred', 'today']) {
    for (const sort of ['newest', 'oldest', 'name', 'largest', 'longest', 'game']) {
      const search = librarySearch(clips, show, sort);
      for (const text of ['', 'r', 'RO', 'round', 'Round 2', 'round 20', 'round', '2', '10', 'goal', 'goal game', 'i', 'İs', '  ', 'again']) {
        assert.deepEqual(search(text), choose(clips, { show, sort, search: text }));
      }
    }
  }
});

test('Equivalent search edits reuse the displayed rows only while the same cutoff applies', (t) => {
  const now = 1_800_000_000_000;
  t.mock.timers.enable({ apis: ['Date'], now });
  const a = clip('Racing final', now), edge = clip('Racing', now - 7 * 864e5);
  const all = librarySearch([a, edge], 'all', 'newest');
  const matched = all('racing');
  assert.equal(all(' RACING '), matched);
  assert.notEqual(all('racing f'), matched);
  const empty = all('not present');
  assert.equal(all('NOT PRESENT '), empty);
  const week = librarySearch([a, edge], 'week', 'newest');
  const first = week('rac');
  assert.deepEqual(first, [a, edge]);
  assert.equal(week('RAC '), first);
  t.mock.timers.tick(1);
  assert.deepEqual(week('RAC '), [a]);
  t.mock.timers.setTime(now);
  assert.deepEqual(week(' rac '), [a, edge]);
});

test('Library search keeps displayed times, raw names, cross-field phrases and Unicode case folding', () => {
  const ordinary = { ...clip('ΟΣ'), app: 'İstanbul' };
  const ranked = { ...clip('2026-07-14 08-03-19 Goal', Date.UTC(2026, 6, 14, 8, 3, 19)), app: 'Racing Night' };
  const clipWithTabs = { ...clip('before\tafter'), app: 'Other' };
  const dotted = { ...clip('Cool Stuff'), app: 'I\u0307' };
  const clips = [ordinary, ranked, clipWithTabs, dotted];
  const clock = title(ranked).slice(0, -' Goal'.length);
  for (const [words, expected] of [
    ['ος', [ordinary]], ['i\u0307', [ordinary, dotted]], ['σ', []],
    [clock, [ranked]], ['08-03-19', [ranked]], ['GOAL', [ranked]],
    ['goal 2026', [ranked]], ['goal racing', [ranked]], ['racing night', [ranked]],
    ['before\tafter', [clipWithTabs]], ['before after', []]
  ]) {
    assert.deepEqual(choose(clips, { show: 'all', sort: 'newest', search: words }), expected, JSON.stringify(words));
  }
  const search = librarySearch(clips, 'all', 'newest');
  assert.deepEqual(search('g'), [ranked]);
  assert.deepEqual(search('goal r'), [ranked]);
  assert.deepEqual(search('GOAL RACING'), [ranked]);
  assert.deepEqual(search('no match'), []);
});

test('Narrowing keeps visible row identity until a clip actually leaves', (t) => {
  const now = 1_800_000_000_000;
  t.mock.timers.enable({ apis: ['Date'], now });
  const a = clip('Racing final', now), edge = clip('Racing qualifier', now - 7 * 864e5);
  const search = librarySearch([a, edge], 'week', 'name');
  const first = search('r');
  assert.equal(search('ra'), first);
  assert.equal(search('raci'), first);
  t.mock.timers.tick(1);
  const narrowed = search('racing');
  assert.deepEqual(narrowed, [a]);
  assert.notEqual(narrowed, first);
  assert.equal(search('racing final'), narrowed);
  assert.deepEqual(first, [a, edge]); // earlier users of the result keep their rows
  t.mock.timers.setTime(now);
  assert.deepEqual(search('ra'), [a, edge]);
});

test('Game phrases can match without formatting the recording time', () => {
  let checks = 0;
  const item = {
    ...clip('2026-07-14 08-03-19 Goal'),
    app: 'Racing İSTANBUL',
    get modified() { checks++; return Date.UTC(2026, 6, 14, 8, 3, 19); }
  };
  assert.deepEqual(choose([item], { ...names, search: 'racing i\u0307stan' }), [item]);
  assert.equal(checks, 1); // date eligibility only, no displayed-time formatting
  assert.deepEqual(choose([item], { ...names, search: 'goal racing' }), [item]);
});

test('Name search reuses its sorted shelf when a query widens, with stable numeric ties', () => {
  const clips = [clip('Round 10'), clip('Round 2'), clip('Round 02'), clip('Round 7')];
  const search = librarySearch(clips, 'all', 'name');
  const full = search('');
  assert.deepEqual(full, [clips[1], clips[2], clips[3], clips[0]]);
  assert.deepEqual(search('Round 10'), [clips[0]]);
  assert.deepEqual(search('Round 2'), [clips[1]]);
  assert.equal(search(''), full);
});

test('The sorted shelf drops expired clips and restores them on clock rollback', (t) => {
  const now = 1_800_000_000_000;
  t.mock.timers.enable({ apis: ['Date'], now });
  const a = clip('Round 2', now), edge = clip('Round 10', now - 7 * 864e5);
  const search = librarySearch([edge, a], 'week', 'name');
  const full = search('');
  assert.deepEqual(full, [a, edge]);
  assert.deepEqual(search('Round 2'), [a]);
  t.mock.timers.tick(1);
  assert.deepEqual(search('Round'), [a]);
  assert.deepEqual(search(''), [a]);
  assert.deepEqual(full, [a, edge]);
  t.mock.timers.setTime(now);
  assert.deepEqual(search(''), [a, edge]);
});

test('Narrowed search respects the moving week boundary, including clock rollback', (t) => {
  const now = 1_800_000_000_000;
  t.mock.timers.enable({ apis: ['Date'], now });
  const first = clip('round', now);
  const old = clip('round', now - 7 * 864e5);
  const search = librarySearch([first, old], 'week', 'newest');
  assert.deepEqual(search('r'), [first, old]);
  t.mock.timers.tick(1);
  assert.deepEqual(search('ro'), [first]);
  t.mock.timers.setTime(now);
  assert.deepEqual(search('rou'), [first, old]);
});

test('Additional search letters only revisit matches and a new snapshot starts fresh', () => {
  let reads = 0;
  const skipped = { ...clip('else'), get name() { reads++; return 'else'; } };
  const hit = clip('round');
  const search = librarySearch([skipped, hit], 'all', 'newest');
  assert.deepEqual(search('r'), [hit]);
  reads = 0;
  assert.deepEqual(search('ro'), [hit]);
  assert.equal(reads, 0);
  assert.deepEqual(search('other'), []);
  assert.ok(reads > 0);
  assert.deepEqual(librarySearch([hit], 'all', 'newest')('round'), [hit]);
});

test('Game sidebar and detail keep the full recording groups while cover search narrows independently', () => {
  const shot = { ...clip('shot'), kind: 'image', app: 'Other', bytes: 42, icon: null };
  const first = { ...clip('one'), app: 'Racing', bytes: 7, icon: 'icon.png' };
  const second = { ...clip('two'), app: 'Racing', bytes: 11, icon: null };
  const third = { ...clip('three'), app: 'Puzzle', bytes: 3, icon: null };
  const items = Object.freeze([shot, first, third, second]);
  const all = games(items);
  const filtered = games([second]);
  assert.deepEqual(all.map((g) => [g.app, g.icon, g.bytes]), [['Racing', 'icon.png', 18], ['Puzzle', null, 3]]);
  assert.deepEqual(all[0].clips, [first, second]);
  assert.deepEqual(filtered.map((g) => [g.app, g.bytes]), [['Racing', 11]]);
  assert.equal(all[0].clips[1], filtered[0].clips[0]);
});

test('Name uses the displayed title, numeric runs, local collation, and stable ties', () => {
  const clips = Object.freeze([
    clip('Round 10'), clip('Round 02'), clip('Round 2'), clip(''), clip('Á'), clip('A\u0301'),
    clip('2025-01-02 10-30-00', 1), clip('2024-12-10 12-00-00', 1), clip('2025-01-02 10-30-00 Play 2', 5000000)
  ]);
  const sorted = choose(clips, names);
  assert.deepEqual(sorted, reference(clips));
  assert.ok(sorted.indexOf(clips[1]) < sorted.indexOf(clips[2]));
  assert.ok(sorted.indexOf(clips[2]) < sorted.indexOf(clips[0]));
  assert.ok(sorted.indexOf(clips[6]) < sorted.indexOf(clips[7]));
  assert.deepEqual(choose(clips, { ...names, sort: 'newest' }), clips);
});

test('Name filters before sorting, keeps clip identity, and picks up new metadata', () => {
  const a = clip('Play 12');
  const b = clip('Play 2');
  const clips = [a, b, clip('skip'), { ...clip('Play 1'), kind: 'image' }];
  const query = { ...names, search: ' PLAY ' };
  assert.deepEqual(choose(clips, query), [b, a]);
  a.name = 'Play 1';
  assert.equal(choose(clips, query)[0], a);
  assert.deepEqual(choose(clips, { ...query, show: 'images' }), [clips[3]]);
  assert.deepEqual(choose(clips, { ...query, show: 'starred' }), []);
});

test('File sizes preserve binary units, locale rules, precision and rounding across render turns', async () => {
  const values = [0, 1, 1024, 1025, 102399, 102400, 2 ** 20 - 1, 2 ** 30 - 1, 2 ** 30, 2 ** 42, Number.MAX_SAFE_INTEGER];
  for (const digits of [undefined, 0, 1, 2, 4]) {
    for (const bytes of values) {
      const [value, places, unit] = bytes >= 2 ** 30
        ? [bytes / 2 ** 30, 2, 'GB']
        : bytes >= 102400 || !bytes
          ? [bytes / 2 ** 20, 1, 'MB']
          : [Math.ceil(bytes / 1024), 0, 'KB'];
      const amount = value.toLocaleString(undefined, { minimumFractionDigits: digits ?? places, maximumFractionDigits: digits ?? places });
      assert.equal(size(bytes, digits), amount + ' ' + unit);
    }
    await Promise.resolve();
  }
  assert.throws(() => size(1024, -1), RangeError);
});

test('Card sizes release their formatter before the next render', async (t) => {
  const NumberFormat = Intl.NumberFormat;
  let locale = 'en-US';
  let created = 0;
  t.mock.method(Intl, 'NumberFormat', function (requested, options) {
    created++;
    return new NumberFormat(requested ?? locale, options);
  });
  const expected = () => new NumberFormat(locale, { minimumFractionDigits: 1, maximumFractionDigits: 1 }).format(1.5) + ' MB';
  const bytes = 1.5 * 2 ** 20;
  for (let i = 0; i < 10; i++) assert.equal(size(bytes), expected());
  assert.equal(created, 1);
  await Promise.resolve();
  locale = 'de-DE';
  assert.equal(size(bytes), expected());
  assert.equal(created, 2);
});

test('Thumbnail cards share visibility tracking, release media on hide and ignore stale observers', (t) => {
  const previous = { document: globalThis.document, observer: globalThis.IntersectionObserver };
  t.after(() => {
    if (previous.document === undefined) delete globalThis.document;
    else globalThis.document = previous.document;
    if (previous.observer === undefined) delete globalThis.IntersectionObserver;
    else globalThis.IntersectionObserver = previous.observer;
  });
  const observers = [];
  globalThis.document = Object.assign(new EventTarget(), { hidden: false });
  globalThis.IntersectionObserver = class {
    nodes = new Set();
    constructor(callback) { observers.push(this); this.callback = callback; }
    observe(node) { this.nodes.add(node); }
    unobserve(node) { this.nodes.delete(node); }
    disconnect() { this.nodes.clear(); }
    report(...nodes) {
      this.callback(nodes.map(([target, isIntersecting]) => ({ target, isIntersecting })), this);
    }
  };

  const a = {}, b = {};
  const visible = new Set();
  const track = (node) => watchStill(node, (near) => near ? visible.add(node) : visible.delete(node));
  const stopA = track(a);
  const stopB = track(b);
  assert.equal(observers.length, 1);
  const [first] = observers;
  first.report([a, true], [b, false]);
  assert.deepEqual([...visible], [a]);
  first.report([a, false], [b, true]);
  assert.deepEqual([...visible], [b]);
  document.hidden = true;
  document.dispatchEvent(new Event('visibilitychange'));
  assert.equal(visible.size, 0);
  assert.equal(first.nodes.size, 0);
  stopA();
  document.hidden = false;
  document.dispatchEvent(new Event('visibilitychange'));
  assert.equal(observers.length, 2);
  assert.deepEqual([...observers[1].nodes], [b]);
  first.report([b, true]);
  assert.equal(visible.size, 0);
  observers[1].report([b, true]);
  assert.deepEqual([...visible], [b]);
  stopB();
  assert.equal(observers[1].nodes.size, 0);
});

test('Stopping a microphone test discards the pending reading and prevents another request', async () => {
  const reading = Promise.withResolvers();
  let requests = 0;
  const levels = [];
  const meter = microphoneTest(() => {
    requests++;
    assert.equal(requests, 1);
    return reading.promise;
  }, (level) => levels.push(level), assert.fail);
  const pending = meter.start();
  meter.stop();
  reading.resolve(0.9);
  await pending;
  assert.equal(requests, 1);
  assert.deepEqual(levels, [0, null]);
});

test('Neither stale readings nor failures can end or overwrite a restarted microphone test', async () => {
  const pending = [];
  const levels = [];
  const errors = [];
  const meter = microphoneTest(() => {
    const reading = Promise.withResolvers();
    pending.push(reading);
    return reading.promise;
  }, (level) => levels.push(level), (e) => errors.push(e));
  const first = meter.start();
  meter.stop();
  const second = meter.start();
  meter.stop();
  const active = meter.start();
  pending[2].resolve(0.25);
  await Promise.resolve();
  pending[0].resolve(0.8);
  pending[1].reject('stale');
  await Promise.all([first, second]);
  assert.equal(pending.length, 4);
  assert.deepEqual(levels, [0, null, 0, null, 0, 0.25]);
  assert.deepEqual(errors, []);
  pending[3].reject('unavailable');
  await active;
  assert.deepEqual(errors, ['unavailable']);
  assert.equal(levels.at(-1), null);
});

test('Synchronous library notifications share one scan, then a later edit starts a new one', async () => {
  const versions = [];
  const refresh = libraryRefresh(async (current) => { versions.push(current); });
  await Promise.all(Array.from({ length: 20 }, refresh));
  assert.equal(versions.length, 1);
  assert.ok(versions[0]());
  await refresh();
  assert.equal(versions.length, 2);
  assert.equal(versions[0](), false); // a late disk report for the old folder
  assert.ok(versions[1]());
});

test('Bursts during a library read wait for the newest snapshot, including edits during the retry', async () => {
  const pending = [];
  const shown = [];
  const refresh = libraryRefresh(async (current) => {
    const read = Promise.withResolvers();
    pending.push(read);
    const value = await read.promise;
    if (current()) shown.push(value);
  });
  const first = refresh();
  await Promise.resolve();
  const rename = refresh();
  const edits = Array.from({ length: 40 }, refresh);
  let done = false;
  rename.then(() => { done = true; });
  assert.equal(pending.length, 1);
  pending[0].resolve('old');
  await new Promise(setImmediate);
  assert.equal(pending.length, 2);
  assert.equal(done, false);
  const last = refresh();
  pending[1].resolve('renamed');
  await new Promise(setImmediate);
  assert.equal(pending.length, 3);
  assert.equal(done, false);
  pending[2].resolve('newest');
  await Promise.all([first, rename, ...edits, last]);
  assert.deepEqual(shown, ['newest']);
  assert.ok(done);
});

test('A failed library scan does not block the next refresh', async () => {
  let calls = 0;
  const refresh = libraryRefresh(async () => {
    if (++calls === 1) throw new Error('offline');
  });
  await assert.rejects(refresh(), /offline/);
  await refresh();
  assert.equal(calls, 2);
});

test('A successful clip scan is visible while settings are pending and after they fail', async () => {
  const prefs = Promise.withResolvers();
  let snapshot = ['old.mp4'];
  let settings = { folder: 'last known' };
  const notices = [];
  const readSettings = refreshReader(() => prefs.promise, (value) => { settings = value; }, (e) => notices.push(['settings', e]));
  const readClips = refreshReader(async () => ['saved.mp4'], (items) => { snapshot = items; }, (e) => notices.push(['clips', e]));

  const refreshingSettings = readSettings();
  await readClips();
  assert.deepEqual(snapshot, ['saved.mp4']);
  assert.deepEqual(notices, []);
  prefs.reject('temporarily unavailable');
  await refreshingSettings;
  assert.deepEqual(snapshot, ['saved.mp4']);
  assert.deepEqual(settings, { folder: 'last known' });
  assert.deepEqual(notices, [['settings', 'temporarily unavailable']]);
});

test('A stale settings response and a failed clip scan leave the last good library intact', async () => {
  let snapshot = ['last good.mp4'];
  const pending = [], folders = [], notices = [];
  const readSettings = refreshReader(
    () => {
      const read = Promise.withResolvers();
      pending.push(read);
      return read.promise;
    },
    (prefs) => folders.push(prefs.folder),
    (e) => notices.push(['settings', e])
  );
  const readClips = refreshReader(
    async () => { throw 'no disk'; },
    (items) => { snapshot = items; },
    (e) => notices.push(['clips', e])
  );

  const first = readSettings();
  await Promise.resolve();
  const next = readSettings();
  await readClips();
  pending[0].resolve({ folder: 'stale' });
  await new Promise(setImmediate);
  assert.deepEqual(folders, []);
  pending[1].resolve({ folder: 'current' });
  await Promise.all([first, next]);
  assert.deepEqual(folders, ['current']);
  assert.deepEqual(snapshot, ['last good.mp4']);
  assert.deepEqual(notices, [['clips', 'no disk']]);
});
