// Drives clip's real UI through a fixed workload as the engine's clock advances, then reports.
(() => {
  const key = (k) => window.dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true }));
  const search = (text) => {
    const input = document.querySelector('input.search');
    if (!input) return;
    input.value = text;
    input.dispatchEvent(new Event('input', { bubbles: true }));
  };
  const steps = [];
  for (let round = 0; round < 4; round++) {
    steps.push(() => key('2'), () => key('1'), () => key('2'));
    for (const text of ['r', 'ra', 'rac', 'racing game 1', '']) steps.push(() => search(text));
    steps.push(() => key('3'), () => key('1'));
  }
  steps.push(() => window.__report());
  // with real stills, Home's grid is then scrolled over the clips that have one, so every still
  // is shown once, as scrolling a library does
  if (window.__stills) {
    steps.push(() => key('1'));
    for (let y = 0; y <= 21000; y += 300) steps.push(() => document.querySelector('.view')?.scrollTo(0, y));
  }
  // every clip of the library on one page, as Library's All clips shelf shows it
  if (window.__all) {
    steps.push(() => key('2'));
    steps.push(() => [...document.querySelectorAll('.side-item')].find((item) => item.textContent.includes('All clips'))?.click());
  }
  let at = 600;
  for (const step of steps) { setTimeout(step, at); at += 150; }
})();
