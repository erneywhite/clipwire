<script lang="ts">
  // Выбор срока под строкой заметки: время пишется словами, повтор кнопками.
  import { onMount } from 'svelte'
  import { t } from '../lib/i18n'
  import { dueLong, dueWords, findDue, REPEAT, type Due } from './due'

  let {
    due,
    onset,
    onclear,
    onclose,
  }: {
    due: Due | null
    onset: (due: Due) => void
    onclear: () => void
    onclose: () => void
  } = $props()

  // Начальные значения: пока выбор открыт, строка снаружи не меняется.
  // svelte-ignore state_referenced_locally
  const was = due ? dueWords(due) : ''
  let words = $state(was)
  // svelte-ignore state_referenced_locally
  let repeat = $state(due?.repeat ?? REPEAT.none)
  let input: HTMLInputElement
  /** Повтор сейчас взят из слов, а не с кнопки. */
  let worded = false

  // Слова не тронуты: менять можно и повтор прошедшего срока.
  const found = $derived(due && words === was ? due : (findDue(words)?.due ?? null))
  const next = $derived(found && { ...found, repeat })
  const repeats = [
    [REPEAT.none, t('Один раз')],
    [REPEAT.day, t('День')],
    [REPEAT.week, t('Неделя')],
    [REPEAT.month, t('Месяц')],
    [REPEAT.year, t('Год')],
  ] as const

  /** Повтор, написанный словами, переключает и кнопку. */
  function typed() {
    const r = findDue(words)?.due.repeat
    if (r) repeat = r
    // «каждый день» из слов стёрли — кнопка тоже отпускается.
    else if (worded) repeat = REPEAT.none
    worded = !!r
  }

  function onkeydown(e: KeyboardEvent) {
    // Клавиши окна вставки (поиск, вкладки, Esc) сюда не относятся.
    e.stopPropagation()
    if (e.isComposing) return
    if (e.key === 'Escape') {
      e.preventDefault()
      onclose()
    } else if (e.key === 'Enter' && e.target === input && next) {
      e.preventDefault()
      onset(next)
    }
  }

  onMount(() => {
    input.focus()
    input.select()
  })
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div class="pick" role="group" aria-label={t('Срок')} {onkeydown}>
  <label>
    <span class="lab">{t('Когда')}</span>
    <input bind:this={input} bind:value={words} oninput={typed} placeholder={t('завтра в 18')} spellcheck="false" autocomplete="off" />
  </label>
  <p class="when" class:none={!next} aria-live="polite">
    {next ? dueLong(next) : words.trim() ? t('Не понял время или оно уже прошло') : t('Например: в пятницу в 10, через 2 часа, 5 января')}
  </p>
  <div>
    <span class="lab">{t('Повторять')}</span>
    <div class="seg" role="radiogroup" aria-label={t('Повторять')}>
      {#each repeats as [id, title] (id)}
        <button type="button" role="radio" aria-checked={repeat === id} onclick={() => (repeat = id)}>{title}</button>
      {/each}
    </div>
  </div>
  <div class="acts">
    <button type="button" class="pri" disabled={!next} onclick={() => next && onset(next)}>{t('Поставить')}</button>
    {#if due}<button type="button" class="quiet" onclick={onclear}>{t('Убрать дату')}</button>{/if}
  </div>
</div>

<style>
  .pick {
    margin: 4px 0 8px;
    padding: var(--space-3);
    display: grid;
    gap: var(--space-3);
    border: 1px solid var(--c-border);
    border-radius: var(--radius-m);
    background: var(--c-bg);
    white-space: normal;
    user-select: none;
    -webkit-user-select: none;
    cursor: default;
  }
  .lab {
    display: block;
    margin-bottom: 4px;
    font-size: var(--text-s);
    color: var(--c-muted);
  }
  input {
    box-sizing: border-box;
    width: 100%;
    padding: 7px var(--space-3);
    border: 1px solid var(--c-border);
    border-radius: var(--radius-m);
    background: var(--c-surface);
    color: var(--c-text);
    font: inherit;
  }
  input:focus {
    outline: 2px solid var(--c-accent);
    outline-offset: -1px;
  }
  .when {
    margin: -8px 0 0;
    font: 400 var(--text-xs) / 1.45 var(--font-mono);
    color: color-mix(in oklch, var(--c-accent) 75%, var(--c-text));
  }
  .when.none {
    color: var(--c-muted);
  }
  .seg {
    display: flex;
    flex-wrap: wrap;
    gap: 2px;
    padding: 2px;
    border-radius: var(--radius-m);
    background: var(--c-surface);
  }
  button {
    border: 1px solid var(--c-border);
    background: none;
    border-radius: var(--radius-m);
    padding: 6px 12px;
    color: var(--c-text);
    font: inherit;
    white-space: nowrap;
    cursor: pointer;
    transition: background var(--dur-fast) var(--ease-out);
  }
  button:hover:not(:disabled) {
    background: var(--c-hover);
  }
  button:focus-visible {
    outline: 2px solid var(--c-accent);
    outline-offset: 1px;
  }
  .seg button {
    flex: 1 1 auto;
    border: 0;
    border-radius: var(--radius-s);
    padding: 4px 6px;
    font-size: var(--text-s);
    color: var(--c-muted);
  }
  .seg button[aria-checked='true'] {
    background: var(--c-hover);
    color: var(--c-text);
    box-shadow: 0 0 0 1px var(--c-border);
  }
  .acts {
    display: flex;
    gap: var(--space-2);
  }
  button.pri {
    background: var(--c-accent);
    border-color: var(--c-accent);
    color: var(--c-on-accent);
  }
  button.pri:hover:not(:disabled) {
    background: var(--c-accent);
    filter: brightness(1.08);
  }
  button.pri:disabled {
    opacity: 0.5;
    cursor: default;
  }
  button.quiet {
    margin-left: auto;
    border-color: transparent;
    color: var(--c-muted);
  }
</style>
