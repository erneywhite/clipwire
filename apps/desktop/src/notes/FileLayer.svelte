<script lang="ts" module>
  // Миниатюры по blob: содержимое под ним не меняется, а редактор
  // пересоздаётся на каждую заметку.
  const thumbs = new Map<string, string>()

  /** Открыто системное окно выбора файла: окно вставки прятать не надо. */
  export const picking = { now: false }
</script>

<script lang="ts">
  // Файлы и картинки в редакторе заметки: карточки, меню, просмотр картинки,
  // вложение. Карточки рисуются узлами ProseMirror, остальное — поверх.
  import { onMount, tick } from 'svelte'
  import { listen } from '@tauri-apps/api/event'
  import { getCurrentWebview } from '@tauri-apps/api/webview'
  import type { Node } from 'prosemirror-model'
  import { NodeSelection } from 'prosemirror-state'
  import type { EditorView, NodeView } from 'prosemirror-view'
  import { api, type Transfer } from '../lib/api'
  import { t } from '../lib/i18n'
  import { isMac } from '../lib/platform'
  import { askText, card, isPicture, thumbWidth, type AttachAsk, type FileSource, type FileState, type FilesMode, type Moving, type NoteFile } from './files'
  import type { Line } from './lines'
  import { removeFile } from './model'

  let {
    view,
    oninsert,
    onerror,
    onsay,
  }: {
    view: () => EditorView | undefined
    oninsert: (lines: Line[]) => void
    onerror: (text: string) => void
    onsay?: (text: string) => void
  } = $props()

  const states = new Map<string, FileState>()
  const moving = new Map<string, Moving>()
  let mode: FilesMode = 'group'
  /** Перерисовать карточки файла. */
  const cards = new Map<string, Set<() => void>>()
  let menu = $state<{ x: number; y: number; file: NoteFile } | null>(null)
  let menuEl = $state<HTMLElement>()
  let shown = $state<{ src: string; name: string } | null>(null)
  let ask = $state<{ source: FileSource; what: AttachAsk } | null>(null)
  let adding = $state(0)
  let dropping = $state(false)

  const draw = (blob: string) => cards.get(blob)?.forEach((f) => f())
  const fail = (e: unknown) => onerror(String(e))

  let queued = false
  /** Спросить состояние всех файлов заметки, одним запросом на пачку. */
  function refresh() {
    if (queued || !cards.size) return
    queued = true
    setTimeout(async () => {
      queued = false
      try {
        const r = await api.noteFilesState([...cards.keys()])
        mode = r.mode
        states.clear()
        for (const s of r.files) states.set(s.blob, s)
        cards.forEach((_, blob) => draw(blob))
      } catch (e) {
        fail(e)
      }
    }, 60)
  }

  function onTransfer(x: Transfer) {
    if (!cards.has(x.blob)) return
    if (x.state === 'active') moving.set(x.blob, x)
    else {
      moving.delete(x.blob)
      refresh()
    }
    draw(x.blob)
  }

  // ── Действия ──
  /** Убрать строку с файлом. */
  function drop(which: (n: Node) => boolean) {
    const v = view()
    if (!v || v.isDestroyed) return
    let at = -1
    v.state.doc.forEach((n, pos) => void (n.attrs.file && which(n) && (at = pos)))
    if (at >= 0) v.dispatch(removeFile(v.state, at))
    v.focus()
  }

  const dropFile = (f: NoteFile) => drop((n) => n.attrs.file.blob === f.blob)

  export async function open(f: NoteFile) {
    onerror('')
    try {
      if (isPicture(f)) shown = { src: await api.noteFileImage(f.blob), name: f.name }
      else await api.noteFileOpen(f.blob)
    } catch (e) {
      fail(e)
    }
  }

  export function copy(f: NoteFile) {
    api.noteFileCopy(f.blob).then(() => onsay?.(t('Скопировано')), fail)
  }

  /** Вырезать. Строка уходит, только когда файл уже в буфере. */
  export function cut({ attrs: { id, file } }: Node) {
    onerror('')
    // Иначе карточка исчезла бы и буфер сменился бы через минуты, в конце скачивания.
    if (states.get(file.blob)?.here === false) return onerror(t('Файла ещё нет на этом устройстве, вырезать его можно после скачивания'))
    api.noteFileCopy(file.blob).then(() => drop((n) => n.attrs.id === id), fail)
  }

  async function saveAs(f: NoteFile) {
    picking.now = true
    try {
      if (await api.noteFileSave(f.blob)) onsay?.(t('Сохранено'))
    } catch (e) {
      fail(e)
    } finally {
      picking.now = false
    }
  }

  function press(f: NoteFile, what: 'cancel' | 'get' | 'retry') {
    onerror('')
    if (what === 'cancel') dropFile(f)
    else (what === 'get' ? api.noteFileGet(f.blob) : api.noteFileRetry(f.blob)).then(refresh, fail)
  }

  // ── Вложение ──
  let running: Promise<void> | null = null
  export const attaching = () => running
  export const asks = () => ask !== null

  export function attach(source: FileSource, confirmed = false): Promise<void> {
    const one = Promise.all([running, add(source, confirmed)]).then(() => {
      if (running === one) running = null
    })
    return (running = one)
  }

  async function add(source: FileSource, confirmed: boolean) {
    ask = null
    onerror('')
    adding++
    try {
      const r = await api.noteAttach(source, confirmed)
      if (r.ask) ask = { source, what: r.ask }
      else oninsert(r.lines)
    } catch (e) {
      fail(e)
    } finally {
      adding--
    }
  }

  export async function pick() {
    picking.now = true
    try {
      const paths = await api.notePickFiles()
      if (paths.length) await attach({ from: 'paths', paths })
      else view()?.focus()
    } catch (e) {
      fail(e)
    } finally {
      picking.now = false
    }
  }

  // ── Карточка ──
  function el<K extends keyof HTMLElementTagNameMap>(tag: K, cls: string, parent?: HTMLElement): HTMLElementTagNameMap[K] {
    const e = document.createElement(tag)
    e.className = cls
    parent?.append(e)
    return e
  }

  const SHEET = 'M6 3h8l4 4v14H6zM14 3v4h4'
  const FOLDER = 'M4 6h6l2 2h8v10H4z'

  export function nodeView(node: Node, v: EditorView, getPos: () => number | undefined): NodeView {
    const f: NoteFile = node.attrs.file
    const pic = isPicture(f)
    const dom = el('div', pic ? 'pic' : 'file')
    dom.title = f.name
    const img = pic ? el('img', '', dom) : null
    if (img) {
      img.alt = f.name
      img.draggable = false
      img.hidden = true
      dom.style.width = `${thumbWidth(f)}px`
    } else {
      dom.insertAdjacentHTML('beforeend', `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="${f.is_dir ? FOLDER : SHEET}"/></svg>`)
    }
    const text = el('div', 'file-text', dom)
    el('b', '', text).textContent = f.name
    const meta = el('small', '', text)
    const line = el('i', 'file-line', text)
    const button = el('button', 'file-act', dom)
    button.type = 'button'

    let asked = false
    async function thumb() {
      if (!img || asked) return
      asked = true
      try {
        const src = thumbs.get(f.blob) ?? (await api.noteFileThumb(f.blob))
        if (src) {
          thumbs.set(f.blob, src)
          img.src = src
          img.hidden = false
          text.hidden = true
        } else asked = false
      } catch {
        // Не картинка внутри: остаётся карточка с именем.
      }
    }

    let act: 'cancel' | 'get' | 'retry' | undefined
    function show() {
      const s = states.get(f.blob)
      const c = card(f, s, mode, moving.get(f.blob))
      meta.textContent = c.meta
      meta.classList.toggle('err', !!c.bad)
      dom.title = c.why ? `${f.name}\n${c.why}` : f.name
      line.hidden = c.part === undefined
      line.style.setProperty('--part', String(c.part ?? 0))
      act = c.button
      // Картинка качается сама; кнопка нужна, только если что-то пошло не так.
      button.hidden = !act || (pic && act !== 'retry')
      button.textContent = act === 'cancel' ? t('Отменить') : act === 'retry' ? t('Повторить') : t('Скачать')
      if (thumbs.has(f.blob) || s?.here) void thumb()
    }
    const mine = cards.get(f.blob) ?? new Set()
    cards.set(f.blob, mine.add(show))
    show()
    refresh()

    const select = () => {
      const pos = getPos()
      if (pos !== undefined) v.dispatch(v.state.tr.setSelection(NodeSelection.create(v.state.doc, pos)))
    }
    button.addEventListener('mousedown', (e) => e.preventDefault())
    button.addEventListener('click', (e) => {
      e.stopPropagation()
      if (act) press(f, act)
    })
    dom.addEventListener('click', (e) => {
      if (e.button === 0 && !e.shiftKey && !e.ctrlKey && !e.metaKey) void open(f)
    })
    dom.addEventListener('contextmenu', (e) => {
      e.preventDefault()
      e.stopPropagation()
      select()
      void showMenu(f, e.clientX, e.clientY)
    })
    return {
      dom,
      update: (n) => n.type === node.type && n.attrs.file.blob === f.blob,
      stopEvent: (e) => e.target === button || e.type === 'contextmenu',
      ignoreMutation: () => true,
      destroy() {
        mine.delete(show)
        if (!mine.size) cards.delete(f.blob)
      },
    }
  }

  // ── Меню ──
  export function menuFor(f: NoteFile, at: HTMLElement) {
    const r = at.getBoundingClientRect()
    void showMenu(f, r.left + 12, r.bottom - 6)
  }

  async function showMenu(file: NoteFile, x: number, y: number) {
    menu = { file, x, y }
    await tick()
    if (!menuEl || !menu) return
    const r = menuEl.getBoundingClientRect()
    menu = { file, x: Math.max(4, Math.min(x, innerWidth - r.width - 4)), y: Math.max(4, Math.min(y, innerHeight - r.height - 4)) }
    menuEl.querySelector('button')?.focus()
  }

  function closeMenu() {
    menu = null
    view()?.focus()
  }

  function choose(act: (f: NoteFile) => unknown) {
    const f = menu!.file
    closeMenu()
    onerror('')
    act(f)
  }

  /** Меню и картинка поверх всего: их клавиши не должны дойти до окна. */
  function onKey(e: KeyboardEvent) {
    if ((!menu && !shown) || e.isComposing) return
    if (shown) {
      if (e.key === 'Escape' || e.key === 'Enter' || e.key === ' ') closePicture()
    } else if (e.key === 'Escape' || e.key === 'Tab') closeMenu()
    else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      const all = [...menuEl!.querySelectorAll('button')]
      const i = all.indexOf(document.activeElement as HTMLButtonElement)
      all[(i + (e.key === 'ArrowDown' ? 1 : -1) + all.length) % all.length].focus()
    } else if (e.key === 'Enter' || e.key === ' ') {
      e.stopImmediatePropagation()
      return
    }
    e.preventDefault()
    e.stopImmediatePropagation()
  }

  function closePicture() {
    shown = null
    view()?.focus()
  }

  onMount(() => {
    const off = [
      listen<Transfer>('clipwire://transfer', (e) => onTransfer(e.payload)),
      listen('clipwire://notes-changed', refresh),
      listen('clipwire://status', refresh),
      // Файл бросили в окно: пути отдаёт Tauri, странице их не видно.
      getCurrentWebview().onDragDropEvent(({ payload: p }) => {
        if (p.type === 'enter') dropping = p.paths.length > 0
        else if (p.type !== 'over') dropping = false
        if (p.type === 'drop' && p.paths.length) void attach({ from: 'paths', paths: p.paths })
      }),
    ]
    api.transfers().then((l) => l.forEach(onTransfer)).catch(() => {})
    return () => off.forEach((p) => p.then((f) => f()))
  })

</script>

<svelte:window onkeydowncapture={onKey} />

{#if adding}
  <p class="adding" role="status">{t('Файл добавляется…')}</p>
{/if}
{#if ask}
  <div class="ask" role="alert">
    <p>{askText(ask.what)}</p>
    <div class="row">
      <button class="main" onclick={() => attach(ask!.source, true)}>{ask.what.big ? t('Залить') : t('Всё равно добавить')}</button>
      <button onclick={() => (ask = null)}>{t('Не добавлять')}</button>
    </div>
  </div>
{/if}
{#if dropping}<div class="drop">{t('Отпустите, и файл появится в заметке')}</div>{/if}
{#if shown}
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <div class="full" role="dialog" aria-label={shown.name} tabindex="-1" onclick={closePicture}>
    <img src={shown.src} alt={shown.name} draggable="false" />
  </div>
{/if}
{#if menu}
  <div class="back" role="presentation" onmousedown={closeMenu} oncontextmenu={(e) => (e.preventDefault(), closeMenu())}></div>
  <div class="menu" role="menu" bind:this={menuEl} style:left="{menu.x}px" style:top="{menu.y}px">
    <button role="menuitem" onclick={() => choose(open)}>{t('Открыть')}<kbd>↵</kbd></button>
    <button role="menuitem" onclick={() => choose(copy)}>{t('Скопировать')}<kbd>{isMac ? '⌘C' : 'Ctrl C'}</kbd></button>
    <button role="menuitem" onclick={() => choose(saveAs)}>{t('Сохранить как…')}</button>
    <button role="menuitem" onclick={() => choose((f) => api.noteFileReveal(f.blob).catch(fail))}>{t('Показать в папке')}</button>
    <hr />
    <button role="menuitem" class="danger" onclick={() => choose(dropFile)}>{t('Убрать из заметки')}<kbd>{isMac ? '⌫' : 'Del'}</kbd></button>
  </div>
{/if}

<style>
  .adding {
    margin: 0;
    font-size: var(--text-s);
    color: var(--c-muted);
  }
  .ask {
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--c-border);
    border-radius: var(--radius-m);
  }
  .ask p {
    margin: 0 0 var(--space-2);
    overflow-wrap: anywhere;
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }
  .row button {
    padding: 6px 12px;
    border: 1px solid var(--c-border);
    border-radius: var(--radius-m);
    background: transparent;
    white-space: nowrap;
    cursor: pointer;
  }
  .row button:hover {
    background: var(--c-hover);
  }
  .row .main {
    background: var(--c-accent);
    border-color: var(--c-accent);
    color: var(--c-on-accent);
  }
  .drop {
    position: fixed;
    inset: 8px;
    z-index: 9;
    display: grid;
    place-items: center;
    padding: var(--space-4);
    border: 1px solid var(--c-accent);
    border-radius: var(--radius-m);
    background: color-mix(in srgb, var(--c-surface) 92%, transparent);
    text-align: center;
    pointer-events: none;
  }
  .full {
    position: fixed;
    inset: 0;
    z-index: 12;
    display: grid;
    place-items: center;
    padding: var(--space-3);
    background: var(--c-bg);
    cursor: zoom-out;
  }
  .full img {
    max-width: 100%;
    max-height: calc(100vh - 2 * var(--space-3));
    object-fit: contain;
  }
  .back {
    position: fixed;
    inset: 0;
    z-index: 10;
  }
  .menu {
    position: fixed;
    z-index: 11;
    min-width: 190px;
    padding: 4px;
    display: flex;
    flex-direction: column;
    background: var(--c-surface);
    border: 1px solid var(--c-border);
    border-radius: var(--radius-m);
    box-shadow: 0 8px 24px rgb(0 0 0 / 0.28);
  }
  .menu button {
    display: flex;
    justify-content: space-between;
    gap: var(--space-4);
    padding: 6px 10px;
    border: 0;
    border-radius: var(--radius-s);
    background: none;
    color: var(--c-text);
    font: inherit;
    text-align: left;
    cursor: default;
  }
  .menu button:hover,
  .menu button:focus-visible {
    background: var(--c-hover);
    outline: none;
  }
  .menu .danger {
    color: var(--c-danger);
  }
  .menu kbd {
    font: 400 var(--text-xs) / 1.6 var(--font-mono);
    color: var(--c-muted);
  }
  .menu hr {
    width: auto;
    margin: 4px 2px;
    border: 0;
    border-top: 1px solid var(--c-border);
  }
</style>
