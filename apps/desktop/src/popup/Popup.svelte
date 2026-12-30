<script lang="ts">
  import { deviceName, isMac, keys } from '../lib/platform'
  import { onMount, tick } from 'svelte'
  import { listen } from '@tauri-apps/api/event'
  import { api, type Entry, type FileInfo, type Folder, type KindFilter, type NoteRow, type Opened, type PinnedDelete, type Settings, type Transfer } from '../lib/api'
  import { canNote, deleteChoices, noteChanged, removeAction } from '../lib/pins'
  import NoteEdit from '../lib/NoteEdit.svelte'
  import { applyTheme } from '../lib/theme'
  import { ago, bytesLabel, filesMeta, isUrl, looksLikeCode, richDoc, sizeLabel } from '../lib/format'
  import { canDownload, canDrop, entriesByBlob, entryProgress, fetchLabel, isGone, isHere, onlyThere, progressLabel, type TransferMap } from '../lib/transfer'
  import { getCurrentWindow } from '@tauri-apps/api/window'
  import EntryRow from '../lib/EntryRow.svelte'
  import { anchored, anchoredById, disjoint, HeightCache, keptInDom, offsets, reloadCount, rowAt, rowsLeft, scrollFor, selectedAfter, visibleRange, type Range, type RowShape } from '../lib/vlist'
  import AppTag from '../lib/AppTag.svelte'
  import AiTag from '../lib/AiTag.svelte'
  import { t } from '../lib/i18n'
  import { debounce } from '../lib/debounce'
  import { inFlight } from '../lib/inflight'
  import LinkCard from './LinkCard.svelte'
  import FilePreview from './FilePreview.svelte'
  import { openUrl, revealItemInDir } from '@tauri-apps/plugin-opener'
  import NoteEditor from '../notes/NoteEditor.svelte'
  import { picking } from '../notes/FileLayer.svelte'
  import { askText, type AttachAsk } from '../notes/files'
  import NoteRows from '../notes/NoteRows.svelte'
  import FolderStrip from '../notes/FolderStrip.svelte'
  import type { Note } from '../notes/sync'
  import { plain } from '../notes/md'

  let query = $state('')
  let tab = $state<'all' | 'pinned' | 'notes'>('all')
  // Фильтр по типу: 'all' — без фильтра. Повторный клик по выбранному снимает его.
  let kind = $state<KindFilter>('all')
  const kinds: { id: Exclude<KindFilter, 'all'>; title: string; icon: string }[] = [
    { id: 'text', title: t('Текст'), icon: 'M5 7h14M5 12h14M5 17h9' },
    { id: 'link', title: t('Ссылки'), icon: 'M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1' },
    { id: 'image', title: t('Картинки'), icon: 'M4 5h16v14H4zM4 16l5-5 4 4 2-2 5 5' },
    { id: 'files', title: t('Файлы'), icon: 'M7 3h7l5 5v11a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2zM14 3v5h5' },
  ]
  function setKind(k: KindFilter) {
    kind = kind === k ? 'all' : k
    reload()
  }
  /** Alt+← / Alt+→: следующий фильтр по кругу, включая «все». */
  function cycleKind(d: number) {
    const order: KindFilter[] = ['all', ...kinds.map((k) => k.id)]
    kind = order[(order.indexOf(kind) + d + order.length) % order.length]
    reload()
  }
  // Записи не меняются по месту, только заменяются целиком: без глубокого
  // прокси Svelte на каждую из тысяч подгруженных.
  let items = $state.raw<Entry[]>([])
  let sel = $state(0)
  let preview = $state<{ entry: Entry; side: 'left' | 'right' } | null>(null)
  // Текст в предпросмотре можно поправить перед вставкой.
  let draft = $state('')
  let editor: HTMLTextAreaElement | undefined = $state()
  // Форматированный текст в предпросмотре: как выглядит (true) или сам текст для правки.
  let richView = $state(true)
  const edited = $derived(preview !== null && draft !== preview.entry.text)
  let error = $state('')
  // macOS: нет разрешения «Универсальный доступ», вставить сам не могу.
  let needAccess = $state(false)
  // Wayland: окно не вставляет само, а только кладёт в буфер.
  let canX11Paste = $state(true)
  let portalPaste = $state(false)
  /** «Вставлять без форматирования»: Enter вставляет только текст, Shift+Enter — с форматированием. */
  let alwaysPlain = $state(false)
  const canPaste = $derived(canX11Paste || portalPaste)
  let input: HTMLInputElement | undefined = $state()
  // Прокручиваемая обёртка списка и сам список внутри неё.
  let listEl: HTMLDivElement | undefined = $state()
  let rowsEl: HTMLUListElement | undefined = $state()

  const current = $derived(items[sel])

  // Передачи файлов по blob: начальное состояние из transfers(), дальше события.
  let transfers = $state<TransferMap>({})
  // Запись, файлы которой сейчас качаются перед вставкой или по кнопке «Скачать».
  let fetching = $state<string | null>(null)
  let pasting = $state(false)
  // Сколько раз окно показывали. Скачивание перед вставкой может идти долго:
  // если за это время окно открыли заново, начатая вставка уже не нужна.
  let shown = 0
  // Текущая ошибка — от неудачного load(): её снимает следующий удачный.
  let loadFailed = false

  /** Имя устройства, откуда пришла запись. */
  function deviceOf(e: Entry): string {
    return e.local ? t('Это устройство') : deviceName(e.device_name) || t('Другое устройство')
  }

  /**
   * «Показать в папке»: файл выделяется в своей папке, а папка открывается
   * сама: у скачанной папки родитель — служебный кэш, смотреть там нечего.
   */
  function showInFolder(f: FileInfo) {
    const p = f.local_path
    if (!p) return
    const done = f.is_dir ? api.folderOpen(p) : revealItemInDir(p)
    done.catch((e) => (error = String(e)))
  }

  /** Есть файлы с другого устройства, которые надо сначала скачать. */
  function needsDownload(e: Entry | undefined): boolean {
    return !!e && e.kind === 'files' && e.files.some(canDownload)
  }

  /** Скачать файлы записи. true — всё скачалось. */
  async function download(entry: Entry): Promise<boolean> {
    if (fetching) return false
    const session = shown
    fetching = entry.id
    error = ''
    let failure = ''
    try {
      await api.filesDownload(entry.id)
    } catch (e) {
      failure = String(e)
    }
    // Окно открыли заново — там уже своё состояние, его не трогаем.
    if (session !== shown) return false
    fetching = null
    // Пути в кэше появились — обновить строку и предпросмотр. Ошибку ставим
    // после: обновление списка её не стирает, но и не должно её опередить.
    await load()
    await refreshPreview()
    if (failure && session === shown) error = failure
    return !failure
  }

  /** Окно на экране и в фокусе: пользователь всё ещё ждёт вставку. */
  async function stillShown(): Promise<boolean> {
    try {
      const w = getCurrentWindow()
      return (await w.isVisible()) && (await w.isFocused())
    } catch {
      // Не узнали — решит Rust, он проверяет то же самое перед Ctrl+V.
      return true
    }
  }

  async function refreshPreview() {
    if (!preview) return
    const id = preview.entry.id
    try {
      const entry = await api.get(id)
      if (preview?.entry.id === id) preview = { ...preview, entry }
    } catch {
      // Запись успели удалить — предпросмотр закроет следующий load.
    }
  }

  // Законченные передачи убираются из карты через несколько секунд, иначе она
  // растёт с каждым переданным файлом. Неудачные живут дольше: ошибку в строке
  // должны успеть увидеть.
  const DONE_KEEP_MS = 5_000
  const FAILED_KEEP_MS = 30_000
  const dropTimers = new Map<string, ReturnType<typeof setTimeout>>()

  /** Новое состояние передачи: законченную запланировать к удалению из карты. */
  function scheduleDrop(t: Transfer) {
    clearTimeout(dropTimers.get(t.blob))
    dropTimers.delete(t.blob)
    if (t.state === 'active') return
    dropTimers.set(t.blob, setTimeout(() => dropTransfer(t.blob), t.state === 'done' ? DONE_KEEP_MS : FAILED_KEEP_MS))
  }

  function onTransfer(t: Transfer) {
    transfers[t.blob] = t
    scheduleDrop(t)
    // Скачивание по кнопке ждёт download(); здесь — чужие скачивания, например
    // начатые из другого окна, чтобы предпросмотр не остался на карточке.
    if (t.direction === 'down' && t.state === 'done' && !fetching) {
      historyChanged()
      if (visible) refreshPreview()
    }
  }

  // Файлы записей на виду (список и предпросмотр) по blob — для dropTransfer.
  // Считается при первом чтении после смены списка, а не на каждую передачу.
  const blobEntries = $derived(
    entriesByBlob((preview ? [...items, preview.entry] : items).filter((e) => e.files.length > 0).map((e) => e.files.map((f) => f.blob))),
  )

  /** Убрать законченную передачу из карты. */
  function dropTransfer(blob: string) {
    dropTimers.delete(blob)
    const x = transfers[blob]
    if (!x || x.state === 'active') return
    // Другой файл той же записи ещё идёт: без готового прогресс записи поедет
    // назад. Ждём ещё, до конца всей записи.
    if (!canDrop(blob, transfers, blobEntries.get(blob) ?? [])) {
      dropTimers.set(blob, setTimeout(() => dropTransfer(blob), DONE_KEEP_MS))
      return
    }
    // Пометку «↑ на сервере» строка берёт из события передачи, пока оно есть,
    // а потом из поля uploaded (журнал загрузок). У строк, прочитанных до
    // конца загрузки, поле ещё старое: выставляем его сами, иначе пометка
    // пропадёт до следующего чтения списка.
    if (x.direction === 'up' && x.state === 'done') {
      const has = (e: Entry) => e.files.some((f) => f.blob === blob && !f.uploaded)
      const mark = (e: Entry): Entry => ({ ...e, files: e.files.map((f) => (f.blob === blob ? { ...f, uploaded: true } : f)) })
      if (items.some(has)) items = items.map((e) => (has(e) ? mark(e) : e))
      if (preview && has(preview.entry)) preview = { ...preview, entry: mark(preview.entry) }
    }
    delete transfers[blob]
  }

  // Лента: записи подгружаются страницами по мере прокрутки. Следующая
  // страница запрашивается заранее, когда до конца остаётся AHEAD записей.
  const PAGE = 200
  const AHEAD = 50
  // Больше этого история за один запрос не отдаёт (commands.rs).
  const MAX_CALL = 1000
  // Записей дальше нет: история кончилась.
  let exhausted = $state(false)
  let loadingMore = false
  // Номер списка: смена запроса, вкладки или фильтра его меняет, и ответы
  // на старые запросы отбрасываются.
  let gen = 0
  // Для какого `gen` список уже показан. Первый ответ нового запроса выбирает
  // верхнюю строку, а не ту, что стояла в прошлом списке.
  let shownGen = -1
  // Запрос, по которому построен текущий список. Строка поиска (query) уходит
  // вперёд на паузу перед запросом; до неё перечитывание по событию и
  // подгрузка следующей страницы должны читать тот же список, что на экране.
  // Меняется вместе с gen: в reload() и при показе окна.
  let applied = ''

  /** `count` записей подряд начиная с `offset` (несколькими запросами, если много). */
  async function fetchRange(offset: number, count: number): Promise<Entry[]> {
    const out: Entry[] = []
    while (out.length < count) {
      const n = Math.min(MAX_CALL, count - out.length)
      const page = await api.list(applied, tab === 'pinned', kind, n, offset + out.length)
      out.push(...page)
      if (page.length < n) break
    }
    return out
  }

  // Окно на экране. Пока оно спрятано, изменения истории список не
  // перечитывают: показ (popup://opened) всё равно перечитает первую страницу.
  let visible = false
  // Перечитывание по событию уже идёт: событие, пришедшее за это время, ждёт его конца.
  let refreshing = false
  let refreshAgain = false

  // Чужую ошибку (скачивания, вставки) load() не стирает: её сбрасывают явные
  // действия — новый запрос, смена вкладки, новое открытие окна, новая вставка.
  // Перечитывает записи до видимого конца с запасом: новая запись не сбрасывает
  // ленту и место прокрутки, а подгруженное ниже не читается заново.
  async function load(want = neededCount()) {
    const g = gen
    try {
      const list = await fetchRange(0, want)
      if (g !== gen) return
      const before = offs
      const idsBefore = items.map((e) => e.id)
      items = list
      exhausted = list.length < want
      // Сверху пришла запись, пока список прокручен вниз: видимое не уезжает.
      const top = listEl?.scrollTop ?? 0
      const y = anchoredById(before, idsBefore, offs, items.map((e) => e.id), top)
      if (y !== top) tick().then(() => setScroll(y))
      const from = shownGen === g ? idsBefore : []
      shownGen = g
      sel = selectedAfter(from, items.map((e) => e.id), sel)
      if (loadFailed) {
        loadFailed = false
        error = ''
      }
    } catch (e) {
      error = String(e)
      loadFailed = true
    }
  }

  /** Сколько записей перечитывать, чтобы не сдвинуть видимое и выбранное. */
  function neededCount(): number {
    return reloadCount(items.length, Math.max(range.end, sel + 1), PAGE, AHEAD)
  }

  /** История изменилась: перечитать список, если окно на экране. */
  function historyChanged() {
    if (!visible || tab === 'notes') return
    if (refreshing) {
      refreshAgain = true
      return
    }
    refreshing = true
    load().finally(() => {
      refreshing = false
      if (refreshAgain) {
        refreshAgain = false
        historyChanged()
      }
    })
  }

  /** Следующая страница ленты, если она есть и ещё не грузится. */
  async function loadMore() {
    // Пока новый список (другой запрос, вкладка или фильтр) не пришёл, на экране
    // старый: смещение по его длине дало бы дыру в новой ленте.
    if (exhausted || loadingMore || listing.busy || !items.length) return
    loadingMore = true
    const g = gen
    try {
      const page = await fetchRange(items.length, PAGE)
      if (g !== gen) return
      // Пока шёл запрос, сверху могли прийти новые записи и сдвинуть
      // страницу: уже показанные не дублируем.
      const seen = new Set(items.map((e) => e.id))
      items = [...items, ...page.filter((e) => !seen.has(e.id))]
      exhausted = page.length < PAGE
    } catch (e) {
      error = String(e)
    } finally {
      loadingMore = false
    }
  }

  /** Подгрузить, если до конца ленты осталось меньше AHEAD записей. */
  function maybeMore() {
    if (exhausted || !items.length) return
    const last = rowAt(offs, scrollTop + (listEl?.clientHeight ?? 0))
    if (rowsLeft(items.length, sel, last) < AHEAD) loadMore()
  }

  /** Явная смена списка: новый запрос или вкладка. Старая ошибка уже ни к чему. */
  function reload(): Promise<void> {
    search.cancel()
    if (tab === 'notes') return loadNotes()
    gen++
    applied = query
    sel = 0
    error = ''
    loadFailed = false
    exhausted = false
    const done = listing.track(load(PAGE))
    setScroll(0)
    return done
  }

  // Поиск — через SEARCH_MS после последней нажатой клавиши: редкое слово ищется
  // полным проходом по истории, и запрос на каждую букву только нагружает базу.
  // Ответы на старые запросы и так отбрасываются по gen.
  const SEARCH_MS = 150
  const search = debounce(reload, SEARCH_MS)
  // Новый список (запрос, вкладка, фильтр, показ окна) ещё читается.
  const listing = inFlight()

  /**
   * Запрос набран, но ещё не отправлен, или новый список ещё читается:
   * отправить и дождаться его. Само чтение редкого слова может идти дольше
   * паузы перед запросом.
   */
  async function flushSearch() {
    if (search.pending) reload()
    await listing.settled()
  }

  /**
   * Клавиша работает со списком (выбор, вставка, удаление, меню): если поиск
   * ещё ждёт паузы, она должна сработать по новому списку, а не по старому.
   */
  function listKey(e: KeyboardEvent): boolean {
    const mod = e.ctrlKey || e.metaKey
    return (
      e.key === 'ArrowDown' ||
      e.key === 'ArrowUp' ||
      e.key === 'Enter' ||
      e.key === 'ContextMenu' ||
      (e.shiftKey && e.key === 'F10') ||
      (e.key === 'Delete' && (e.shiftKey || query === '')) ||
      (e.key === ' ' && query === '') ||
      (mod && /^(KeyE|KeyP|KeyR|Digit[1-9])$/.test(e.code)) ||
      (isMac && e.metaKey && e.key === 'Backspace')
    )
  }

  // Виртуальная прокрутка: в DOM только видимые строки и OVERSCAN строк
  // сверху и снизу, сколько бы записей ни было подгружено. Место остальных
  // занимают поля списка сверху и снизу. Высоты отрисованных строк меряет
  // ResizeObserver, незамеренные оцениваются (lib/vlist.ts).
  const OVERSCAN = 10
  // Пока окно ещё не измерено.
  const FALLBACK_VIEW = 600
  const heights = new HeightCache()
  // Меняется при каждом новом замере: по нему пересчитываются отступы строк.
  let hver = $state(0)
  let scrollTop = $state(0)
  let viewH = $state(0)

  function shapeOf(e: Entry): RowShape {
    return e.thumb || e.kind === 'image' ? 'thumb' : 'row'
  }

  const offs = $derived.by(() => {
    void hver
    const list = items
    return offsets(list.length, (i) => heights.get(list[i].id, shapeOf(list[i])))
  })
  // Тот же отрезок — тот же объект, чтобы прокрутка внутри него не перерисовывала строки.
  let lastRange: Range = { start: 0, end: 0 }
  const range = $derived.by(() => {
    const r = visibleRange(offs, scrollTop, viewH || FALLBACK_VIEW, OVERSCAN)
    if (r.start === lastRange.start && r.end === lastRange.end) return lastRange
    return (lastRange = r)
  })
  const rows = $derived(items.slice(range.start, range.end))

  function setScroll(y: number) {
    if (listEl) {
      listEl.scrollTop = y
      scrollTop = listEl.scrollTop
    } else {
      scrollTop = 0
    }
  }

  function onScroll() {
    const prev = lastRange
    if (listEl) scrollTop = listEl.scrollTop
    // Прыжок (перетащили ползунок, щёлкнули по полосе прокрутки): отрисованы только новые строки,
    // прежних в DOM не осталось.
    if (disjoint(prev, range)) markJump(false)
    maybeMore()
  }

  // Положение только что выставлено по настоящим строкам в DOM (прыжок к
  // выбранной строке или к далёкому месту): поправку высот считаем по полю
  // сверху (keptInDom), а не по оценкам строк над верхом окна (anchored).
  // Флаг живёт два кадра: ResizeObserver сообщает о новых строках в том же
  // кадре, где они разложены.
  let jumped = false
  // Выбранную строку после поправки снова показать целиком.
  let revealSel = false
  let jumpFrame = 0

  function markJump(reveal: boolean) {
    jumped = true
    if (reveal) revealSel = true
    if (typeof requestAnimationFrame === 'undefined') return
    cancelAnimationFrame(jumpFrame)
    jumpFrame = requestAnimationFrame(() => {
      jumpFrame = requestAnimationFrame(() => {
        jumped = false
        revealSel = false
      })
    })
  }

  function revealSelected() {
    listEl?.querySelector<HTMLElement>(`[data-i="${sel}"]`)?.scrollIntoView({ block: 'nearest' })
  }

  // Другой список (пустой ↔ непустой): новый элемент прокрутки начинает с
  // нуля, прокрутка от старого не годится, иначе строки нарисуются за полем
  // сверху, а на виду будет пусто.
  $effect(() => {
    scrollTop = listEl ? listEl.scrollTop : 0
  })

  const observed = new Set<Element>()
  const resizes = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(onResize)

  /** Новые высоты строк: запомнить и удержать видимое на месте. */
  function onResize(entries: ResizeObserverEntry[]) {
    const list = items
    let changed = false
    // Строки стали другой ширины — замеры под старую ширину забываются. Новые
    // высоты всех отрисованных строк приходят здесь же: смена ширины — тоже
    // смена размера, ResizeObserver о ней сообщает.
    if (rowsEl && heights.setWidth(rowsEl.clientWidth)) changed = true
    for (const en of entries) {
      const el = en.target as HTMLElement
      if (!el.isConnected) continue
      const e = list[Number(el.dataset.i)]
      const h = en.borderBoxSize?.[0]?.blockSize ?? el.getBoundingClientRect().height
      // Нулевая высота — окно спрятано или строка ещё не разложена: это не замер.
      if (!e || !(h > 0)) continue
      if (Math.abs(heights.set(e.id, shapeOf(e), h)) > 0.01) changed = true
    }
    if (!changed) return
    // Строки выше окна поменяли высоту (или их оценку): та строка, что была
    // вверху окна, должна там и остаться. Встроенную привязку прокрутки
    // браузера (overflow-anchor) не берём: в WebKit её нет.
    const before = offs
    const top = listEl?.scrollTop ?? 0
    const first = Number((rowsEl?.firstElementChild as HTMLElement | null)?.dataset.i ?? 0)
    hver++
    const y = jumped ? keptInDom(before, offs, first, top) : anchored(before, offs, top)
    const reveal = revealSel
    if (y === top && !reveal) return
    tick().then(() => {
      if (y !== top) setScroll(y)
      if (reveal) revealSelected()
    })
  }

  // Следить за размером строк, которые сейчас в DOM; ушедшие отпускать.
  $effect(() => {
    void rows
    if (!resizes) return
    for (const el of observed) {
      if (el.isConnected) continue
      resizes.unobserve(el)
      observed.delete(el)
    }
    if (!rowsEl) return
    for (const el of rowsEl.children) {
      if (observed.has(el)) continue
      resizes.observe(el)
      observed.add(el)
    }
  })

  async function scrollToSel() {
    // Выбранной строки может не быть в DOM: сначала прокрутка по расчёту,
    // потом, когда строка отрисована, точно по ней.
    const prev = lastRange
    if (listEl) setScroll(scrollFor(offs, sel, listEl.scrollTop, listEl.clientHeight))
    await tick()
    revealSelected()
    // Прыжок (по кругу с первой записи на последнюю): в DOM только новые
    // строки, их сейчас замерят, и поле сверху сдвинется. Поправка — по полю
    // сверху, а строку надо будет показать снова (onResize). Обычный шаг
    // стрелкой оставляет в DOM прежние строки, ему подходит привязка к строке
    // вверху окна (anchored): с keptInDom незамеренная строка над окном сдвигала
    // бы всё видимое на разницу с оценкой.
    if (disjoint(prev, range)) markJump(true)
  }

  function move(d: number) {
    if (!items.length) return
    // Вниз с последней записи: по кругу наверх, только если история кончилась,
    // иначе ждём следующую страницу на последней строке.
    if (d > 0 && sel + d >= items.length && !exhausted) sel = items.length - 1
    else sel = (sel + d + items.length) % items.length
    scrollToSel()
    maybeMore()
    if (preview) openPreview()
  }

  // ── Вкладка «Заметки» ──
  // Справа всегда открыт редактор: выбранной заметки или новой.
  let notes = $state.raw<NoteRow[]>([])
  let moreNotes = $state(false)
  let folders = $state.raw<Folder[]>([])
  /** Открытая папка: null — все заметки, '' — без папки. */
  let folder = $state<string | null>(null)
  const named = $derived(folders.filter((f) => f.name))
  let open = $state.raw<{ key: number; id: string | null; note: Note | null; focus: boolean; folder: string } | null>(null)
  let noteSide = $state<'left' | 'right'>('right')
  let noteEditor: ReturnType<typeof NoteEditor> | undefined = $state()
  /** Какая заметка была открыта в прошлый раз: к ней вкладка и вернётся. */
  let lastNote: string | null = null
  let noteKey = 0
  let notesGen = 0

  async function loadNotes() {
    const g = ++notesGen
    try {
      const res = await api.notesList(query, folder)
      if (g !== notesGen || tab !== 'notes') return
      folders = res.folders
      // Открытую папку переименовали или убрали, может быть на другом устройстве.
      if (folder && !folders.some((f) => f.name === folder)) {
        folder = null
        return loadNotes()
      }
      notes = res.rows
      moreNotes = res.more
      if (loadFailed) error = ''
      loadFailed = false
      // Новую, ещё пустую заметку перечитывание списка не закрывает.
      if (open && (open.id === null || query === '' || notes.some((n) => n.id === open!.id))) return
      const next = notes.find((n) => n.id === lastNote) ?? notes[0]
      if (next) await openNote(next.id)
      else newNote(false)
    } catch (e) {
      error = String(e)
      loadFailed = true
    }
  }

  async function openNote(id: string, focus = false) {
    if (open?.id === id) {
      if (focus) noteEditor?.focus()
      return
    }
    const key = ++noteKey
    lastNote = id
    try {
      const note = await api.noteGet(id)
      // Пока читалась, выбрали другую или ушли с вкладки.
      if (key !== noteKey || tab !== 'notes') return
      if (note) open = { key, id, note, focus, folder: '' }
      else noteGone()
    } catch (e) {
      error = String(e)
    }
  }

  function newNote(focus = true) {
    open = { key: ++noteKey, id: null, note: null, focus, folder: folder ?? '' }
  }

  function setFolder(name: string | null) {
    folder = name
    // Справа остаётся открытая заметка, если она есть и в этой папке.
    open = null
    noteKey++
    void loadNotes()
    input?.focus()
  }

  function cycleFolder(d: number) {
    if (!named.length) return
    const loose = folders.some((f) => !f.name && f.count)
    const order = [null, ...named.map((f) => f.name), ...(loose || folder === '' ? [''] : [])]
    setFolder(order[(order.indexOf(folder) + d + order.length) % order.length])
  }

  async function moveToFolder(id: string, name: string) {
    closeMenu()
    try {
      await api.noteSetFolder(id, name)
      // Из открытой папки заметка ушла: справа следующая.
      if (folder !== null && folder !== name && open?.id === id) setFolder(folder)
    } catch (e) {
      error = String(e)
    }
  }

  /** Имя введено: новая папка (сразу с заметкой, если меню от неё) или другое имя. */
  async function nameFolder(e: SubmitEvent) {
    e.preventDefault()
    if (!menu || !folderText.trim()) return
    const { note, folder: from } = menu
    const name = folderText
    closeMenu()
    try {
      if (from) {
        await api.noteFolderRename(from, name)
        if (folder === from) setFolder(name.trim().replace(/\s+/g, ' '))
      } else {
        const made = await api.noteFolderCreate(name)
        if (note) await moveToFolder(note, made)
        else setFolder(made)
      }
    } catch (err) {
      error = String(err)
    }
  }
  let folderText = $state('')

  function askFolderName(from?: string) {
    if (!menu) return
    folderText = from ?? ''
    showMenu({ ...menu, folder: from, kind: 'folder-name' }, true)
  }

  async function removeFolder(name: string) {
    closeMenu()
    try {
      await api.noteFolderRename(name, null)
    } catch (e) {
      error = String(e)
    }
  }

  function noteMenu(id: string | null | undefined, kind: 'note-actions' | 'note-folder', at = rowAnchor(id)) {
    if (id) showMenu({ entry: null, note: id, x: at.x, y: at.y, kind }, true, at.top)
  }

  /** Под строкой заметки в списке. */
  function rowAnchor(id: string | null | undefined): Anchor {
    const r = document.querySelector(`[data-id="${id}"]`)?.getBoundingClientRect()
    return { x: r ? r.left + 24 : 24, y: r ? r.bottom - 6 : 60 }
  }

  /** Заметку удалили здесь или на другом устройстве. */
  function noteGone() {
    open = null
    noteKey++
    void loadNotes()
  }

  /** Перейти на вкладку. Заметкам нужно окно с правой частью, остальным нет. */
  async function goTab(to: typeof tab, focusNew = false) {
    if (to === tab) return
    const from = tab
    tab = to
    noting = null
    error = ''
    if (to === 'notes') {
      preview = null
      kind = 'all'
      // Набранный поиск к заметкам не относится, и наоборот.
      query = ''
      if (focusNew) newNote()
      noteSide = await api.preview(true)
    } else if (from === 'notes') {
      open = null
      noteKey++
      query = ''
      await api.preview(false)
    }
    await reload()
    if (!focusNew) input?.focus()
  }

  function moveNote(d: number) {
    if (!notes.length) return
    const i = notes.findIndex((n) => n.id === open?.id)
    openNote(notes[i < 0 ? 0 : (i + d + notes.length) % notes.length].id)
  }

  /** «Вставить» у вставки в заметке: в прежнее окно. */
  async function pasteClip(text: string) {
    await noteEditor?.flush()
    try {
      await api.pasteText(text)
    } catch (e) {
      error = String(e)
    }
  }

  async function detach() {
    await noteEditor?.flush()
    if (!open?.id) return
    try {
      await api.noteDetach(open.id)
    } catch (e) {
      error = String(e)
    }
  }

  function askNoteRemove(id: string | null | undefined, at?: Anchor) {
    if (!id) return
    at ??= rowAnchor(id)
    showMenu({ entry: null, note: id, x: at.x, y: at.y, kind: 'note-delete' }, true, at.top)
  }

  async function removeNote(id: string) {
    closeMenu()
    try {
      // Редактор закроется и попробует дописать правку: удаление после неё.
      if (open?.id === id) await noteEditor?.flush()
      await api.noteDelete(id)
      if (open?.id === id) noteGone()
    } catch (e) {
      error = String(e)
    }
    input?.focus()
  }

  /** «В заметку»: новая или одна из последних, выбор на месте меню. */
  async function pickNote() {
    if (!menu?.entry) return
    const { entry, x, y } = menu
    try {
      recent = (await api.notesList('')).rows.slice(0, 5)
    } catch (e) {
      error = String(e)
      return closeMenu()
    }
    showMenu({ entry, note: null, x, y, kind: 'note' }, true)
  }
  let recent = $state.raw<NoteRow[]>([])

  async function addToNote(entry: Entry, note: string | null, confirmed = false) {
    const at = menu ?? { x: 24, y: 60 }
    closeMenu()
    try {
      const ask = await api.noteAddEntry(note, entry.id, confirmed)
      if (!ask) say(t('Добавлено в заметку'))
      else showMenu({ entry, note, ask, x: at.x, y: at.y, kind: 'note-ask' }, true)
    } catch (e) {
      error = String(e)
    }
  }

  /** Короткое сообщение вместо подсказок внизу. */
  let info = $state('')
  let infoTimer: ReturnType<typeof setTimeout> | undefined
  function say(text: string) {
    info = text
    clearTimeout(infoTimer)
    infoTimer = setTimeout(() => (info = ''), 2500)
  }

  function notesKey(e: KeyboardEvent) {
    // В редакторе клавиши его: Esc возвращает в поиск (NoteEditor).
    if ((e.target as HTMLElement | null)?.closest?.('.preview-pane')) return
    if (e.altKey && (e.key === 'ArrowLeft' || e.key === 'ArrowRight')) cycleFolder(e.key === 'ArrowRight' ? 1 : -1)
    else if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10')) noteMenu(open?.id, 'note-actions')
    else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') moveNote(e.key === 'ArrowDown' ? 1 : -1)
    else if (e.key === 'Enter') noteEditor?.focus()
    else if (e.key === 'Escape') void api.hidePopup()
    else if (e.key === 'Tab') void goTab(e.shiftKey ? 'pinned' : 'all')
    else if ((e.key === 'Delete' && (e.shiftKey || query === '')) || (isMac && e.metaKey && e.key === 'Backspace'))
      askNoteRemove(open?.id)
    else return
    e.preventDefault()
  }

  // Какие файлы записи вставлять: null — все. Сбрасывается при открытии предпросмотра.
  let picked = $state<number[] | null>(null)

  function togglePick(i: number, total: number) {
    const cur = picked ?? Array.from({ length: total }, (_, k) => k)
    const next = cur.includes(i) ? cur.filter((k) => k !== i) : [...cur, i].sort((a, b) => a - b)
    picked = next.length === total ? null : next
  }

  /** Вставить только отмеченные файлы записи. */
  function pastePicked(entry: Entry) {
    if (picked && picked.length === 0) return
    paste(entry, undefined, undefined, picked ?? undefined)
  }

  async function paste(entry: Entry | undefined, intoActive?: boolean, plain?: boolean, only?: number[]) {
    if (!entry || pasting) return
    // Файлы с другого устройства сначала скачиваются: окно остаётся открытым и
    // показывает прогресс. popup_paste скачал бы и сам, но тогда до конца
    // загрузки не видно, что происходит, а ошибка приходит уже после закрытия.
    // Часть файлов Rust скачает сам: заранее качать все незачем.
    if (!only && needsDownload(entry)) {
      // shortcut: одно скачивание за раз, второе не встаёт в очередь; переделать, если будут жалобы.
      if (fetching) {
        error = fetching === entry.id ? t('Файлы ещё скачиваются') : t('Сначала дождитесь, пока скачаются файлы другой записи')
        return
      }
      const session = shown
      pasting = true
      const ok = await download(entry)
      // Пока качалось, окно открыли заново (там уже сброшено своё состояние)
      // или спрятали: Ctrl+V ушёл бы туда, где пользователь уже работает.
      // Файлы остаются в кэше, вставить можно ещё раз.
      if (session !== shown) return
      pasting = false
      if (!ok || !(await stillShown()) || session !== shown) return
    } else {
      error = ''
    }
    // Если это элемент из предпросмотра и его поправили — вставляем изменённый текст.
    const text = preview && preview.entry.id === entry.id && edited ? draft : null
    await closePreview()
    try {
      if (text !== null) await api.pasteText(text, intoActive)
      else await api.paste(entry.id, intoActive, plain, only)
    } catch (e) {
      error = String(e)
    }
  }

  async function saveDraft() {
    if (!preview || !edited) return
    try {
      await api.update(preview.entry.id, draft)
      preview = { ...preview, entry: await api.get(preview.entry.id) }
      await load()
    } catch (e) {
      error = String(e)
    }
  }

  async function openPreview() {
    if (!current) return
    const entry = await api.get(current.id)
    const side = preview ? preview.side : await api.preview(true)
    if (preview?.entry.id !== entry.id) picked = null
    if (noting?.where === 'preview' && noting.id !== entry.id) noting = null
    preview = { entry, side }
    draft = entry.text
    richView = true
  }

  async function closePreview() {
    if (!preview) return
    preview = null
    if (noting?.where === 'preview') noting = null
    await api.preview(false)
  }

  /** Картинка или файл-картинка — их можно открыть в редакторе. */
  function editable(e: Entry | undefined): boolean {
    return !!e && (e.kind === 'image' || (e.kind === 'files' && e.width > 0))
  }

  /** Открыть картинку в редакторе: стрелки, текст, размытие. */
  async function edit(entry: Entry | undefined) {
    if (!entry || !editable(entry)) return
    await closePreview()
    try {
      await api.editImage(entry.id)
    } catch (e) {
      error = String(e)
    }
  }

  /**
   * Ctrl+P, пункт меню и кнопки предпросмотра. Закреп заливает файлы записи в
   * хранилище группы независимо от порога «сразу заливать»: если их больше
   * порога, сначала спросить (меню 'pin' с размером).
   */
  async function togglePin(entry: Entry | undefined, at?: Anchor) {
    if (!entry) return
    if (!entry.pinned && entry.kind === 'files') {
      let size = 0
      try {
        size = await api.pinSize(entry.id)
      } catch (e) {
        error = String(e)
        return
      }
      if (size > 0) return askPin(entry, size, at)
    }
    await api.pin(entry.id, !entry.pinned)
    await load()
  }

  /** Сколько байт уйдёт при закреплении (для вопроса в меню 'pin'). */
  let pinBytes = $state(0)

  async function askPin(entry: Entry, bytes: number, at?: Anchor) {
    if (!at) {
      if (entry.id === current?.id) await scrollToSel()
      const r = listEl?.querySelector<HTMLElement>(`[data-i="${sel}"]`)?.getBoundingClientRect()
      at = { x: r ? r.left + 24 : 24, y: r ? r.bottom - 6 : 60 }
    }
    pinBytes = bytes
    openMenu(entry, at.x, at.y, true, 'pin', at.top)
  }

  async function confirmPin(entry: Entry) {
    closeMenu()
    try {
      await api.pin(entry.id, true)
    } catch (e) {
      error = String(e)
    }
    await load()
    await refreshPreview()
  }

  async function remove(entry: Entry | undefined) {
    if (!entry) return
    closeMenu()
    // Удаляемая запись открыта в предпросмотре — закрыть его.
    if (preview?.entry.id === entry.id) await closePreview()
    try {
      await api.remove(entry.id)
    } catch (e) {
      error = String(e)
    }
    await load()
  }

  /**
   * Del, корзина, пункт «Удалить» и кнопка в предпросмотре. Обычная запись
   * удаляется сразу, у закреплённой сначала выбор из трёх (меню 'delete'):
   * закреп синхронизируется по группе, и молча снимать его везде нельзя.
   * `at` — где открыть выбор; без него — у выбранной строки.
   */
  async function askRemove(entry: Entry | undefined, at?: Anchor) {
    if (!entry) return
    if (removeAction(entry) === 'remove') return remove(entry)
    if (!at) {
      if (entry.id === current?.id) await scrollToSel()
      const r = listEl?.querySelector<HTMLElement>(`[data-i="${sel}"]`)?.getBoundingClientRect()
      at = { x: r ? r.left + 24 : 24, y: r ? r.bottom - 6 : 60 }
    }
    openMenu(entry, at.x, at.y, true, 'delete', at.top)
  }

  /** Где открыть меню: x, y — левый верхний угол; top — верх кнопки, над ним меню встаёт, если внизу не влезает. */
  type Anchor = { x: number; y: number; top?: number }

  /** Под кнопкой, а у нижнего края окна — над ней, не закрывая её. */
  function below(el: EventTarget | null): Anchor | undefined {
    const r = (el as HTMLElement | null)?.getBoundingClientRect()
    return r ? { x: r.left, y: r.bottom + 2, top: r.top - 2 } : undefined
  }

  /** Пункт выбора у закреплённой записи. */
  async function removePinned(entry: Entry, mode: PinnedDelete) {
    closeMenu()
    if (mode === 'delete' && preview?.entry.id === entry.id) await closePreview()
    try {
      await api.deletePinned(entry.id, mode)
    } catch (e) {
      error = String(e)
    }
    await load()
    await refreshPreview()
  }

  // Подпись, которая сейчас правится: в строке списка или в предпросмотре.
  let noting = $state<{ id: string; where: 'row' | 'preview' } | null>(null)

  /** Ctrl+R и пункт «Подписать…»: поле правки на месте заголовка. */
  async function startNote(entry: Entry | undefined) {
    if (!entry) return
    if (!canNote(entry)) {
      error = t('Подпись бывает только у закреплённых записей: сначала закрепите (Ctrl+P)')
      return
    }
    error = ''
    if (preview?.entry.id === entry.id) {
      noting = { id: entry.id, where: 'preview' }
      return
    }
    noting = { id: entry.id, where: 'row' }
    if (entry.id !== current?.id) return
    // Строка может быть за краем окна, а с полем вместо новой подписи она
    // выше на строку: вернуть её в окно сейчас и ещё раз после замера высоты.
    await scrollToSel()
    if (typeof requestAnimationFrame !== 'undefined') requestAnimationFrame(() => revealSelected())
  }

  async function saveNote(entry: Entry, text: string) {
    noting = null
    input?.focus()
    if (!noteChanged(entry.note, text)) return
    try {
      await api.note(entry.id, text)
    } catch (e) {
      error = String(e)
    }
    await load()
    await refreshPreview()
  }

  function cancelNote() {
    if (!noting) return
    noting = null
    input?.focus()
  }

  // Меню по правому клику: координаты в окне и запись, к которой оно.
  // 'delete' — выбор, как убрать закреплённую запись.
  // 'note' — в какую заметку добавить, 'note-ask' — согласие для записи
  // «только здесь» или большого файла, 'note-delete' — удаление заметки `note`, 'note-folder' — в
  // какую папку её положить. 'folder-*' — про папку `folder`.
  type MenuKind = 'actions' | 'delete' | 'pin' | 'note' | 'note-ask' | 'note-delete' | 'note-actions' | 'note-folder' | 'folder' | 'folder-name' | 'folder-remove'
  type Menu = { x: number; y: number; entry: Entry | null; note: string | null; kind: MenuKind; folder?: string; ask?: AttachAsk }
  let menu = $state<Menu | null>(null)
  let menuEl: HTMLElement | undefined = $state()

  function openMenu(entry: Entry, x: number, y: number, keyboard = false, kind: MenuKind = 'actions', top = y) {
    return showMenu({ entry, note: null, x, y, kind }, keyboard, top)
  }

  async function showMenu(m: Menu, keyboard = false, top = m.y) {
    const { x, y } = m
    menu = m
    await tick()
    if (!menuEl) return
    // Прижать к краям окна: оно маленькое, меню у нижних строк иначе уедет.
    const r = menuEl.getBoundingClientRect()
    const nx = Math.max(4, Math.min(x, window.innerWidth - r.width - 4))
    const ny = y + r.height > window.innerHeight - 4 ? Math.max(4, top - r.height) : y
    menu = { ...m, x: nx, y: ny }
    if (!keyboard) return
    const first = menuEl.querySelector<HTMLElement>('input, button')
    first?.focus()
    if (first instanceof HTMLInputElement) first.select()
  }

  function closeMenu() {
    if (!menu) return
    menu = null
    input?.focus()
  }

  /**
   * Пункт меню: закрыть меню, потом действие над его записью. Запись берётся
   * до закрытия: `m` в разметке ({@const m = menu.entry}) — производное от
   * menu, и после closeMenu() чтение m падало на null, действие не выполнялось.
   */
  function act(fn: (e: Entry) => unknown) {
    const entry = menu?.entry
    closeMenu()
    if (entry) fn(entry)
  }

  /** Стрелки внутри меню переходят между пунктами, Esc и Tab закрывают. */
  function menuKey(e: KeyboardEvent) {
    // Enter и Esc при наборе иероглифов — методу ввода (как в onKey).
    if (e.isComposing || e.keyCode === 229) return
    const buttons = [...(menuEl?.querySelectorAll<HTMLButtonElement>('button') ?? [])]
    const i = buttons.indexOf(document.activeElement as HTMLButtonElement)
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      const d = e.key === 'ArrowDown' ? 1 : -1
      buttons[(i + d + buttons.length) % buttons.length]?.focus()
    } else if (e.key === 'Escape' || e.key === 'Tab') {
      closeMenu()
    } else {
      return
    }
    e.preventDefault()
    e.stopPropagation()
  }

  /** Меню для выбранной строки с клавиатуры (клавиша меню или Shift+F10). */
  async function menuForCurrent() {
    if (!current) return
    // Строка могла уйти из DOM при прокрутке: сначала вернуть её в окно.
    await scrollToSel()
    const row = listEl?.querySelector<HTMLElement>(`[data-i="${sel}"]`)
    const r = row?.getBoundingClientRect()
    openMenu(current, r ? r.left + 24 : 24, r ? r.bottom - 6 : 60, true)
  }

  async function onKey(e: KeyboardEvent) {
    // Enter и стрелки во время набора иероглифов принадлежат методу ввода.
    // WebKit на последнем Enter уже сбрасывает isComposing, остаётся код 229.
    if (e.isComposing || e.keyCode === 229) return
    // Поле подписи держит клавиши у себя (NoteEdit). Сюда они доходить не
    // должны, но если дойдут — ни списку, ни поиску они не принадлежат.
    if ((e.target as HTMLElement | null)?.closest?.('.note-edit')) return
    // Открытое меню обрабатывает клавиши само (menuKey); Esc мимо него — закрыть.
    if (menu) {
      if (e.key === 'Escape') {
        e.preventDefault()
        closeMenu()
      }
      return
    }
    if ((e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey && e.code === 'KeyN') {
      e.preventDefault()
      if (tab === 'notes') newNote()
      else void goTab('notes', true)
      return
    }
    if (tab === 'notes') return notesKey(e)
    if ((search.pending || listing.busy) && e.target !== editor && listKey(e)) {
      // Отменить действие браузера надо сразу, до ожидания; ниже клавиша
      // обрабатывается как обычно, уже по новому списку.
      e.preventDefault()
      const session = shown
      await flushSearch()
      // Пока ждали, окно спрятали или открыли заново: клавиша относилась к
      // списку, которого уже нет, вставлять или удалять по ней нельзя.
      if (session !== shown || !visible) return
    }
    if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10')) {
      e.preventDefault()
      menuForCurrent()
      return
    }
    // В редакторе предпросмотра клавиши работают как в обычном поле ввода,
    // кроме двух: Ctrl+Enter вставляет изменённый текст, Esc возвращает к списку.
    if (e.target === editor) {
      if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
        e.preventDefault()
        paste(preview?.entry)
      } else if (e.key === 'Escape') {
        e.preventDefault()
        editor?.blur()
        input?.focus()
      } else if ((e.ctrlKey || e.metaKey) && e.code === 'KeyS') {
        e.preventDefault()
        saveDraft()
      }
      return
    }
    switch (e.key) {
      case 'ArrowDown':
        e.preventDefault()
        move(1)
        return
      case 'ArrowUp':
        e.preventDefault()
        move(-1)
        return
      case 'Enter':
        // Shift+Enter — наоборот настройке «Вставлять без форматирования».
        e.preventDefault()
        // В предпросмотре файлов отмечена часть — вставляем только её.
        if (picked && current && preview?.entry.id === current.id) pastePicked(current)
        else paste(current, undefined, e.shiftKey ? !alwaysPlain : undefined)
        return
      case 'Escape':
        e.preventDefault()
        if (preview) await closePreview()
        else await api.hidePopup()
        return
      case 'Tab':
        e.preventDefault()
        goTab(e.shiftKey ? (tab === 'all' ? 'notes' : 'all') : tab === 'all' ? 'pinned' : 'notes')
        return
      case ' ':
        // Пробел открывает предпросмотр, пока строка поиска пустая; иначе это пробел в запросе.
        if (query === '') {
          e.preventDefault()
          if (preview) await closePreview()
          else await openPreview()
        }
        return
    }
    if (e.altKey && (e.key === 'ArrowLeft' || e.key === 'ArrowRight')) {
      e.preventDefault()
      cycleKind(e.key === 'ArrowRight' ? 1 : -1)
      return
    }
    if ((e.ctrlKey || e.metaKey) && e.code === 'KeyE') {
      e.preventDefault()
      edit(current)
    } else if ((e.ctrlKey || e.metaKey) && e.code === 'KeyP') {
      e.preventDefault()
      togglePin(current)
    } else if ((e.ctrlKey || e.metaKey) && e.code === 'KeyR') {
      // Ctrl+R в окне не перезагружает страницу (main.ts гасит), здесь он — подпись.
      // Открыт предпросмотр — подпись того, что в нём (обычно это и есть выбранная).
      e.preventDefault()
      startNote(preview?.entry ?? current)
    } else if (
      (e.key === 'Delete' && (e.shiftKey || query === '')) ||
      (isMac && e.metaKey && e.key === 'Backspace')
    ) {
      // При пустом поиске Delete удаляет запись; с текстом в поиске он стирает
      // символ, тогда удаление — Shift+Delete. На маке клавиша «delete» — это
      // Backspace, удаление записи — ⌘⌫, как «в корзину» в Finder.
      e.preventDefault()
      askRemove(current)
    } else if ((e.ctrlKey || e.metaKey) && /^Digit[1-9]$/.test(e.code)) {
      e.preventDefault()
      paste(items[Number(e.code.slice(5)) - 1])
    }
  }

  function applySettings(s: Settings) {
    // Замеры высот под другую ширину забывает onResize, когда строки правда
    // стали другой ширины: ширина окна зажата в пределы (popup.rs), и разные
    // настройки дают одинаковые строки.
    portalPaste = s.portal_paste && s.paste_into_active
    alwaysPlain = s.always_plain_text
    applyTheme(s.theme, s.mode)
    // При открытом предпросмотре окно шире, а список сохраняет свою ширину.
    document.documentElement.style.setProperty('--popup-w', `${s.popup_width}px`)
  }

  /** Окно показали. */
  async function onOpened(what: Opened | null) {
    visible = true
    search.cancel()
    // Новый показ: начатые в прошлый раз скачивание и вставка сюда уже не
    // относятся (скачивание дойдёт в фоне, но вставлять не станет).
    shown++
    pasting = false
    fetching = null
    query = ''
    // Фильтр — на один показ: в новый раз окно открывается со всем подряд.
    kind = 'all'
    menu = null
    noting = null
    sel = 0
    preview = null
    error = ''
    needAccess = false
    loadFailed = false
    gen++
    applied = ''
    exhausted = false
    // Окно показано без правой части: вкладка «Заметки» начинается с неё.
    if (tab === 'notes') tab = 'all'
    open = null
    noteKey++
    info = ''
    if (what?.note) {
      lastNote = what.id
      folder = null
      await goTab('notes', !what.id)
      noteEditor?.focus()
      return
    }
    // Показ перечитывает первую страницу всегда, даже без изменений истории:
    // фильтры сброшены, а файлы на диске могли пропасть или появиться.
    await listing.track(load(PAGE))
    await tick()
    // Окно не пересоздаётся, а прокрутка остаётся с прошлого раза: без этого
    // список мог открыться в середине, и свежие элементы были не видны.
    setScroll(0)
    input?.focus()
  }

  onMount(() => {
    const opened = listen<Opened>('popup://opened', ({ payload }) => onOpened(payload))
    opened
      .then(() => api.popupReady())
      .then((missed) => missed && onOpened(missed))
      .catch(() => {})
    api.settings().then(applySettings)
    api.deviceInfo().then((i) => (canX11Paste = i.can_paste_into_active)).catch(() => {})
    load()
    const unlisten = [
      listen<Transfer>('clipwire://transfer', (e) => onTransfer(e.payload)),
      listen('clipwire://history-changed', historyChanged),
      listen('clipwire://notes-changed', () => {
        if (!visible || tab !== 'notes') return
        noteEditor?.refresh()
        void loadNotes()
      }),
      listen<string>('clipwire://note-failed', (e) => (error = String(e.payload))),
      listen('clipwire://need-accessibility', () => (needAccess = true)),
      // Сервер не принял закреп (квота, предел числа закрепов): здесь он уже
      // закреплён, но до других устройств не дойдёт.
      listen<string>('clipwire://pin-failed', (e) => (error = String(e.payload))),
      listen<Settings>('clipwire://settings-changed', (e) => applySettings(e.payload)),
      // Живое превью размера из настроек: ширина списка меняется вместе с окном.
      opened,
      // Окно вставки прячется, как только теряет фокус (lib.rs, Focused(false)),
      // поэтому потеря фокуса и есть скрытие.
      getCurrentWindow().onFocusChanged(({ payload: focused }) => {
        if (focused) visible = true
        // Системное окно выбора файла окно вставки не прячет.
        else if (!picking.now) onHidden()
      }),
    ]
    // Начальные передачи — после подписки, и событие новее не затирается.
    unlisten[0]
      .then(() => api.transfers())
      .then((list) => {
        for (const t of list) {
          if (transfers[t.blob]) continue
          transfers[t.blob] = t
          scheduleDrop(t)
        }
      })
      .catch(() => {})
    return () => {
      unlisten.forEach((p) => p.then((f) => f()))
      resizes?.disconnect()
      search.cancel()
      for (const id of dropTimers.values()) clearTimeout(id)
    }
  })

  /**
   * Окно спрятали: отпустить то, что набралось за показ. Лента сокращается до
   * первой страницы, предпросмотр с полной картинкой закрывается, кэш высот
   * чистится от ушедших строк. Изменения истории до следующего показа список
   * не перечитывают (historyChanged).
   */
  function onHidden() {
    visible = false
    // Редактор закрывается и дописывает правку.
    open = null
    noteKey++
    search.cancel()
    // Ответы на запросы, начатые до скрытия, уже не к месту: следующий показ
    // перечитает список заново.
    gen++
    if (items.length > PAGE) {
      items = items.slice(0, PAGE)
      exhausted = false
    }
    if (sel >= items.length) sel = 0
    preview = null
    draft = ''
    menu = null
    noting = null
    heights.keepOnly(new Set(items.map((e) => e.id)))
    setScroll(0)
  }
</script>

<svelte:window onkeydown={onKey} />

<div class="frame" class:left={(tab === 'notes' ? noteSide : preview?.side) === 'left'}>
  <section class="list-pane">
    <label class="search">
      <svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="11" cy="11" r="6.5" /><path d="m16 16 4.5 4.5" /></svg>
      <input
        bind:this={input}
        bind:value={query}
        oninput={search}
        placeholder={tab === 'notes' ? t('Найти в заметках') : t('Найти в буфере')}
        spellcheck="false"
        aria-label={tab === 'notes' ? t('Поиск по заметкам') : t('Поиск по истории')}
      />
    </label>

    <div class="tabs" role="tablist">
      <button role="tab" aria-selected={tab === 'all'} onclick={() => goTab('all')}>{t('История')}</button>
      <button role="tab" aria-selected={tab === 'pinned'} onclick={() => goTab('pinned')}>{t('Закреплённое')}</button>
      <button role="tab" aria-selected={tab === 'notes'} onclick={() => goTab('notes')}>{t('Заметки')}</button>
      {#if tab === 'notes'}
        <button class="new" title={t('Новая заметка (Ctrl+N)')} onclick={() => newNote()}>
          <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 5v14M5 12h14" /></svg>{t('Новая')}
        </button>
      {:else}
      <span class="kinds" role="group" aria-label={t('Тип записей')}>
        {#each kinds as k (k.id)}
          <button
            class="kind"
            aria-pressed={kind === k.id}
            title={t('{kind} (Alt + ← →)', { kind: k.title })}
            aria-label={k.title}
            onclick={() => setKind(k.id)}
          >
            <svg viewBox="0 0 24 24" aria-hidden="true"><path d={k.icon} /></svg>
          </button>
        {/each}
      </span>
      {/if}
    </div>

    {#if error}
      <p class="error">{error}</p>
    {/if}
    {#if needAccess}
      <div class="access" role="alert">
        <p>{t('Скопировано в буфер, вставьте сами (Cmd+V). Чтобы Clipwire вставлял сразу, нажмите «Открыть настройки» и включите его в открывшемся списке.')}</p>
        <button onclick={() => api.openAccessibilitySettings().catch((e) => (error = String(e)))}>{t('Открыть настройки')}</button>
      </div>
    {/if}

    {#if tab === 'notes'}
      {#if named.length}
        <FolderStrip
          {folders}
          selected={folder}
          onselect={setFolder}
          onmenu={(name, x, y) => showMenu({ entry: null, note: null, folder: name, x, y, kind: 'folder' }, true)}
          onnew={(el) => {
            const at = below(el)!
            folderText = ''
            showMenu({ entry: null, note: null, x: at.x, y: at.y, kind: 'folder-name' }, true, at.top)
          }}
        />
      {/if}
      {#if notes.length === 0}
        <div class="empty">
          {#if query && folder !== null}
            <p>{folder ? t('В папке «{folder}» ничего не нашлось по «{query}»', { folder, query }) : t('Без папки ничего не нашлось по «{query}»', { query })}</p>
            <button onclick={() => setFolder(null)}>{t('Искать во всех заметках')}</button>
          {:else if query}
            <p>{t('Ничего не нашлось по «{query}»', { query })}</p>
          {:else if folder !== null}
            <p>{t('В этой папке пока пусто. Новая заметка появится здесь')}</p>
          {:else}
            <p>{t('Здесь появятся ваши заметки. Они видны на всех устройствах группы')}</p>
          {/if}
        </div>
      {:else}
        <NoteRows
          rows={notes}
          more={moreNotes}
          selected={open?.id ?? null}
          onselect={(id) => openNote(id)}
          onopen={() => noteEditor?.focus()}
          onmenu={(id, x, y) => openNote(id).then(() => noteMenu(id, 'note-actions', { x, y }))}
        />
      {/if}
    {:else if items.length === 0}
      <div class="empty">
        {#if query}
          <p>{t('Ничего не нашлось по «{query}»', { query })}</p>
        {:else if kind !== 'all'}
          <p>{t('Здесь нет записей этого типа')}</p>
        {:else if tab === 'pinned'}
          <p>{t('Закрепите нужное сочетанием Ctrl+P, и оно не пропадёт из истории')}</p>
        {:else}
          <p>{t('Здесь появится всё, что копируется на ваших устройствах')}</p>
        {/if}
      </div>
    {:else}
      <!-- Виртуальная прокрутка: строки вне окна заменены полями списка сверху
           и снизу. Прокручивается обёртка: поля на самом прокручиваемом
           элементе не дали бы ему сжаться меньше их суммы. -->
      <div class="list" bind:this={listEl} bind:clientHeight={viewH} onscroll={onScroll}>
      <ul
        bind:this={rowsEl}
        style:padding-top="{offs[range.start]}px"
        style:padding-bottom="{offs[items.length] - offs[range.end]}px"
        role="listbox"
        aria-label={t('История буфера')}
      >
        {#each rows as item, k (item.id)}
          {@const i = range.start + k}
          <EntryRow
            {item}
            {transfers}
            index={i}
            setsize={exhausted ? items.length : -1}
            selected={i === sel}
            onselect={() => (sel = i)}
            onpaste={() => paste(item)}
            onpin={() => togglePin(item)}
            onremove={(r) => askRemove(item, { x: r.left, y: r.bottom + 2, top: r.top - 2 })}
            onmenu={(x, y) => openMenu(item, x, y)}
            noting={noting?.where === 'row' && noting.id === item.id}
            onnotesave={(text) => saveNote(item, text)}
            onnotecancel={cancelNote}
          />
        {/each}
      </ul>
      </div>
    {/if}

    <footer class="hints">
      {#if info}
      <span role="status">{info}</span>
      {:else if tab === 'notes'}
      <span><kbd>↵</kbd> {t('править')}</span>
      <span><kbd>{keys('Ctrl N')}</kbd> {t('новая')}</span>
      {#if open?.id}<span><kbd>{isMac ? '⌘⌫' : 'Del'}</kbd> {t('удалить')}</span>{/if}
      {:else}
      <span><kbd>↵</kbd> {canPaste ? t('вставить') : t('в буфер')}</span>
      <span><kbd>␣</kbd> {t('просмотр')}</span>
      {#if editable(current)}
        <span><kbd>{keys('Ctrl E')}</kbd> {t('изменить')}</span>
      {:else if current?.pinned}
        <span><kbd>{keys('Ctrl R')}</kbd> {t('подписать')}</span>
      {:else}
        <span><kbd>{keys('Ctrl P')}</kbd> {t('закрепить')}</span>
      {/if}
      <span><kbd>{isMac ? '⌘⌫' : 'Del'}</kbd> {t('удалить')}</span>
      {/if}
    </footer>
  </section>

  {#if tab === 'notes'}
    <section class="preview-pane" aria-label={t('Заметка')}>
      {#if open}
        {#key open.key}
          <NoteEditor
            bind:this={noteEditor}
            note={open.note}
            autofocus={open.focus}
            folder={open.folder}
            onclip={pasteClip}
            onsay={say}
            oncreated={(id) => {
              if (open) open = { ...open, id }
              lastNote = id
              void loadNotes()
            }}
            ongone={noteGone}
            onescape={() => input?.focus()}
            ondetach={detach}
            onfolder={(el) => noteMenu(open?.id, 'note-folder', below(el))}
            onremove={(el) => askNoteRemove(open?.id, below(el))}
          />
        {/key}
      {/if}
    </section>
  {:else if preview}
    <section class="preview-pane" aria-label={t('Предпросмотр')}>
      {#if canNote(preview.entry)}
        {@const pe = preview.entry}
        <!-- Подпись закрепа сверху; щелчок по ней (или Ctrl+R) — правка на месте. -->
        <div class="preview-note">
          {#if noting?.where === 'preview' && noting.id === pe.id}
            <NoteEdit value={pe.note ?? ''} onsave={(text) => saveNote(pe, text)} oncancel={cancelNote} />
          {:else}
            <button
              class:empty={!pe.note}
              title={t('Изменить подпись ({keys})', { keys: keys('Ctrl+R') })}
              onclick={() => startNote(pe)}>{pe.note || t('+ подпись')}</button
            >
          {/if}
        </div>
      {/if}
      {#if preview.entry.kind === 'image'}
        <div class="image-view">
          {#if preview.entry.image}
            <img src={preview.entry.image} alt={t('Картинка {w}×{h}', { w: preview.entry.width, h: preview.entry.height })} draggable="false" />
          {/if}
        </div>
        <div class="preview-meta">
          {deviceOf(preview.entry)}{#if preview.entry.by_ai}&nbsp;· <AiTag client={preview.entry.by_ai} />{/if}{#if preview.entry.source_app}&nbsp;· <AppTag app={preview.entry.source_app} />{/if} · {ago(preview.entry.seen_ms)} · {preview.entry.width}×{preview.entry.height} · {bytesLabel(preview.entry.bytes)}
        </div>
        <div class="actions">
          <button class="primary" onclick={() => paste(preview?.entry)}>{t('Вставить')}</button>
          <button onclick={() => edit(preview?.entry)}>{t('Изменить')}</button>
          <button onclick={(e) => togglePin(preview?.entry, below(e.currentTarget)).then(openPreview)}>
            {preview.entry.pinned ? t('Открепить') : t('Закрепить')}
          </button>
          <button class="danger icon" title={t('Удалить')} aria-label={t('Удалить')} onclick={(e) => askRemove(preview?.entry, below(e.currentTarget))}><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 7h14M10 7V5h4v2M7 7l1 12h8l1-12M10.5 11v5M13.5 11v5" /></svg></button>
        </div>
      {:else if preview.entry.kind === 'files'}
        {@const entry = preview.entry}
        {@const device = deviceOf(entry)}
        {@const single = !entry.image && entry.files.length === 1}
        {@const progress = entryProgress(entry.files, transfers)}
        {#if entry.image}
          <div class="image-view">
            <img src={entry.image} alt={entry.files[0]?.name} draggable="false" />
          </div>
        {:else if single}
          <FilePreview file={entry.files[0]} {device} {transfers} ondownload={() => download(entry)} />
        {:else}
          <ul class="file-list">
            {#each entry.files as f, i (f.path)}
              {@const fp = entryProgress([f], transfers)}
              <li class:gone={isGone(f)} class:off={picked !== null && !picked.includes(i)}>
                <label class="fname">
                  <input
                    type="checkbox"
                    checked={picked === null || picked.includes(i)}
                    onchange={() => togglePick(i, entry.files.length)}
                    aria-label={t('Вставить «{name}»', { name: f.name })}
                  />
                  <span>{f.name}</span>
                </label>
                <span class="fmeta">
                  {f.is_dir ? (f.size > 0 ? t('папка · {size}', { size: bytesLabel(f.size) }) : t('папка')) : bytesLabel(f.size)}{#if isGone(f)}
                    · {f.is_dir ? t('папки нет на месте') : t('файла нет на месте')}{:else if onlyThere(f)}
                    · {t('есть только на устройстве «{device}»', { device })}{:else if fp}
                    · {progressLabel(fp)}{:else if canDownload(f)}
                    · {fetchLabel(f, device)}{/if}
                </span>
                {#if isHere(f)}
                  <span class="fpath">{f.local_path}</span>
                {/if}
              </li>
            {/each}
          </ul>
        {/if}
        <div class="preview-meta">
          {entry.files.length === 1 ? `${entry.files[0].name} · ` : ''}{filesMeta(entry.files, entry.bytes, entry.width, entry.height)}{#if !single && progress}
            · {progressLabel(progress)}{:else if entry.image && onlyThere(entry.files[0])}
            · {t('есть только на устройстве «{device}»', { device })}{/if}
        </div>
        <div class="actions">
          <button class="primary" disabled={pasting || picked?.length === 0} onclick={() => pastePicked(entry)}>
            {#if pasting && fetching === entry.id}
              {progress && !progress.error ? t('Скачивается {percent}%', { percent: progress.percent }) : t('Скачивается…')}
            {:else if picked}
              {t('Вставить выбранные ({n})', { n: picked.length })}
            {:else}
              {t('Вставить')}
            {/if}
          </button>
          {#if editable(entry)}
            <button onclick={() => edit(entry)}>{t('Изменить')}</button>
          {/if}
          {#if !single && entry.files.some(canDownload) && !pasting}
            <button disabled={fetching === entry.id} onclick={() => download(entry)}>
              {fetching === entry.id ? t('Скачивается…') : t('Скачать')}
            </button>
          {/if}
          {#if isHere(entry.files[0])}
            <button onclick={() => showInFolder(entry.files[0])}>{t('Показать в папке')}</button>
          {/if}
          <button onclick={(e) => togglePin(entry, below(e.currentTarget)).then(openPreview)}>
            {entry.pinned ? t('Открепить') : t('Закрепить')}
          </button>
          <button class="danger icon" title={t('Удалить')} aria-label={t('Удалить')} onclick={(e) => askRemove(entry, below(e.currentTarget))}><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 7h14M10 7V5h4v2M7 7l1 12h8l1-12M10.5 11v5M13.5 11v5" /></svg></button>
        </div>
      {:else}
      {#if preview.entry.html || isUrl(preview.entry.text)}
        <div class="seg" role="tablist" aria-label={t('Вид')}>
          <button role="tab" aria-selected={richView} onclick={() => (richView = true)}>
            {isUrl(preview.entry.text) ? t('Карточка') : t('Форматирование')}
          </button>
          <button role="tab" aria-selected={!richView} onclick={() => (richView = false)}>{t('Текст')}</button>
        </div>
      {/if}
      {#if isUrl(preview.entry.text) && richView}
        <LinkCard url={preview.entry.text.trim()} />
      {:else if preview.entry.html && richView}
        <iframe class="rich-view" sandbox="" title={t('Текст с форматированием')} srcdoc={richDoc(preview.entry.html)}></iframe>
      {:else}
        <textarea
          bind:this={editor}
          bind:value={draft}
          class="editor"
          class:mono={looksLikeCode(draft)}
          spellcheck="false"
          aria-label={t('Текст элемента, можно поправить перед вставкой')}
        ></textarea>
      {/if}
      <div class="preview-meta">
        {#if edited}
          {t('изменено · Ctrl+Enter вставить · Ctrl+S сохранить')}
        {:else}
          {deviceOf(preview.entry)}{#if preview.entry.by_ai}&nbsp;· <AiTag client={preview.entry.by_ai} />{/if}{#if preview.entry.source_app}&nbsp;· <AppTag app={preview.entry.source_app} />{/if} · {ago(preview.entry.seen_ms)} · {sizeLabel(preview.entry.chars, preview.entry.lines)}{preview.entry.rich ? ` · ${preview.entry.rich}` : ''}
        {/if}
      </div>
      <div class="actions">
        <button class="primary" onclick={() => paste(preview?.entry)}>{t('Вставить')}</button>
        {#if edited}
          <button onclick={saveDraft}>{t('Сохранить в истории')}</button>
          <button onclick={() => preview && (draft = preview.entry.text)}>{t('Отменить правку')}</button>
        {:else}
          {#if isUrl(preview.entry.text)}
            <button onclick={() => preview && openUrl(preview.entry.text.trim())}>{t('Открыть в браузере')}</button>
          {:else if preview.entry.rich}
            <button onclick={() => paste(preview?.entry, undefined, !alwaysPlain)}>{alwaysPlain ? t('С форматированием') : t('Без форматирования')}</button>
          {/if}
          <button onclick={(e) => togglePin(preview?.entry, below(e.currentTarget)).then(openPreview)}>
            {preview.entry.pinned ? t('Открепить') : t('Закрепить')}
          </button>
          <button class="danger icon" title={t('Удалить')} aria-label={t('Удалить')} onclick={(e) => askRemove(preview?.entry, below(e.currentTarget))}><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 7h14M10 7V5h4v2M7 7l1 12h8l1-12M10.5 11v5M13.5 11v5" /></svg></button>
        {/if}
      </div>
      {/if}
    </section>
  {/if}
</div>

{#if menu}
  {@const m = menu.entry!}
  <!-- Подложка ловит клик мимо меню: он только закрывает меню. -->
  <div
    class="menu-backdrop"
    role="presentation"
    onmousedown={closeMenu}
    oncontextmenu={(e) => {
      e.preventDefault()
      closeMenu()
    }}
  ></div>
  <div
    class="menu"
    role="menu"
    tabindex="-1"
    aria-label={menu.kind.startsWith('folder') ? t('Папка') : menu.kind === 'note-actions' ? t('Заметка') : menu.kind === 'note-folder' ? t('В папку') : menu.kind === 'note-delete' ? t('Удалить заметку') : menu.kind.startsWith('note') ? t('В заметку') : menu.kind === 'delete' ? t('Убрать закреплённую запись') : menu.kind === 'pin' ? t('Закрепить и залить') : undefined}
    bind:this={menuEl}
    style:left="{menu.x}px"
    style:top="{menu.y}px"
    onkeydown={menuKey}
  >
    {#if menu.kind === 'note-actions'}
      {@const id = menu.note!}
      {@const at = { x: menu.x, y: menu.y }}
      <button role="menuitem" onclick={() => (closeMenu(), detach())}>{t('Открепить заметку')}</button>
      <button role="menuitem" onclick={() => noteMenu(id, 'note-folder', at)}>{t('В папку')}<kbd>›</kbd></button>
      <hr />
      <button role="menuitem" class="danger" onclick={() => askNoteRemove(id, at)}>{t('Удалить')}<kbd>{isMac ? '⌘⌫' : 'Del'}</kbd></button>
    {:else if menu.kind === 'note-folder'}
      {@const id = menu.note!}
      {@const now = notes.find((n) => n.id === id)?.folder ?? ''}
      <p class="menu-head">{t('В папку')}</p>
      {#if named.length}
        <div class="menu-list">
          {#each named as f (f.name)}
            <button role="menuitemradio" aria-checked={f.name === now} onclick={() => moveToFolder(id, f.name)}
              ><span class="cut">{f.name}</span>{#if f.name === now}<span class="tick">✓</span>{/if}</button
            >
          {/each}
        </div>
        <hr />
      {/if}
      {#if now}<button role="menuitem" onclick={() => moveToFolder(id, '')}>{t('Без папки')}</button>{/if}
      <button role="menuitem" onclick={() => askFolderName()}>{t('Новая папка…')}</button>
    {:else if menu.kind === 'folder'}
      {@const name = menu.folder!}
      <button role="menuitem" onclick={() => askFolderName(name)}>{t('Переименовать…')}</button>
      <hr />
      <button role="menuitem" class="danger" onclick={() => menu && showMenu({ ...menu, kind: 'folder-remove' }, true)}>{t('Убрать папку…')}</button>
    {:else if menu.kind === 'folder-name'}
      <form class="folder-name" onsubmit={nameFolder}>
        <input
          bind:value={folderText}
          maxlength="40"
          spellcheck="false"
          placeholder={t('Имя папки')}
          aria-label={t('Имя папки')}
        />
        <button disabled={!folderText.trim()}>{menu.folder ? t('Переименовать') : t('Создать')}</button>
      </form>
    {:else if menu.kind === 'folder-remove'}
      {@const name = menu.folder!}
      <p class="menu-head wrap">{t('Убрать папку «{name}» на всех устройствах? Заметки останутся, без папки.', { name })}</p>
      <button role="menuitem" class="danger" onclick={() => removeFolder(name)}>{t('Убрать')}</button>
      <button role="menuitem" onclick={closeMenu}>{t('Оставить')}</button>
    {:else if menu.kind === 'note-delete'}
      {@const id = menu.note!}
      <p class="menu-head">{t('Удалить заметку на всех устройствах группы?')}</p>
      <button role="menuitem" class="danger" onclick={() => removeNote(id)}>{t('Удалить')}</button>
      <button role="menuitem" onclick={closeMenu}>{t('Оставить')}</button>
    {:else if menu.kind === 'note'}
      <p class="menu-head">{t('В заметку')}</p>
      <button role="menuitem" onclick={() => addToNote(m, null)}>{t('Новая заметка')}</button>
      {#if recent.length}<hr />{/if}
      {#each recent as n (n.id)}
        <button role="menuitem" onclick={() => addToNote(m, n.id)}><span class="cut">{plain(n.title) || t('Пустая заметка')}</span></button>
      {/each}
    {:else if menu.kind === 'note-ask'}
      {@const note = menu.note}
      <p class="menu-head wrap">{askText(menu.ask!)}</p>
      <button role="menuitem" onclick={() => addToNote(m, note, true)}>{menu.ask!.big ? t('Залить') : t('Всё равно добавить')}</button>
      <button role="menuitem" onclick={closeMenu}>{t('Не добавлять')}</button>
    {:else if menu.kind === 'pin'}
      <!-- Закреп заливает файлы в хранилище группы: большие — только с согласия. -->
      <p class="menu-head">{t('Закрепить и залить {size} в хранилище?', { size: bytesLabel(pinBytes) })}</p>
      <button role="menuitem" class="choice" onclick={() => confirmPin(m)}>
        <span>{t('Закрепить и залить')}</span><small>{t('файлы будут доступны на всех устройствах группы')}</small>
      </button>
      <button role="menuitem" class="choice" onclick={closeMenu}>
        <span>{t('Не закреплять')}</span><small>{t('запись останется как есть')}</small>
      </button>
    {:else if menu.kind === 'delete'}
      <!-- Закреп живёт на всех устройствах группы: что именно убрать. -->
      <p class="menu-head">{t('Закреплённая запись')}</p>
      {#each deleteChoices() as c (c.mode)}
        <button role="menuitem" class="choice" class:danger={c.danger} onclick={() => removePinned(m, c.mode)}>
          <span>{c.label}</span><small>{c.hint}</small>
        </button>
      {/each}
    {:else}
    <button role="menuitem" onclick={() => act((e) => paste(e))}>{canPaste ? t('Вставить') : t('В буфер')}<kbd>Enter</kbd></button>
    {#if m.kind === 'text' && m.rich}
      <button role="menuitem" onclick={() => act((e) => paste(e, undefined, !alwaysPlain))}>{alwaysPlain ? t('С форматированием') : t('Без форматирования')}<kbd>Shift Enter</kbd></button>
    {/if}
    <button role="menuitem" onclick={() => act(openPreview)}>{t('Просмотр')}<kbd>{t('Пробел')}</kbd></button>
    {#if editable(m)}
      <button role="menuitem" onclick={() => act((e) => edit(e))}>{t('Изменить')}<kbd>{keys('Ctrl E')}</kbd></button>
    {/if}
    {#if m.kind === 'text' && isUrl(m.text)}
      <button role="menuitem" onclick={() => act((e) => openUrl(e.text.trim()))}>{t('Открыть в браузере')}</button>
    {/if}
    {#if m.kind === 'files' && m.files[0]?.local_path}
      <button role="menuitem" onclick={() => act((e) => showInFolder(e.files[0]))}>{t('Показать в папке')}</button>
    {/if}
    {#if m.kind !== 'other'}
      <button role="menuitem" onclick={pickNote}>{t('В заметку')}<kbd>›</kbd></button>
    {/if}
    <button role="menuitem" onclick={() => act((e) => togglePin(e))}>{m.pinned ? t('Открепить') : t('Закрепить')}<kbd>{keys('Ctrl P')}</kbd></button>
    {#if canNote(m)}
      <button role="menuitem" onclick={() => act((e) => startNote(e))}>{t('Подписать…')}<kbd>{keys('Ctrl R')}</kbd></button>
    {/if}
    <hr />
    <!-- У закреплённой записи «Удалить» открывает выбор на том же месте. -->
    <button role="menuitem" class="danger" onclick={() => menu && askRemove(m, { x: menu.x, y: menu.y })}
      >{t('Удалить')}{#if m.pinned}…{/if}<kbd>{isMac ? '⌘⌫' : 'Del'}</kbd></button
    >
    {/if}
  </div>
{/if}

<style>
  .menu-backdrop {
    position: fixed;
    inset: 0;
    z-index: 10;
  }
  .menu {
    position: fixed;
    z-index: 11;
    min-width: 200px;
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
    align-items: center;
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
  .menu button.danger {
    color: var(--c-danger);
  }
  .menu kbd {
    color: var(--c-muted);
  }
  .menu .cut {
    max-width: 220px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  /* Папок может быть много, а окно маленькое. */
  .menu-list {
    display: flex;
    flex-direction: column;
    max-height: 210px;
    overflow-y: auto;
  }
  .menu .tick {
    color: var(--c-accent);
  }
  .menu .folder-name {
    display: flex;
    gap: 4px;
  }
  .folder-name input {
    width: 168px;
    padding: 5px 8px;
    border: 1px solid var(--c-border);
    border-radius: var(--radius-s);
    background: var(--c-bg);
    color: var(--c-text);
    font: inherit;
  }
  .folder-name input:focus {
    outline: 1px solid var(--c-accent);
  }
  .menu .folder-name button:disabled {
    color: var(--c-muted);
  }
  .menu-head.wrap {
    max-width: 240px;
  }
  .menu-head {
    margin: 2px 10px 4px;
    font-size: var(--text-xs);
    color: var(--c-muted);
  }
  /* Пункт выбора у закрепа: действие и под ним пояснение. */
  .menu button.choice {
    flex-direction: column;
    align-items: flex-start;
    gap: 0;
  }
  .menu button.choice small {
    font-size: var(--text-xs);
    color: var(--c-muted);
  }
  .preview-note {
    min-width: 0;
  }
  .preview-note button {
    display: block;
    max-width: 100%;
    padding: 0;
    border: 0;
    background: none;
    color: color-mix(in oklch, var(--c-accent) 75%, var(--c-text));
    font: inherit;
    font-weight: 500;
    text-align: left;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    cursor: text;
  }
  .preview-note button.empty {
    color: var(--c-muted);
    font-weight: 400;
    font-size: var(--text-s);
  }
  .preview-note button:hover {
    text-decoration: underline;
  }
  .menu hr {
    border: 0;
    border-top: 1px solid var(--c-border);
    margin: 4px 2px;
  }
  .frame {
    display: flex;
    height: 100vh;
    background: var(--c-bg);
    border: 1px solid var(--c-border);
    border-radius: var(--radius-l);
    overflow: hidden;
  }
  .frame.left {
    flex-direction: row-reverse;
  }
  .list-pane {
    flex: 0 0 auto;
    width: min(100%, var(--popup-w, 380px));
    min-width: 0;
    display: flex;
    flex-direction: column;
    padding: var(--space-2);
  }
  .frame:not(:has(.preview-pane)) .list-pane {
    width: 100%;
  }
  .search {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    background: var(--c-surface);
    border: 1px solid var(--c-border);
    border-radius: var(--radius-m);
    padding: 0 var(--space-3);
    color: var(--c-muted);
  }
  .search svg {
    width: 16px;
    height: 16px;
    flex: none;
    fill: none;
    stroke: currentColor;
    stroke-width: 2;
  }
  .search input {
    flex: 1;
    min-width: 0;
    border: 0;
    background: transparent;
    padding: 9px 0;
    outline: none;
    color: var(--c-text);
  }
  .search input::placeholder {
    color: var(--c-muted);
  }
  .tabs {
    display: flex;
    /* В самом узком окне (320 px) значки типа уходят на вторую строку. */
    flex-wrap: wrap;
    gap: 6px 14px;
    padding: var(--space-3) var(--space-1) var(--space-2);
  }
  .tabs button {
    border: 0;
    background: none;
    padding: 0 0 3px;
    font-size: var(--text-s);
    color: var(--c-muted);
    border-bottom: 2px solid transparent;
    cursor: pointer;
    white-space: nowrap;
  }
  .tabs button[aria-selected='true'] {
    color: var(--c-text);
    border-bottom-color: var(--c-accent);
  }
  .tabs .new {
    margin: -3px 0 0 auto;
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 2px 6px 2px 4px;
    border: 0;
    border-radius: var(--radius-s);
    color: var(--c-text);
  }
  .tabs .new:hover {
    background: var(--c-hover);
  }
  .new svg {
    width: 16px;
    height: 16px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.8;
    stroke-linecap: round;
  }
  /* Фильтр по типу — значками справа от вкладок, чтобы не съедать высоту. */
  .kinds {
    margin-left: auto;
    display: flex;
    gap: 2px;
    align-self: center;
  }
  .tabs .kind {
    width: 24px;
    height: 22px;
    display: grid;
    place-items: center;
    padding: 0;
    border: 0;
    border-radius: var(--radius-s);
    color: var(--c-muted);
  }
  .tabs .kind:hover {
    background: var(--c-hover);
    color: var(--c-text);
  }
  .tabs .kind[aria-pressed='true'] {
    background: var(--c-sel);
    color: var(--c-accent);
  }
  .kind svg {
    width: 15px;
    height: 15px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.8;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .list {
    overflow-y: auto;
    /* Место прокрутки держит сам список (anchored в lib/vlist.ts). */
    overflow-anchor: none;
    flex: 1;
    min-height: 0;
  }
  .list ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .preview-meta {
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    color: var(--c-muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .editor.mono {
    font-family: var(--font-mono);
    font-size: var(--text-s);
  }
  .empty {
    flex: 1;
    display: grid;
    place-items: center;
    align-content: center;
    gap: var(--space-2);
    text-align: center;
    color: var(--c-muted);
    padding: var(--space-5);
  }
  .empty button {
    padding: 4px 10px;
    border: 1px solid var(--c-border);
    border-radius: var(--radius-s);
    background: none;
    color: var(--c-text);
    font: inherit;
    cursor: pointer;
  }
  .empty button:hover {
    background: var(--c-hover);
  }
  .access {
    display: flex;
    gap: var(--space-2);
    align-items: center;
    margin: 0 var(--space-1) var(--space-2);
    font-size: var(--text-s);
  }
  .access p {
    margin: 0;
    flex: 1;
  }
  .access button {
    flex: none;
    border: 1px solid var(--c-border);
    border-radius: var(--radius-m);
    padding: 6px 12px;
    background: var(--c-surface);
    color: var(--c-text);
    cursor: pointer;
  }
  .access button:hover {
    background: var(--c-hover);
  }
  .error {
    /* Адреса и пути в ошибках длинные и без пробелов: переносить где угодно. */
    overflow-wrap: anywhere;
    color: var(--c-danger);
    font-size: var(--text-s);
    margin: 0 var(--space-1) var(--space-2);
  }
  .hints {
    display: flex;
    gap: var(--space-3);
    flex-wrap: wrap;
    padding: var(--space-2) var(--space-1) 0;
    margin-top: var(--space-2);
    border-top: 1px solid var(--c-border);
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    color: var(--c-muted);
  }
  kbd {
    font-family: var(--font-mono);
  }
  .preview-pane {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    padding: var(--space-3);
    background: var(--c-surface);
    border-left: 1px solid var(--c-border);
  }
  .frame.left .preview-pane {
    border-left: 0;
    border-right: 1px solid var(--c-border);
  }
  .editor {
    flex: 1;
    margin: 0;
    resize: none;
    border: 1px solid transparent;
    border-radius: var(--radius-m);
    background: transparent;
    padding: var(--space-2);
    overflow: auto;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-family: var(--font-ui);
    font-size: var(--text-m);
    line-height: 1.45;
    color: var(--c-text);
    outline: none;
  }
  .editor:hover {
    border-color: var(--c-border);
  }
  .editor:focus {
    border-color: var(--c-accent);
    background: var(--c-bg);
  }
  .seg {
    display: flex;
    gap: 2px;
    padding: 2px;
    align-self: flex-start;
    border-radius: var(--radius-m);
    background: var(--c-bg);
  }
  .seg button {
    border: 0;
    background: transparent;
    color: var(--c-muted);
    font: inherit;
    font-size: var(--text-xs);
    padding: 3px var(--space-2);
    border-radius: var(--radius-s);
    cursor: default;
  }
  .seg button[aria-selected='true'] {
    background: var(--c-surface);
    color: var(--c-text);
    box-shadow: 0 0 0 1px var(--c-border);
  }
  /* Бумага, а не тема: HTML из писем и страниц почти всегда свёрстан под белый фон. */
  .rich-view {
    flex: 1;
    min-height: 0;
    width: 100%;
    border: 1px solid var(--c-border);
    border-radius: var(--radius-m);
    background: #fff;
  }
  .file-list {
    flex: 1;
    min-height: 0;
    overflow: auto;
    margin: 0;
    padding: 0;
    list-style: none;
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
  }
  .file-list li {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 0 var(--space-2);
    padding: var(--space-2);
    border-radius: var(--radius-m);
    background: var(--c-bg);
  }
  .fname {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .fmeta,
  .fpath {
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    color: var(--c-muted);
  }
  .fpath {
    grid-column: 1 / -1;
    overflow-wrap: anywhere;
  }
  .fname {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    min-width: 0;
  }
  .fname span {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .fname input {
    flex: none;
    margin: 0;
    accent-color: var(--c-accent);
  }
  .file-list li.off {
    opacity: 0.55;
  }
  .file-list li.gone .fname {
    text-decoration: line-through;
    color: var(--c-muted);
  }
  .image-view {
    flex: 1;
    min-height: 0;
    display: grid;
    place-items: center;
    background: var(--c-bg);
    border-radius: var(--radius-m);
    overflow: hidden;
  }
  .image-view img {
    max-width: 100%;
    max-height: 100%;
    object-fit: contain;
  }

  .actions {
    display: flex;
    /* Узкое окно или длинные подписи (английский, «Без форматирования»):
       кнопки переносятся на вторую строку, а не уезжают за край. */
    flex-wrap: wrap;
    gap: var(--space-2);
  }
  .actions button {
    border: 1px solid var(--c-border);
    background: transparent;
    border-radius: var(--radius-m);
    padding: 6px 12px;
    cursor: pointer;
    white-space: nowrap;
    transition: background var(--dur-fast) var(--ease-out);
  }
  .actions button:hover {
    background: var(--c-hover);
  }
  .actions button.danger {
    color: var(--c-danger);
  }
  /* «Удалить» — иконка в конце ряда: с подписью четыре кнопки не влезали в
     строку и она уезжала на вторую. */
  .actions button.icon {
    margin-left: auto;
    display: grid;
    place-items: center;
    padding: 6px 8px;
  }
  .actions button.icon svg {
    width: 18px;
    height: 18px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.7;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .actions button.primary {
    background: var(--c-accent);
    border-color: var(--c-accent);
    color: var(--c-on-accent);
  }
  .actions button:disabled {
    opacity: 0.7;
    cursor: default;
  }
  .actions button:active:not(:disabled) {
    transform: translateY(1px);
  }
</style>
