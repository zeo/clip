import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import test from 'node:test';

// The keyboard map is the only UI dependency in types.ts; don't start the desktop host.
const hooks = registerHooks({
  resolve(specifier, context, next) {
    return specifier === './view.svelte' ? { shortCircuit: true, url: 'data:text/javascript,export const keys={}' } : next(specifier, context);
  }
});
const { choose, title } = await import('../web/src/types.ts');
hooks.deregister();

const names = { show: 'all', search: '', sort: 'name' };
const clip = (name, modified = 1) => ({ kind: 'clip', name, modified, app: 'Game' });
const reference = (clips) => [...clips].sort((a, b) => title(a).localeCompare(title(b), undefined, { numeric: true }));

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
