// Reopening the same clip starts a different visit. A pending rename or save
// may refresh the library, but only the visit that started it may follow it.
export type EditorVisit = Readonly<{ path: string }>;

export async function followEditorMove(
  visit: EditorVisit,
  refresh: () => Promise<void>,
  current: () => EditorVisit | null,
  follow: () => void
) {
  await refresh();
  if (current() === visit) follow();
}

// Keep the order from the opened shelf, but step past any files that
// disappeared while the editor was open. Newly listed files are not siblings.
export function editorNeighbors<T extends { path: string }>(siblings: readonly string[], opened: string | null, clips: readonly T[]): { prev?: T; next?: T } {
  const at = opened === null ? -1 : siblings.indexOf(opened);
  if (at < 0) return {};
  let byPath: Map<string, T> | undefined;
  const inRange = (i: number) => i >= 0 && i < siblings.length;
  function near(dir: -1 | 1) {
    let i = at + dir;
    if (!inRange(i)) return;
    if (!byPath) {
      const adjacent = clips.find((clip) => clip.path === siblings[i]);
      if (adjacent) return adjacent;
      i += dir;
      if (!inRange(i)) return;
      // Index the snapshot only on a gap, avoiding repeated scans for a run of missing paths.
      byPath = new Map();
      for (const clip of clips) byPath.set(clip.path, clip);
    }
    for (; inRange(i); i += dir) {
      const candidate = byPath.get(siblings[i]);
      if (candidate) return candidate;
    }
  }
  return { prev: near(-1), next: near(1) };
}

// Keep keyboard ranges and editor siblings in display order. A normal newest-first
// snapshot already has each session together, and ungrouped shelves use list order
// directly. Only interleaved sessions need a second array of clip references.
// a session that holds the same clips as in `before` keeps its array, so it isn't redrawn
export function libraryRows<T extends { session: number }>(listed: T[], grouped: boolean, before: readonly T[][] = []) {
  if (!grouped || listed.length < 2) return { sessions: listed.length ? [listed] : [], clips: listed };
  const groups = new Map<number, T[]>();
  let previous: T[] | undefined;
  let ordered = true;
  for (const clip of listed) {
    let group = groups.get(clip.session);
    if (group) {
      if (group !== previous) ordered = false;
      group.push(clip);
    } else {
      group = [clip];
      groups.set(clip.session, group);
    }
    previous = group;
  }
  const drawn = new Map(before.map((session) => [session[0], session]));
  const sessions = Array.from(groups.values(), (session) => {
    const was = drawn.get(session[0]);
    return was?.length === session.length && was.every((clip, i) => clip === session[i]) ? was : session;
  });
  if (ordered) return { sessions, clips: listed };
  const clips = new Array<T>(listed.length);
  let at = 0;
  for (const session of sessions) for (const clip of session) clips[at++] = clip;
  return { sessions, clips };
}

// Reattach a hovered path after its rows change. Pointer moves already
// know their rendered section and never need this lookup.
export function previewSession<T extends { path: string }>(sessions: readonly (readonly T[])[], path: string): number {
  return sessions.findIndex((session) => session.some((clip) => clip.path === path));
}

// Follow the rows as drawn, including across sessions with shorter last rows.
export function verticalCard(from: HTMLElement, cards: ArrayLike<HTMLElement>, dir: 1 | -1, far = 0, index = -1): HTMLElement {
  const ordered = index >= 0 && cards[index] === from;
  const step = ordered ? dir : 1;
  let i = ordered ? index + step : 0;
  return closestRow(from, () => {
    const card = i >= 0 && i < cards.length ? cards[i] : undefined;
    i += step;
    return card;
  }, dir, far, ordered);
}

// Each row's cards are siblings; a session boundary only needs a lookup within
// the adjacent session. Don't materialize every card in the library per key.
export function verticalGridCard(from: HTMLElement, dir: 1 | -1, far = 0): HTMLElement {
  const sibling = dir === 1 ? 'nextElementSibling' : 'previousElementSibling';
  const edge = dir === 1 ? 'firstElementChild' : 'lastElementChild';
  let card: HTMLElement = from;
  return closestRow(from, () => {
    const neighbor = card[sibling];
    if (neighbor) return (card = neighbor as HTMLElement);
    for (let session = card.parentElement?.parentElement?.[sibling]; session; session = session[sibling]) {
      const item = session.querySelector('.grid')?.[edge];
      if (item) return (card = item as HTMLElement);
    }
    return undefined;
  }, dir, far, true);
}

function closestRow(from: HTMLElement, next: () => HTMLElement | undefined, dir: 1 | -1, far: number, ordered: boolean) {
  const here = from.getBoundingClientRect();
  let target: HTMLElement | undefined;
  let row = 0;
  let gap = 0;
  for (let card = next(); card; card = next()) {
    if (card === from) continue;
    const rect = card.getBoundingClientRect();
    const distance = dir * (Math.round(rect.top) - here.top);
    if (distance <= 1) continue;
    if (ordered && target && row >= far && distance > row) break;

    // Page keys take the first row at least a page away, or the farthest row if none reaches it.
    const betterRow = row < far ? distance > row : distance >= far && distance < row;
    const x = Math.abs(rect.left - here.left);
    // When walking up, an equal horizontal gap found later comes first in DOM order.
    if (!target || betterRow || (distance === row && (x < gap || (ordered && dir < 0 && x === gap)))) {
      target = card;
      row = distance;
      gap = x;
    }
  }
  return target ?? from;
}

// A redrawn Shift range owns only what it added, not pre-existing picks.
// Keep the overlap selected so each step only notifies the cards that changed.
export function pickRange(
  clips: readonly { path: string }[],
  from: number,
  to: number,
  selected: Set<string>,
  previous: ReadonlySet<string>
): Set<string> {
  const next = new Set<string>();
  for (let i = Math.min(from, to); i <= Math.max(from, to); i++) {
    const path = clips[i].path;
    if (!selected.has(path)) selected.add(path);
    else if (!previous.has(path)) continue;
    next.add(path);
  }
  for (const path of previous) if (!next.has(path)) selected.delete(path);
  return next;
}

// Only the moved edges can change while the displayed rows and other picks
// stay put. Keep the original rebuild for a new snapshot or external edits.
export function rangePicker(selected: Set<string>) {
  type Rows = readonly { path: string }[];
  const seen = new WeakMap<Rows, number>(); // don't retain an old library snapshot
  let version = 0;
  let owned = new Set<string>();
  let first = 0;
  let last = -1;
  function add(clips: Rows, start: number, end: number) {
    for (let i = start; i <= end; i++) {
      const path = clips[i].path;
      if (!selected.has(path)) {
        selected.add(path);
        owned.add(path);
      }
    }
  }
  function drop(clips: Rows, start: number, end: number) {
    for (let i = start; i <= end; i++) {
      const path = clips[i].path;
      if (owned.delete(path)) selected.delete(path);
    }
  }
  return {
    invalidate() { version++; },
    reset() {
      version++;
      owned.clear();
    },
    pick(clips: Rows, from: number, to: number) {
      const start = Math.min(from, to), end = Math.max(from, to);
      const sameRows = seen.get(clips) === version;
      if (!sameRows || start > last || end < first) {
        owned = pickRange(clips, from, to, selected, owned);
      } else {
        add(clips, start, first - 1);
        add(clips, last + 1, end);
        drop(clips, first, start - 1);
        drop(clips, end + 1, last);
      }
      first = start;
      last = end;
      if (!sameRows) seen.set(clips, ++version);
    }
  };
}
