<script lang="ts">
  import { onMount } from 'svelte';
  import { chord, does, short, type Hotkey } from './types';
  import sheetCss from './sheet.css?inline';
  import { addStyles } from './styles';

  addStyles(sheetCss);

  let { hotkeys, buffer, onclose }: { hotkeys: Hotkey[]; buffer: number; onclose: () => void } = $props();
  let sheet = $state<HTMLDialogElement>();
  const rows = $derived<[string, [string[], string][]][]>([
    [
      'Anywhere in clip',
      [
        [['1', '2', '3'], 'Home, Library, Settings'],
        [['Ctrl+F'], 'Search'],
        [['Ctrl+=', 'Ctrl+-'], 'Make everything bigger or smaller'],
        [['Ctrl+0'], 'Back to 100%'],
        [['Esc'], 'Back'],
        [['?'], 'This list']
      ]
    ],
    [
      'Clips',
      [
        [['Arrows', 'Home', 'End'], 'Move between clips'],
        [['Page Up', 'Page Down'], 'Move a screen of clips'],
        [['Enter'], 'Open the clip'],
        [['Space', 'Ctrl+Click'], 'Select a clip'],
        [['Shift+Space', 'Shift+Click'], 'Select every clip up to it'],
        [['Ctrl+A'], 'Select all'],
        [['S'], 'Star or unstar'],
        [['Ctrl+C'], 'Copy the files to paste anywhere'],
        [['Del'], 'Delete, with a few seconds to undo'],
        [['Ctrl+Z'], 'Undo the delete'],
        [['Esc'], 'Clear the selection'],
        [['Ctrl+B'], 'Show or hide the sidebar'],
        [['Ctrl+Wheel'], 'Bigger or smaller cards']
      ]
    ],
    [
      'Playing a clip',
      [
        [['Space', 'K'], 'Play or pause'],
        [['J', 'L'], 'Back or ahead 5 seconds'],
        [['Left', 'Right', ',', '.'], 'Step a frame'],
        [['<', '>'], 'Slower or faster'],
        [['Up', 'Down'], 'Volume'],
        [['I', 'O'], 'Set where the cut starts and ends'],
        [['S'], 'Split the cut at the playhead'],
        [['Del'], 'Cut out the part the handles are on'],
        [['M'], 'Mark the moment'],
        [['Del'], 'Remove the mark in focus'],
        [['F'], 'Fill the screen'],
        [['Shift+P', 'Shift+N'], 'Previous or next clip'],
        [['Ctrl+C'], 'Copy the file to paste anywhere']
      ]
    ],
    [
      'Viewing a screenshot',
      [
        [['Left', 'Right'], 'Previous or next'],
        [['S'], 'Star or unstar'],
        [['Del'], 'Delete, with a few seconds to undo'],
        [['Ctrl+C'], 'Copy the file to paste anywhere'],
        [['Esc'], 'Back']
      ]
    ],
    [
      'In games',
      hotkeys
        .filter((h) => h.key)
        .map((h): [string[], string] => [[chord(h)], h.action === 'save' ? `${short(h)} clip` : does(h.action, buffer)])
    ]
  ]);

  onMount(() => sheet?.showModal());
</script>

<!-- keys stop at the sheet, so the page behind never takes them, and a click on the backdrop closes it -->
<!-- svelte-ignore a11y_no_noninteractive_element_interactions, a11y_click_events_have_key_events -->
<dialog
  class="sheet"
  bind:this={sheet}
  {onclose}
  aria-labelledby="sheet-title"
  onkeydown={(e) => e.stopPropagation()}
  onclick={(e) => e.target === sheet && sheet.close()}
>
  <div class="sheet-body">
    <header class="sheet-head">
      <h2 id="sheet-title">Keys</h2>
      <button class="gel" onclick={() => sheet?.close()}>Close <kbd>Esc</kbd></button>
    </header>
    {#each rows as [name, keys] (name)}
      {#if keys.length}
        <section>
          <h3 class="side-head">{name}</h3>
          <dl class="sheet-rows">
            {#each keys as [chords, what], n (n)}
              <div>
                <dt>{#each chords as key, i (key)}{#if i > 0}<span class="mute"> or </span>{/if}<kbd class="key">{key}</kbd>{/each}</dt>
                <dd>{what}</dd>
              </div>
            {/each}
          </dl>
        </section>
      {/if}
    {/each}
  </div>
</dialog>
