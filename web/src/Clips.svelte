<script lang="ts">
  import { flushSync, untrack } from 'svelte';
  import { invoke, listen } from './host';
  import { SvelteSet } from 'svelte/reactivity';
  import Thumb from './Thumb.svelte';
  import { libraryRows, previewSession, rangePicker } from './navigation';
  import { leftOut, rowsBetween, stack, verticalStep, type Layout } from './rows';
  import { afterRemoval, at, clock, day, size, title, type Clip, type Query } from './types';
  import { cards, closed, discard, reduced, say, star, view } from './view.svelte';

  let {
    clips: listed,
    onopen,
    showApp = true,
    grouped = true
  }: { clips: Clip[]; onopen: (clip: Clip, list: Clip[]) => void; showApp?: boolean; grouped?: boolean } = $props();
  let hovered = $state.raw<{ path: string; owner: string | null } | null>(null);
  let box = $state<HTMLElement>();
  const uid = $props.id();
  // the one clip in the tab order, the first until another takes focus
  let focused = $state(closed.path);
  const selected = new SvelteSet<string>();
  let selectionRevision = 0;
  // where a shift click's range starts, and what the last range from there added
  let anchor: string | null = null;
  const ranged = rangePicker(selected);
  const columns: [string, Query['sort'] | null][] = [
    ['Name', 'name'],
    ['Game', 'game'],
    ['Saved', 'newest'],
    ['Length', 'longest'],
    ['Size', 'largest'],
    ['Marks', null]
  ];

  let drawn: Clip[][] = [];
  const rows = $derived.by(() => {
    const next = libraryRows(listed, grouped, drawn);
    drawn = next.sessions;
    return next;
  });
  const sessions = $derived(rows.sessions);
  const clips = $derived(rows.clips);
  const picked = $derived(selected.size ? clips.filter((clip) => selected.has(clip.path)) : []);
  const picking = $derived(picked.length > 0);
  const allStarred = $derived(picked.length > 0 && picked.every((clip) => clip.starred));
  const joinable = $derived(picked.length > 1 && picked.every((clip) => clip.kind === 'clip'));
  let joining = $state<number | null>(null);
  const stop = $derived(clips.find((clip) => clip.path === focused) ?? clips[0]);

  // only the rows near the viewport hold cards. padding keeps the place of a session's other rows, and a
  // session with none of them near isn't in the page, its place kept by the margin of the next one that is,
  // so a library of thousands lays out a few dozen cards. by a session's first clip, the first and last card
  // of its rows
  let near = $state.raw<ReadonlyMap<string, [number, number]>>(new Map());
  let layout = $state.raw<Layout | null>(null);
  const REACH = 200;
  const BETWEEN = 26;
  const gap = $derived(view.list ? 0 : 14);
  // a session of one clip has no timeline, so the first of each kind is always drawn to tell what
  // the rest of its kind take beside their rows. a title over two lines makes that differ, by the first clip
  const kinds = $derived([sessions.findIndex((session) => session.length === 1), sessions.findIndex((session) => session.length > 1)]);
  let beside = $state.raw([0, 0]);
  let differ = $state.raw<ReadonlyMap<string, number>>(new Map());
  // the sessions whose place went by the rest of their kind
  const guessed = new Set<string>();
  const head = (session: Clip[]) => differ.get(session[0].path) ?? beside[session.length > 1 ? 1 : 0];

  // the sessions in the page, by index
  const filled = $derived.by(() => {
    const held = sessions.findIndex((session) => !grouped || session[0].session === stop.session);
    return Array.from(sessions.keys()).filter((n) => near.has(sessions[n][0].path) || n === held || kinds.includes(n));
  });
  // how many px below the first session each starts, and where one more would
  const starts = $derived(stack(sessions.map((session) => (layout ? head(session) + leftOut(session.length, layout, 0, 0)[0] : 0)), BETWEEN));
  // the px from the bottom of session `above` to the top of session `n` when none between them is in the page
  const apart = (above: number, n: number) => starts[n] - starts[above + 1] + BETWEEN;

  // every card is as high and as wide as the next, so any one in the flow of its grid tells for all
  function measure() {
    const card = box?.querySelector('.clip:not(.away)');
    if (!card) return false;
    const { width, height } = card.getBoundingClientRect();
    if (!height) return false;
    const columns = Math.max(1, Math.round((card.parentElement!.clientWidth + gap) / (width + gap)));
    const next = { columns, step: height + gap, gap, width };
    const heads = kinds.map((n, kind) => {
      if (n < 0) return beside[kind];
      const section = box!.children[filled.indexOf(n)];
      const grid = section.lastElementChild as HTMLElement;
      return section.getBoundingClientRect().height - grid.getBoundingClientRect().height + grid.offsetHeight - grid.clientHeight;
    });
    const same = (a: number, b: number) => Math.abs(a - b) < 0.01;
    if (layout && layout.columns === columns && layout.gap === gap && same(layout.step, next.step) && same(layout.width, width) && heads.every((h, i) => same(h, beside[i]))) return false;
    differ = new Map();
    guessed.clear();
    beside = heads;
    layout = next;
    return true;
  }

  function top(n: number) {
    const i = filled.filter((other) => other <= n).length - 1;
    const area = box!.children[i].getBoundingClientRect();
    return (filled[i] === n ? area.top : area.bottom + apart(filled[i], n)) + head(sessions[n]);
  }

  function look() {
    if (!box || !layout) return;
    const page = box.closest('.view')!;
    const frame = page.getBoundingClientRect();
    const [from, to] = [frame.top - REACH, frame.bottom + REACH];
    const areas = Array.from(box.children, (section) => section.getBoundingClientRect());
    const heads = new Map(differ);
    let taller = false;
    let moved = 0;
    for (const [i, area] of areas.entries()) {
      const session = sessions[filled[i]];
      const { path } = session[0];
      const height = area.height - leftOut(session.length, layout, 0, 0)[0];
      const more = height - head(session);
      if (Math.abs(more) > 0.5) {
        if (guessed.has(path) && area.top < frame.top) moved += more;
        heads.set(path, height);
        taller = true;
      }
      guessed.delete(path);
    }
    if (taller) differ = heads;
    const spans = new Map<string, [number, number]>();
    let pointed = false;
    let i = Math.max(0, areas.filter((area) => area.top <= from).length - 1);
    for (let n = filled[i]; n < sessions.length; n++) {
      if (n === filled[i + 1]) i++;
      const session = sessions[n];
      const { path } = session[0];
      const drawn = n === filled[i];
      const above = drawn ? areas[i].top : areas[i].bottom + apart(filled[i], n);
      if (above > to) break;
      const start = above + head(session);
      if (start + leftOut(session.length, layout, 0, 0)[0] < from) continue;
      if (!drawn) guessed.add(path);
      const [first, last] = rowsBetween(session.length, layout, from - start, to - start);
      const was = near.get(path);
      spans.set(path, was?.[0] === first && was[1] === last ? was : [first, last]);
      pointed ||= session.slice(first, last).some((clip) => clip.path === hovered?.path);
    }
    if (spans.size !== near.size || Array.from(spans).some(([path, span]) => near.get(path) !== span)) near = spans;
    // a card that goes from under the pointer sends no pointerout
    if (hovered && !pointed) hovered = null;
    // what's in view stays there when a session above it turns out higher than guessed
    if (moved) page.scrollTop += moved;
  }

  // a new layout moves the sessions below, so they're drawn before looking which are near
  function place() {
    // ceri runs what's waiting on a promise when a card in focus is removed, in the middle of svelte's update
    if ($effect.tracking()) setTimeout(place);
    else if (box && placed === filled && !measure()) look();
  }

  // what the page holds, which trails `filled` until svelte's next update
  let placed: number[] | undefined;
  $effect(() => {
    void [layout, view.list, view.card];
    placed = filled;
    queueMicrotask(place);
  });

  $effect(() => {
    const page = box!.closest('.view')!;
    const sized = new ResizeObserver(place);
    sized.observe(box!, { box: 'border-box' });
    sized.observe(page);
    page.addEventListener('scroll', place);
    return () => {
      sized.disconnect();
      page.removeEventListener('scroll', place);
    };
  });

  // the cards a session draws, by index, with the one that holds the tab stop wherever it is
  function shown(session: Clip[], span: [number, number] | undefined, held: number) {
    const [first, last] = span ?? [0, 0];
    const all = Array.from({ length: Math.min(last, session.length) - first }, (_, i) => first + i);
    if (held >= 0 && held < first) all.unshift(held);
    else if (held >= last) all.push(held);
    return all;
  }

  // A hover already knows which section owns it. Avoid looking through
  // every session's clips on each pointer transition.
  function hover(path: string, owner: string | null) {
    if (hovered?.path !== path || hovered.owner !== owner) hovered = { path, owner };
  }

  // A library refresh, sort or filter can move the hovered path to a
  // different section. Rebind once per new row layout, not on hover.
  $effect.pre(() => {
    const current = sessions;
    const groups = grouped;
    untrack(() => {
      if (!hovered) return;
      const at = previewSession(current, hovered.path);
      hover(hovered.path, at < 0 ? null : groups ? `${uid}-${at}` : '');
    });
  });

  const when = (clip: Clip) => `${day(clip.modified)} ${at(clip.modified)}`;
  function sessionTime(session: Clip[]) {
    const newest = session[0];
    const oldest = session[session.length - 1];
    return when(oldest) + (newest !== oldest ? ' to ' + at(newest.modified) : '');
  }

  // clips are stamped when saved, so they began their length earlier
  const start = (clip: Clip) => clip.modified - (clip.kind === 'clip' ? clip.seconds * 1000 : 0);

  function pick(clip: Clip, range: boolean) {
    const from = anchor === null ? -1 : clips.findIndex((c) => c.path === anchor);
    const to = clips.indexOf(clip);
    if (to < 0) return;
    selectionRevision++;
    if (range && from >= 0) {
      // a range redrawn from the same start gives back what the last one took, as explorer does
      ranged.pick(clips, from, to);
      return;
    }
    if (selected.has(clip.path)) selected.delete(clip.path);
    else selected.add(clip.path);
    anchor = clip.path;
    ranged.reset();
  }

  function clearPicks() {
    selected.clear();
    selectionRevision++;
    ranged.invalidate();
  }

  function pickAll() {
    for (const clip of clips) selected.add(clip.path);
    selectionRevision++;
    ranged.invalidate();
  }

  function forgetPicks(paths: readonly string[]) {
    let changed = false;
    for (const path of paths) if (selected.delete(path)) changed = true;
    if (changed) selectionRevision++;
    ranged.invalidate();
  }

  function copy(files: Clip[]) {
    invoke('copy_files', { paths: files.map((clip) => clip.path) }).then(
      () => say(`Copied ${files.length === 1 ? title(files[0]) : `${files.length} clips`}, paste into a chat or folder`),
      (e) => say(String(e), true)
    );
  }

  async function join() {
    if (joining !== null || !joinable) return;
    // oldest first, the order they happened in
    const paths = [...picked].sort((a, b) => a.modified - b.modified).map((clip) => clip.path);
    const started = selectionRevision;
    joining = 0;
    let heard: (() => void) | undefined;
    try {
      heard = await listen<number>('export-progress', (e) => (joining = e.payload));
      const out = await invoke<string>('join', { paths });
      // Keep any picks made while this join was in flight, and any filtered-out picks.
      if (started === selectionRevision) forgetPicks(paths);
      say(`Joined ${paths.length} clips into ${out.split(/[\\/]/).pop()}`);
    } catch (e) {
      say(String(e), true);
    } finally {
      heard?.();
      joining = null;
    }
  }

  function remove(chosen: Clip[]) {
    const gone = chosen.filter((clip) => !clip.source);
    if (gone.length < chosen.length) say(`Clips in other apps' folders stay, clip only reads them`, true);
    if (gone.length === 0) return;
    const next = afterRemoval(clips, gone);
    const paths = gone.map((clip) => clip.path);
    discard(paths, gone.length === 1 ? title(gone[0]) : `${gone.length} clips`);
    forgetPicks(paths);
    if (next && box?.contains(document.activeElement)) move(next.path);
  }

  function card(path: string) {
    return box?.querySelector<HTMLElement>(`[data-path="${CSS.escape(path)}"]`);
  }

  function move(path: string) {
    focused = path;
    // the card may be far away and only drawn now that it holds the tab stop
    flushSync();
    card(path)?.focus();
  }

  // A refresh or sort can replace a session and drop its focused card from the DOM.
  // Only restore the path captured for this render, and never take focus from another control.
  let restore: string | undefined;
  $effect.pre(() => {
    const active = document.activeElement;
    restore = sessions.length && active instanceof HTMLElement && box?.contains(active) ? active.dataset.path : undefined;
  });
  $effect(() => {
    if (!sessions.length || restore === undefined) return;
    const path = restore;
    restore = undefined;
    if (document.activeElement !== document.body || !document.hasFocus()) return;
    if (!document.querySelector('dialog[open], [role="dialog"]')) card(path)?.focus({ preventScroll: true });
  });

  // the list takes the cards' clicks, focus, hover and drags, so a card holds no handlers of its own
  const cardOf = (e: Event) => (e.target as Element).closest<HTMLElement>('[role="option"]');

  function click(e: MouseEvent) {
    const path = cardOf(e)?.dataset.path;
    const clip = clips.find((c) => c.path === path);
    if (!clip) return;
    if (picked.length > 0 || e.shiftKey || e.ctrlKey) pick(clip, e.shiftKey);
    else onopen(clip, clips);
  }

  function over(e: PointerEvent) {
    const card = cardOf(e);
    const path = card?.dataset.path;
    if (path && path !== hovered?.path) hover(path, card?.closest('.session')?.getAttribute('aria-labelledby') ?? '');
  }

  function out(e: PointerEvent) {
    const card = cardOf(e);
    // a move between the parts of one card stays over it
    if (card && hovered?.path === card.dataset.path && !(e.relatedTarget instanceof Node && card.contains(e.relatedTarget))) hovered = null;
  }

  function drag(e: DragEvent) {
    const path = cardOf(e)?.dataset.path;
    if (!path) return;
    // windows runs the drag, so the files land in explorer, chats and browsers as real files
    e.preventDefault();
    const paths = selected.has(path) ? picked.map((c) => c.path) : [path];
    invoke('drag_out', { paths }).catch((err) => say(String(err), true));
  }

  function vertical(index: number, dir: 1 | -1, far = 0) {
    return layout ? clips[verticalStep(sessions.map((session) => session.length), layout, index, dir, far, top)].path : undefined;
  }

  function keys(e: KeyboardEvent) {
    const el = cardOf(e);
    if (!el) return;
    const path = el.dataset.path;
    const i = clips.findIndex((c) => c.path === path);
    if (i < 0) return;
    const clip = clips[i];
    const page = (box?.closest('.view')?.clientHeight ?? 600) * 0.8;
    const mod = e.ctrlKey || e.metaKey;
    const to =
      e.altKey || mod
        ? undefined
        : ({
            ArrowLeft: () => clips[i - 1]?.path,
            ArrowRight: () => clips[i + 1]?.path,
            ArrowUp: () => vertical(i, -1),
            ArrowDown: () => vertical(i, 1),
            PageUp: () => vertical(i, -1, page),
            PageDown: () => vertical(i, 1, page),
            Home: () => clips[0].path,
            End: () => clips[clips.length - 1].path
          } as Record<string, () => string | undefined>)[e.key];
    if (to) {
      e.preventDefault();
      const path = to();
      if (!path) return;
      move(path);
      if (!e.shiftKey) {
        anchor = path;
        ranged.reset();
        return;
      }
      anchor ??= clip.path;
      pick(clips.find((c) => c.path === path)!, true);
      return;
    }
    if (mod && e.key.toLowerCase() === 'a') {
      e.preventDefault();
      pickAll();
    } else if (mod && e.key.toLowerCase() === 'c' && !e.altKey) {
      e.preventDefault();
      copy(picked.length > 0 ? picked : [clip]);
    } else if (e.key === 'Enter' && !mod) {
      onopen(clip, clips);
    } else if (e.key === ' ' && !mod) {
      e.preventDefault();
      pick(clip, e.shiftKey);
    } else if (e.key.toLowerCase() === 's' && !mod && !e.altKey) {
      star([clip.path], !clip.starred);
    } else if (e.key === 'Delete' && !mod) {
      remove(picked.length > 0 ? picked : [clip]);
    }
  }

  function wheel(e: WheelEvent) {
    if (!e.ctrlKey || view.list) return;
    e.preventDefault();
    const at = cards.indexOf(view.card);
    view.card = cards[Math.min(cards.length - 1, Math.max(0, (at < 0 ? 1 : at) + (e.deltaY < 0 ? 1 : -1)))];
  }

  function sortBy(sort: Query['sort']) {
    view.sort = sort === 'newest' && view.sort === 'newest' ? 'oldest' : sort;
  }
</script>

{#snippet sub(clip: Clip)}<span class="clip-sub">{showApp ? `${clip.app}, ` : ''}{when(clip)}</span>{/snippet}

{#if view.list}
  <div class="list-head" class:bare={!showApp} role="toolbar" aria-label="Sort by">
    <span></span>
    <span></span>
    {#each columns as [label, sort] (label)}
      {#if label !== 'Game' || showApp}
        {#if sort}
          {@const on = view.sort === sort || (sort === 'newest' && view.sort === 'oldest')}
          <button class:on aria-pressed={on} onclick={() => sortBy(sort)}>
            {label}{#if on}<span aria-hidden="true">{view.sort === 'oldest' ? ' ▴' : ' ▾'}</span>{/if}
          </button>
        {:else}
          <span>{label}</span>
        {/if}
      {/if}
    {/each}
    <span></span>
  </div>
{/if}

<!-- the pick and star spots are for the pointer, space and s do the same from the keys -->
<!-- the cards take the keys, the box only hands them on -->
<div
  class="sessions"
  class:listing={view.list}
  class:tight={view.card === cards[0]}
  class:bare={!showApp}
  style:--card="{view.card}px"
  style:--gap="{gap}px"
  style:padding-bottom="{sessions.length ? apart(filled[filled.length - 1], sessions.length) - BETWEEN : 0}px"
  role="listbox"
  aria-multiselectable="true"
  aria-label="Clips"
  tabindex="-1"
  bind:this={box}
  onkeydown={keys}
  onwheel={wheel}
  onclick={click}
  onfocusin={(e) => (focused = cardOf(e)?.dataset.path ?? focused)}
  onpointerover={over}
  onpointerout={out}
  ondragstart={drag}
>
  {#each filled as n, i (sessions[n][0].path)}
    {@const session = sessions[n]}
    {@const tab = !grouped || stop?.session === session[0].session ? stop?.path : undefined}
    {@const label = grouped ? `${uid}-${n}` : ''}
    {@const preview = hovered?.owner === label ? hovered.path : null}
    {@const span = near.get(session[0].path)}
    {@const held = tab ? session.indexOf(stop) : -1}
    {@const spare = layout && leftOut(session.length, layout, ...(span ?? [0, 0]))}
    <section
      class="session"
      role={grouped ? 'group' : 'presentation'}
      aria-labelledby={label || undefined}
      style:margin-top={i ? `${apart(filled[i - 1], n)}px` : undefined}
    >
      {#if grouped}
        <div class="session-head" id="{uid}-{n}">
          {#if showApp}<span>{session[0].app}</span>{/if}
          <span class:session-when={showApp}>{sessionTime(session)}</span>
          <span class="mono">{session.length} {session[0].kind === 'image' ? 'image' : 'clip'}{session.length === 1 ? '' : 's'}</span>
        </div>
        {#if session.length > 1}
          <!-- the cards below carry the same clips for the keys and screen readers, this is the pointer's map of the session -->
          <div class="timeline" aria-hidden="true">
            {#if span?.[0] === 0 && span[1]}
              {@const from = Math.min(...session.map(start))}
              {@const whole = Math.max(session[0].modified - from, 1)}
              {#each session as clip (clip.path)}
                <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
                <span
                  class="timeline-clip"
                  class:on={preview === clip.path}
                  class:starred={clip.starred}
                  style:left="{((start(clip) - from) / whole) * 100}%"
                  style:width="{((clip.seconds * 1000) / whole) * 100}%"
                  title="{title(clip)}, {at(start(clip))}, {clock(clip.seconds)}"
                  onpointerenter={() => hover(clip.path, label)}
                  onpointerleave={() => hovered?.path === clip.path && (hovered = null)}
                  onclick={() => onopen(clip, clips)}
                >
                  {#each clip.marks as mark (mark)}<i style:left="{(mark / Math.max(clip.seconds, 1)) * 100}%"></i>{/each}
                </span>
              {/each}
            {/if}
          </div>
        {/if}
      {/if}
      <ul class="grid" class:picking role="presentation" style:padding-top={spare && `${spare[0]}px`} style:padding-bottom={spare && `${spare[1]}px`}>
        {#each shown(session, span, held) as n (session[n].path)}
          {@const clip = session[n]}
          {@const chosen = selected.has(clip.path)}
          {@const away = layout && !(span && n >= span[0] && n < span[1])}
          <li
            class="clip"
            class:alt={n % 2 === 1}
            class:picked={chosen}
            class:away
            style:top={away ? `${Math.floor(n / layout!.columns) * layout!.step}px` : undefined}
            style:left={away ? `${(n % layout!.columns) * (layout!.width + layout!.gap)}px` : undefined}
            style:width={away ? `${layout!.width}px` : undefined}
            role="option"
            aria-selected={chosen}
            tabindex={clip.path === tab ? 0 : -1}
            data-path={clip.path}
            draggable="true"
          >
            <!-- the title comes first, so it starts the name a screen reader gives the card, and css draws the still above it -->
            <span class="clip-name">{title(clip)}</span>
            {#if view.list}
              {#if showApp}<span class="clip-cell">{clip.app}{#if clip.source}<span class="clip-source">{clip.source}</span>{/if}</span>{/if}
              <span class="clip-cell">{when(clip)}</span>
              <span class="clip-cell mono">{clip.kind === 'clip' ? clock(clip.seconds) : ''}</span>
              <span class="clip-cell mono">{size(clip.bytes)}</span>
              <span class="clip-cell mono">{#if clip.marks.length}{clip.marks.length}<span class="spoken"> marks</span>{/if}</span>
            {:else}
              <span class="clip-meta mono">
                {#if clip.marks.length}<span class="clip-marks"><span aria-hidden="true">◆</span>{clip.marks.length}<span class="spoken"> marks</span></span>{/if}
                {#if clip.source}<span class="clip-source" title="In {clip.source}'s folder, clip only reads it">{clip.source}</span>{/if}
                <span class="clip-size">{size(clip.bytes)}</span>
              </span>
              {#if !grouped}{@render sub(clip)}{/if}
            {/if}
            <Thumb {clip} badge={!view.list} live={!view.list && view.previews && !reduced.current && preview === clip.path} />
            <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
            <span
              class="pick"
              aria-hidden="true"
              onclick={(e) => {
                e.stopPropagation();
                pick(clip, e.shiftKey);
              }}
            >
              <svg viewBox="0 0 16 16"><path d="M3.5 8.5l3 3 6-7" /></svg>
            </span>
            <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
            <span
              class="star"
              class:on={clip.starred}
              aria-hidden="true"
              onclick={(e) => {
                e.stopPropagation();
                star([clip.path], !clip.starred);
              }}
            >
              <svg viewBox="0 0 16 16"><path d="M8 1.6l1.9 4 4.3.5-3.2 3 .9 4.3L8 11.2l-3.9 2.2.9-4.3-3.2-3 4.3-.5z" /></svg>
            </span>
            {#if clip.starred}<span class="spoken">, starred</span>{/if}
          </li>
        {/each}
      </ul>
    </section>
  {/each}
</div>
{#if picking || joining !== null}
  <div class="selection" role="toolbar" aria-label={picking ? 'Selected clips' : 'Join clips'}>
    {#if picking}<span class="mono">{picked.length} selected, {size(picked.reduce((total, clip) => total + clip.bytes, 0))}</span>{/if}
    <span class="grow"></span>
    {#if picking}
      {#if picked.length < clips.length}<button class="gel" onclick={pickAll}>Select all <kbd>Ctrl+A</kbd></button>{/if}
      <button class="gel" onclick={() => star(picked.map((clip) => clip.path), !allStarred)}>
        {allStarred ? 'Unstar' : 'Star'}
      </button>
      <button class="gel" onclick={() => copy(picked)}>Copy <kbd>Ctrl+C</kbd></button>
    {/if}
    {#if joining !== null}
      <span class="mono" role="status">Joining {joining}%</span>
      <button class="gel" onclick={() => invoke('cancel_export')}>Cancel</button>
    {:else if joinable}
      <button class="gel" title="One clip of these, oldest first" onclick={join}>Join</button>
    {/if}
    {#if picking}
      <button class="gel danger" onclick={() => remove(picked)}>Delete <kbd>Del</kbd></button>
      <button class="gel" onclick={clearPicks}>Clear <kbd>Esc</kbd></button>
    {/if}
  </div>
{/if}

<svelte:window
  onkeydowncapture={(e) => {
    if (e.key !== 'Escape' || selected.size === 0 || (e.target instanceof Element && e.target.closest('dialog'))) return;
    // the page behind would take esc as back too
    e.preventDefault();
    clearPicks();
  }}
/>
