// the rules only a page read in later uses come with its code, so a window that never opens the
// page never parses them; they go in as a <style>, as ceri applies a stylesheet <link> added after
// the page has loaded but never fires its load event, which vite's own css loading waits for
const added = new Set<string>();

export function addStyles(css: string) {
  if (added.has(css)) return;
  added.add(css);
  const style = document.createElement('style');
  style.textContent = css;
  document.head.append(style);
}
