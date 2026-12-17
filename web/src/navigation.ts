// Keep keyboard ranges and editor siblings in display order. A normal newest-first
// snapshot already has each session together, and ungrouped shelves use list order
// directly. Only interleaved sessions need a second array of clip references.
export function libraryRows<T extends { session: number }>(listed: T[], grouped: boolean) {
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
  const sessions = [...groups.values()];
  if (ordered) return { sessions, clips: listed };
  const clips = new Array<T>(listed.length);
  let at = 0;
  for (const session of sessions) for (const clip of session) clips[at++] = clip;
  return { sessions, clips };
}

// Follow the rows as drawn, including across sessions with shorter last rows.
export function verticalCard(from: HTMLElement, cards: ArrayLike<HTMLElement>, dir: 1 | -1, far = 0, index = -1): HTMLElement {
  const here = from.getBoundingClientRect();
  let target: HTMLElement | undefined;
  let row = 0;
  let gap = 0;
  // Grid and list options follow row order in the DOM. Start beside the
  // focused option, unless a refresh has changed the supplied index.
  const ordered = index >= 0 && cards[index] === from;
  const step = ordered ? dir : 1;
  for (let i = ordered ? index + step : 0; i >= 0 && i < cards.length; i += step) {
    const card = cards[i];
    if (card === from) continue;
    const rect = card.getBoundingClientRect();
    const distance = dir * (Math.round(rect.top) - here.top);
    if (distance <= 1) continue;
    if (ordered && target && row >= far && distance > row) break;

    // Page keys take the first row at least a page away, or the farthest row if none reaches it.
    const betterRow = row < far ? distance > row : distance >= far && distance < row;
    const x = Math.abs(rect.left - here.left);
    // When walking up, an equal horizontal gap found later comes first in DOM order.
    if (!target || betterRow || (distance === row && (x < gap || (step < 0 && x === gap)))) {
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
