// Лёгкий Markdown заметок: `код`, **жирный**, ссылки, пункты и блоки кода.
// В заметке лежит исходный текст, разметка только меняет показ, поэтому
// разбор отдаёт места в тексте, а не HTML.
import { KIND, newLine, type Line } from './lines.ts'

export interface Token {
  kind: 'code' | 'bold' | 'link'
  from: number
  to: number
  /** Служебные символы: их не видно, пока в строке нет курсора. */
  marks: [number, number][]
  href?: string
}

// Без просмотра назад («?» и «<=» после скобки): в WebKit старых macOS такое выражение — ошибка,
// и не открылось бы всё окно.
const INLINE =
  /(`+)([^`]|[^`].*?[^`])\1(?!`)|\*\*(\S|\S.*?\S)\*\*|\[([^\]\n]+)\]\((https?:\/\/[^\s)]+)\)|https?:\/\/[^\s<>"'`]+/g

/**
 * Длиннее строка показывается как есть. Поиск пар квадратичный: 30 КБ из
 * одних «[» разбирались 0,7 с, и так на каждую клавишу.
 */
const INLINE_MAX = 4000

/** Разметка внутри одной строки. */
export function inline(text: string): Token[] {
  const out: Token[] = []
  if (text.length > INLINE_MAX) return out
  for (const m of text.matchAll(INLINE)) {
    const from = m.index
    let to = from + m[0].length
    if (m[1]) {
      const n = m[1].length
      out.push({ kind: 'code', from, to, marks: [[from, from + n], [to - n, to]] })
    } else if (m[3]) {
      out.push({ kind: 'bold', from, to, marks: [[from, from + 2], [to - 2, to]] })
    } else if (m[4]) {
      const close = from + 1 + m[4].length
      out.push({ kind: 'link', from, to, marks: [[from, from + 1], [close, to]], href: m[5] })
    } else {
      // Точка или скобка после адреса — уже знаки предложения.
      const href = m[0].replace(/[.,;:!?)\]]+$/, '')
      to = from + href.length
      out.push({ kind: 'link', from, to, marks: [], href })
    }
  }
  return out
}

/** Текст без служебных символов — для списка заметок. */
export function plain(text: string): string {
  let out = ''
  let at = 0
  for (const [a, b] of inline(text).flatMap((t) => t.marks)) {
    out += text.slice(at, a)
    at = b
  }
  return out + text.slice(at)
}

const TASK = /^\s*(?:[-*]\s+)?\[([ xX]?)\]\s+(.*)$/
const FENCE = /^(`{3,})[^`]*$/

/** Вставленный текст строками заметки: пункты и блоки кода узнаются. */
export function parse(text: string): Line[] {
  const src = text.replace(/\r\n?/g, '\n').replace(/\n+$/, '').split('\n')
  const out: Line[] = []
  for (let i = 0; i < src.length; i++) {
    const fence = FENCE.exec(src[i])
    const end = fence ? src.indexOf(fence[1], i + 1) : -1
    if (end > 0) {
      out.push(newLine(KIND.clip, src.slice(i + 1, end).join('\n')))
      i = end
      continue
    }
    const task = TASK.exec(src[i])
    if (task) out.push({ ...newLine(KIND.task, task[2]), done: /x/i.test(task[1]) })
    else out.push(newLine(KIND.text, src[i]))
  }
  return out
}

/** Строки заметки текстом: для копирования. `parse` читает его обратно. */
export function serialize(lines: Pick<Line, 'kind' | 'text' | 'done'>[]): string {
  return lines
    .map((l) => {
      if (l.kind === KIND.task) return `- [${l.done ? 'x' : ' '}] ${l.text}`
      if (l.kind !== KIND.clip) return l.text
      const inner = Math.max(2, ...(l.text.match(/`{3,}/g) ?? []).map((s) => s.length))
      const fence = '`'.repeat(inner + 1)
      return `${fence}\n${l.text}\n${fence}`
    })
    .join('\n')
}
