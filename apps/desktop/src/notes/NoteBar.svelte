<script lang="ts">
  // Строка форматирования над заметкой. В откреплённом окне она стоит в его
  // шапке, поэтому там только значки.
  import { t } from '../lib/i18n'
  import { isMac } from '../lib/platform'
  import { PAPERCLIP } from './files'
  import type { NoteAct } from './NoteEditor.svelte'

  let { onact, small = false }: { onact: (act: NoteAct) => void; small?: boolean } = $props()

  const acts: { id: NoteAct; title: string; label?: string; icon: string }[] = [
    { id: 'bold', title: t('Жирный ({keys})', { keys: isMac ? '⌘B' : 'Ctrl+B' }), icon: 'M8 5h5a3.5 3.5 0 0 1 0 7H8zM8 12h6a3.5 3.5 0 0 1 0 7H8z' },
    { id: 'code', title: t('Код'), icon: 'm9 7-5 5 5 5M15 7l5 5-5 5' },
    { id: 'link', title: t('Ссылка'), icon: 'M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1' },
    { id: 'task', title: t('Пункт с галкой'), label: t('Пункт'), icon: 'M5 5h14v14H5zM8.5 12l2.5 2.5 4.5-5' },
    { id: 'remind', title: t('Дата и напоминание'), label: t('Напомнить'), icon: 'M12 5a7 7 0 1 0 0 14 7 7 0 0 0 0-14zM12 8.5V12l2.5 1.5' },
    { id: 'file', title: t('Вложить файл или картинку'), label: t('Файл'), icon: PAPERCLIP },
  ]
</script>

<div class="bar" class:small role="toolbar" aria-label={t('Форматирование')}>
  {#each acts as a (a.id)}
    <!-- Нажатие мышью не должно забирать у редактора выделение. -->
    <button
      class:strong={a.id === 'bold'}
      class:next={a.id === 'task'}
      title={a.title}
      aria-label={a.title}
      onmousedown={(e) => e.preventDefault()}
      onclick={() => onact(a.id)}
    >
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d={a.icon} /></svg>
      {#if a.label && !small}{a.label}{/if}
    </button>
  {/each}
</div>

<style>
  .bar {
    display: flex;
    align-items: center;
    gap: 2px;
    flex: none;
  }
  /* В окне вставки строка стоит вровень с текстом заметки. */
  .bar:not(.small) {
    margin: 0 -6px;
    padding-bottom: var(--space-2);
    border-bottom: 1px solid var(--c-border);
  }
  button {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    min-width: 28px;
    height: 28px;
    padding: 0 6px;
    border: 0;
    border-radius: var(--radius-s);
    background: none;
    color: var(--c-muted);
    font: 400 var(--text-s) / 1 var(--font-ui);
    white-space: nowrap;
    cursor: pointer;
  }
  .next {
    margin-left: var(--space-2);
  }
  button:hover {
    background: var(--c-hover);
    color: var(--c-text);
  }
  button:active {
    transform: translateY(1px);
  }
  button:focus-visible {
    outline: 2px solid var(--c-accent);
    outline-offset: -2px;
  }
  svg {
    width: 16px;
    height: 16px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.8;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .strong svg {
    stroke-width: 2.6;
  }
</style>
