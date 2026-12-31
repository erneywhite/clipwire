<script lang="ts" module>
  import type { Mark } from './model'

  export type NoteAct = Mark | 'task' | 'remind' | 'file'
</script>

<script lang="ts">
  // Редактор одной заметки: в окне вставки справа от списка и в откреплённом
  // окне. Компонент живёт, пока открыта одна заметка: для другой его создают
  // заново ({#key}), а этот при закрытии дописывает правку.
  import { mount, onMount, unmount } from 'svelte'
  import { EditorView, type NodeView } from 'prosemirror-view'
  import type { Node } from 'prosemirror-model'
  import type { Transaction } from 'prosemirror-state'
  import { openUrl } from '@tauri-apps/plugin-opener'
  import { api } from '../lib/api'
  import { t } from '../lib/i18n'
  import { deviceName, isMac } from '../lib/platform'
  import DuePicker from './DuePicker.svelte'
  import FileLayer from './FileLayer.svelte'
  import NoteBar from './NoteBar.svelte'
  import { dueLong, dueShort, isLate, repeatLabel, type Due } from './due'
  import { pastesFiles } from './files'
  import { isBlank, NOTE_ROOM, noteSize, type Line } from './lines'
  import { inline } from './md'
  import {
    acceptDue,
    addClip,
    copyText,
    createState,
    format,
    lineAfterFile,
    lineBelow,
    pasteText,
    pickedFile,
    picking,
    replaceDoc,
    setDue,
    toggleTask,
    toLines,
    typeBox,
  } from './model'
  import { NoteSync, type Note, type SaveState } from './sync'

  let {
    note,
    autofocus = false,
    compact = false,
    onclip,
    onsay,
    oncreated,
    ongone,
    onescape,
    ondetach,
    onfolder,
    onremove,
    folder = '',
  }: {
    /** null — новая: на диске появится с первой буквой. */
    note: Note | null
    autofocus?: boolean
    /** Откреплённое окно: без ряда кнопок. */
    compact?: boolean
    /** Кнопка у вставки из буфера. */
    onclip: (text: string) => void
    /** Короткое сообщение об удаче. */
    onsay?: (text: string) => void
    oncreated?: (id: string) => void
    ongone?: () => void
    onescape?: () => void
    ondetach?: () => void
    onfolder?: (at: HTMLElement) => void
    onremove?: (at: HTMLElement) => void
    /** Папка, в которой появится новая заметка. */
    folder?: string
  } = $props()

  let host: HTMLDivElement
  let view: EditorView | undefined
  let sync: NoteSync | undefined
  let into = ''
  let files: ReturnType<typeof FileLayer> | undefined = $state()
  let save = $state<SaveState>('new')
  let error = $state('')
  let empty = $state(false)
  // Запись «только здесь» ждёт согласия: заметка уйдёт в группу.
  let asking = $state<Line | null>(null)

  const status = $derived(
    {
      new: t('новая заметка'),
      editing: t('сохраняется'),
      local: t('сохранено на этом устройстве'),
      synced: t('сохранено · есть на сервере'),
      error: '',
    }[save],
  )

  /** Дописать правку и дождаться. `false` — не записалась. */
  export async function flush(): Promise<boolean> {
    await sync?.flush()
    return !sync?.unsaved
  }

  /** Файлы, которые ещё копируются в заметку; null — таких нет. */
  export function attaching(): Promise<void> | null {
    return files?.attaching() ?? null
  }

  /** Вложить пришлось бы с вопросом, и он ждёт ответа. */
  export function asks(): boolean {
    return files?.asks() ?? false
  }

  // Дописывает правку при закрытии. Файл мог ещё копироваться, и тогда он
  // уходит в конец заметки уже без редактора.
  let closing: Promise<void> | undefined
  // Пустую заметку закрытие убирает само, и для файла нужна новая. Заметку с
  // текстом мог удалить только человек, возвращать её незачем.
  let blank = false
  let lateId: string | null = null
  function insertLate(line: Line | Line[]) {
    // По очереди: иначе каждый файл завёл бы свою заметку.
    closing = closing!.then(async () => {
      const id: string | null = lateId ?? sync?.id ?? null
      const create = blank || id === null ? into : null
      lateId = await api.noteAddLines(id, [line].flat(), create)
    }).catch((e) => onsay?.(String(e)))
  }

  /** Правка не помещается в заметку. Убавлять можно и сверх предела. */
  function tooBig(tr: Transaction): boolean {
    // Дешёвая оценка сверху: точный подсчёт нужен только большим заметкам.
    const lines = toLines(tr.doc)
    if (lines.reduce((n, l) => n + l.text.length * 3 + l.ext.length + 24, 0) <= NOTE_ROOM) return false
    const size = noteSize(lines)
    return size > NOTE_ROOM && size > noteSize(toLines(tr.before))
  }

  export function focus() {
    view?.focus()
  }

  // Выбор срока рисуется под строкой заметки, внутри редактора: место даёт
  // декорация, а содержимое — обычный компонент.
  const pickHost = document.createElement('div')
  pickHost.contentEditable = 'false'
  let picker: Record<string, unknown> | undefined

  /** Место строки, под которой открыт выбор. */
  function pickPos(): number | null {
    const id = view && picking.getState(view.state)
    let at: number | null = null
    if (id) view!.state.doc.forEach((n, pos) => void (n.attrs.id === id && (at = pos)))
    return at
  }

  function closePicker(refocus = true) {
    if (!picker || !view) return
    void unmount(picker)
    picker = undefined
    view.dispatch(view.state.tr.setMeta(picking, null))
    if (refocus) view.focus()
  }

  function openPicker(pos: number) {
    const v = view
    const n = v?.state.doc.nodeAt(pos)
    if (!v || !n) return
    const again = picking.getState(v.state) === n.attrs.id
    closePicker(false)
    if (again) return v.focus()
    error = ''
    v.dispatch(v.state.tr.setMeta(picking, n.attrs.id))
    const put = (due: Due | null) => {
      const at = pickPos()
      if (at !== null) v.dispatch(setDue(v.state, at, due))
      closePicker()
    }
    picker = mount(DuePicker, {
      target: pickHost,
      props: { due: n.attrs.due, onset: put, onclear: () => put(null), onclose: () => closePicker() },
    })
    pickHost.scrollIntoView({ block: 'nearest' })
  }

  function remind() {
    if (!view) return
    const at = view.state.selection.$to
    if (!at.depth || at.parent.type.name === 'clip') {
      error = t('Напоминание ставится на строку текста')
      return
    }
    openPicker(at.before())
  }

  export function refresh() {
    void sync?.refresh()
  }

  function el<K extends keyof HTMLElementTagNameMap>(tag: K, cls: string, text = ''): HTMLElementTagNameMap[K] {
    const e = document.createElement(tag)
    e.className = cls
    if (text) e.textContent = text
    return e
  }

  /** Нажатие мышью не должно забирать у редактора фокус и курсор. */
  function button(e: HTMLElement, act: () => void) {
    e.addEventListener('mousedown', (ev) => ev.preventDefault())
    e.addEventListener('click', act)
  }

  const ticks = new Set<() => void>()

  function taskView(node: Node, v: EditorView, getPos: () => number | undefined): NodeView {
    const dom = el('div', 'task')
    const box = el('input', 'box')
    box.type = 'checkbox'
    box.contentEditable = 'false'
    const contentDOM = el('div', 'task-text')
    const due = el('button', 'due')
    due.type = 'button'
    due.contentEditable = 'false'
    dom.append(box, contentDOM, due)
    const show = (n: Node) => {
      const d: Due | null = n.attrs.due
      due.hidden = !d
      if (d) {
        due.textContent = dueShort(d)
        due.classList.toggle('late', !n.attrs.done && isLate(d))
        due.title = dueLong(d)
        due.classList.toggle('rep', !!repeatLabel(d))
      }
      box.checked = n.attrs.done
      box.setAttribute('aria-label', n.textContent || t('Пункт'))
      dom.classList.toggle('done', n.attrs.done)
    }
    show(node)
    // «сегодня» и опоздание меняются и без правок.
    const tick = () => show(node)
    ticks.add(tick)
    button(due, () => {
      const pos = getPos()
      if (pos !== undefined) openPicker(pos)
    })
    button(box, () => {
      const pos = getPos()
      const n = pos === undefined ? null : v.state.doc.nodeAt(pos)
      if (n) v.dispatch(v.state.tr.setNodeAttribute(pos!, 'done', !n.attrs.done))
    })
    return {
      dom,
      contentDOM,
      update: (n) => n.type === node.type && (show((node = n)), true),
      stopEvent: (e) => e.target === box || e.target === due,
      destroy: () => void ticks.delete(tick),
      ignoreMutation: (m) => m.type !== 'selection' && !contentDOM.contains(m.target),
    }
  }

  function clipView(node: Node): NodeView {
    const dom = el('div', 'clip')
    const contentDOM = el('pre', '')
    const paste = el('button', 'clip-paste')
    paste.type = 'button'
    paste.contentEditable = 'false'
    paste.textContent = compact ? t('Скопировать') : t('Вставить')
    if (!compact) paste.title = t('Вставить в прежнее окно')
    // Курсор остаётся в тексте.
    paste.addEventListener('mousedown', (e) => e.preventDefault())
    paste.addEventListener('click', () => onclip(node.textContent))
    paste.hidden = !node.textContent
    dom.append(contentDOM, paste)
    if (node.attrs.app) {
      const from = el('div', 'clip-from')
      from.contentEditable = 'false'
      if (node.attrs.app.icon) {
        const img = el('img', '')
        img.src = node.attrs.app.icon
        img.alt = ''
        img.draggable = false
        from.append(img)
      }
      from.append(node.attrs.app.name)
      dom.append(from)
    }
    return {
      dom,
      contentDOM,
      update(n) {
        if (n.type !== node.type || n.attrs.app?.name !== node.attrs.app?.name) return false
        node = n
        paste.hidden = !n.textContent
        return true
      },
      stopEvent: (e) => e.target === paste,
      ignoreMutation: (m) => m.type !== 'selection' && !contentDOM.contains(m.target),
    }
  }

  function changed(v: EditorView) {
    const doc = v.state.doc
    empty = doc.childCount === 1 && doc.firstChild!.content.size === 0 && doc.firstChild!.type.name === 'line'
  }

  onMount(() => {
    const labels = {
      link: isMac ? t('⌘ и щелчок — открыть ссылку') : t('Ctrl и щелчок — открыть ссылку'),
      conflict: (device: string) => t('другой вариант с «{device}»', { device: deviceName(device) }),
      clear: t('Убрать пометку'),
      due: (d: Due) => dueLong(d),
      pick: pickHost,
    }
    const v: EditorView = new EditorView(host, {
      state: createState(note?.lines ?? [], labels),
      attributes: { 'aria-label': t('Текст заметки'), role: 'textbox', 'aria-multiline': 'true', spellcheck: 'false' },
      nodeViews: { task: taskView, clip: clipView, file: (n, w, pos) => files!.nodeView(n, w, pos) },
      dispatchTransaction(tr) {
        if (tr.docChanged && !tr.getMeta('remote') && tooBig(tr)) {
          // Набранное браузер уже вписал в страницу: вернуть как было.
          v.updateState(v.state)
          error = t('Не поместилось: заметка не может быть больше 256 КБ')
          return
        }
        v.updateState(v.state.apply(tr))
        if (!tr.docChanged) return
        changed(v)
        // Строку удалили, пока выбирали ей срок.
        if (picker && pickPos() === null) closePicker(false)
        if (!tr.getMeta('remote')) sync?.edited()
      },
      handleTextInput(_v, _from, _to, text) {
        const tr = pickedFile(v.state) ? lineAfterFile(v.state, text) : typeBox(v.state, text)
        if (tr) v.dispatch(tr)
        return !!tr
      },
      // Всегда текстом: оформление из чужих программ заметке не нужно.
      handlePaste(_v, e) {
        const text = e.clipboardData?.getData('text/plain') ?? ''
        const names = [...(e.clipboardData?.files ?? [])].map((f) => f.name)
        if (pastesFiles(text, names)) void files?.attach({ from: 'clipboard', names })
        else if (text) v.dispatch(pasteText(v.state, text))
        return true
      },
      clipboardTextSerializer: copyText,
      handleClick(_v, pos, e) {
        if (!(isMac ? e.metaKey : e.ctrlKey)) return false
        const at$ = v.state.doc.resolve(pos)
        const at = at$.parentOffset
        const link = inline(at$.parent.textContent).find((x) => x.href && x.from <= at && at <= x.to)
        if (link) openUrl(link.href!).catch((err) => (error = String(err)))
        return !!link
      },
      handleDOMEvents: {
        // Сюда приходят меню «Правка» на macOS, Shift+Delete и Ctrl+Insert.
        copy(_v, e) {
          const node = pickedFile(v.state)
          if (!node) return false
          e.preventDefault()
          files?.copy(node.attrs.file)
          return true
        },
        cut(_v, e) {
          const node = pickedFile(v.state)
          if (!node) return false
          e.preventDefault()
          files?.cut(node)
          return true
        },
        // Щелчок по пустому месту под последним блоком.
        mousedown(_v, e) {
          const last = v.dom.lastElementChild
          // Щелчок по подсказке не должен уводить курсор: она пропала бы.
          if ((e.target as HTMLElement).closest('.due-hint')) {
            e.preventDefault()
            return true
          }
          if (e.button !== 0 || e.target !== v.dom || !last || e.clientY <= last.getBoundingClientRect().bottom) return false
          if (!lineBelow(v.state, v.dispatch)) return false
          e.preventDefault()
          v.focus()
          return true
        },
        click(_v, e) {
          if ((e.target as HTMLElement).closest('.due-hint')) return acceptDue(v.state, v.dispatch)
          const b = (e.target as HTMLElement).closest<HTMLElement>('.clash')
          if (!b) return false
          v.dispatch(v.state.tr.setNodeAttribute(Number(b.dataset.pos), 'conflict', null))
          return true
        },
      },
      handleKeyDown(_v, e) {
        if (e.key === 'Escape' && picker) {
          closePicker()
          return true
        }
        const node = pickedFile(v.state)
        // AltGr на Windows приходит как Ctrl+Alt и набирает буквы: «ź», «č».
        const mod = isMac ? e.metaKey : e.ctrlKey && !e.altKey
        // Иероглифы и буквы с ударением браузер вписывает в страницу сам: место
        // им нужно до начала ввода.
        if (node && (e.key === 'Process' || e.key === 'Dead' || (e.keyCode === 229 && e.key.length === 1))) {
          v.dispatch(lineAfterFile(v.state))
          return false
        }
        if (node && !e.isComposing) {
          if (e.key === 'Enter') void files?.open(node.attrs.file)
          else if (mod && e.code === 'KeyC') files?.copy(node.attrs.file)
          else if (mod && e.code === 'KeyX') files?.cut(node)
          else if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10'))
            files?.menuFor(node.attrs.file, v.nodeDOM(v.state.selection.from) as HTMLElement)
          else if (e.key !== 'Escape') return false
          if (e.key !== 'Escape') return true
        }
        if (e.key !== 'Escape' || !onescape || e.isComposing) return false
        onescape()
        return true
      },
    })
    view = v
    // Папка берётся на момент открытия: недописанная заметка сохраняется уже
    // после того, как выбрали другую.
    into = folder
    const store = {
      get: api.noteGet,
      save: (id: string | null, seen: Line[], lines: Line[]) => api.noteSave(id, seen, lines, into),
      remove: api.noteDelete,
    }
    const s = new NoteSync(store, {
      read: () => toLines(v.state.doc),
      apply(lines) {
        const tr = replaceDoc(v.state, lines)
        if (tr) v.dispatch(tr.setMeta('remote', true))
      },
      created: (id) => oncreated?.(id),
      gone: () => ongone?.(),
      state(x, err) {
        save = x
        error = err ?? ''
      },
    }, note)
    sync = s
    changed(v)
    if (autofocus) v.focus()
    const clock = setInterval(() => ticks.forEach((f) => f()), 30_000)
    return () => {
      clearInterval(clock)
      if (picker) void unmount(picker)
      blank = isBlank(toLines(v.state.doc))
      closing = s.close()
      v.destroy()
    }
  })

  /** Кнопка строки форматирования. */
  export function act(what: NoteAct) {
    if (!view) return
    error = ''
    if (what === 'remind') return remind()
    if (what === 'file') return void files?.pick()
    const done = (what === 'task' ? toggleTask : format(what))(view.state, view.dispatch)
    if (!done) error = t('В блоке кода форматирования нет')
    view.focus()
  }

  async function fromClipboard() {
    try {
      const { line, entry, local_only } = await api.noteClip(
        view ? toLines(view.state.doc).flatMap((l) => (l.app?.icon ? [l.app.name] : [])) : [],
      )
      if (!line) await files?.attach({ from: 'entry', id: entry })
      else if (local_only) asking = line
      else insert(line)
    } catch (e) {
      error = String(e)
    }
  }

  function insert(line: Line | Line[]) {
    asking = null
    if (closing) return insertLate(line)
    if (!view) return
    view.dispatch(addClip(view.state, line))
    view.focus()
  }
</script>

{#if !compact}<NoteBar onact={act} />{/if}
<div class="doc" class:empty data-hint={t('Напишите что-нибудь, [] и пробел — пункт')} bind:this={host}></div>
<FileLayer bind:this={files} view={() => view} oninsert={insert} onerror={(text) => (error = text)} {onsay} />
{#if asking}
  <div class="ask" role="alert">
    <p>{t('Эта запись не уходит на другие устройства, а заметка видна всей группе.')}</p>
    <div class="acts">
      <button onclick={() => insert(asking!)}>{t('Всё равно добавить')}</button>
      <button onclick={() => (asking = null)}>{t('Не добавлять')}</button>
    </div>
  </div>
{/if}
{#if error}
  <p class="error" role="alert">{error}</p>
{:else if !compact}
  <div class="status" aria-live="polite">{status}</div>
{/if}
{#if !compact}
  <div class="acts">
    <button onclick={fromClipboard}>{t('Из буфера')}</button>
    <button class="icon push" disabled={save === 'new'} title={t('В папку')} aria-label={t('В папку')} onclick={(e) => onfolder?.(e.currentTarget)}>
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 6h6l2 2h8v10H4z" /></svg>
    </button>
    <button class="icon" disabled={save === 'new'} title={t('Открепить заметку')} aria-label={t('Открепить заметку')} onclick={ondetach}>
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M13 5h6v6M19 5l-8 8M10 6H5v13h13v-5" /></svg>
    </button>
    <button
      class="icon danger"
      disabled={save === 'new'}
      title={t('Удалить')}
      aria-label={t('Удалить')}
      onclick={(e) => onremove?.(e.currentTarget)}
    >
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 7h14M10 7V5h4v2M7 7l1 12h8l1-12M10.5 11v5M13.5 11v5" /></svg>
    </button>
  </div>
{/if}

<style>
  .doc {
    flex: 1;
    min-height: 0;
    overflow: auto;
    display: flex;
    position: relative;
  }
  .doc.empty::before {
    content: attr(data-hint);
    position: absolute;
    inset: 6px 0 auto;
    color: var(--c-muted);
    pointer-events: none;
  }
  .doc :global(.ProseMirror) {
    flex: 1;
    min-width: 0;
    height: max-content;
    min-height: 100%;
    padding: 4px 0;
    outline: none;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    line-height: 1.45;
    user-select: text;
    -webkit-user-select: text;
    cursor: text;
  }
  .doc :global(.ProseMirror p) {
    margin: 0;
    padding: 2px 0;
  }
  /* Первая строка служит заголовком. */
  .doc :global(.ProseMirror > p:first-child) {
    font-size: var(--text-l);
    font-weight: 500;
    padding-bottom: 4px;
  }
  .doc :global(.task) {
    display: grid;
    grid-template-columns: 16px minmax(0, 1fr) auto;
    gap: 10px;
    align-items: start;
    padding: 4px 0;
  }
  .doc :global(.task .box) {
    appearance: none;
    width: 16px;
    height: 16px;
    margin: 1px 0 0;
    border: 1.5px solid var(--c-muted);
    border-radius: 4px;
    cursor: pointer;
    display: grid;
    place-items: center;
  }
  .doc :global(.task .box:checked) {
    background: var(--c-accent);
    border-color: var(--c-accent);
  }
  .doc :global(.task .box:checked::after) {
    content: '';
    width: 8px;
    height: 4px;
    border: solid var(--c-on-accent);
    border-width: 0 0 2px 2px;
    transform: translateY(-1px) rotate(-45deg);
  }
  .doc :global(.due) {
    max-width: 180px;
    margin: 1px 0 0;
    padding: 0 4px;
    border: 0;
    border-radius: 4px;
    background: none;
    font: 400 var(--text-xs) / 16px var(--font-mono);
    color: color-mix(in oklch, var(--c-accent) 75%, var(--c-text));
    white-space: nowrap;
    cursor: pointer;
    user-select: none;
    -webkit-user-select: none;
  }
  .doc :global(.due:hover) {
    background: var(--c-hover);
  }
  .doc :global(.due.late) {
    color: var(--c-danger);
  }
  .doc :global(.due.rep::before) {
    content: '↻ ';
  }
  .doc :global(.task.done .due) {
    color: var(--c-muted);
  }
  .doc :global(.due-word) {
    text-decoration: underline;
    text-decoration-color: var(--c-accent);
    text-underline-offset: 3px;
    text-decoration-thickness: 1px;
  }
  .doc :global(.due-hint) {
    display: flex;
    gap: var(--space-2);
    align-items: baseline;
    width: max-content;
    max-width: 100%;
    margin: 2px 0 4px;
    padding: 4px 8px;
    border: 1px solid var(--c-border);
    border-radius: var(--radius-s);
    background: var(--c-bg);
    color: var(--c-text);
    font: 400 var(--text-s) / 1.4 var(--font-ui);
    text-align: left;
    cursor: pointer;
    user-select: none;
    -webkit-user-select: none;
  }
  .doc :global(.task + .due-hint) {
    margin-left: 26px;
    max-width: calc(100% - 26px);
  }
  .doc :global(.due-hint:hover) {
    background: var(--c-hover);
  }
  .doc :global(.due-hint kbd) {
    font: 400 var(--text-xs) / 1.4 var(--font-mono);
    color: var(--c-muted);
  }
  .doc :global(.task.done .task-text) {
    color: var(--c-muted);
    text-decoration: line-through;
  }
  .doc :global(.clip) {
    position: relative;
    margin: 6px 0;
    padding: 8px 12px;
    border-radius: var(--radius-m);
    background: var(--c-bg);
  }
  .doc :global(.clip pre) {
    margin: 0;
    font: 400 var(--text-s) / 1.5 var(--font-mono);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .doc :global(.clip-paste) {
    position: absolute;
    top: 4px;
    right: 4px;
    padding: 2px 8px;
    border: 1px solid var(--c-border);
    border-radius: 6px;
    background: var(--c-surface);
    color: var(--c-text);
    font: 400 var(--text-xs) / 1.5 var(--font-ui);
    cursor: pointer;
    opacity: 0;
  }
  .doc :global(.clip:hover .clip-paste),
  .doc :global(.clip-paste:focus-visible) {
    opacity: 1;
  }
  .doc :global(.clip-from) {
    display: flex;
    align-items: center;
    gap: 4px;
    margin-top: 4px;
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    color: var(--c-muted);
    user-select: none;
    -webkit-user-select: none;
  }
  .doc :global(.clip-from img) {
    width: 14px;
    height: 14px;
  }
  /* Картинки подряд стоят в ряд, файлы — карточками во всю ширину. */
  .doc :global(.pic) {
    display: inline-block;
    position: relative;
    max-width: 100%;
    height: 100px;
    margin: 4px 8px 4px 0;
    vertical-align: top;
    overflow: hidden;
    border: 1px solid var(--c-border);
    border-radius: var(--radius-s);
    background: var(--c-bg);
    cursor: zoom-in;
  }
  .doc :global(.pic img) {
    display: block;
    width: 100%;
    height: 100%;
    object-fit: cover;
  }
  .doc :global(.pic .file-text) {
    padding: 8px;
  }
  .doc :global(.pic .file-act) {
    position: absolute;
    left: 6px;
    bottom: 6px;
    background: var(--c-surface);
  }
  .doc :global(.file) {
    display: grid;
    grid-template-columns: 18px minmax(0, 1fr) auto;
    gap: 10px;
    align-items: center;
    margin: 6px 0;
    padding: 8px 10px;
    border: 1px solid var(--c-border);
    border-radius: var(--radius-s);
    background: var(--c-bg);
    line-height: 1.4;
    cursor: pointer;
  }
  .doc :global(.file:hover) {
    background: var(--c-hover);
  }
  .doc :global(.file > svg) {
    width: 18px;
    height: 18px;
    fill: none;
    stroke: var(--c-muted);
    stroke-width: 1.8;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .doc :global(.pic),
  .doc :global(.file) {
    user-select: none;
    -webkit-user-select: none;
  }
  .doc :global(.pic.ProseMirror-selectednode),
  .doc :global(.file.ProseMirror-selectednode) {
    outline: 2px solid var(--c-accent);
    outline-offset: -2px;
  }
  .doc :global(.file-text b),
  .doc :global(.file-text small) {
    display: block;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .doc :global(.file-text b) {
    font-weight: 500;
  }
  .doc :global(.file-text small) {
    font: 400 var(--text-xs) / 1.5 var(--font-mono);
    color: var(--c-muted);
  }
  .doc :global(.file-text .err) {
    color: var(--c-danger);
  }
  .doc :global(.file-line) {
    display: block;
    height: 3px;
    margin-top: 6px;
    border-radius: 2px;
    background: linear-gradient(var(--c-accent), var(--c-accent)) 0 / calc(var(--part) * 100%) 100% no-repeat var(--c-border);
  }
  .doc :global(.pic [hidden]),
  .doc :global(.file [hidden]) {
    display: none;
  }
  .doc :global(.file-act) {
    padding: 3px 9px;
    border: 1px solid var(--c-border);
    border-radius: var(--radius-s);
    background: none;
    color: var(--c-text);
    font: 400 var(--text-s) / 1.4 var(--font-ui);
    white-space: nowrap;
    cursor: pointer;
  }
  .doc :global(.file-act:hover) {
    background: var(--c-hover);
  }
  .doc :global(.md-code) {
    font-family: var(--font-mono);
    font-size: 0.92em;
    background: var(--c-bg);
    border-radius: 4px;
    padding: 1px 4px;
  }
  .doc :global(.md-bold) {
    font-weight: 700;
  }
  .doc :global(.md-link) {
    color: color-mix(in oklch, var(--c-accent) 75%, var(--c-text));
    text-decoration: underline;
    text-underline-offset: 3px;
    text-decoration-thickness: 1px;
  }
  .doc :global(.md-mark) {
    color: var(--c-muted);
  }
  .doc :global(.md-off) {
    display: none;
  }
  .doc :global(.clash) {
    display: block;
    margin: 0 0 4px 26px;
    padding: 0;
    border: 0;
    background: none;
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    color: var(--c-muted);
    cursor: pointer;
  }
  .doc :global(.clash:hover) {
    color: var(--c-text);
    text-decoration: underline;
  }
  .status {
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    color: var(--c-muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .error {
    margin: 0;
    font-size: var(--text-s);
    color: var(--c-danger);
    overflow-wrap: anywhere;
  }
  .ask {
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--c-border);
    border-radius: var(--radius-m);
  }
  .ask p {
    margin: 0 0 var(--space-2);
  }
  .acts {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }
  .acts button {
    border: 1px solid var(--c-border);
    background: transparent;
    border-radius: var(--radius-m);
    padding: 6px 12px;
    cursor: pointer;
    white-space: nowrap;
    transition: background var(--dur-fast) var(--ease-out);
  }
  .acts button:hover:not(:disabled) {
    background: var(--c-hover);
  }
  .acts button:active:not(:disabled) {
    transform: translateY(1px);
  }
  .acts button:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .acts .icon {
    display: grid;
    place-items: center;
    padding: 6px 8px;
  }
  .acts .push {
    margin-left: auto;
  }
  .acts .danger {
    color: var(--c-danger);
  }
  .acts svg {
    width: 18px;
    height: 18px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.7;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
</style>
