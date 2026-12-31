/// <reference types="node" />
// Заметки: разметка, правки в редакторе, сохранение. Запуск:
// node src/notes/notes.test.ts, как остальные *.test.ts.
import { strict as assert } from 'node:assert'
import { undo } from 'prosemirror-history'
import { AllSelection, NodeSelection, TextSelection, type Command, type EditorState } from 'prosemirror-state'
import { KIND, newLine, NOTE_ROOM, noteSize, sameLines, type Line } from './lines.ts'
import { card, pastesFiles, thumbWidth, type NoteFile } from './files.ts'
import { inline, parse, plain, serialize } from './md.ts'
import { addClip, copyText, createState, format, lineAfterFile, type Mark, pasteText, pickedFile, removeFile, replaceDoc, setDue, suggestion, toLines, toggleTask, typeBox } from './model.ts'
import { NoteSync, type Note, type NoteView } from './sync.ts'

const ln = (id: string, text: string, kind: number = KIND.text, done = false): Line => ({
  ...newLine(kind, text),
  id,
  done,
})
const brief = (s: EditorState | Line[]) =>
  (Array.isArray(s) ? s : toLines(s.doc)).map((l) => `${'-.#'[l.kind] ?? '?'}${l.done ? 'x' : ''}${l.text}`)

// ── Markdown ──
assert.deepEqual(
  inline('см. `a b` и **важно**: https://x.org/a.').map((t) => [t.kind, t.from, t.to, t.href]),
  [['code', 4, 9, undefined], ['bold', 12, 21, undefined], ['link', 23, 38, 'https://x.org/a']],
)
assert.equal(plain('**Дела** и `код`, [сайт](https://x.org)'), 'Дела и код, сайт')
assert.equal(plain('2 ** 3 ** 4, `, []'), '2 ** 3 ** 4, `, []')
assert.equal(inline('[x](javascript:alert(1))').length, 0, 'ссылки только http(s)')
const md = 'Дела\n- [x] раз\n- [ ] два\n```\na\n\n  b\n```\n'
assert.deepEqual(brief(parse(md)), ['-Дела', '.xраз', '.два', '#a\n\n  b'])
assert.equal(serialize(parse(md)), md.trimEnd())
const fenced = [ln('1', 'текст\n```\nещё', KIND.clip)]
assert.deepEqual(brief(parse(serialize(fenced))), brief(fenced), 'блок с ``` внутри')
assert.deepEqual(brief(parse('```\nне закрыт')), ['-```', '-не закрыт'])

// ── Редактор ──
const labels = { link: '', conflict: () => '', clear: '', due: () => '', pick: null as never }
const open = (...l: Line[]) => createState(l, labels)
const at = (s: EditorState, row: number, off: number) => {
  let pos = 1 + off
  for (let i = 0; i < row; i++) pos += s.doc.child(i).nodeSize
  return s.apply(s.tr.setSelection(TextSelection.create(s.doc, pos)))
}
const run = (s: EditorState, cmd: Command) => {
  let out = s
  cmd(s, (tr) => (out = s.applyTransaction(tr).state))
  return out
}
const key = (s: EditorState, name: string, altKey = false) => {
  let out = s
  const view = { state: s, dispatch: (tr: never) => (out = out.applyTransaction(tr).state), endOfTextblock: () => true }
  const ev = { key: name, keyCode: 0, ctrlKey: false, altKey, metaKey: false, shiftKey: false }
  for (const p of s.plugins) if (p.props.handleKeyDown?.call(p, view as never, ev as never)) break
  return out
}
const idsOf = (s: EditorState) => toLines(s.doc).map((l) => l.id)

let s = at(open(ln('a', 'раздва', KIND.task, true), ln('b', 'три')), 0, 3)
s = key(s, 'Enter')
assert.deepEqual(brief(s), ['.xраз', '.два', '-три'], 'новый пункт без галки')
assert.equal(idsOf(s)[0], 'a')
assert.equal(new Set(idsOf(s)).size, 3)
// Enter в начале: текст остаётся со своим id.
s = key(at(open(ln('a', 'раз', KIND.task, true)), 0, 0), 'Enter')
assert.deepEqual(brief(s), ['.', '.xраз'])
assert.equal(idsOf(s)[1], 'a')
// Пустой пункт заканчивает список, Backspace в начале снимает пункт.
assert.deepEqual(brief(key(open(ln('a', '', KIND.task)), 'Enter')), ['-'])
assert.deepEqual(brief(key(at(open(ln('a', 'x', KIND.task)), 0, 0), 'Backspace')), ['-x'])
// «[]» и пробел.
for (const [text, want] of [['[]', '.'], ['- [ ]', '.'], ['[x]', '.x']]) {
  const b = open(ln('a', text))
  const done = b.apply(typeBox(b, ' ')!)
  assert.deepEqual([brief(done), idsOf(done)], [[want], ['a']])
}
assert.equal(typeBox(open(ln('a', 'см. []')), ' '), null)
assert.equal(typeBox(open(ln('a', '[] x')), 'y'), null)
s = open(ln('a', ''))
assert.deepEqual(brief(s.apply(typeBox(s, '[] раз')!)), ['.раз'])
// Блок кода: ``` и Enter, выход двумя пустыми строками.
s = key(open(ln('a', '```')), 'Enter')
assert.deepEqual([brief(s), idsOf(s)], [['#'], ['a']])
s = s.apply(s.tr.insertText('ls'))
s = key(key(s, 'Enter'), 'Enter')
assert.deepEqual(brief(s), ['#ls\n\n'])
assert.deepEqual(brief(key(s, 'Enter')), ['#ls', '-'])
// Вставка текста: строками, внутрь блока — как есть.
s = at(open(ln('a', 'началоконец')), 0, 6)
s = s.applyTransaction(pasteText(s, ' раз\r\n- [ ] два\n')).state
assert.deepEqual(brief(s).slice(0, 2), ['-начало раз', '.два'])
assert.equal(brief(s).join('').includes('конец'), true)
assert.equal(new Set(idsOf(s)).size, idsOf(s).length)
s = open(ln('a', 'x', KIND.clip))
assert.deepEqual(brief(s.apply(pasteText(s, '\n- [ ] y'))), ['#x\n- [ ] y'])
// Копирование: кусок строки — текстом, несколько строк — разметкой.
s = open(ln('a', 'раз', KIND.task), ln('b', 'два'))
assert.equal(copyText(s.doc.slice(1, 3)), 'ра')
assert.equal(copyText(s.doc.slice(1, s.doc.content.size - 1)), '- [ ] раз\nдва')
// «Пункт» туда и обратно, id прежние.
s = run(open(ln('a', 'раз')), toggleTask)
assert.deepEqual([brief(s), idsOf(s)], [['.раз'], ['a']])
assert.deepEqual(brief(run(s, toggleTask)), ['-раз'])
// «Из буфера» на пустой строке встаёт вместо неё, ниже есть куда писать.
s = open(ln('a', 'Дела'), ln('b', ''))
assert.deepEqual(brief(s.apply(addClip(s, ln('c', 'ls', KIND.clip)))), ['-Дела', '#ls', '-'])
// Посреди заметки курсор остаётся рядом со вставкой.
s = at(open(ln('a', 'раз'), ln('b', 'два'), ln('c', 'три')), 0, 3)
s = s.apply(addClip(s, ln('x', 'ls', KIND.clip)))
assert.deepEqual([brief(s), s.selection.$from.index(0)], [['-раз', '#ls', '-два', '-три'], 2])
// Блок — единственная или последняя строка: под него и над ним есть выход.
const only = open(ln('a', 'x\ny', KIND.clip))
for (const k of ['ArrowDown', 'ArrowRight']) {
  const n = key(only, k)
  assert.deepEqual([brief(n), n.selection.$from.index(0)], [['#x\ny', '-'], 1], k)
  assert.deepEqual(brief(key(n, k)), brief(n), 'вторая строка не заводится')
}
assert.deepEqual(brief(key(at(only, 0, 1), 'ArrowRight')), ['#x\ny'])
for (const k of ['ArrowUp', 'Enter']) {
  const n = key(at(only, 0, 0), k)
  assert.deepEqual([brief(n), n.selection.$from.index(0)], [['-', '#x\ny'], 0], k)
}
assert.deepEqual(brief(run(only, toggleTask)), ['#x\ny', '.'])
s = open(ln('a', ''))
assert.deepEqual(brief(s.apply(pasteText(s, '```\nls\n```'))).slice(-2), ['#ls', '-'])
// Backspace и Delete на границе не вливают блок в соседа.
for (const [a, b] of [[KIND.text, KIND.clip], [KIND.clip, KIND.text], [KIND.clip, KIND.clip], [KIND.task, KIND.clip]]) {
  const two = open(ln('a', 'x\ny'.slice(0, a === KIND.clip ? 3 : 1), a), ln('b', b === KIND.clip ? 'p\nq' : 'p', b))
  assert.deepEqual(brief(key(at(two, 1, 0), 'Backspace')), brief(two))
  assert.deepEqual(brief(key(at(two, 0, two.doc.child(0).content.size), 'Delete')), brief(two))
}
assert.deepEqual(brief(key(open(ln('a', 'x', KIND.clip), ln('b', '')), 'Backspace')), ['#x'])
assert.deepEqual(brief(key(at(open(ln('b', ''), ln('a', 'x', KIND.clip)), 1, 0), 'Backspace')), ['#x'])
// Хвост блока после удаления выделенного — отдельные строки, а не одна с переводами.
s = open(ln('a', 'раз'), ln('b', 'a\nb\nc', KIND.clip))
s = s.apply(s.tr.setSelection(TextSelection.create(s.doc, 2, 8)))
s = s.applyTransaction(s.tr.deleteSelection()).state
assert.deepEqual(brief(s), ['-рb', '-c'])
assert.equal(new Set(idsOf(s)).size, 2)
// Незнакомый вид бывает и многострочным: правка рядом его не режет.
s = at(open(ln('a', 'x\ny', 77), ln('b', 'z')), 1, 1)
s = s.applyTransaction(s.tr.insertText('!')).state
assert.deepEqual(toLines(s.doc).map((l) => [l.kind, l.text]), [[77, 'x\ny'], [0, 'z!']])
// Удаление по слову (Option на macOS) карточку тоже не склеивает.
s = at(open(ln('a', 'раз'), ln('b', 'p\nq', KIND.clip)), 1, 0)
assert.deepEqual(brief(key(s, 'Backspace', true)), ['-раз', '#p\nq'])
// Вставка строк в начало заметки, которая кончается карточкой.
s = at(open(ln('a', 'раз'), ln('b', 'два'), ln('c', 'x', KIND.clip)), 0, 3)
s = s.applyTransaction(pasteText(s, 'one\ntwo')).state
assert.deepEqual([brief(s), s.selection.$from.index(0)], [['-разone', '-two', '-два', '#x'], 1])
// Выделено всё (Ctrl+A).
const all = (...l: Line[]) => {
  const t = open(...l)
  return t.apply(t.tr.setSelection(new AllSelection(t.doc)))
}
s = all(ln('a', 'раз'), ln('b', 'x', KIND.clip))
assert.deepEqual(brief(s.apply(addClip(s, ln('c', 'ls', KIND.clip)))), ['-раз', '#x', '#ls', '-'])
assert.deepEqual(brief(run(all(ln('a', 'x', KIND.clip)), toggleTask)), ['#x', '.'])
assert.deepEqual(brief(key(s, 'Enter')), ['-'])
assert.deepEqual(brief(key(s, 'Backspace')).join(''), '-')
assert.deepEqual(brief(s.applyTransaction(pasteText(s, 'новое')).state), ['-новое'])
assert.deepEqual(brief(s.applyTransaction(pasteText(s, 'раз\nдва')).state), ['-раз', '-два'])
// Незнакомый вид и метки не теряются.
const alien = { ...ln('a', 'x', 77, true), ext: 'AAA=' }
assert.ok(sameLines(toLines(open(alien).doc), [alien]))
// Чужая версия меняет только своё место: курсор стоит, отмена своей правки жива.
s = at(open(ln('a', 'раз'), ln('b', 'два')), 1, 3)
s = s.apply(s.tr.insertText('!'))
s = s.apply(replaceDoc(s, [ln('n', 'новая'), ln('a', 'раз'), ln('b', 'два!')])!)
assert.deepEqual(brief(s), ['-новая', '-раз', '-два!'])
assert.equal(s.selection.$from.parent.textContent, 'два!')
assert.equal(replaceDoc(s, toLines(s.doc)), null)
for (const [x, y] of [['аа', 'ааа'], ['ааа', 'аа'], ['', 'а']]) {
  const t = open(ln('a', x))
  assert.deepEqual(brief(t.apply(replaceDoc(t, [ln('a', y)])!)), [`-${y}`])
}

// ── Сохранение ──
class Fake implements NoteView {
  lines: Line[] = [ln('a', '')]
  states: string[] = []
  id: string | null = null
  isGone = false
  read = () => this.lines
  apply = (l: Line[]) => void (this.lines = l)
  created = (id: string) => void (this.id = id)
  gone = () => void (this.isGone = true)
  state = (x: string) => void this.states.push(x)
}
const calls: [string | null, string[], string[]][] = []
let reply: (l: Line[]) => Note | null = (lines) => ({ id: 'n', lines, synced: false })
let during = () => {}
let removed = 0
const api = {
  get: async () => reply([ln('a', 'с диска')]),
  save: async (id: string | null, seen: Line[], lines: Line[]) => {
    calls.push([id, brief(seen), brief(lines)])
    const f = during
    during = () => {}
    f()
    return reply(lines)
  },
  remove: async () => void removed++,
}
const v = new Fake()
const sync = new NoteSync(api, v, null)
sync.edited()
await sync.flush()
assert.equal(calls.length, 0, 'пустая новая заметка не создаётся')
v.lines = [ln('a', 'раз')]
sync.edited()
await sync.flush()
assert.deepEqual([calls.pop(), v.id, v.states.at(-1)], [[null, [], ['-раз']], 'n', 'local'])
// Пока идёт сохранение, пишут дальше, и в ответе чужая правка: свой текст в
// редакторе не трогается, следующее сохранение считает от отправленного.
v.lines = [ln('a', 'раз два')]
during = () => {
  v.lines = [ln('a', 'раз два три')]
  sync.edited()
  reply = (lines) => ({ id: 'n', lines, synced: true })
}
const foreign = ln('z', 'чужая')
reply = (lines) => ({ id: 'n', lines: [...lines, foreign], synced: false })
const first = reply
during = ((f) => () => {
  f()
  const next = reply
  reply = (l) => {
    reply = next
    return first(l)
  }
})(during)
sync.edited()
await sync.flush()
assert.deepEqual(calls.splice(0), [
  ['n', ['-раз'], ['-раз два']],
  ['n', ['-раз два'], ['-раз два три']],
])
assert.deepEqual([brief(v.lines), v.states.at(-1)], [['-раз два три'], 'synced'])
// Чужая правка без своих — показывается; ошибка не теряет текст.
await sync.refresh()
assert.deepEqual(brief(v.lines), ['-с диска'])
reply = () => {
  throw new Error('диск')
}
v.lines = [ln('a', 'важное')]
sync.edited()
await sync.flush()
assert.deepEqual([v.states.at(-1), brief(v.lines)], ['error', ['-важное']])
reply = (lines) => ({ id: 'n', lines, synced: true })
await sync.flush()
assert.deepEqual(calls.at(-1)![2], ['-важное'], 'повтор после ошибки')
// Закрытие дописывает последнюю правку; опустевшая заметка удаляется.
v.lines = [ln('a', ' ')]
sync.edited()
await sync.close()
assert.deepEqual([calls.at(-1)![2], removed], [['- '], 1])
reply = () => null
const g = new Fake()
await new NoteSync(api, g, { id: 'n', lines: [], synced: true }).refresh()
assert.ok(g.isGone)
// Не записалось до закрытия: открытая снова заметка начинает с набранного.
reply = () => {
  throw new Error('диск')
}
const lost = new Fake()
lost.lines = [ln('a', 'было')]
const s1 = new NoteSync(api, lost, { id: 'd', lines: [ln('a', 'было')], synced: true })
lost.lines = [ln('a', 'стало')]
s1.edited()
await s1.flush()
assert.ok(s1.unsaved)
await s1.close()
reply = (lines) => ({ id: 'd', lines, synced: true })
const again = new Fake()
const s2 = new NoteSync(api, again, { id: 'd', lines: [ln('a', 'было')], synced: true })
assert.deepEqual(brief(again.lines), ['-стало'])
await s2.flush()
assert.deepEqual([calls.at(-1), s2.unsaved], [['d', ['-было'], ['-стало']], false])
const third = new Fake()
new NoteSync(api, third, { id: 'd', lines: [], synced: true })
assert.deepEqual(brief(third.lines), brief(new Fake().lines), 'черновик используется один раз')

// ── Строка форматирования ──
const sel = (s: EditorState, a: number, b: number) => s.apply(s.tr.setSelection(TextSelection.create(s.doc, a, b)))
/** Нажать кнопку на строке `text` с выделением a…b: текст и что выделено потом. */
const press = (mark: Mark, text: string, a: number, b = a) => {
  const x = run(sel(open(ln('a', text)), a + 1, b + 1), format(mark))
  const { from, to } = x.selection
  return [toLines(x.doc)[0].text, x.doc.textBetween(from, to)]
}
assert.deepEqual(press('bold', 'раз два три', 4, 7), ['раз **два** три', 'два'])
assert.deepEqual(press('bold', 'раз два три', 3, 8), ['раз **два** три', 'два'], 'пробелы остаются снаружи')
assert.deepEqual(press('bold', 'раз два три', 5), ['раз **два** три', ''], 'слово под курсором')
assert.deepEqual(press('bold', 'раз **два** три', 7), ['раз два три', ''], 'снимается из середины слова')
assert.deepEqual(press('bold', 'раз ', 4), ['раз ****', ''])
assert.deepEqual(press('bold', 'раз ****', 6), ['раз ', ''], 'пустая пара убирается')
assert.deepEqual(press('code', 'набери a`b тут', 7, 10), ['набери ``a`b`` тут', 'a`b'])
assert.deepEqual(press('code', 'набери `ls` тут', 9), ['набери ls тут', ''])
assert.deepEqual(press('link', 'наш сайт', 4, 8), ['наш [сайт](https://)', 'https://'])
assert.deepEqual(press('link', 'см. https://x.org/a', 4, 19), ['см. [текст](https://x.org/a)', 'текст'])
assert.deepEqual(press('link', 'наш [сайт](https://x.org)', 6), ['наш сайт', ''])
assert.equal(press('link', 'наш [сайт](https://) тут', 11, 19)[0], 'наш сайт тут', 'второе нажатие снимает пустую ссылку')
assert.equal(format('bold')(at(open(ln('a', 'код', KIND.clip)), 0, 1)), false, 'в блоке кода не работает')
s = open(ln('a', 'раз'), ln('b', 'два', KIND.task), ln('c', ''))
s = run(sel(s, 1, s.doc.content.size - 1), format('bold'))
assert.deepEqual(brief(s), ['-**раз**', '.**два**', '-'], 'несколько строк')
assert.deepEqual(brief(run(sel(s, 1, s.doc.content.size - 1), format('bold'))), ['-раз', '.два', '-'])
s = open(ln('a', 'npm ci'), ln('b', ''), ln('c', 'npm test'), ln('d', 'дальше'))
s = run(sel(s, 3, 14), format('code'))
assert.deepEqual(brief(s), ['#npm ci\n\nnpm test', '-дальше'], 'обычные строки становятся блоком')
assert.equal(new Set(idsOf(s)).size, 2)
s = open(ln('a', 'npm ci'), ln('b', 'npm test'))
s = run(s.apply(s.tr.setSelection(new AllSelection(s.doc))), format('code'))
assert.deepEqual(brief(s), ['#npm ci\nnpm test'], 'Ctrl+A')
s = open(ln('a', 'npm ci'), ln('b', 'npm test'), ln('c', 'дальше'))
s = run(sel(s, 1, 19), format('code'))
assert.deepEqual(brief(s), ['#npm ci\nnpm test', '-дальше'], 'Shift+↓: последняя строка не выделена')
s = open(ln('a', 'раз'), ln('b', 'два', 77))
assert.deepEqual(brief(run(sel(s, 1, 9), format('code'))).length, 2, 'незнакомая строка в блок не уходит')
s = open({ ...ln('a', 'раз'), ext: 'AAAA' }, ln('b', 'два'))
assert.equal(toLines(run(sel(s, 1, 9), format('code')).doc)[0].ext, 'AAAA')

// ── Сроки ──
const tab = (l: Line, off = l.text.length) => key(at(open(l), 0, off), 'Tab')
s = tab(ln('a', 'Созвон завтра в 18 с Лёхой'))
assert.deepEqual(brief(s), ['.Созвон с Лёхой'], 'Tab ставит срок, строка становится пунктом')
assert.equal(idsOf(s)[0], 'a')
const set = toLines(s.doc)[0].due!
assert.deepEqual([set.at.slice(10), set.time, set.repeat], ['T18:00', true, 0])
assert.equal(suggestion(s), null, 'второй срок не предлагается')
assert.deepEqual(brief(tab(ln('a', 'завтра в 18'))), ['.завтра в 18'], 'текст из одного срока не пропадает')
assert.deepEqual(brief(tab(ln('a', 'просто текст'))), ['-просто текст'])
assert.equal(suggestion(at(open(ln('a', 'завтра в 18', KIND.clip)), 0, 3)), null, 'в блоке срок не ищется')
assert.equal(suggestion(at(open(ln('a', 'завтра в 18', KIND.task, true)), 0, 3)), null, 'сделанному срок не нужен')

// Срок остаётся у своей строки и не копируется в новую.
const dated = { ...ln('a', 'раздва', KIND.task), due: { at: '2030-01-05T10:00', time: true, repeat: 2 }, snooze: 5 }
s = key(at(open(dated), 0, 3), 'Enter')
assert.deepEqual(toLines(s.doc).map((l) => [l.text, l.due?.at, l.snooze]), [['раз', dated.due.at, 5], ['два', undefined, null]])
assert.ok(sameLines(toLines(open(dated).doc), [dated]), 'срок проходит через редактор')
assert.ok(!sameLines([dated], [{ ...dated, due: { ...dated.due, repeat: 1 } }]))
// Новый срок отменяет «отложить»; обычная строка срока не держит.
s = open(dated)
s = s.apply(setDue(s, 0, { ...dated.due, at: '2030-02-01T10:00' }))
assert.deepEqual([toLines(s.doc)[0].due!.at, toLines(s.doc)[0].snooze], ['2030-02-01T10:00', null])
s = run(at(open(dated), 0, 0), toggleTask)
assert.equal(toLines(s.doc)[0].due, null)
s = open(dated)
s = s.apply(setDue(s, 0, null))
assert.deepEqual([brief(s), toLines(s.doc)[0].due], [['.раздва'], null], 'без срока остаётся пунктом')
// Срок поменялся на другом устройстве.
const moved = { ...dated, due: { ...dated.due, at: '2030-01-12T10:00' }, snooze: null }
s = open(dated)
assert.ok(sameLines(toLines(s.apply(replaceDoc(s, [moved])!).doc), [moved]))
// Меняются одни метки: курсор на месте, набранное перед этим отменяется.
s = at(open(dated, ln('b', 'ещё')), 0, 3)
s = s.apply(s.tr.insertText('!'))
s = s.apply(replaceDoc(s, [{ ...moved, text: 'раз!два' }, ln('b', 'ещё')])!)
assert.equal(s.selection.from, 5)
s = run(s, undo)
assert.deepEqual([toLines(s.doc)[0].text, toLines(s.doc)[0].due!.at], ['раздва', moved.due.at])

// Отмена не возвращает старый срок и метки поверх пришедших с другого устройства.
s = open({ ...dated, ext: 'AAAA' })
s = s.apply(setDue(s, 0, { ...dated.due, at: '2030-02-01T10:00' }))
s = s.apply(replaceDoc(s, [{ ...toLines(s.doc)[0], ext: 'BBBB' }])!)
s = run(s, undo)
assert.deepEqual([toLines(s.doc)[0].due!.at, toLines(s.doc)[0].ext], ['2030-02-01T10:00', 'BBBB'])

// Размер — по байтам UTF-8, с метками; длинная строка не размечается.
assert.equal(noteSize([{ ...ln('a', 'яя'), ext: 'AAAA' }]), 4 + 3 + 24)
assert.ok(NOTE_ROOM < 256 * 1024)
const t0 = performance.now()
assert.deepEqual(inline('['.repeat(30_000)), [])
inline('**a '.repeat(1000))
assert.ok(performance.now() - t0 < 200, 'разбор длинной строки не тормозит')

// ── Файлы ──
const nf = (name: string, o: Partial<NoteFile> = {}): NoteFile => ({ blob: name, name, size: 2048, is_dir: false, width: 0, height: 0, ...o })
const fl = (id: string, name: string): Line => ({ ...ln(id, name, KIND.file), ext: 'метка-' + id, file: nf(name) })
{
  const files = open(ln('a', 'текст'), fl('f', 'a.pdf'), ln('b', 'ниже'))
  assert.ok(sameLines(toLines(files.doc), [ln('a', 'текст'), fl('f', 'a.pdf'), ln('b', 'ниже')]), 'файл проходит через редактор')
  // Backspace под файлом сначала выбирает его.
  let x = key(at(files, 2, 0), 'Backspace')
  assert.ok(x.selection instanceof NodeSelection && x.doc.childCount === 3)
  x = key(x, 'Backspace')
  assert.deepEqual(toLines(x.doc).map((l) => l.text), ['текст', 'ниже'])
  // Файлы подряд: удаление одного не выбирает следующий под то же нажатие.
  x = open(fl('f', 'a.pdf'), fl('g', 'b.pdf'), ln('b', ''))
  x = key(key(x, 'Backspace'), 'Backspace')
  assert.deepEqual([toLines(x.doc).map((l) => l.text), pickedFile(x)], [['a.pdf', ''], null])
  x = key(x, 'Backspace')
  assert.ok(pickedFile(x) && x.doc.childCount === 1)
  assert.deepEqual(toLines(key(x, 'Delete').doc).map((l) => l.text), [''])
  // Убирают не тот файл, что выбран: выбор и строки на месте.
  x = open(fl('f', 'a.pdf'), ln('a', 'между'), fl('g', 'b.pdf'), ln('b', 'конец'))
  x = x.apply(x.tr.setSelection(NodeSelection.create(x.doc, 0)))
  x = x.apply(removeFile(x, x.doc.child(0).nodeSize + x.doc.child(1).nodeSize))
  assert.deepEqual([toLines(x.doc).map((l) => l.text), pickedFile(x)?.attrs.text], [['a.pdf', 'между', 'конец'], 'a.pdf'])
  // Выбранный файл не заменяется ни вставкой, ни Enter.
  const on = files.apply(files.tr.setSelection(NodeSelection.create(files.doc, files.doc.child(0).nodeSize)))
  x = on.apply(pasteText(on, 'раз\nдва'))
  assert.deepEqual(toLines(x.doc).map((l) => l.text), ['текст', 'a.pdf', 'раз', 'два', 'ниже'])
  assert.deepEqual(toLines(key(on, 'Enter').doc).map((l) => l.text), ['текст', 'a.pdf', '', 'ниже'])
  // Файлы встают под строку с курсором, под ними есть куда писать.
  x = open(ln('a', 'текст'))
  x = x.apply(addClip(x, [fl('f', '1.png'), fl('g', '2.png')]))
  assert.deepEqual(toLines(x.doc).map((l) => l.text), ['текст', '1.png', '2.png', ''])
  assert.deepEqual(toLines(x.doc).map((l) => l.ext), ['', 'метка-f', 'метка-g', ''])
  // Файл первым и последним: стрелки заводят строку.
  x = open(fl('f', 'a.pdf'))
  x = x.apply(x.tr.delete(x.doc.child(0).nodeSize, x.doc.content.size))
  x = x.apply(x.tr.setSelection(NodeSelection.create(x.doc, 0)))
  assert.deepEqual(toLines(key(x, 'ArrowUp').doc).map((l) => l.kind), [KIND.text, KIND.file])
  assert.deepEqual(toLines(key(x, 'ArrowDown').doc).map((l) => l.kind), [KIND.file, KIND.text])

  assert.ok(pastesFiles('', ['a.png']) && !pastesFiles('', []) && !pastesFiles('текст', ['image.png']))
  assert.ok(pastesFiles('/home/я/a.txt\nb', ['a.txt', 'b']) && pastesFiles('file:///a%20b.txt\r\n', []) && !pastesFiles('a.txt', []))
  assert.deepEqual([thumbWidth(nf('', { width: 4000, height: 100 })), thumbWidth(nf('', { width: 10, height: 1000 })), thumbWidth(nf('', { width: 300, height: 200 }))], [240, 56, 150])
  const st = (here: boolean, sent: boolean, error: string | null = null) => ({ here, sent, error })
  assert.equal(card(nf('a.pdf'), st(true, true), 'group').meta, 'PDF · 2 КБ')
  assert.equal(card(nf('a.pdf'), st(false, true), 'group').button, 'get')
  assert.equal(card(nf('a.pdf'), st(true, false, 'нет места'), 'group').button, 'retry')
  assert.equal(card(nf('a.pdf'), st(true, false), 'group').button, undefined)
  assert.equal(card(nf('a.pdf'), st(true, false), 'local').meta, 'PDF · 2 КБ')
  assert.equal(card(nf('a.pdf'), undefined, 'group', { direction: 'up', done: 512, total: 2048 }).part, 0.25)
}

console.log('заметки: всё прошло')

// ── Файл в конце заметки: набор и открытие его не трогают ──
{
  const file: NoteFile = { blob: 'aa', name: 'отчёт.pdf', size: 5, is_dir: false, width: 0, height: 0 }
  const lines = [ln('1', 'текст'), { ...ln('2', file.name, KIND.file), file }]
  const s = createState(lines, {} as never)
  assert.equal(pickedFile(s), null, 'при открытии файл не выбран')
  assert.equal(s.selection.$from.parent.textContent, 'текст')
  const only = createState([lines[1]], {} as never)
  assert.equal(pickedFile(only), null, 'в заметке из одних файлов есть место для курсора')
  assert.equal(only.selection.$from.parent.textContent, '')
  assert.equal(replaceDoc(only, [lines[1]]), null, 'обновление списка заметок строку не убирает')
  const bare = only.apply(only.tr.delete(0, only.doc.child(0).nodeSize))
  assert.deepEqual(toLines(bare.doc).map((l) => [l.kind, l.text]), [[KIND.text, '']])
  const more = replaceDoc(only, [lines[1], { ...lines[1], id: '3' }])!
  assert.equal(pickedFile(only.apply(more)), null)
  assert.equal(more.doc.childCount, 3)
  const chosen = only.apply(only.tr.setSelection(NodeSelection.create(only.doc, 0)))
  const typed = chosen.apply(lineAfterFile(chosen, 'ы'))
  assert.deepEqual(toLines(typed.doc).map((l) => [l.text, !!l.file]), [['отчёт.pdf', true], ['ы', false], ['', false]])
  assert.equal(typed.selection.$from.parentOffset, 1)
  assert.ok(pastesFiles('a.txt\rb.txt', ['a.txt', 'b.txt']), 'Finder разделяет имена через \\r')
}
