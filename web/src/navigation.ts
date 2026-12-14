// Follow the rows as drawn, including across sessions with shorter last rows.
export function verticalCard(from: HTMLElement, cards: Iterable<HTMLElement>, dir: 1 | -1, far = 0): HTMLElement {
  const here = from.getBoundingClientRect();
  let target: HTMLElement | undefined;
  let row = 0;
  let gap = 0;
  for (const card of cards) {
    if (card === from) continue;
    const rect = card.getBoundingClientRect();
    const distance = dir * (Math.round(rect.top) - here.top);
    if (distance <= 1) continue;

    // Page keys take the first row at least a page away, or the farthest row if none reaches it.
    const betterRow = row < far ? distance > row : distance >= far && distance < row;
    const x = Math.abs(rect.left - here.left);
    if (!target || betterRow || (distance === row && x < gap)) {
      target = card;
      row = distance;
      gap = x;
    }
  }
  return target ?? from;
}
