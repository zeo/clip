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
