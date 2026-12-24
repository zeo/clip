<script lang="ts">
  import { untrack } from 'svelte';
  import { invoke, listen } from './host';
  import { SvelteSet } from 'svelte/reactivity';
  import Thumb from './Thumb.svelte';
  import { libraryRows, previewSession, rangePicker, verticalCard, verticalGridCard } from './navigation';
  import { watchStill } from './stills';
  import { afterRemoval, at, clock, day, size, title, type Clip, type Query } from './types';
  import { cards, discard, reduced, say, star, view } from './view.svelte';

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
  let focused = $state<string | null>(null);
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

  // a card far from the viewport keeps its place, name and size but nothing else, so a library
  // of thousands lays out and holds a few elements a card instead of a dozen
  const near = $state<Record<string, true>>({});
  function nearby(node: HTMLElement, path: string) {
    const stop = watchStill(node, (visible) => {
      if (visible) near[path] = true;
      else delete near[path];
    });
    return {
      destroy() {
        stop();
        delete near[path];
      }
    };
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

  function vertical(from: HTMLElement, index: number, dir: 1 | -1, far = 0): HTMLElement {
    // Keep simple enumeration for small grids. Large grids only need nearby cards.
    return clips.length < 128
      ? verticalCard(from, box!.querySelectorAll<HTMLElement>('[role="option"]'), dir, far, index)
      : verticalGridCard(from, dir, far);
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
            ArrowUp: () => vertical(el, i, -1).dataset.path,
            ArrowDown: () => vertical(el, i, 1).dataset.path,
            PageUp: () => vertical(el, i, -1, page).dataset.path,
            PageDown: () => vertical(el, i, 1, page).dataset.path,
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
  {#each sessions as session, n (session[0].path)}
    {@const tab = !grouped || stop?.session === session[0].session ? stop?.path : undefined}
    {@const label = grouped ? `${uid}-${n}` : ''}
    {@const preview = hovered?.owner === label ? hovered.path : null}
    <section class="session" role={grouped ? 'group' : 'presentation'} aria-labelledby={label || undefined}>
      {#if grouped}
        <div class="session-head" id="{uid}-{n}">
          {#if showApp}<span>{session[0].app}</span>{/if}
          <span class:session-when={showApp}>{sessionTime(session)}</span>
          <span class="mono">{session.length} {session[0].kind === 'image' ? 'image' : 'clip'}{session.length === 1 ? '' : 's'}</span>
        </div>
        {#if session.length > 1}
          <!-- the cards below carry the same clips for the keys and screen readers, this is the pointer's map of the session -->
          <div class="timeline" aria-hidden="true">
            {#if near[session[0].path]}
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
      <ul class="grid" class:picking role="presentation">
        {#each session as clip (clip.path)}
          {@const chosen = selected.has(clip.path)}
          <li
            class="clip"
            class:picked={chosen}
            role="option"
            aria-selected={chosen}
            tabindex={clip.path === tab ? 0 : -1}
            data-path={clip.path}
            use:nearby={clip.path}
            draggable="true"
          >
            <!-- the title comes first, so it starts the name a screen reader gives the card, and css draws the still above it -->
            <span class="clip-name">{title(clip)}</span>
            {#if near[clip.path]}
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
            {:else if clip.starred}
              <!-- far from view, only what sets the card's height, the line under it and the still's box, and the star a screen reader names -->
              {#if !view.list && !grouped}{@render sub(clip)}{/if}
              <div class="thumb"></div>
              <span class="spoken">, starred</span>
            {:else if !view.list && !grouped}
              {@render sub(clip)}
              <div class="thumb"></div>
            {:else}
              <div class="thumb"></div>
            {/if}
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
