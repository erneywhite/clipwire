// Документ редактора заметок (ProseMirror) и правки в нём. Каждая строка
// заметки — узел верхнего уровня со своим id: по ним сливаются правки с
// разных устройств. Разметка в документ не попадает, её рисуют декорации.
import { baseKeymap, chainCommands, exitCode, newlineInCode } from 'prosemirror-commands'
import { history, redo, undo } from 'prosemirror-history'
import { keymap } from 'prosemirror-keymap'
import { Fragment, Schema, Slice, type Node } from 'prosemirror-model'
import {
  EditorState,
  Plugin,
  PluginKey,
  TextSelection,
  type Command,
  type Transaction,
} from 'prosemirror-state'
import { Decoration, DecorationSet } from 'prosemirror-view'
import { KIND, newId, newLine, type Line } from './lines.ts'
import { inline, parse, serialize } from './md.ts'

const attrs = { id: { default: '' }, ext: { default: '' }, conflict: { default: null }, done: { default: false } }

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
    text: {},
  },
})

const { line, task, clip } = schema.nodes

function toNode(l: Line): Node {
  const text = l.text ? schema.text(l.text) : null
  const a = { id: l.id, ext: l.ext, conflict: l.conflict, done: l.done }
  if (l.kind === KIND.task) return task.create(a, text)
  if (l.kind === KIND.clip) return clip.create({ ...a, app: l.app }, text)
  return line.create({ ...a, kind: l.kind }, text)
}

export function toDoc(lines: Line[]): Node {
  return schema.node('doc', null, (lines.length ? lines : [newLine(KIND.text, '')]).map(toNode))
}

function toLine(n: Node): Line {
  const { id, ext, conflict, done } = n.attrs
  const kind = n.type === task ? KIND.task : n.type === clip ? KIND.clip : n.attrs.kind
  return { id, kind, text: n.textContent, done, ext, app: n.attrs.app ?? null, conflict }
}

export function toLines(doc: Node): Line[] {
  const out: Line[] = []
  doc.forEach((n) => out.push(toLine(n)))
  return out
}

/** У каждой строки свой id: вставка и перетаскивание могут его повторить. */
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
      tr.setNodeMarkup(pos, null, { ...n.attrs, ...kind, id: newId(), ext: '', conflict: null })
    })
    return tr.docChanged ? tr : null
  },
})

/** Разметка в строках. Строка с курсором показывается исходным текстом. */
export const markup = new PluginKey<boolean>('markup')

export interface Labels {
  link: string
  conflict: (device: string) => string
  clear: string
}

function decorate(state: EditorState, labels: Labels): DecorationSet {
  const focused = markup.getState(state)
  const { from, to } = state.selection
  const out: Decoration[] = []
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
    if (n.type === clip) return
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

/** Кнопка «Пункт»: выделенные строки становятся пунктами или обратно. */
export const toggleTask: Command = (state, dispatch) => {
  const { from, to } = state.selection
  const found: [number, Node][] = []
  state.doc.nodesBetween(from, to, (n, pos) => {
    if (n.type === line || n.type === task) found.push([pos, n])
    return false
  })
  if (!found.length) return false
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
    // Две пустые строки подряд в конце заканчивают блок.
    const end = $from.parentOffset === n.content.size && state.selection.empty
    if (!end || !n.textContent.endsWith('\n\n')) return newlineInCode(state, dispatch)
    const tr = state.tr.delete($from.pos - 2, $from.pos)
    const after = tr.mapping.map($from.after())
    tr.insert(after, line.create({ id: newId() }))
    dispatch?.(tr.setSelection(TextSelection.create(tr.doc, after + 1)).scrollIntoView())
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

/** Ctrl+B: обернуть выделенное в ** или снять. */
const bold: Command = (state, dispatch) => {
  const { $from, $to, from, to, empty } = state.selection
  if (empty || !$from.sameParent($to) || $from.parent.type === clip) return false
  const text = $from.parent.textContent
  const [a, b] = [$from.parentOffset, $to.parentOffset]
  const tr = state.tr
  if (text.slice(a - 2, a) === '**' && text.slice(b, b + 2) === '**') {
    tr.delete(to, to + 2).delete(from - 2, from)
  } else {
    tr.insertText('**', to).insertText('**', from)
    tr.setSelection(TextSelection.create(tr.doc, from + 2, to + 2))
  }
  dispatch?.(tr)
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
  return state.tr.replaceSelection(new Slice(nodes, open(lines[0]), open(lines[lines.length - 1]))).scrollIntoView()
}

export function copyText(slice: Slice): string {
  const out: Line[] = []
  slice.content.forEach((n) => out.push(toLine(n)))
  // Кусок одной строки копируется без значков пункта и блока.
  return out.length === 1 && slice.openStart > 0 ? out[0].text : serialize(out)
}

/** Вставка из буфера после строки с курсором, а пустую строку — вместо неё. */
export function addClip(state: EditorState, l: Line): Transaction {
  const { $to } = state.selection
  const n = $to.parent
  const at = $to.after()
  const tr = state.tr
  const node = toNode(l)
  if (n.type === line && n.content.size === 0) tr.replaceWith($to.before(), at, node)
  else tr.insert(at, node)
  // Под вставкой всегда есть куда писать дальше.
  const end = tr.doc.content.size
  if (tr.doc.lastChild!.type === clip) tr.insert(end, line.create({ id: newId() }))
  return tr.setSelection(TextSelection.create(tr.doc, tr.doc.content.size - 1)).scrollIntoView()
}

/**
 * Показать версию с другого устройства. Меняется только отличающийся кусок:
 * курсор и отмена своих правок остаются на месте.
 */
export function replaceDoc(state: EditorState, lines: Line[]): Transaction | null {
  const next = toDoc(lines).content
  const cur = state.doc.content
  const start = cur.findDiffStart(next)
  if (start === null) return null
  let { a, b } = cur.findDiffEnd(next)!
  // Одинаковые куски с двух сторон могли перекрыться («aa» → «aaa»).
  const over = start - Math.min(a, b)
  if (over > 0) {
    a += over
    b += over
  }
  const doc = toDoc(lines)
  return state.tr.replace(start, a, doc.slice(start, b)).setMeta('addToHistory', false)
}

export function createState(lines: Line[], labels: Labels): EditorState {
  const doc = toDoc(lines)
  return EditorState.create({
    doc,
    selection: TextSelection.atEnd(doc),
    plugins: [
      history(),
      keymap({
        'Mod-z': undo,
        'Mod-y': redo,
        'Shift-Mod-z': redo,
        'Mod-b': bold,
        Enter: enter,
        'Shift-Enter': enter,
        'Mod-Enter': exitCode,
        Backspace: chainCommands(backspace, baseKeymap.Backspace),
      }),
      keymap(baseKeymap),
      ids,
      markupPlugin(labels),
    ],
  })
}
