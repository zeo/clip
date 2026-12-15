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
  let at = 600;
  for (const step of steps) { setTimeout(step, at); at += 150; }
})();
