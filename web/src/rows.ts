// How the cards of a page sit: `columns` in a row, `step` px from one row's top to the next
export type Layout = Readonly<{ columns: number; step: number; gap: number; width: number }>;

// The cards out of `count` in the rows that reach between `from` and `to` px below the first row's top
export function rowsBetween(count: number, { columns, step }: Layout, from: number, to: number): [number, number] {
  const first = Math.max(0, Math.floor(from / step)) * columns;
  const last = Math.min(count, Math.max(0, Math.ceil(to / step)) * columns);
  return first < last ? [first, last] : [0, 0];
}

// The px the rows above and below cards `first` to `last` would take, or all rows when no such card is left
export function leftOut(count: number, { columns, step, gap }: Layout, first: number, last: number): [number, number] {
  const all = Math.ceil(count / columns);
  const end = Math.min(count, last);
  if (first >= end) return [all * step - gap, 0];
  return [Math.floor(first / columns) * step, (all - Math.ceil(end / columns)) * step];
}

// how many px below the first of boxes this high each starts, with `between` px from one to the next, and
// where one more would
export function stack(heights: readonly number[], between: number): number[] {
  let at = 0;
  return [0, ...heights.map((height) => (at += height + between))];
}

// The card an up, down or page key moves to from card `at`, counted across sessions of `counts` cards whose
// first rows start at `top`: in the first row at least `far` px away, or the last row that way if none is,
// and nearest the column it left
export function verticalStep(
  counts: readonly number[],
  { columns, step }: Layout,
  at: number,
  dir: 1 | -1,
  far: number,
  top: (session: number) => number
): number {
  let session = 0;
  let start = 0;
  while (at - start >= counts[session]) start += counts[session++];
  const column = (at - start) % columns;
  let row = Math.floor((at - start) / columns);
  const here = top(session) + row * step;
  let to = at;
  for (;;) {
    row += dir;
    if (row < 0 || row * columns >= counts[session]) {
      if (dir > 0) start += counts[session];
      session += dir;
      if (session < 0 || session === counts.length) return to;
      if (dir < 0) start -= counts[session];
      row = dir > 0 ? 0 : Math.ceil(counts[session] / columns) - 1;
    }
    to = start + Math.min(row * columns + column, counts[session] - 1);
    if (dir * (Math.round(top(session) + row * step) - here) >= far) return to;
  }
}
