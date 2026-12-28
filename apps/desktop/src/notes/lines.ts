// Строки заметки, как их отдаёт и принимает Rust (`notes.rs`).

export interface SourceApp {
  name: string
  icon: string | null
}

export interface Line {
  /** 16 hex, уникален в пределах заметки. */
  id: string
  kind: number
  text: string
  done: boolean
  /** Метки строки: редактор возвращает их как есть. */
  ext: string
  app: SourceApp | null
  /** С какого устройства этот вариант строки; null — обычная строка. */
  conflict: string | null
}

/** Виды строк, как `note::kind` в clipwire-core. */
export const KIND = { text: 0, task: 1, clip: 2 } as const

export function newId(): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(8)), (b) => b.toString(16).padStart(2, '0')).join('')
}

export function newLine(kind: number, text: string): Line {
  return { id: newId(), kind, text, done: false, ext: '', app: null, conflict: null }
}

export function sameLines(a: Line[], b: Line[]): boolean {
  return (
    a.length === b.length &&
    a.every((x, i) => {
      const y = b[i]
      return (
        x.id === y.id &&
        x.kind === y.kind &&
        x.text === y.text &&
        x.done === y.done &&
        x.ext === y.ext &&
        x.conflict === y.conflict
      )
    })
  )
}

/** В заметке ничего нет. Строка незнакомого вида пустой не считается. */
export function isBlank(lines: Line[]): boolean {
  return lines.every((l) => l.kind <= KIND.clip && l.text.trim() === '')
}

/**
 * Сколько байт текста и меток помещается в заметку. Предел — 256 КБ вместе с
 * шифрованием и служебными полями (`MAX_NOTE_BYTES` в clipwire-core), запас
 * оставлен на них и на пометки слияния.
 */
export const NOTE_ROOM = 252 * 1024

const utf8 = new TextEncoder()

/** Размер строк в заметке, с округлением вверх. `ext` приходит в base64. */
export function noteSize(lines: Line[]): number {
  return lines.reduce((n, l) => n + utf8.encode(l.text).length + Math.ceil(l.ext.length * 0.75) + 24, 0)
}
