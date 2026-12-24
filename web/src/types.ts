import { keys } from './view.svelte';

export type Settings = {
  buffer: number;
  fps: number;
  height: number;
  mbps: number;
  hdr10: boolean;
  mic: boolean;
  apps: string[];
  record: string[];
  folder: string;
  sources: string[];
  startWithWindows: boolean;
  cap: number;
  hasSgdbKey: boolean;
  hotkeys: Hotkey[];
  volumes: Record<string, number>;
  micDevice: string;
  pushToTalk: number;
  sound: boolean;
  soundVolume: number;
  notify: boolean;
  keepDays: number;
  openOnStart: boolean;
  closeToTray: boolean;
  ignore: string[];
  notice: boolean;
  noticeCorner: Corner;
  auto: string[];
  autoBefore: number;
  autoAfter: number;
};

export type AutoGame = { id: string; name: string; plays: string; missing: string | null };

export type Corner = 'top-left' | 'top-right' | 'bottom-left' | 'bottom-right';

// mods are MOD_ALT 1, MOD_CONTROL 2, MOD_SHIFT 4 and MOD_WIN 8, key is a virtual key code with 0 for none
export type Hotkey = { action: Action; mods: number; key: number; seconds: number };
export type Action = 'save' | 'mark' | 'shot' | 'mic' | 'record' | 'rewind';

export const ACTIONS: Record<Action, { name: string; does: string; key: string }> = {
  save: { name: 'Save a clip', does: 'Saves what the buffer holds', key: 'Save' },
  mark: { name: 'Mark a moment', does: 'Marks now and saves a moment later', key: 'Mark' },
  shot: { name: 'Take a screenshot', does: 'Saves the next frame as a png', key: 'Screenshot' },
  mic: { name: 'Mute the mic', does: 'Mutes or unmutes the mic in clips', key: 'Mic' },
  record: { name: 'Start or stop recording', does: 'Records until pressed again', key: 'Record' },
  rewind: { name: 'Rewind the buffer', does: 'Opens the buffer in clip to keep just a part', key: 'Rewind' }
};

const ALT = 1;
const CTRL = 2;
const SHIFT = 4;
const F = (n: number) => 0x6f + n;
const hot = (action: Action, mods: number, key: number): Hotkey => ({ action, mods, key, seconds: 0 });

// each app's keys as it ships them, so people coming over keep their muscle memory
export const PRESETS: { name: string; hotkeys: Hotkey[] }[] = [
  { name: 'clip', hotkeys: [hot('save', ALT, F(9)), hot('mark', ALT, F(10))] },
  { name: 'Medal', hotkeys: [hot('save', 0, F(8)), hot('record', ALT, F(7))] },
  { name: 'NVIDIA App', hotkeys: [hot('save', ALT, F(10)), hot('record', ALT, F(9)), hot('shot', ALT, F(1))] },
  { name: 'SteelSeries Moments', hotkeys: [hot('save', ALT, 0x53), hot('mic', ALT, 0x4d)] },
  {
    name: 'AMD Software',
    hotkeys: [hot('save', CTRL | SHIFT, 0x53), hot('record', CTRL | SHIFT, 0x45), hot('shot', CTRL | SHIFT, 0x49)]
  }
];


export type Status = {
  recording: boolean;
  app: string;
  exe: string;
  message: string;
  paused: boolean;
  hotkeys: (Hotkey & { taken: boolean })[];
  mic_muted: boolean;
  // ms since 1970 a long recording started, 0 when none runs
  taping: number;
  // no hardware encoder was found, so the cpu records at 720p30
  on_cpu: boolean;
  // the encoder, size, rate and colour being recorded
  summary: string;
};

// how long after a mark the clip saves, which a short buffer halves so the mark stays in it
export function markWait(buffer: number): string {
  return length(Math.min(15, Math.floor(buffer / 2)));
}

export function does(action: Action, buffer: number): string {
  return action === 'mark' ? `Marks now and saves ${markWait(buffer)} later` : ACTIONS[action].does;
}

export function short(hotkey: Hotkey): string {
  return hotkey.action === 'save' && hotkey.seconds ? `Save ${length(hotkey.seconds)}` : ACTIONS[hotkey.action].key;
}

export const resolution = (height: number) => (height >= 4320 ? 'Native size' : `${height}p`);

export function quality(s: Pick<Settings, 'height' | 'fps' | 'mbps'>): string {
  return `${resolution(s.height)}, ${s.fps} fps, ${s.mbps} Mbps`;
}

const named: Record<number, string> = {
  0x08: 'Backspace', 0x09: 'Tab', 0x0d: 'Enter', 0x13: 'Pause', 0x14: 'Caps Lock', 0x1b: 'Esc', 0x20: 'Space',
  0x21: 'Page Up', 0x22: 'Page Down', 0x23: 'End', 0x24: 'Home', 0x25: 'Left', 0x26: 'Up', 0x27: 'Right', 0x28: 'Down',
  0x2c: 'Print Screen', 0x2d: 'Insert', 0x2e: 'Delete', 0x6a: 'Num *', 0x6b: 'Num +', 0x6d: 'Num -', 0x6e: 'Num .',
  0x6f: 'Num /', 0x90: 'Num Lock', 0x91: 'Scroll Lock', 0xba: ';', 0xbb: '=', 0xbc: ',', 0xbd: '-', 0xbe: '.', 0xbf: '/',
  0xc0: '`', 0xdb: '[', 0xdc: '\\', 0xdd: ']', 0xde: "'"
};

export function keyName(vk: number): string {
  if (vk >= 0x70 && vk <= 0x87) return `F${vk - 0x6f}`;
  if ((vk >= 0x30 && vk <= 0x39) || (vk >= 0x41 && vk <= 0x5a)) return String.fromCharCode(vk);
  if (vk >= 0x60 && vk <= 0x69) return `Num ${vk - 0x60}`;
  return keys[vk] ?? named[vk] ?? `Key ${vk}`;
}

export function chord(hotkey: Pick<Hotkey, 'mods' | 'key'>): string {
  if (!hotkey.key) return 'None';
  const mods = ([[2, 'Ctrl'], [4, 'Shift'], [1, 'Alt'], [8, 'Win']] as const).filter(([bit]) => hotkey.mods & bit);
  return [...mods.map(([, name]) => name), keyName(hotkey.key)].join('+');
}

// the first working key of an action, for labels that name it
export function keyFor(status: Status, action: Hotkey['action']): string | null {
  const hotkey = status.hotkeys.find((h) => h.action === action && h.key && !h.taken);
  return hotkey ? chord(hotkey) : null;
}

export type Disk = { free: number; total: number };

export type Mic = { id: string; name: string };

export function length(seconds: number): string {
  return seconds < 60 ? `${seconds} s` : seconds < 3600 ? `${seconds / 60} min` : `${seconds / 3600} h`;
}

export type Clip = {
  path: string;
  kind: 'clip' | 'image';
  // the folder name when it's another app's, which clip only reads
  source: string | null;
  app: string;
  name: string;
  bytes: number;
  modified: number;
  seconds: number;
  fps: number;
  hdr: boolean;
  starred: boolean;
  marks: number[];
  session: number;
  thumb: string | null;
  icon: string | null;
};

export type Game = { app: string; icon: string | null; clips: Clip[]; bytes: number };

export type Track = { name: string; path: string; peaks: number[] };

// a longer buffer goes to a hidden folder in the clips folder instead of memory
export const IN_MEMORY = 600;

// The limit and meter apply to Clip's own folder, including screenshots; imported folders don't count.
export function recordingStorage(clips: readonly Clip[]) {
  let bytes = 0;
  let recordings = 0;
  for (const clip of clips) {
    if (clip.source) continue;
    bytes += clip.bytes;
    if (clip.kind === 'clip') recordings++;
  }
  return { bytes, recordings };
}

// the app and everything else at 192 kbps each, plus every app split out and the mic when it's on
export function bufferCost(s: Settings): string {
  const tracks = 2 + s.apps.length + (s.mic ? 1 : 0);
  const bytes = (s.buffer * (s.mbps * 1e6 + tracks * 192e3)) / 8;
  if (s.buffer <= IN_MEMORY) return `About ${size(bytes, 0)} of memory`;
  const drive = /^[a-z]:/i.exec(s.folder)?.[0] ?? 'the clips drive';
  return `About ${size(bytes, 0)} on ${drive}, in a hidden .buffer folder`;
}

export const GB = 2 ** 30;
const MB = 2 ** 20;

// A render formats many card sizes in one turn. Reuse up to three formatters
// for that batch only; the next turn picks up the current default locale.
const amounts = new Map<number, Intl.NumberFormat>();

// in the powers of 1024 explorer shows, so a size here matches the file's properties
export function size(bytes: number, digits?: number): string {
  const n = (value: number, places: number) => {
    const precision = digits ?? places;
    let format = amounts.get(precision);
    if (!format) {
      format = new Intl.NumberFormat(undefined, { minimumFractionDigits: precision, maximumFractionDigits: precision });
      if (precision === 0 || precision === 1 || precision === 2) {
        if (!amounts.size) queueMicrotask(() => amounts.clear());
        amounts.set(precision, format);
      }
    }
    return format.format(value);
  };
  if (bytes >= GB) return `${n(bytes / GB, 2)} GB`;
  return bytes >= 100 * 1024 || bytes === 0 ? `${n(bytes / MB, 1)} MB` : `${n(Math.ceil(bytes / 1024), 0)} KB`;
}

export const lastWeek = () => Date.now() - 7 * 864e5;

export function clock(seconds: number, hundredths = false): string {
  const m = Math.floor(seconds / 60);
  const s = seconds - m * 60;
  return `${m}:${hundredths ? s.toFixed(2).padStart(5, '0') : String(Math.floor(s)).padStart(2, '0')}`;
}

const hour = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit' });
const formatHour = hour.format.bind(hour);
const date = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric' });

// Most automatically named clips in a busy session show the same minute.
// Keep one formatted label, not a string or cache entry per library row.
// Legacy timestamps retain the exact formatter path for historical sub-minute offsets.
const modernStart = Date.UTC(2000, 0, 1);
const modernEnd = Date.UTC(2100, 0, 1);
let lastMinute = -1;
let lastTime = '';
export function at(ms: number): string {
  if (ms < modernStart || ms >= modernEnd) return formatHour(ms);
  const minute = Math.floor(ms / 60_000);
  if (minute === lastMinute) return lastTime;
  const label = formatHour(ms);
  lastMinute = minute;
  lastTime = label;
  return label;
}

export function day(ms: number): string {
  const start = new Date();
  // Move by local midnights: a calendar day need not contain 24 hours.
  if (ms >= start.setHours(0, 0, 0, 0)) {
    return ms < start.setHours(24, 0, 0, 0) ? 'Today' : date.format(ms);
  }
  if (ms >= start.setHours(-24, 0, 0, 0)) return 'Yesterday';
  return date.format(ms);
}

// clips keep the time they were saved as their name until renamed
// a name that's only the time it was saved reads as that time, and an auto clip keeps its play after it
const stampedName = /^\d{4}-\d\d-\d\d \d\d-\d\d-\d\d( .+)?$/;

export function title(clip: Clip): string {
  const stamped = stampedName.exec(clip.name);
  return stamped ? at(clip.modified) + (stamped[1] ?? '') : clip.name;
}

// clips arrive newest first, so games come out in order of their latest clip and keep their clips in that order
export function games(clips: readonly Clip[]): Game[] {
  const found = new Map<string, Game>();
  for (const clip of clips) {
    if (clip.kind !== 'clip') continue;
    let game = found.get(clip.app);
    if (!game) found.set(clip.app, (game = { app: clip.app, icon: clip.icon, clips: [], bytes: 0 }));
    game.clips.push(clip);
    game.bytes += clip.bytes;
  }
  return [...found.values()];
}

// Apply pending library edits without copying an untouched snapshot.
export function withEdits(found: readonly Clip[], gone: ReadonlySet<string>, stars: ReadonlyMap<string, boolean>): readonly Clip[] {
  if (!found.length) return found;
  const filtered = gone.size ? found.filter((clip) => !gone.has(clip.path)) : undefined;
  const kept = filtered ?? found;
  if (!stars.size) return kept;
  if (stars.size === 1) {
    // Use the one pending value rather than asking the reactive map about
    // every clip. Keep the snapshot when disk already agrees with the edit.
    const entry = stars.entries().next().value;
    if (!entry) return kept;
    const [path, starred] = entry;
    let edited = filtered; // already a new array if removals filtered it
    for (let i = 0; i < kept.length; i++) {
      const clip = kept[i];
      if (clip.path === path && clip.starred !== starred) (edited ??= [...kept])[i] = { ...clip, starred };
    }
    return edited ?? kept;
  }
  return kept.map((clip) => {
    const starred = stars.get(clip.path);
    return starred === undefined || starred === clip.starred ? clip : { ...clip, starred };
  });
}

// Keep optimistic edits until disk catches up. For a batch, look for all
// pending paths in one pass, preserving the first match as with find().
export function reconcile(clips: readonly Clip[], gone: Set<string>, stars: Map<string, boolean>) {
  const count = gone.size + stars.size;
  if (!count) return;
  let index: Map<string, Clip | null> | undefined;
  // A single click or a few edits need no temporary map.
  if (count > 4) {
    index = new Map();
    for (const path of gone) index.set(path, null);
    for (const path of stars.keys()) index.set(path, null);
    let left = index.size;
    for (const clip of clips) {
      if (index.get(clip.path) !== null) continue;
      index.set(clip.path, clip);
      if (--left === 0) break;
    }
  }
  function lookup(path: string) {
    if (index) return index.get(path);
    for (const clip of clips) if (clip.path === path) return clip;
    return undefined;
  }
  for (const path of gone) if (!lookup(path)) gone.delete(path);
  for (const [path, on] of stars) if ((lookup(path)?.starred ?? on) === on) stars.delete(path);
}

// Removal keeps display order. After the last removed clip, wrap to the first
// survivor: that's where the removed prefix and the visible list first differ.
export function afterRemoval(clips: readonly Clip[], removed: readonly Clip[]): Clip | undefined {
  const after = clips.indexOf(removed[removed.length - 1]) + 1;
  return clips[after] ?? clips.find((clip, i) => clip !== removed[i]);
}

// Home needs weekly totals, not another list of every recording or two sets of
// the same session IDs. Include recordings from other folders just like the feed.
export function recentSummary(clips: readonly Clip[], since: number) {
  const first = clips.findIndex((clip) => clip.kind === 'clip');
  if (first < 0) return { hasClips: false, count: 0, bytes: 0, sessions: 0 };
  let count = 0;
  let bytes = 0;
  const sessions = new Set<number>();
  for (let i = first; i < clips.length; i++) {
    const clip = clips[i];
    if (clip.kind !== 'clip') continue;
    if (clip.modified >= since) {
      count++;
      bytes += clip.bytes;
      sessions.add(clip.session);
    }
  }
  return { hasClips: true, count, bytes, sessions: sessions.size };
}

export function sessionCount(clips: Clip[]): number {
  return new Set(clips.map((clip) => clip.session)).size;
}

export type Query = {
  show: 'all' | 'starred' | 'today' | 'week' | 'images';
  sort: 'newest' | 'oldest' | 'longest' | 'largest' | 'name' | 'game';
  search: string;
};

const orders: Partial<Record<Query['sort'], (a: Clip, b: Clip) => number>> = {
  oldest: (a, b) => a.modified - b.modified,
  longest: (a, b) => b.seconds - a.seconds,
  largest: (a, b) => b.bytes - a.bytes,
  game: (a, b) => a.app.localeCompare(b.app) || b.modified - a.modified
};

const shelfStarts = () => ({ all: 0, starred: 0, images: 0, today: new Date().setHours(0, 0, 0, 0), week: lastWeek() });

// Count the unsearched shelves together rather than building five filtered lists.
export function shelfCounts(clips: readonly Clip[]): Record<Query['show'], number> {
  const since = shelfStarts();
  const counts = { all: 0, starred: 0, today: 0, week: 0, images: 0 };
  for (const clip of clips) {
    const { modified } = clip;
    if (clip.kind === 'image') {
      if (modified >= since.images) counts.images++;
      continue;
    }
    if (modified >= since.all) counts.all++;
    if (modified >= since.starred && clip.starred) counts.starred++;
    if (modified >= since.today) counts.today++;
    if (modified >= since.week) counts.week++;
  }
  return counts;
}

// every listing brings a new object per clip, and a card redraws when its object is new, so
// keep the objects on show that read the same, and the list itself when all of them do. labels
// name the day and a shelf holds the last 7 days, so a clip crossing either counts as a change
export function libraryUpdate() {
  let today = 0;
  let week = 0;
  return (shown: readonly Clip[], listed: readonly Clip[]): readonly Clip[] => {
    const [day, from] = [today, week];
    ({ today, week } = shelfStarts());
    if (day !== today || !listed.length) return listed;
    const fields = (Object.keys(listed[0]) as (keyof Clip)[]).filter((field) => field !== 'marks' && field !== 'session');
    const known = new Map(shown.map((clip) => [clip.path, clip]));
    let same = shown.length === listed.length;
    const kept = listed.map((clip, i) => {
      const was = known.get(clip.path);
      if (!was || String(was.marks) !== String(clip.marks) || fields.some((field) => was[field] !== clip[field])) {
        same = false;
        return clip;
      }
      const { modified, session } = clip;
      if (was !== shown[i] || was.session !== session || modified >= from !== modified >= week) same = false;
      // sessions are numbered from the newest, so a new one renumbers all the others
      was.session = session;
      return was;
    });
    return same ? shown : kept;
  };
}

function matcher(words: string): (clip: Clip) => boolean {
  // A phrase with a space can cross field boundaries; preserve the full search
  // in that case, including its locale-sensitive displayed recording time.
  if (words.includes(' ')) {
    const matched = new Map<string, boolean>();
    let checks = 0, gamePhrase = false;
    return (clip) => {
      const app = clip.app;
      // Try the usual game-name search first; if none of the first rows match
      // their app, don't keep probing on filename-only or cross-field phrases.
      if (gamePhrase || checks++ < 32) {
        let hit = matched.get(app);
        if (hit === undefined) {
          hit = app.toLowerCase().includes(words);
          if (matched.size < 32) matched.set(app, hit);
        }
        if (hit) {
          gamePhrase = true;
          return true;
        }
      }
      return `${title(clip)} ${clip.name} ${app}`.toLowerCase().includes(words);
    };
  }
  return (clip) => {
    const name = clip.name;
    if (name.toLowerCase().includes(words) || clip.app.toLowerCase().includes(words)) return true;
    const stamped = stampedName.exec(name);
    return stamped !== null && (at(clip.modified) + (stamped[1] ?? '')).toLowerCase().includes(words);
  };
}

// The window creates a fresh search on every new snapshot, shelf or sort.
// A longer phrase can only remove matches, so keep the previous result (not
// a second index of titles) and preserve its order. A wider date window needs
// the full shelf again, for instance if the system clock moves backwards.
export function librarySearch(clips: readonly Clip[], show: Query['show'], sort: Query['sort']) {
  let previous: Clip[] | undefined;
  let phrase = '';
  let cutoff = 0;
  let orderedShelf: Clip[] | undefined;
  let orderedSince = 0;
  return (search: string): Clip[] => {
    const words = search.trim().toLowerCase();
    const since = shelfStarts()[show];
    // Case edits and a trailing space don't change the visible list. Keep its identity
    // unless the date boundary moved, even if the normalized query is the same.
    if (previous && words === phrase && since === cutoff) return previous;
    const base = previous && since >= cutoff && words.includes(phrase)
      ? previous
      : since >= orderedSince ? orderedShelf : undefined;
    if (base) {
      const match = words ? matcher(words) : undefined;
      // Typing often changes the query but leaves exactly the same rows.
      // Keep that array, so the grid needn't regroup for a no-op narrowing.
      let kept: Clip[] | undefined;
      for (let i = 0; i < base.length; i++) {
        const clip = base[i];
        if (clip.modified >= since && (!match || match(clip))) kept?.push(clip);
        else kept ??= base.slice(0, i);
      }
      previous = kept ?? base;
    } else {
      previous = choose(clips, { show, sort, search }, since);
    }
    // Backspace and clear can reuse the original name order, including ties.
    // Keep only an already-calculated unsearched order, not another index
    // of formatted titles. Drop it on clock rollback or very large shelves.
    if (since < orderedSince) orderedShelf = undefined;
    if (!words && sort === 'name') {
      orderedShelf = previous.length <= 16_384 ? previous : undefined;
      orderedSince = since;
    }
    phrase = words;
    cutoff = since;
    return previous;
  };
}

export function choose(clips: readonly Clip[], query: Query, since = shelfStarts()[query.show]): Clip[] {
  const words = query.search.trim().toLowerCase();
  const match = words ? matcher(words) : undefined;
  const kept = clips.filter(
    (clip) =>
      clip.modified >= since &&
      (clip.kind === 'image') === (query.show === 'images') &&
      (query.show !== 'starred' || clip.starred) &&
      (!match || match(clip))
  );
  if (query.sort === 'name' && kept.length > 1) {
    // Match the displayed name, including numeric runs in labels like "Round 10".
    const compare = new Intl.Collator(undefined, { numeric: true }).compare;
    const named = kept.map((clip) => ({ clip, name: title(clip) }));
    named.sort((a, b) => compare(a.name, b.name));
    return named.map(({ clip }) => clip);
  }
  const order = orders[query.sort];
  return order ? kept.sort(order) : kept;
}

// The trim handles can only move inside their nearest untouched ranges.
// Compute both limits without allocating or spreading temporary lists.
export function trimBounds(parts: readonly (readonly [number, number])[], start: number, end: number, duration: number) {
  let lo = 0;
  let hi = duration;
  for (const [a, b] of parts) {
    if (b <= start) lo = Math.max(lo, b);
    if (a >= end) hi = Math.min(hi, a);
  }
  return { lo, hi };
}

export function trimGaps(parts: readonly (readonly [number, number])[], duration: number) {
  const gaps: [number, number][] = [];
  let after = 0;
  for (const [a, b] of parts) {
    if (a > after) gaps.push([after, a]);
    after = b;
  }
  if (duration > after) gaps.push([after, duration]);
  return gaps;
}

export function sentence(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}
