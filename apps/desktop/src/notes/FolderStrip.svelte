<script lang="ts">
  // Папки заметок одной строкой. Что не влезло, прокручивается колесом:
  // полосы нет, о продолжении говорят затухание и стрелка у края.
  import { tick } from 'svelte'
  import type { Folder } from '../lib/api'
  import { t } from '../lib/i18n'

  let {
    folders,
    selected,
    onselect,
    onmenu,
    onnew,
  }: {
    folders: Folder[]
    /** null — все заметки, '' — без папки. */
    selected: string | null
    onselect: (name: string | null) => void
    onmenu: (name: string, x: number, y: number) => void
    onnew: (at: HTMLElement) => void
  } = $props()

  const total = $derived(folders.reduce((n, f) => n + f.count, 0))
  // «Без папки» есть, только когда там что-то лежит или она открыта.
  const shown = $derived(folders.filter((f) => f.name || f.count || selected === ''))

  let el: HTMLElement | undefined = $state()
  let width = $state(0)
  let before = $state(false)
  let after = $state(false)

  function edges() {
    if (!el) return
    before = el.scrollLeft > 1
    after = el.scrollLeft + el.clientWidth < el.scrollWidth - 1
  }

  $effect(() => {
    void [shown, width]
    void tick().then(edges)
  })
  // Порядок меняется и от переименования. Счётчики не в счёт: иначе строка
  // отъезжала бы назад при каждой правке заметки.
  const names = $derived(shown.map((f) => f.name).join('\n'))
  $effect(() => {
    void [selected, names]
    void tick().then(() => el?.querySelector('[aria-pressed="true"]')?.scrollIntoView({ block: 'nearest', inline: 'nearest' }))
  })

  const page = (d: number) => el?.scrollBy({ left: d * el.clientWidth * 0.7, behavior: 'smooth' })

  function onwheel(e: WheelEvent) {
    // Тачпад прокручивает вбок сам.
    if (!el || Math.abs(e.deltaX) > Math.abs(e.deltaY) || el.scrollWidth <= el.clientWidth) return
    e.preventDefault()
    el.scrollLeft += e.deltaMode === 1 ? e.deltaY * 16 : e.deltaY
  }
</script>

<div class="strip">
<div class="view">
<div
  class="folders"
  class:before
  class:after
  role="group"
  aria-label={t('Папки заметок')}
  bind:this={el}
  bind:clientWidth={width}
  onscroll={edges}
  {onwheel}
>
  <button aria-pressed={selected === null} onclick={() => onselect(null)}>{t('Все')}<span>{total}</span></button>
  {#each shown as f (f.name)}
    <button
      aria-pressed={selected === f.name}
      onclick={() => onselect(f.name)}
      oncontextmenu={(e) => {
        e.preventDefault()
        if (f.name) onmenu(f.name, e.clientX, e.clientY)
      }}>{f.name || t('Без папки')}<span>{f.count}</span></button
    >
  {/each}
</div>
<!-- Стрелки для мыши: с клавиатуры папки листает Alt + ← →. -->
{#if before}
  <button class="more left" tabindex="-1" aria-hidden="true" onclick={() => page(-1)}><svg viewBox="0 0 24 24"><path d="m14 7-5 5 5 5" /></svg></button>
{/if}
{#if after}
  <button class="more right" tabindex="-1" aria-hidden="true" onclick={() => page(1)}><svg viewBox="0 0 24 24"><path d="m10 7 5 5-5 5" /></svg></button>
{/if}
</div>
  <button class="add" title={t('Новая папка')} aria-label={t('Новая папка')} onclick={(e) => onnew(e.currentTarget)}>
    <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 5v14M5 12h14" /></svg>
  </button>
</div>

<style>
  .strip {
    flex: none;
    display: flex;
    gap: 4px;
    margin-bottom: var(--space-2);
  }
  .view {
    position: relative;
    min-width: 0;
  }
  .folders {
    --l: 0px;
    --r: 0px;
    display: flex;
    gap: 4px;
    overflow-x: auto;
    scrollbar-width: none;
    -webkit-mask-image: linear-gradient(
      to right,
      transparent calc(var(--l) * 0.45),
      #000 var(--l),
      #000 calc(100% - var(--r)),
      transparent calc(100% - var(--r) * 0.45)
    );
    mask-image: linear-gradient(
      to right,
      transparent calc(var(--l) * 0.45),
      #000 var(--l),
      #000 calc(100% - var(--r)),
      transparent calc(100% - var(--r) * 0.45)
    );
  }
  .folders::-webkit-scrollbar {
    display: none;
  }
  .before {
    --l: 40px;
  }
  .after {
    --r: 40px;
  }
  button {
    flex: none;
    display: flex;
    align-items: baseline;
    gap: 6px;
    padding: 4px 8px;
    border: 0;
    border-radius: var(--radius-s);
    background: none;
    color: var(--c-muted);
    font: inherit;
    font-size: var(--text-s);
    white-space: nowrap;
    cursor: pointer;
    /* Подъехавшая папка не прячется под затуханием. */
    scroll-margin: 0 40px;
  }
  button:hover {
    background: var(--c-hover);
  }
  button:focus-visible {
    outline: 2px solid var(--c-accent);
    outline-offset: -2px;
  }
  button[aria-pressed='true'] {
    background: var(--c-surface);
    color: var(--c-text);
    box-shadow: inset 0 0 0 1px var(--c-border);
  }
  span {
    font-family: var(--font-mono);
    font-size: var(--text-xs);
  }
  .add,
  .more {
    align-items: center;
  }
  .more {
    position: absolute;
    top: 0;
    bottom: 0;
    padding: 4px 2px;
    color: var(--c-text);
  }
  .left {
    left: 0;
  }
  .right {
    right: 0;
  }
  svg {
    width: 14px;
    height: 14px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.8;
    stroke-linecap: round;
  }
</style>
