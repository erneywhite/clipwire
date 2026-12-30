<script lang="ts">
  // Список заметок в окне вставки.
  import type { NoteRow } from '../lib/api'
  import { ago } from '../lib/format'
  import { t } from '../lib/i18n'
  import { deviceName } from '../lib/platform'
  import { dueShort, isLate } from './due'
  import { PAPERCLIP } from './files'
  import { plain } from './md'

  let {
    rows,
    more,
    selected,
    onselect,
    onopen,
    onmenu,
  }: {
    rows: NoteRow[]
    /** Показаны не все. */
    more: boolean
    selected: string | null
    onselect: (id: string) => void
    onopen: () => void
    onmenu: (id: string, x: number, y: number) => void
  } = $props()

  let list: HTMLUListElement | undefined = $state()
  $effect(() => {
    void rows
    if (selected) list?.querySelector(`[data-id="${selected}"]`)?.scrollIntoView({ block: 'nearest' })
  })

  const count = (r: NoteRow) => (r.total ? [t('{done} из {total}', { done: r.done, total: r.total })] : [])

  function meta(r: NoteRow): string {
    return [...count(r), r.device ? deviceName(r.device) : t('Это устройство'), ago(r.at_ms)].join(' · ')
  }
</script>

{#snippet clips(r: NoteRow)}
  {#if r.files}
    <span class="clips" title={t('Файлов и картинок: {n}', { n: r.files })}>
      &nbsp;· <svg viewBox="0 0 24 24" aria-hidden="true"><path d={PAPERCLIP} /></svg>{r.files}
    </span>
  {/if}
{/snippet}

<div class="scroll">
  <ul bind:this={list} role="listbox" aria-label={t('Заметки')}>
    {#each rows as r (r.id)}
      <li
        role="option"
        data-id={r.id}
        aria-selected={r.id === selected}
        class:sel={r.id === selected}
        onclick={() => onselect(r.id)}
        ondblclick={onopen}
        oncontextmenu={(e) => {
          e.preventDefault()
          onmenu(r.id, e.clientX, e.clientY)
        }}
        onkeydown={() => {}}
      >
        <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 4h14v11l-5 5H5zM14 20v-5h5M8.5 8.5h7M8.5 12h4" /></svg>
        <div>
          <b>{plain(r.title) || t('Пустая заметка')}</b>
          {#if r.excerpt}<span class="ex">{plain(r.excerpt)}</span>{/if}
          {#if r.due}
            <span class="meta"><span class:late={isLate(r.due)}>{dueShort(r.due)}</span>{count(r).map((c) => ` · ${c}`)}{@render clips(r)}</span>
          {:else}
            <span class="meta">{meta(r)}{@render clips(r)}</span>
          {/if}
        </div>
      </li>
    {/each}
  </ul>
  {#if more}<p>{t('Показаны последние {n}, остальные найдёт поиск', { n: rows.length })}</p>{/if}
</div>

<style>
  .scroll {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  li {
    display: grid;
    grid-template-columns: 22px minmax(0, 1fr);
    gap: var(--space-2);
    padding: 7px var(--space-2);
    border-radius: var(--radius-m);
    cursor: default;
  }
  li:hover {
    background: var(--c-hover);
  }
  li.sel {
    background: var(--c-sel);
    box-shadow: inset 0 0 0 1px color-mix(in oklch, var(--c-accent) 55%, transparent);
  }
  svg {
    width: 18px;
    height: 18px;
    margin-top: 1px;
    fill: none;
    stroke: var(--c-muted);
    stroke-width: 1.8;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .sel svg {
    stroke: var(--c-accent);
  }
  b,
  .ex,
  .meta {
    display: block;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  b {
    font-weight: 500;
  }
  .ex {
    color: var(--c-muted);
  }
  .meta {
    margin-top: 2px;
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    color: var(--c-muted);
  }
  .meta .clips svg {
    display: inline-block;
    width: 12px;
    height: 12px;
    margin: 0 2px 0 0;
    stroke: currentColor;
    vertical-align: -2px;
  }
  .late {
    color: var(--c-danger);
  }
  p {
    margin: var(--space-2);
    font-size: var(--text-s);
    color: var(--c-muted);
  }
</style>
