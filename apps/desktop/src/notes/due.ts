// Срок пункта: разбор слов («завтра в 18», «каждую пятницу в 10») и подписи.
// Время местное, без пояса, как в `note::Due` (clipwire-core).
import * as en from 'chrono-node/en'
import * as ru from 'chrono-node/ru'
import { lang, t } from '../lib/i18n.ts'

export interface Due {
  /** `2026-12-30T19:00` */
  at: string
  /** Время задано; иначе только день, а час — из настроек. */
  time: boolean
  repeat: number
}

/** Повторы, как `note::repeat` в clipwire-core. */
export const REPEAT = { none: 0, day: 1, week: 2, month: 3, year: 4 } as const

export interface Found {
  due: Due
  /** Куски текста, из которых взят срок. */
  cut: [number, number][]
}

let dayTime = '09:00'
/** Час для сроков без времени (`remind_time` из настроек). */
export function setDayTime(v: string) {
  if (/^([01]\d|2[0-3]):[0-5]\d$/.test(v)) dayTime = v
}

/** «9:00» — час для сроков без времени. */
export const dayClock = () => dayTime.replace(/^0/, '')

const pad = (n: number, w = 2) => String(n).padStart(w, '0')

export function stamp(d: Date): string {
  return `${pad(d.getFullYear(), 4)}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`
}

/** Когда сработает. Без пояса строка разбирается как местное время. */
export function moment(d: Due): Date {
  return new Date(d.time ? d.at : `${d.at.slice(0, 10)}T${dayTime}`)
}

// ── Разбор ──

const DAYS = ['воскресенье', 'понедельник', 'вторник', 'среду', 'четверг', 'пятницу', 'субботу']
const BY_DAYS = ['воскресеньям', 'понедельникам', 'вторникам', 'средам', 'четвергам', 'пятницам', 'субботам']
// \b в JS кириллицу не знает.
const L = '(?<![\\p{L}\\d])'
const R = '(?![\\p{L}\\d])'
const re = (s: string) => new RegExp(L + s + R, 'iu')

type Parts = { day: number; month: number; year?: number }

function extra(c: InstanceType<typeof ru.Chrono>) {
  // «31.12», «31.12.2027». Месяц двузначный: «1.5 литра» — не первое мая.
  // Первым: «5.01» chrono считает временем 5:01, а из двух равных берёт первый.
  c.parsers.unshift({
    pattern: () => /(?<![\d.,])(\d{1,2})\.(0[1-9]|1[0-2])(?:\.(\d{4}|\d{2}))?(?![\d.]*\d)/u,
    extract: (ctx, m): Parts | null => {
      const [day, month, y] = [Number(m[1]), Number(m[2]), m[3]]
      if (day < 1 || day > 31) return null
      if (y) return { day, month, year: y.length === 2 ? 2000 + Number(y) : Number(y) }
      // Без года — ближайшая такая дата.
      const now = ctx.refDate
      const past = month < now.getMonth() + 1 || (month === now.getMonth() + 1 && day < now.getDate())
      return { day, month, year: now.getFullYear() + (past ? 1 : 0) }
    },
  })
  // «15 числа», «15-го числа»: ближайшее такое число.
  c.parsers.push({
    pattern: () => /(?<![\d.,])(\d{1,2})(?:-?го)?\s+числ[ао](?!\p{L})/iu,
    extract: (ctx, m): Parts | null => {
      const day = Number(m[1])
      const now = ctx.refDate
      if (day < 1 || day > 31) return null
      for (let i = 0; i < 12; i++) {
        const d = new Date(now.getFullYear(), now.getMonth() + i, day)
        if (d.getDate() === day && (i > 0 || day >= now.getDate())) {
          return { day, month: d.getMonth() + 1, year: d.getFullYear() }
        }
      }
      return null
    },
  })
  // Последний фильтр chrono выбрасывает всё, что похоже на дробь, и «31.12» тоже.
  const unlikely = c.refiners.pop()!
  c.refiners.push({
    refine: (ctx, found) =>
      found.filter((r) => (r.start.isCertain('day') ? r.start.isValidDate() : unlikely.refine(ctx, [r]).length > 0)),
  })
  return c
}

const parserRu = extra(ru.casual.clone())
const parserEn = en.casual

/** «утром» и «вечером» — это время, но у chrono утро в шесть. */
const PARTS: [RegExp, number][] = [
  [re('(?:утром|morning)'), 9],
  [re('(?:дн[её]м|afternoon)'), 14],
  [re('(?:вечером|evening)'), 19],
  [re('(?:ночью|tonight|night)'), 22],
]

/** Слова, которые чаще значат другое, если стоят одни; «30 минут» — не срок. */
const UNITS = 'мин|час|сек|дн|день|недел|месяц|год|лет|min|hour|sec|day|week|month|year'
const AMBIGUOUS = new RegExp(`^(?:sun|sat|mon|may|march|now|second|сейчас|\\d+\\s*(?:${UNITS})\\p{L}*)$`, 'iu')

interface Repeat {
  repeat: number
  from: number
  to: number
  /** Чем заменить для разбора дня; той же длины. */
  as: string
  /** Чем заменить, если другого дня в тексте нет. */
  or?: string
}

function findRepeat(s: string): Repeat | null {
  const make = (m: RegExpExecArray, repeat: number, as: string, or?: string): Repeat => {
    const n = m[0].length
    return { repeat, from: m.index, to: m.index + n, as: as.padEnd(n), or: or?.padEnd(n) }
  }
  let m = re(`кажд(?:ый|ую|ое)\\s+(${DAYS.join('|')})`).exec(s)
  if (m) return make(m, REPEAT.week, `в ${m[1]}`)
  m = re(`по\\s+(${BY_DAYS.join('|')})`).exec(s)
  if (m) return make(m, REPEAT.week, `в ${DAYS[BY_DAYS.indexOf(m[1].toLowerCase())]}`)
  m = re('every\\s+((?:mon|tues|wednes|thurs|fri|satur|sun)day)').exec(s)
  if (m) return make(m, REPEAT.week, m[1])
  m = re('кажд(?:ое|ого)\\s+(\\d{1,2})(?:-?е|-?го)?\\s+числ[оа]').exec(s)
  if (m) return make(m, REPEAT.month, `${m[1]} числа`)
  const plain: [string, number][] = [
    ['(?:каждый\\s+день|ежедневно|every\\s*day|daily)', REPEAT.day],
    ['(?:каждую\\s+неделю|еженедельно|every\\s+week|weekly)', REPEAT.week],
    ['(?:кажд(?:ый|ого)\\s+месяца?|ежемесячно|every\\s+month|monthly)', REPEAT.month],
    ['(?:каждый\\s+год|ежегодно|every\\s+year|yearly|annually)', REPEAT.year],
  ]
  for (const [src, repeat] of plain) {
    m = re(src).exec(s)
    if (m) return make(m, repeat, '', /\p{Script=Cyrillic}/u.test(m[0]) ? 'сегодня' : 'today')
  }
  return null
}

/** Следующий раз для срока, который уже прошёл. */
function step(d: Date, repeat: number): Date {
  const n = new Date(d)
  if (repeat === REPEAT.day) n.setDate(n.getDate() + 1)
  else if (repeat === REPEAT.week) n.setDate(n.getDate() + 7)
  else {
    // 31-е переносится туда, где оно есть: первый раз человек видит в подсказке.
    const day = n.getDate()
    do n.setMonth(n.getMonth() + (repeat === REPEAT.year ? 12 : 1), day)
    while (n.getDate() !== day)
  }
  return n
}

function parseDay(s: string, now: Date) {
  const opts = { forwardDate: true }
  const ok = (r: { text: string }) => !AMBIGUOUS.test(r.text.trim())
  const all = [...parserRu.parse(s, now, opts), ...parserEn.parse(s, now, opts)].filter(ok)
  // Самая подробная: «5 января в 10», а не «завтра» рядом.
  return all.reduce<(typeof all)[0] | null>((a, b) => (a && a.text.length >= b.text.length ? a : b), null)
}

/** Найти срок в тексте. `null` — его нет или он уже прошёл. */
export function findDue(text: string, now = new Date()): Found | null {
  const rep = findRepeat(text)
  const put = (as: string) => (rep ? text.slice(0, rep.from) + as + text.slice(rep.to) : text)
  let r = parseDay(put(rep?.as ?? ''), now)
  if (rep?.or && !(r && (r.start.isCertain('day') || r.start.isCertain('weekday')))) r = parseDay(put(rep.or), now)
  if (!r) return null

  let at = r.start.date()
  at.setSeconds(0, 0)
  let time = r.start.isCertain('hour')
  const part = time ? undefined : PARTS.find(([p]) => p.test(r.text))
  if (part) {
    at.setHours(part[1], 0)
    time = true
  }
  if (!time) at.setHours(Number(dayTime.slice(0, 2)), Number(dayTime.slice(3)))
  const repeat = rep?.repeat ?? REPEAT.none
  if (at <= now) {
    if (!repeat) return null
    at = step(at, repeat)
    if (at <= now) return null
  }

  // Конец без пробелов, которыми дополнена замена.
  const end = r.index + r.text.trimEnd().length
  const spans: [number, number][] = [[r.index, end]]
  if (rep) spans.push([rep.from, rep.to])
  spans.sort((a, b) => a[0] - b[0])
  const cut: [number, number][] = []
  for (const [a, b] of spans) {
    const last = cut[cut.length - 1]
    if (last && !text.slice(last[1], a).trim()) last[1] = Math.max(last[1], b)
    else cut.push([a, b])
  }
  return { due: { at: time ? stamp(at) : `${stamp(at).slice(0, 10)}T00:00`, time, repeat }, cut }
}

/** Текст без слов о сроке. */
export function without(text: string, cut: [number, number][]): string {
  let out = text
  for (const [a, b] of [...cut].reverse()) out = `${out.slice(0, a).trimEnd()} ${out.slice(b).trimStart()}`
  return out.trim().replace(/\s+([,.;:!?])/g, '$1').replace(/[,;:\s]+$/, '')
}

// ── Подписи ──

const locale = () => (lang() === 'en' ? 'en-GB' : 'ru-RU')
const clock = (d: Date) => `${d.getHours()}:${pad(d.getMinutes())}`
const days = (a: Date, b: Date) =>
  Math.round((Date.UTC(a.getFullYear(), a.getMonth(), a.getDate()) - Date.UTC(b.getFullYear(), b.getMonth(), b.getDate())) / 86_400_000)

/** «сегодня 18:00», «пт 10:00», «5 янв. 10:00»; без времени — только день. */
export function dueShort(d: Due, now = new Date()): string {
  const at = moment(d)
  const n = days(at, now)
  const day =
    n === 0
      ? t('сегодня')
      : n === 1
        ? t('завтра')
        : n === -1
          ? t('вчера')
          : n > 1 && n < 7
            ? at.toLocaleDateString(locale(), { weekday: 'short' })
            : at.toLocaleDateString(locale(), {
                day: 'numeric',
                month: 'short',
                ...(at.getFullYear() === now.getFullYear() || (n > 0 && n < 180) ? {} : { year: 'numeric' }),
              })
  return d.time ? `${day} ${clock(at)}` : day
}

/** «среда, 30 декабря, 19:00» — со временем, в которое напомнит. */
export function dueLong(d: Due, now = new Date()): string {
  const at = moment(d)
  const year = at.getFullYear() !== now.getFullYear() && days(at, now) > 180
  const date = at.toLocaleDateString(locale(), {
    weekday: 'long',
    day: 'numeric',
    month: 'long',
    ...(year ? { year: 'numeric' } : {}),
  })
  return [date, clock(at), ...(d.repeat ? [repeatLabel(d)] : [])].join(', ')
}

/** Срок словами, которые поймёт `findDue`: с них начинается правка. */
export function dueWords(d: Due, now = new Date()): string {
  const at = moment(d)
  const clockWords = d.time ? ` ${clock(at)}` : ''
  const short = `${pad(at.getDate())}.${pad(at.getMonth() + 1)}`
  const same = findDue(short + clockWords, now)?.due.at === d.at
  return `${short}${same ? '' : `.${at.getFullYear()}`}${clockWords}`
}

/** «8 января» */
export function dayLabel(d: Due): string {
  return moment(d).toLocaleDateString(locale(), { day: 'numeric', month: 'long' })
}

/** «каждую пятницу», «каждый месяц» */
export function repeatLabel(d: Due): string {
  switch (d.repeat) {
    case REPEAT.day:
      return t('каждый день')
    case REPEAT.week: {
      const day = moment(d).getDay()
      if (lang() === 'en') return `every ${moment(d).toLocaleDateString('en-GB', { weekday: 'long' })}`
      return `${['каждое', 'каждый', 'каждый', 'каждую', 'каждый', 'каждую', 'каждую'][day]} ${DAYS[day]}`
    }
    case REPEAT.month:
      return t('каждый месяц')
    case REPEAT.year:
      return t('каждый год')
    default:
      return ''
  }
}

/** Срок прошёл; без времени — прошёл весь день. */
export function isLate(d: Due, now = new Date()): boolean {
  return d.time ? moment(d) < now : days(moment(d), now) < 0
}
