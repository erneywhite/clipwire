<script lang="ts">
  // Окно напоминания в углу экрана. Что показывать, решает Rust; страница
  // рисует, сообщает свою высоту и отвечает. Фокус окно не берёт, поэтому всё
  // делается мышью, а с клавиатуры ответить можно в самой заметке.
  import { onMount, tick } from 'svelte'
  import { listen } from '@tauri-apps/api/event'
  import { api, type Reminder, type ReminderAnswer, type Settings } from '../lib/api'
  import { t, tn } from '../lib/i18n'
  import { applyTheme } from '../lib/theme'
  import { dayClock, dayLabel, dueShort, repeatLabel } from './due'
  import { plain } from './md'

  let items = $state.raw<Reminder[]>([])
  let error = $state('')
  /** У какого напоминания открыты варианты «Отложить». */
  let later = $state<string | null>(null)
  let root: HTMLElement
  let now = $state(new Date())

  /**
   * Окно появляется само и может встать под курсор: щелчок, предназначенный
   * другой программе, не должен ничего отметить. То же, когда строки сдвинулись.
   */
  const ARM_MS = 700
  let armed = $state(false)
  let arming: ReturnType<typeof setTimeout> | undefined

  const key = (r: Reminder) => `${r.note}-${r.line}-${r.key}`
  const one = $derived(items.length === 1 ? items[0] : null)
  const snoozes = $derived<[ReminderAnswer, string][]>([
    ['ten_minutes', t('10 минут')],
    ['hour', t('Час')],
    ['tomorrow', t('Завтра {time}', { time: dayClock() })],
  ])

  async function refresh() {
    const had = new Set(items.map(key))
    const next = await api.reminders().catch((e) => ((error = String(e)), items))
    now = new Date()
    if (next.length !== had.size || next.some((r) => !had.has(key(r)))) {
      armed = false
      clearTimeout(arming)
      arming = setTimeout(() => (armed = true), ARM_MS)
    }
    items = next
    if (!next.some((r) => key(r) === later)) later = null
    await tick()
    fit()
  }

  function fit() {
    if (items.length) api.remindersFit(Math.ceil(root.getBoundingClientRect().height)).catch((e) => (error = String(e)))
  }

  async function answer(list: Reminder[], how: ReminderAnswer) {
    if (!armed) return
    error = ''
    try {
      await api.remindersAnswer(
        list.map(({ key, note, line }) => ({ key, note, line })),
        how,
      )
    } catch (e) {
      error = String(e)
    }
  }

  onMount(() => {
    const theme = (s: Settings) => applyTheme(s.theme, s.mode)
    api.settings().then(theme).catch(() => {})
    const size = new ResizeObserver(fit)
    size.observe(root)
    const un = [
      listen<Settings>('clipwire://settings-changed', (e) => theme(e.payload)),
      listen('clipwire://reminders', () => refresh()),
    ]
    // Сначала подписка, потом запрос: иначе напоминание проскочит между ними.
    Promise.all(un).then(refresh, refresh)
    return () => {
      size.disconnect()
      clearTimeout(arming)
      un.forEach((p) => p.then((f) => f()))
    }
  })
</script>

{#snippet options(r: Reminder)}
  {#each snoozes as [id, title] (id)}
    <button onclick={() => answer([r], id)}>{title}</button>
  {/each}
{/snippet}

<main bind:this={root}>
  <header>
    {#if one}
      <span class="when" class:late={one.missed}>{dueShort(one, now)}</span>
    {:else if items.length}
      <span>{items.every((r) => r.missed) ? t('Пока Clipwire не работал') : tn(items.length, ['напоминание', 'напоминания', 'напоминаний'], ['reminder', 'reminders'])}</span>
    {/if}
    <button class="x" title={t('Скрыть на этом устройстве')} aria-label={t('Скрыть')} onclick={() => answer(items, 'hide')}>
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="m6 6 12 12M18 6 6 18" /></svg>
    </button>
  </header>

  {#if one}
    <p class="what">{plain(one.text) || t('Пустой пункт')}</p>
    {#if one.repeat && one.next}
      <p class="meta">
        ↻ {t('{repeat}, дальше {date}', { repeat: repeatLabel(one), date: dayLabel({ ...one, at: one.next }) })}
      </p>
    {/if}
    <button class="from" onclick={() => api.noteOpen(one.note).catch((e) => (error = String(e)))}>
      {plain(one.title) || t('Открыть заметку')}
    </button>
    <div class="acts">
      {#if later === key(one)}
        {@render options(one)}
        <button class="quiet push" onclick={() => (later = null)}>{t('Назад')}</button>
      {:else}
        <button class="pri" onclick={() => answer([one], 'done')}>{t('Готово')}</button>
        <button onclick={() => (later = key(one))}>{t('Отложить')}</button>
      {/if}
    </div>
  {:else}
    <ul>
      {#each items as r (key(r))}
        <li>
          <input
            type="checkbox"
            aria-label={t('Готово')}
            onclick={(e) => {
              // Строка уйдёт, когда ответ запишется; до тех пор галка не стоит.
              e.preventDefault()
              void answer([r], 'done')
            }}
          />
          <div>
            <button class="name" title={t('Открыть заметку')} onclick={() => api.noteOpen(r.note).catch((e) => (error = String(e)))}>
              {plain(r.text) || t('Пустой пункт')}
            </button>
            <span class="when" class:late={r.missed}>{dueShort(r, now)}</span>
          </div>
          <button class="quiet" onclick={() => (later = later === key(r) ? null : key(r))}>
            {later === key(r) ? t('Назад') : t('Отложить')}
          </button>
          {#if later === key(r)}<div class="opts">{@render options(r)}</div>{/if}
        </li>
      {/each}
    </ul>
    <div class="acts">
      <button onclick={() => answer(items, 'hour')}>{t('Отложить все на час')}</button>
    </div>
  {/if}
  {#if error}<p class="error" role="alert">{error}</p>{/if}
</main>

<style>
  main {
    box-sizing: border-box;
    padding: 12px 16px 16px;
    background: var(--c-surface);
    border: 1px solid var(--c-border);
    border-radius: var(--radius-window);
  }
  p {
    margin: 0;
  }
  header {
    display: flex;
    align-items: center;
    min-height: 24px;
  }
  .when,
  .meta {
    font: 400 var(--text-xs) / 1.45 var(--font-mono);
  }
  .when {
    color: color-mix(in oklch, var(--c-accent) 75%, var(--c-text));
  }
  .when.late {
    color: var(--c-danger);
  }
  .meta {
    color: var(--c-muted);
  }
  .what {
    margin: 4px 0 2px;
    font-size: var(--text-l);
    font-weight: 500;
    line-height: 1.35;
    overflow-wrap: anywhere;
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 3;
    line-clamp: 3;
    overflow: hidden;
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
  button:hover {
    background: var(--c-hover);
  }
  button:active {
    transform: translateY(1px);
  }
  button.pri {
    background: var(--c-accent);
    border-color: var(--c-accent);
    color: var(--c-on-accent);
  }
  button.pri:hover {
    background: var(--c-accent);
    filter: brightness(1.08);
  }
  button.quiet {
    border-color: transparent;
    color: var(--c-muted);
  }
  .push {
    margin-left: auto;
  }
  .x {
    margin: 0 -8px 0 auto;
    padding: 4px;
    border: 0;
    border-radius: var(--radius-s);
    display: grid;
    color: var(--c-muted);
  }
  svg {
    width: 16px;
    height: 16px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.8;
    stroke-linecap: round;
  }
  .from,
  .name {
    display: block;
    max-width: 100%;
    padding: 0;
    border: 0;
    border-radius: 2px;
    text-align: left;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .from {
    color: var(--c-muted);
  }
  .name {
    white-space: normal;
    overflow-wrap: anywhere;
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
  }
  .from:hover,
  .name:hover {
    background: none;
    text-decoration: underline;
    text-underline-offset: 3px;
    text-decoration-thickness: 1px;
  }
  .acts {
    display: flex;
    gap: var(--space-2);
    margin-top: var(--space-4);
  }
  ul {
    list-style: none;
    margin: 4px -8px 0 0;
    padding: 0 8px 0 0;
    max-height: 280px;
    overflow-y: auto;
  }
  ul + .acts {
    margin-top: var(--space-2);
  }
  li {
    display: grid;
    grid-template-columns: 16px minmax(0, 1fr) auto;
    gap: 2px var(--space-3);
    align-items: start;
    padding: var(--space-2) 0;
  }
  li + li {
    border-top: 1px solid var(--c-border);
  }
  li input {
    appearance: none;
    width: 16px;
    height: 16px;
    margin: 1px 0 0;
    border: 1.5px solid var(--c-muted);
    border-radius: 4px;
    cursor: pointer;
  }
  li input:hover {
    border-color: var(--c-accent);
  }
  li .quiet {
    padding: 0 4px;
  }
  .opts {
    grid-column: 2 / -1;
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    margin-top: 4px;
  }
  .opts button {
    padding: 4px 8px;
    font-size: var(--text-s);
  }
  .error {
    margin-top: var(--space-2);
    font-size: var(--text-s);
    color: var(--c-danger);
    overflow-wrap: anywhere;
  }
</style>
