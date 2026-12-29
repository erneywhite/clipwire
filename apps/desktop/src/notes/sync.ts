// Сохранение открытой заметки. Правка уходит в Rust через паузу после
// последней клавиши, запросы идут по одному. `seen` — строки, от которых
// идёт правка: если заметку тем временем поменяли в другом окне или на другом
// устройстве, Rust сливает правки по ним.
import { isBlank, sameLines, type Line } from './lines.ts'

export interface Note {
  id: string
  lines: Line[]
  synced: boolean
}

export interface NoteApi {
  get(id: string): Promise<Note | null>
  save(id: string | null, seen: Line[], lines: Line[]): Promise<Note | null>
  remove(id: string): Promise<void>
}

export interface NoteView {
  /** Что сейчас в редакторе. */
  read(): Line[]
  /** Показать версию, пришедшую снаружи. */
  apply(lines: Line[]): void
  /** Заметка получила id. */
  created(id: string): void
  /** Заметки больше нет. */
  gone(): void
  state(s: SaveState, error?: string): void
}

export type SaveState = 'new' | 'editing' | 'local' | 'synced' | 'error'

const PAUSE_MS = 400

/**
 * Правки, которые не записались до закрытия редактора (диск полон). Живут,
 * пока живо окно: открытая снова заметка начнёт с них. Ключ новой заметки — ''.
 */
const drafts = new Map<string, { seen: Line[]; lines: Line[] }>()

export class NoteSync {
  id: string | null
  private seen: Line[]
  private dirty = false
  private running: Promise<void> | null = null
  private timer: ReturnType<typeof setTimeout> | null = null
  private closed = false
  private readonly api: NoteApi
  private view: NoteView

  constructor(api: NoteApi, view: NoteView, note: Note | null) {
    this.api = api
    this.view = view
    this.id = note?.id ?? null
    this.seen = note?.lines ?? []
    view.state(note ? (note.synced ? 'synced' : 'local') : 'new')
    const draft = drafts.get(this.id ?? '')
    if (draft) {
      drafts.delete(this.id ?? '')
      this.seen = draft.seen
      view.apply(draft.lines)
      this.edited()
    }
  }

  /** Есть правка, которой нет на диске. */
  get unsaved(): boolean {
    return this.dirty
  }

  /** В редакторе что-то поменяли. */
  edited() {
    this.dirty = true
    this.view.state('editing')
    if (this.timer !== null) clearTimeout(this.timer)
    this.timer = setTimeout(() => void this.flush(), PAUSE_MS)
  }

  /** Сохранить всё, что ещё не сохранено, и дождаться. */
  flush(): Promise<void> {
    if (this.timer !== null) clearTimeout(this.timer)
    this.timer = null
    this.running ??= this.run().finally(() => (this.running = null))
    return this.running
  }

  private async run() {
    while (this.dirty) {
      this.dirty = false
      const sent = this.view.read()
      if (this.id === null && isBlank(sent)) {
        this.view.state('new')
        return
      }
      let res: Note | null
      try {
        res = await this.api.save(this.id, this.seen, sent)
      } catch (e) {
        // Текст остаётся в редакторе и уйдёт со следующей правкой.
        this.dirty = true
        this.view.state('error', String(e))
        return
      }
      if (!res) {
        // Пока сохраняли, человек продолжил писать: заметка нужна.
        if (this.dirty) continue
        this.view.gone()
        return
      }
      if (this.id === null) {
        this.id = res.id
        this.view.created(res.id)
      }
      if (this.dirty && !sameLines(res.lines, sent)) {
        // Чужая правка пришла, а здесь уже пишут дальше: следующее
        // сохранение сольёт их, отсчёт идёт от того, что отправлено.
        this.seen = sent
        continue
      }
      if (!this.dirty && !sameLines(res.lines, sent)) this.view.apply(res.lines)
      this.seen = res.lines
      if (!this.dirty) this.view.state(res.synced ? 'synced' : 'local')
    }
  }

  /** Заметки где-то поменялись: показать новое, если здесь не правят. */
  async refresh() {
    if (this.id === null || this.closed) return
    // Несохранённая правка сольётся с чужой при сохранении.
    if (this.dirty) return
    await this.running
    let note: Note | null
    try {
      note = await this.api.get(this.id)
    } catch {
      return
    }
    if (this.dirty || this.running || this.closed) return
    if (!note) return this.view.gone()
    if (!sameLines(note.lines, this.view.read())) this.view.apply(note.lines)
    this.seen = note.lines
    this.view.state(note.synced ? 'synced' : 'local')
  }

  /** Редактор закрывают: дописать правку, пустую заметку убрать. */
  async close() {
    if (this.closed) return
    this.closed = true
    const last = this.view.read()
    this.view = { read: () => last, apply() {}, created() {}, gone() {}, state() {} }
    await this.flush()
    if (this.dirty) drafts.set(this.id ?? '', { seen: this.seen, lines: last })
    if (this.id !== null && isBlank(last) && !this.dirty) await this.api.remove(this.id).catch(() => {})
  }
}
