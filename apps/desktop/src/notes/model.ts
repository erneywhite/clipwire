// Документ редактора заметок (ProseMirror) и правки в нём. Каждая строка
// заметки — узел верхнего уровня со своим id: по ним сливаются правки с
// разных устройств. Разметка в документ не попадает, её рисуют декорации.
import { baseKeymap, chainCommands, exitCode, newlineInCode } from 'prosemirror-commands'
import { history, redo, undo } from 'prosemirror-history'
import { keymap } from 'prosemirror-keymap'
import { Fragment, Schema, Slice, type Node } from 'prosemirror-model'
import {
  EditorState,
  NodeSelection,
  Plugin,
  PluginKey,
  Selection,
  TextSelection,
  type Command,
  type Transaction,
} from 'prosemirror-state'
import { Decoration, DecorationSet } from 'prosemirror-view'
import { findDue, without, type Due, type Found } from './due.ts'
import { t } from '../lib/i18n.ts'
import { KIND, newId, newLine, type Line } from './lines.ts'
import { inline, parse, serialize } from './md.ts'

const attrs = { id: { default: '' }, ext: { default: '' }, conflict: { default: null }, done: { default: false }, due: { default: null }, snooze: { default: null } }

export const schema = new Schema({
  nodes: {
    doc: { content: 'block+' },
    line: {
      group: 'block',
      content: 'text*',
      // Вид хранится: незнакомый (из новой версии) показывается текстом и
      // возвращается каким был.
      attrs: { ...attrs, kind: { default: KIND.text } },
      parseDOM: [{ tag: 'p' }, { tag: 'li' }, { tag: 'div' }],
      toDOM: () => ['p', 0],
    },
    task: { group: 'block', content: 'text*', attrs, toDOM: () => ['p', 0] },
    clip: {
      group: 'block',
      content: 'text*',
      code: true,
      defining: true,
      attrs: { ...attrs, app: { default: null } },
      parseDOM: [{ tag: 'pre', preserveWhitespace: 'full' }],
      toDOM: () => ['pre', 0],
    },
    // Файл или картинка: содержимого в документе нет, рисует FileLayer.
    file: {
      group: 'block',
      atom: true,
      selectable: true,
      draggable: false,
      attrs: { ...attrs, text: { default: '' }, file: { default: null } },
      toDOM: () => ['div'],
    },
    text: {},
  },
})

const { line, task, clip, file } = schema.nodes

function toNode(l: Line): Node {
  const text = l.text ? schema.text(l.text) : null
  const a = { id: l.id, ext: l.ext, conflict: l.conflict, done: l.done, due: l.due, snooze: l.snooze }
  if (l.kind === KIND.task) return task.create(a, text)
  if (l.kind === KIND.clip) return clip.create({ ...a, app: l.app }, text)
  if (l.file) return file.create({ ...a, text: l.text, file: l.file })
  return line.create({ ...a, kind: l.kind }, text)
}

export function toDoc(lines: Line[]): Node {
  return schema.node('doc', null, (lines.length ? lines : [newLine(KIND.text, '')]).map(toNode))
}

/** В заметке из одних файлов курсору негде встать, и он выбрал бы файл. */
const onlyFiles = (lines: Line[]) => lines.length > 0 && lines.every((l) => l.file)

function toLine(n: Node): Line {
  const { id, ext, conflict, done, due, snooze } = n.attrs
  const kind = n.type === task ? KIND.task : n.type === clip ? KIND.clip : n.type === file ? KIND.file : n.attrs.kind
  const text = n.type === file ? n.attrs.text : n.textContent
  return { id, kind, text, done, ext, app: n.attrs.app ?? null, conflict, due, snooze, file: n.attrs.file ?? null }
}

export function toLines(doc: Node): Line[] {
  const out: Line[] = []
  doc.forEach((n) => out.push(toLine(n)))
  return out
}

/**
 * У каждой строки свой id: вставка и перетаскивание могут его повторить.
 * Перевод строки бывает только внутри блока: остаток блока, попавший в
 * обычную строку, расходится по строкам заметки.
 */
const ids = new Plugin({
  appendTransaction(trs, _old, state) {
    if (!trs.some((t) => t.docChanged)) return null
    const seen = new Set<string>()
    const tr = state.tr
    state.doc.forEach((n, pos) => {
      const id: string = n.attrs.id
      if (id && !seen.has(id)) {
        seen.add(id)
        return
      }
      const kind = n.type === line ? { kind: KIND.text } : {}
      // Файл лежит в `ext`: без него строка осталась бы именем.
      const ext = n.type === file ? n.attrs.ext : ''
      tr.setNodeMarkup(pos, null, { ...n.attrs, ...kind, id: newId(), ext, conflict: null, due: null, snooze: null })
    })
    if (!trs.some((t) => t.getMeta('remote'))) {
      const breaks: [number, Node][] = []
      state.doc.forEach((n, pos) => {
        // Незнакомый вид (из новой версии) может быть и многострочным.
        if (n.type === clip || (n.type === line && n.attrs.kind !== KIND.text)) return
        const text = n.textContent
        for (let i = text.indexOf('\n'); i >= 0; i = text.indexOf('\n', i + 1)) breaks.push([pos + 1 + i, n])
      })
      // С конца: места перед разрезом не сдвигаются.
      for (const [pos, n] of breaks.reverse()) {
        tr.delete(pos, pos + 1).split(pos, 1, [{ type: n.type, attrs: { id: newId() } }])
      }
    }
    return tr.docChanged ? tr : null
  },
})

/** Разметка в строках. Строка с курсором показывается исходным текстом. */
export const markup = new PluginKey<boolean>('markup')

/** Строка (её id), под которой открыт выбор срока. */
export const picking = new PluginKey<string | null>('picking')

const pickPlugin = new Plugin<string | null>({
  key: picking,
  state: { init: () => null, apply: (tr, v) => (tr.getMeta(picking) !== undefined ? tr.getMeta(picking) : v) },
})

/** Срок, написанный словами в строке с курсором, у которой срока ещё нет. */
export function suggestion(state: EditorState): (Found & { pos: number }) | null {
  const { $from, empty } = state.selection
  if (!empty || !$from.depth) return null
  const n = $from.parent
  if (isBlock(n) || n.attrs.due || n.attrs.done || (n.type === line && n.attrs.kind !== KIND.text)) return null
  const found = findDue(n.textContent)
  return found && { ...found, pos: $from.before() }
}

/** Поставить строке срок (она становится пунктом) или убрать его. */
export function setDue(state: EditorState, pos: number, due: Due | null, cut: Found['cut'] = []): Transaction {
  const tr = state.tr
  const n = state.doc.nodeAt(pos)!
  const rest = without(n.textContent, cut)
  // Кроме срока в строке ничего нет: пустой пункт никому не нужен.
  if (cut.length && rest) {
    tr.insertText(rest, pos + 1, pos + 1 + n.content.size)
    tr.setSelection(TextSelection.create(tr.doc, pos + 1 + rest.length))
  }
  // Пункт меняется по одному атрибуту: отмена иначе вернула бы и старый `ext`
  // поверх меток, которые тем временем пришли с другого устройства.
  if (n.type === task) return tr.setNodeAttribute(pos, 'due', due).setNodeAttribute(pos, 'snooze', null)
  const { id, ext, conflict, done } = n.attrs
  return tr.setNodeMarkup(pos, due ? task : null, { ...(due ? {} : n.attrs), id, ext, conflict, done, due, snooze: null })
}

const acceptDue: Command = (state, dispatch) => {
  const s = suggestion(state)
  if (!s) return false
  dispatch?.(setDue(state, s.pos, s.due, s.cut).scrollIntoView())
  return true
}

export interface Labels {
  link: string
  /** Подпись подсказки срока. */
  due: (due: Due) => string
  /** Сюда редактор рисует выбор срока. */
  pick: HTMLElement
  conflict: (device: string) => string
  clear: string
}

export { acceptDue }

function decorate(state: EditorState, labels: Labels): DecorationSet {
  const focused = markup.getState(state)
  const { from, to } = state.selection
  const out: Decoration[] = []
  const pick = picking.getState(state)
  const hint = focused && !pick ? suggestion(state) : null
  state.doc.forEach((n, pos) => {
    const end = pos + n.nodeSize
    if (n.attrs.conflict !== null) {
      const note = () => {
        const b = document.createElement('button')
        b.className = 'clash'
        b.type = 'button'
        b.contentEditable = 'false'
        b.dataset.pos = String(pos)
        b.title = labels.clear
        b.textContent = labels.conflict(n.attrs.conflict)
        return b
      }
      out.push(Decoration.widget(end, note, { side: -1, key: `clash-${n.attrs.id}-${pos}` }))
    }
    if (pick === n.attrs.id) {
      out.push(Decoration.widget(end, () => labels.pick, { side: -1, key: 'pick', stopEvent: () => true, ignoreSelection: true }))
    }
    if (hint?.pos === pos) {
      for (const [a, b] of hint.cut) out.push(Decoration.inline(pos + 1 + a, pos + 1 + b, { class: 'due-word' }))
      const text = labels.due(hint.due)
      const chip = () => {
        const b = document.createElement('button')
        b.className = 'due-hint'
        b.type = 'button'
        b.contentEditable = 'false'
        const key = document.createElement('kbd')
        key.textContent = 'Tab'
        b.append(text, key)
        return b
      }
      out.push(Decoration.widget(end, chip, { side: -1, key: `due-${pos}-${text}` }))
    }
    if (isBlock(n)) return
    const active = focused && from < end && to > pos
    for (const t of inline(n.textContent)) {
      const at = pos + 1
      const link = t.kind === 'link' ? { title: `${t.href}\n${labels.link}` } : {}
      out.push(Decoration.inline(at + t.from, at + t.to, { class: `md-${t.kind}`, ...link }))
      for (const [a, b] of t.marks) {
        out.push(Decoration.inline(at + a, at + b, { class: active ? 'md-mark' : 'md-mark md-off' }))
      }
    }
  })
  return DecorationSet.create(state.doc, out)
}

function markupPlugin(labels: Labels) {
  return new Plugin<boolean>({
    key: markup,
    state: { init: () => false, apply: (tr, v) => tr.getMeta(markup) ?? v },
    props: {
      decorations: (s) => decorate(s, labels),
      handleDOMEvents: {
        focus: (v) => void v.dispatch(v.state.tr.setMeta(markup, true)),
        blur: (v) => void v.dispatch(v.state.tr.setMeta(markup, false)),
      },
    },
  })
}

/** Сменить вид строки, в которой курсор; id и метки остаются. */
function turn(tr: Transaction, pos: number, to: typeof line, extra: object = {}): Transaction {
  const n = tr.doc.nodeAt(pos)!
  const kind = to === line ? { kind: KIND.text } : {}
  const { id, ext, conflict } = n.attrs
  return tr.setNodeMarkup(pos, to, { id, ext, conflict, done: false, ...kind, ...extra })
}

/** Место после строки с концом выделения; у «выделить всё» — конец заметки. */
function after({ doc, selection: { $to } }: EditorState): number {
  return $to.depth ? $to.after() : $to.pos
}

/** Новая пустая строка на месте `pos`, курсор в ней. */
function openLine(tr: Transaction, pos: number, type: typeof line = line): Transaction {
  tr.insert(pos, type.create({ id: newId() }))
  return tr.setSelection(TextSelection.create(tr.doc, pos + 1)).scrollIntoView()
}

const isBlock = (n: Node) => n.type === clip || n.type === file

/** Выбранный файл или картинка. */
export function pickedFile(state: EditorState): Node | null {
  const s = state.selection
  return s instanceof NodeSelection && s.node.type === file ? s.node : null
}

/** Строка под выбранным файлом: набранное встаёт туда, а не вместо файла. */
export function lineAfterFile(state: EditorState, text = ''): Transaction {
  const tr = openLine(state.tr, state.selection.to)
  return text ? tr.insertText(text) : tr
}

/** Убрать строку файла. Вместо выбранного соседний не выбирается: следующий Backspace стёр бы и его. */
export function removeFile(state: EditorState, pos: number): Transaction {
  const tr = state.tr.delete(pos, pos + state.doc.nodeAt(pos)!.nodeSize)
  if (!pickedFile(state) || state.selection.from !== pos) return tr
  const s = tr.selection
  return s instanceof NodeSelection && s.node.type === file ? openLine(tr, pos) : tr.scrollIntoView()
}

/** Под последним блоком нет строки, куда встать курсору: завести её. */
export const lineBelow: Command = (state, dispatch) => {
  if (!isBlock(state.doc.lastChild!)) return false
  dispatch?.(openLine(state.tr, state.doc.content.size))
  return true
}

/** Стрелка вниз или вправо с конца последнего блока. */
const leaveDown =
  (dir: 'down' | 'right'): Command =>
  (state, dispatch, view) => {
    const { $from, $to, empty } = state.selection
    if (pickedFile(state)) return $to.pos === state.doc.content.size && lineBelow(state, dispatch)
    if (!empty || $from.after() !== state.doc.content.size || $from.parent.type !== clip) return false
    const edge = dir === 'down' ? view?.endOfTextblock('down') : $from.parentOffset === $from.parent.content.size
    return edge ? lineBelow(state, dispatch) : false
  }

/** Стрелка вверх из блока в самом начале заметки. */
const leaveUp: Command = (state, dispatch, view) => {
  const { $from, empty } = state.selection
  if (pickedFile(state) && $from.pos === 0) {
    dispatch?.(openLine(state.tr, 0))
    return true
  }
  if (!empty || $from.before() !== 0 || $from.parent.type !== clip || !view?.endOfTextblock('up')) return false
  dispatch?.(openLine(state.tr, 0))
  return true
}

/**
 * Backspace в начале и Delete в конце не склеивают блок с соседом: пустой
 * сосед убирается, к непустому переходит курсор.
 */
const keepClip =
  (dir: -1 | 1): Command =>
  (state, dispatch) => {
    const { $from, empty } = state.selection
    if (pickedFile(state)) {
      dispatch?.(removeFile(state, $from.pos))
      return true
    }
    const n = $from.parent
    if (!empty || $from.parentOffset !== (dir < 0 ? 0 : n.content.size)) return false
    const edge = dir < 0 ? $from.before() : $from.after()
    const near = dir < 0 ? state.doc.resolve(edge).nodeBefore : state.doc.resolve(edge).nodeAfter
    if (!near || (n.type !== clip && !isBlock(near))) return false
    const tr = state.tr
    if (near.type === file) {
      // Файл сначала выбирается, удаляет его второе нажатие. Пустая строка
      // между ними при этом уходит.
      if (n.content.size === 0 && state.doc.childCount > 1 && n.type !== task) tr.delete($from.before(), $from.after())
      tr.setSelection(NodeSelection.create(tr.doc, dir < 0 ? edge - near.nodeSize : tr.mapping.map(edge)))
      dispatch?.(tr.scrollIntoView())
      return true
    }
    if (near.content.size === 0) tr.delete(Math.min(edge, edge + dir * near.nodeSize), Math.max(edge, edge + dir * near.nodeSize))
    else {
      tr.setSelection(TextSelection.create(tr.doc, edge + dir))
      if (n.content.size === 0) tr.delete($from.before(), $from.after())
    }
    dispatch?.(tr.scrollIntoView())
    return true
  }

/** Кнопка «Пункт»: выделенные строки становятся пунктами или обратно. */
export const toggleTask: Command = (state, dispatch) => {
  const { from, to } = state.selection
  const found: [number, Node][] = []
  state.doc.nodesBetween(from, to, (n, pos) => {
    if (n.type === line || n.type === task) found.push([pos, n])
    return false
  })
  if (!found.length) {
    // Курсор в блоке: сам он пунктом не станет, пункт встаёт под ним.
    dispatch?.(openLine(state.tr, after(state), task))
    return true
  }
  const next = found.every(([, n]) => n.type === task) ? line : task
  const tr = state.tr
  for (const [pos, n] of found) if (n.type !== next) turn(tr, pos, next)
  dispatch?.(tr)
  return true
}

const enter: Command = (state, dispatch) => {
  const { $from, $to } = state.selection
  const n = $from.parent
  if (n.type === clip) {
    if (state.selection.empty && $from.parentOffset === 0 && n.content.size > 0) {
      dispatch?.(openLine(state.tr, $from.before()))
      return true
    }
    // Две пустые строки подряд в конце заканчивают блок.
    const end = $from.parentOffset === n.content.size && state.selection.empty
    if (!end || !n.textContent.endsWith('\n\n')) return newlineInCode(state, dispatch)
    const tr = state.tr.delete($from.pos - 2, $from.pos)
    dispatch?.(openLine(tr, tr.mapping.map($from.after())))
    return true
  }
  if (pickedFile(state)) {
    dispatch?.(openLine(state.tr, $to.pos))
    return true
  }
  if (!$from.depth) {
    // Выделено всё: Enter, как в любом редакторе, оставляет пустую строку.
    const tr = state.tr.replaceWith(0, state.doc.content.size, line.create({ id: newId() }))
    dispatch?.(tr.setSelection(TextSelection.create(tr.doc, 1)))
    return true
  }
  const start = $from.before()
  if (state.selection.empty && /^`{3,}[^`]*$/.test(n.textContent)) {
    const tr = state.tr.delete($from.start(), $from.end())
    dispatch?.(turn(tr, start, clip).scrollIntoView())
    return true
  }
  if (n.type === task && n.content.size === 0) {
    dispatch?.(turn(state.tr, start, line))
    return true
  }
  if (!$from.sameParent($to)) return false
  const type = n.type
  const fresh = { id: newId() }
  const tr = state.tr.deleteSelection()
  if ($from.parentOffset === 0 && tr.doc.nodeAt(start)!.content.size > 0) {
    // Курсор в начале: новая строка встаёт сверху, а текст остаётся со
    // своим id и галкой.
    tr.insert(start, type.create(fresh))
  } else {
    tr.split($from.pos, 1, [{ type, attrs: fresh }])
  }
  dispatch?.(tr.scrollIntoView())
  return true
}

/** Backspace в начале пункта или пустого блока делает его обычной строкой. */
const backspace: Command = (state, dispatch) => {
  const { $from, empty } = state.selection
  const n = $from.parent
  if (!empty || $from.parentOffset > 0) return false
  if (n.type !== task && !(n.type === clip && n.content.size === 0)) return false
  dispatch?.(turn(state.tr, $from.before(), line))
  return true
}

export type Mark = 'bold' | 'code' | 'link'

/** Слово вокруг курсора; `null` — курсор не в слове. */
function wordAt(text: string, at: number): [number, number] | null {
  const from = at - /[\p{L}\p{N}_-]*$/u.exec(text.slice(0, at))![0].length
  const to = at + /^[\p{L}\p{N}_-]*/u.exec(text.slice(at))![0].length
  return from < to ? [from, to] : null
}

/** Знаки вокруг кода: в самом тексте такой подряд идущей серии быть не должно. */
function fence(text: string): string {
  return '`'.repeat(Math.max(0, ...(text.match(/`+/g) ?? []).map((x) => x.length)) + 1)
}

/**
 * Жирный, код или ссылка: разметить выделенное, слово под курсором или снять
 * уже стоящую разметку. В блоке кода разметки нет, там команда не работает.
 */
export const format =
  (mark: Mark): Command =>
  (state, dispatch) => {
    const { from, to, empty } = state.selection
    const parts: { pos: number; text: string; a: number; b: number }[] = []
    const rows: { pos: number; node: Node }[] = []
    let plainLines = true
    state.doc.nodesBetween(from, to, (n, pos) => {
      if (n.type !== line && n.type !== task) {
        plainLines = false
        return false
      }
      // Выделение кончается в самом начале строки (Shift+↓): она ни при чём.
      if (!empty && to === pos + 1 && from < pos) return false
      plainLines &&= n.type === line && n.attrs.kind === KIND.text
      rows.push({ pos, node: n })
      let [a, b] = [Math.max(0, from - pos - 1), Math.min(n.content.size, to - pos - 1)]
      const text = n.textContent
      // «** слово **» жирным не считается: пробелы по краям остаются снаружи.
      while (a < b && /\s/.test(text[a])) a++
      while (a < b && /\s/.test(text[b - 1])) b--
      if (empty || a < b) parts.push({ pos: pos + 1, text, a, b })
      return false
    })
    if (!parts.length) return false
    const tr = state.tr

    // Несколько обычных строк кодом — это блок.
    if (mark === 'code' && parts.length > 1 && plainLines) {
      const [first, last] = [rows[0], rows[rows.length - 1]]
      const text = rows.map((r) => r.node.textContent).join('\n')
      const at = first.pos
      const { id, ext } = first.node.attrs
      tr.replaceWith(at, last.pos + last.node.nodeSize, clip.create({ id, ext }, schema.text(text)))
      tr.setSelection(TextSelection.create(tr.doc, at + 1 + text.length))
      dispatch?.(tr.scrollIntoView())
      return true
    }

    // Второе нажатие «Ссылка»: адрес ещё пустой, и разбор её ссылкой не считает.
    const blank = (text: string) =>
      [...text.matchAll(/\[([^\]\n]+)\]\(https?:\/\/\)/g)].map((m) => {
        const [from, to, close] = [m.index, m.index + m[0].length, m.index + 1 + m[1].length]
        return { kind: 'link', from, to, marks: [[from, from + 1], [close, to]] as [number, number][] }
      })
    const tokens = (text: string) => (mark === 'link' ? [...blank(text), ...inline(text)] : inline(text))
    const inside = parts.map((p) => tokens(p.text).find((x) => x.kind === mark && x.marks.length > 0 && x.from <= p.a && p.b <= x.to))
    if (inside.every(Boolean)) {
      parts.forEach((p, i) => {
        for (const [a, b] of [...inside[i]!.marks].reverse()) tr.delete(tr.mapping.map(p.pos + a), tr.mapping.map(p.pos + b))
      })
      dispatch?.(tr)
      return true
    }

    if (mark === 'link') {
      // Ссылка одна: из первой выделенной строки.
      const p = parts[0]
      const [a, b] = p.a < p.b ? [p.a, p.b] : (wordAt(p.text, p.a) ?? [p.a, p.a])
      const picked = p.text.slice(a, b)
      const isUrl = /^https?:\/\/\S+$/.test(picked)
      const label = isUrl || !picked ? t('текст') : picked
      const url = isUrl ? picked : 'https://'
      tr.insertText(`[${label}](${url})`, p.pos + a, p.pos + b)
      // Выделено то, что осталось вписать.
      const start = p.pos + a + (label === picked ? label.length + 3 : 1)
      tr.setSelection(TextSelection.create(tr.doc, start, start + (label === picked ? url : label).length))
      dispatch?.(tr.scrollIntoView())
      return true
    }

    let picked: [number, number] | null = null
    parts.forEach((p, i) => {
      if (inside[i]) return
      const [a, b] = p.a < p.b ? [p.a, p.b] : (wordAt(p.text, p.a) ?? [p.a, p.a])
      const sign = mark === 'bold' ? '**' : fence(p.text.slice(a, b))
      const [x, y] = [tr.mapping.map(p.pos + a), tr.mapping.map(p.pos + b)]
      // Второе нажатие убирает пустую пару, в которую ничего не вписали.
      if (a === b && p.text.slice(a - sign.length, a) === sign && p.text.slice(a, a + sign.length) === sign) {
        tr.delete(x - sign.length, x + sign.length)
        return
      }
      tr.insertText(sign, y).insertText(sign, x)
      picked = [x + sign.length, y + sign.length]
      if (empty && a < b) picked = [picked[0] + p.a - a, picked[0] + p.a - a]
    })
    if (parts.length === 1 && picked) tr.setSelection(TextSelection.create(tr.doc, picked[0], picked[1]))
    dispatch?.(tr.scrollIntoView())
    return true
  }

const BOX = /^(?:[-*] )?\[([ xX]?)\] /

/** «[]», «[ ]» или «- [x]» и пробел в начале строки делают пункт. */
export function typeBox(state: EditorState, text: string): Transaction | null {
  const { $from, empty } = state.selection
  if (!empty || $from.parent.type !== line) return null
  // Текст приходит и по букве, и куском (автозамена, экранная клавиатура).
  const before = $from.parent.textContent.slice(0, $from.parentOffset)
  const m = BOX.exec(before + text)
  if (!m || BOX.test(before)) return null
  const rest = (before + text).slice(m[0].length)
  const tr = state.tr.insertText(rest, $from.start(), $from.pos)
  return turn(tr, $from.before(), task, { done: /x/i.test(m[1]) })
}

/** Вставка текста: внутри блока как есть, иначе строками заметки. */
export function pasteText(state: EditorState, text: string): Transaction {
  const lines = parse(text)
  if (pickedFile(state)) {
    // Текст встаёт под файлом, а не вместо него.
    const at = state.selection.to
    const tr = state.tr.insert(at, lines.map(toNode))
    return tr.setSelection(Selection.near(tr.doc.resolve(tr.mapping.map(at)), -1)).scrollIntoView()
  }
  const { $from, $to } = state.selection
  if ($from.sameParent($to) && $from.parent.type === clip) {
    return state.tr.insertText(text.replace(/\r\n?/g, '\n')).scrollIntoView()
  }
  if (lines.length === 1 && lines[0].kind === KIND.text) {
    return state.tr.insertText(lines[0].text).scrollIntoView()
  }
  // Крайние обычные строки продолжают ту, куда вставляют.
  const open = (l: Line) => (l.kind === KIND.text ? 1 : 0)
  const nodes = Fragment.from(lines.map(toNode))
  const tr = state.tr.replaceSelection(new Slice(nodes, open(lines[0]), open(lines[lines.length - 1])))
  const { $from: cur } = tr.selection
  const end = tr.doc.content.size
  if (cur.parent.type === clip && cur.after() === end) return openLine(tr, end)
  return tr.scrollIntoView()
}

export function copyText(slice: Slice): string {
  const out: Line[] = []
  slice.content.forEach((n) => out.push(toLine(n)))
  // Кусок одной строки копируется без значков пункта и блока.
  return out.length === 1 && slice.openStart > 0 ? out[0].text : serialize(out)
}

/** Вставка из буфера или файлы после строки с курсором, а пустую строку — вместо неё. */
export function addClip(state: EditorState, l: Line | Line[]): Transaction {
  const { $to } = state.selection
  const n = $to.parent
  const at = after(state)
  const tr = state.tr
  const add = Fragment.from([l].flat().map(toNode))
  const from = n.type === line && n.content.size === 0 ? $to.before() : at
  tr.replaceWith(from, at, add)
  // Под вставкой всегда есть куда писать дальше.
  const end = from + add.size
  const next = tr.doc.nodeAt(end)
  if (!next || isBlock(next)) return openLine(tr, end)
  return tr.setSelection(TextSelection.create(tr.doc, end + 1)).scrollIntoView()
}

/**
 * Показать версию с другого устройства. Меняется только отличающийся кусок:
 * курсор и отмена своих правок остаются на месте.
 */
export function replaceDoc(state: EditorState, lines: Line[]): Transaction | null {
  // Строка, которую под файлами завёл createState: в самой заметке её нет.
  const last = state.doc.lastChild!
  const room = onlyFiles(lines) && last.type === line && !last.content.size
  const doc = toDoc(room ? [...lines, toLine(last)] : lines)
  const next = doc.content
  // Сначала срок, галка и метки: замена всей строки увела бы из неё курсор и
  // стёрла бы отмену набранного.
  const byId = new Map<string, Node>()
  next.forEach((n) => byId.set(n.attrs.id, n))
  const tr = state.tr
  state.doc.forEach((n, pos) => {
    const to = byId.get(n.attrs.id)
    if (to && to.type === n.type && !n.hasMarkup(to.type, to.attrs)) tr.setNodeMarkup(pos, null, to.attrs)
  })
  const cur = tr.doc.content
  const start = cur.findDiffStart(next)
  if (start === null) return tr.docChanged ? tr.setMeta('addToHistory', false) : null
  let { a, b } = cur.findDiffEnd(next)!
  // Одинаковые куски с двух сторон могли перекрыться («aa» → «aaa»).
  const over = start - Math.min(a, b)
  if (over > 0) {
    a += over
    b += over
  }
  return tr.replace(start, a, doc.slice(start, b)).setMeta('addToHistory', false)
}

export function createState(lines: Line[], labels: Labels): EditorState {
  // Пустая строка под файлами сохранится только вместе с правкой.
  const doc = toDoc(onlyFiles(lines) ? [...lines, newLine(KIND.text, '')] : lines)
  return EditorState.create({
    doc,
    // Не atEnd: у заметки, которая кончается файлом, он выбрал бы файл, и
    // первое же Backspace его удалило бы.
    selection: Selection.findFrom(doc.resolve(doc.content.size), -1, true) ?? Selection.atEnd(doc),
    plugins: [
      history(),
      keymap({
        'Mod-z': undo,
        'Mod-y': redo,
        'Shift-Mod-z': redo,
        'Mod-b': format('bold'),
        Tab: acceptDue,
        Enter: enter,
        'Shift-Enter': enter,
        'Mod-Enter': exitCode,
        Backspace: chainCommands(backspace, keepClip(-1), baseKeymap.Backspace),
        'Mod-Backspace': keepClip(-1),
        'Shift-Backspace': keepClip(-1),
        Delete: keepClip(1),
        'Mod-Delete': keepClip(1),
        // То же удаление другими клавишами macOS (macBaseKeymap).
        'Alt-Backspace': keepClip(-1),
        'Alt-Delete': keepClip(1),
        ...(baseKeymap['Ctrl-h'] && {
          'Alt-d': keepClip(1),
          'Ctrl-h': keepClip(-1),
          'Ctrl-d': keepClip(1),
          'Ctrl-Alt-Backspace': keepClip(1),
        }),
        ArrowDown: leaveDown('down'),
        ArrowRight: leaveDown('right'),
        ArrowUp: leaveUp,
      }),
      keymap(baseKeymap),
      ids,
      pickPlugin,
      markupPlugin(labels),
    ],
  })
}
