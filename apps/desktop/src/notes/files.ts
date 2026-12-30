// Файлы и картинки в заметке: подписи и что показать на карточке.
import { bytesLabel } from '../lib/format.ts'
import { t } from '../lib/i18n.ts'

/** Файл строки, как его отдаёт Rust (`note_files.rs`). */
export interface NoteFile {
  blob: string
  name: string
  size: number
  is_dir: boolean
  /** Размеры картинки; 0 — не картинка. */
  width: number
  height: number
}

/** Откуда вложить файлы. */
export type FileSource =
  | { from: 'paths'; paths: string[] }
  | { from: 'clipboard'; names: string[] }
  | { from: 'entry'; id: string }

/** Вопрос перед вложением: запись «только здесь» или файл больше предела. */
export interface AttachAsk {
  local_only: boolean
  big: { name: string; size: number } | null
}

export interface FileState {
  here: boolean
  sent: boolean
  error: string | null
}

/** `local` — без группы, `old` — сервер не хранит файлы заметок. */
export type FilesMode = 'local' | 'old' | 'group'

export interface Moving {
  direction: 'up' | 'down'
  done: number
  total: number
}

export interface Card {
  meta: string
  bad?: boolean
  /** Подсказка при наведении: причина ошибки. */
  why?: string
  /** Сколько передано, 0…1. */
  part?: number
  button?: 'cancel' | 'get' | 'retry'
}

/** Значок вложения, 24×24. */
export const PAPERCLIP = 'm20 11-8.2 8.2a5 5 0 0 1-7-7L13 4a3.3 3.3 0 0 1 4.7 4.7l-8.2 8.2a1.7 1.7 0 0 1-2.4-2.4l7.6-7.5'

export const isPicture = (f: NoteFile) => f.width > 0 && f.height > 0 && !f.is_dir

/** Высота миниатюры и пределы её ширины, пикселей. */
const THUMB = { h: 100, min: 56, max: 240 }

export function thumbWidth(f: NoteFile): number {
  return Math.round(Math.min(THUMB.max, Math.max(THUMB.min, (f.width / f.height) * THUMB.h)))
}

function label(f: NoteFile): string {
  if (f.is_dir) return `${t('папка')} · ${bytesLabel(f.size)}`
  const ext = /\.([\p{L}\p{N}]{1,8})$/u.exec(f.name)?.[1].toUpperCase()
  return ext ? `${ext} · ${bytesLabel(f.size)}` : bytesLabel(f.size)
}

export function card(f: NoteFile, s: FileState | undefined, mode: FilesMode, moving?: Moving): Card {
  const meta = label(f)
  if (moving) {
    const part = moving.total > 0 ? Math.min(1, moving.done / moving.total) : 0
    const text = t('{done} из {total}', { done: bytesLabel(moving.done), total: bytesLabel(moving.total) })
    // Скачивание само не мешает, а отменить заливку — значит убрать файл.
    return { meta: text, part, button: moving.direction === 'up' ? 'cancel' : undefined }
  }
  if (!s) return { meta }
  if (!s.here) return mode === 'local' ? { meta: `${meta} · ${t('остался в группе')}` } : { meta, button: 'get' }
  if (s.sent || mode === 'local') return { meta }
  if (mode === 'old') return { meta: `${meta} · ${t('только здесь: нужен сервер новее')}` }
  if (s.error) return { meta: t('есть только на этом устройстве'), bad: true, why: s.error, button: 'retry' }
  return { meta: `${meta} · ${t('ждёт отправки')}` }
}

/** Имена через запятую, длинный список обрезан. */
export function nameList(names: string[]): string {
  const head = names.slice(0, 5).join(', ')
  return names.length > 5 ? t('{names} и ещё {n}', { names: head, n: names.length - 5 }) : head
}

export function askText(a: AttachAsk): string {
  const parts = []
  if (a.local_only) parts.push(t('Эта запись не уходит на другие устройства, а заметка видна всей группе.'))
  if (a.big) parts.push(t('«{name}» весит {size}. Залить в хранилище группы?', { name: a.big.name, size: bytesLabel(a.big.size) }))
  return parts.join(' ')
}

/**
 * Вставляют файлы, а не текст. Файловые менеджеры кладут рядом с файлами их
 * имена или пути (macOS, Linux), а браузеры и Office рядом с картинкой —
 * настоящий текст, и он важнее.
 */
export function pastesFiles(text: string, names: string[]): boolean {
  const lines = text.split(/\r\n?|\n/).filter((l) => l.trim() !== '')
  if (!lines.length) return names.length > 0
  if (lines.every((l) => l.startsWith('file://'))) return true
  return names.length > 0 && lines.every((l) => names.includes(l.replace(/[\\/]+$/, '').split(/[\\/]/).pop()!))
}
