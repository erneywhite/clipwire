<script lang="ts">
  // Откреплённая заметка: маленькое окно поверх остальных. Id — в метке окна.
  import { onMount } from 'svelte'
  import { listen } from '@tauri-apps/api/event'
  import { getCurrentWindow } from '@tauri-apps/api/window'
  import { api, type Settings } from '../lib/api'
  import { t } from '../lib/i18n'
  import { applyTheme } from '../lib/theme'
  import NoteBar from './NoteBar.svelte'
  import NoteEditor from './NoteEditor.svelte'
  import type { Note } from './sync'

  const win = getCurrentWindow()
  const id = win.label.replace(/^note-/, '')

  let note = $state.raw<Note | null>(null)
  let info = $state('')
  let editor: ReturnType<typeof NoteEditor> | undefined = $state()
  let timer: ReturnType<typeof setTimeout> | undefined

  function say(text: string) {
    info = text
    clearTimeout(timer)
    timer = setTimeout(() => (info = ''), 2000)
  }

  // Правка не записалась, и человек об этом уже знает: второе закрытие проходит.
  let warned = false

  async function canClose(): Promise<boolean> {
    // Вместе с окном пропал бы и файл, который ещё копируется.
    const files = editor?.attaching()
    if (files) {
      clearTimeout(timer)
      info = t('Файл копируется, окно закроется следом')
      await files
      info = ''
      if (editor?.asks()) {
        void api.noteDetach(id)
        return false
      }
    }
    const saved = await (editor?.flush() ?? true)
    if (saved || warned) return true
    warned = true
    // Окно остаётся, а Rust на закрытие уже забыл его место: вернуть.
    void api.noteDetach(id)
    info = t('Правка не сохранена. Закрыть ещё раз — потерять её')
    clearTimeout(timer)
    return false
  }

  async function back() {
    if (!(await canClose())) return
    await api.noteOpen(id)
    await win.close()
  }

  async function copy(text: string) {
    try {
      await api.noteCopy(text)
      say(t('Скопировано'))
    } catch (e) {
      say(String(e))
    }
  }

  onMount(() => {
    const theme = (s: Settings) => applyTheme(s.theme, s.mode)
    api.settings().then(theme)
    api
      .noteGet(id)
      .then((n) => {
        if (n) note = n
        else void win.close()
      })
      .catch((e) => (info = String(e)))
    const off = [
      listen<Settings>('clipwire://settings-changed', (e) => theme(e.payload)),
      listen('clipwire://notes-changed', () => editor?.refresh()),
      // Сюда приходят и крестик, и Alt+F4.
      win.onCloseRequested(async (e) => {
        if (!(await canClose())) e.preventDefault()
      }),
      win.onFocusChanged(({ payload }) => {
        if (!payload) void editor?.flush().then((saved) => saved && (warned = false))
      }),
    ]
    return () => off.forEach((p) => p.then((f) => f()))
  })
</script>

<main>
  <header data-tauri-drag-region>
    <!-- Заголовок заметки — её первая строка, повторять его здесь незачем. -->
    <!-- Сообщение на время занимает место кнопок: рядом они не поместятся. -->
    {#if note && !info}<NoteBar small onact={(a) => editor?.act(a)} />{/if}
    <span data-tauri-drag-region role="status">{info}</span>
    <button title={t('Вернуть в Clipwire')} aria-label={t('Вернуть в Clipwire')} onclick={back}>
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M19 13v6H5V5h6M11 13l8-8M11 8v5h5" /></svg>
    </button>
    <button title={t('Закрыть')} aria-label={t('Закрыть')} onclick={() => win.close()}>
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="m6 6 12 12M18 6 6 18" /></svg>
    </button>
  </header>
  <section>
    {#if note}
      <NoteEditor bind:this={editor} {note} compact onclip={copy} onsay={say} ongone={() => win.close()} />
    {/if}
  </section>
</main>

<style>
  main {
    height: 100vh;
    display: flex;
    flex-direction: column;
    background: var(--c-surface);
    border: 1px solid var(--c-border);
    border-radius: var(--radius-window);
  }
  header {
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 4px 4px 0 8px;
  }
  span {
    flex: 1;
    min-width: 0;
    min-height: 28px;
    align-content: center;
    font-size: var(--text-s);
    color: var(--c-muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  header > button {
    flex: none;
    display: grid;
    place-items: center;
    width: 28px;
    height: 28px;
    padding: 0;
    border: 0;
    border-radius: var(--radius-s);
    background: none;
    color: var(--c-muted);
    cursor: pointer;
  }
  header > button:hover {
    background: var(--c-hover);
    color: var(--c-text);
  }
  header > button svg {
    width: 16px;
    height: 16px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.8;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  section {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    padding: 0 14px 12px;
  }
</style>
