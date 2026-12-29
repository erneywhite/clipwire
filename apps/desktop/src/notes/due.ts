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

const NUMBER_BEFORE = /(?:верси\p{L}*|version|ver\.?|цен\p{L}*|price|сумм\p{L}*|итого|total|[$€£])\s*$/iu
const NUMBER_AFTER = /^\s*(?:[$€£%₽]|(?:евро|eur|usd|руб\p{L}*|цент\p{L}*|[кмс]?м|к?г|м?л|[кмгт]б|[kmgt]b|kg|v|в)(?![\p{L}\d]|\s+\d))/iu

/** Ближайший день с таким числом, сегодня тоже подходит. */
function nearestDay(day: number, now: Date): Date | null {
  if (day < 1 || day > 31) return null
  for (let i = 0; i < 12; i++) {
    const d = new Date(now.getFullYear(), now.getMonth() + i, day)
    if (d.getDate() === day && (i > 0 || day >= now.getDate())) return d
  }
  return null
}

function extra(c: InstanceType<typeof ru.Chrono>) {
  // «31.12», «31.12.2027». Месяц двузначный: «1.5 литра» — не первое мая.
  // Первым: «5.01» chrono считает временем 5:01, а из двух равных берёт первый.
  c.parsers.unshift({
    pattern: () => /(?<![\p{L}\d.,])(\d{1,2})\.(0[1-9]|1[0-2])(?:\.(\d{4}|\d{2}))?(?![\d.]*\d)/u,
    extract: (ctx, m): Parts | null => {
      const [day, month, y] = [Number(m[1]), Number(m[2]), m[3]]
      const at = m.index ?? 0
      // После отказа chrono ищет дальше с середины числа: «31.02» → «1.02».
      if (/[\p{L}\d.,]/u.test(ctx.text[at - 1] ?? '')) return null
      if (y) return { day, month, year: y.length === 2 ? 2000 + Number(y) : Number(y) }
      // «версия 12.05», «12.10 евро» — числа, а не даты.
      if (NUMBER_BEFORE.test(ctx.text.slice(0, at)) || NUMBER_AFTER.test(ctx.text.slice(at + m[0].length))) return null
      // Без года — ближайшая такая дата; 29 февраля бывает не каждый год.
      const now = ctx.refDate
      const today = new Date(now.getFullYear(), now.getMonth(), now.getDate())
      for (let year = now.getFullYear(); year <= now.getFullYear() + 8; year++) {
        const d = new Date(year, month - 1, day)
        if (d.getDate() === day && d >= today) return { day, month, year }
      }
      return null
    },
  })
  // «15 числа», «15-го числа»: ближайшее такое число.
  c.parsers.push({
    pattern: () => /(?<![\d.,])(\d{1,2})(?:-?го)?\s+числ[ао](?!\p{L})/iu,
    extract: (ctx, m): Parts | null => {
      const d = nearestDay(Number(m[1]), ctx.refDate)
      return d && { day: d.getDate(), month: d.getMonth() + 1, year: d.getFullYear() }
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

/** Слова, которые чаще значат другое, если стоят одни: «30 минут», «хороший день», «2 по 5». */
const UNITS = 'мин|час|сек|дн|день|недел|месяц|год|лет|min|hour|sec|day|week|month|year'
const AMBIGUOUS = new RegExp(`^(?:sun|sat|mon|may|march|now|second|сейчас|(?:\\d+\\s*)?(?:${UNITS})\\p{L}*|\\d+\\s*по\\s*\\d+)$`, 'iu')

const PAST = /(?<!\p{L})(?:last|прошл\p{L}*)(?!\p{L})/iu

/** Чем дополнять замены. Не пробел: к «марта» chrono берёт все пробелы следом,
 * и «марта    » оказывается длиннее, чем «3 марта». */
const FILL = '·'

/** Фразы, которые chrono не знает, — теми, которые знает, не длиннее. */
function known(s: string, now: Date): { text: string; subs: [number, number][] } {
  const subs: [number, number][] = []
  const put = (re: RegExp, as: (m: RegExpExecArray) => string | null) => {
    const m = re.exec(s)
    const v = m && as(m)
    if (!m || v === null || v.length > m[0].length) return
    s = s.slice(0, m.index) + v.padEnd(m[0].length, FILL) + s.slice(m.index + m[0].length)
    subs.push([m.index, m.index + m[0].length])
  }
  put(re('12\\s+(?:часов\\s+)?ночи'), () => '0:00')
  put(re('полтора\\s+часа'), () => '90 минут')
  put(re('29(?:-?го)?\\s+фев\\p{L}*(?!\\s+\\d{4})'), () => '29.02')
  put(re('(?:29(?:th)?\\s+feb\\p{L}*|feb\\p{L}*\\s+29(?:th)?)(?![\\s,]+\\d{4})'), () => '29.02')
  put(re('(\\d{1,2})-го(?=\\s+(?:янв|фев|мар|апр|ма[йя]|июн|июл|авг|сен|окт|ноя|дек))'), (m) => m[1].padEnd(m[0].length))
  // «13-го» chrono читает как «в 13 часов».
  put(re('(\\d{1,2})-го(?!\\s+(?:числ|янв|фев|мар|апр|ма[йя]|июн|июл|авг|сен|окт|ноя|дек))'), (m) => {
    const d = nearestDay(Number(m[1]), now)
    return d && `${m[1]}.${pad(d.getMonth() + 1)}`
  })
  return { text: s, subs }
}

interface Repeat {
  repeat: number
  from: number
  to: number
  /** Чем заменить для разбора дня; той же длины. */
  as: string
  /** Дня во фразе нет: если его нет и в остальном тексте, первый раз сегодня. */
  anyDay?: boolean
  /** «каждый вечер»: час, если он не назван. */
  part?: number
}

function findRepeat(s: string): Repeat | null {
  const make = (m: RegExpExecArray, repeat: number, as: string, more: Partial<Repeat> = {}): Repeat => {
    const n = m[0].length
    return { repeat, from: m.index, to: m.index + n, as: as.padEnd(n, FILL), ...more }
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
    if (m) return make(m, repeat, '', { anyDay: true })
  }
  const parts: [string, number][] = [
    ['(?:каждое\\s+утро|every\\s+morning)', 9],
    ['(?:каждый\\s+вечер|every\\s+evening)', 19],
    ['(?:каждую\\s+ночь|every\\s+night)', 22],
  ]
  for (const [src, part] of parts) {
    m = re(src).exec(s)
    if (m) return make(m, REPEAT.day, '', { anyDay: true, part })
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
    // Считать от исходного месяца: у переполненной даты он уже другой.
    const k = repeat === REPEAT.year ? 12 : 1
    for (let i = 1; i <= 8; i++) {
      n.setFullYear(d.getFullYear(), d.getMonth() + i * k, d.getDate())
      if (n.getDate() === d.getDate()) break
    }
  }
  return n
}

/** День и время в тексте; они могут стоять не рядом: «завтра позвонить в 10». */
function parseWhen(s: string, now: Date) {
  const opts = { forwardDate: true }
  const all = [...parserRu.parse(s, now, opts), ...parserEn.parse(s, now, opts)].filter(
    (r) => !AMBIGUOUS.test(r.text.trim()) && !PAST.test(r.text) && !PAST.test(s.slice(Math.max(0, r.index - 12), r.index)),
  )
  const hasDay = (r: (typeof all)[0]) => r.start.isCertain('day') || r.start.isCertain('weekday')
  // Число точнее дня недели, дальше — самая подробная фраза.
  const rank = (r: (typeof all)[0]) => (r.start.isCertain('day') ? 1000 : 0) + r.text.length
  const best = (l: typeof all) => l.reduce<(typeof all)[0] | null>((a, b) => (a && rank(a) >= rank(b) ? a : b), null)
  const day = best(all.filter((r) => hasDay(r) || !r.start.isCertain('hour')))
  const hour = day?.start.isCertain('hour') ? null : best(all.filter((r) => !hasDay(r) && r.start.isCertain('hour')))
  // «в пятницу 13-го»: день недели рядом с числом тоже уходит из текста.
  const extra = all.filter((r) => day && r !== day && hasDay(r) && !s.slice(r.index + r.text.length, day.index).trim() && r.index < day.index)
  return { day, hour, spans: [day, hour, ...extra].flatMap((r) => (r ? [[r.index, r.index + r.text.trimEnd().length] as [number, number]] : [])) }
}

/** Найти срок в тексте. `null` — его нет или он уже прошёл. */
export function findDue(text: string, now = new Date()): Found | null {
  const rep = findRepeat(text)
  const { text: s, subs } = known(rep ? text.slice(0, rep.from) + rep.as + text.slice(rep.to) : text, now)
  const { day, hour, spans } = parseWhen(s, now)
  if (!day && !hour && !rep?.anyDay) return null

  // Дня нет: у повтора первый раз сегодня, у времени chrono сам взял ближайшее.
  let at = day ? day.start.date() : rep?.anyDay ? new Date(now) : hour!.start.date()
  const clockAt = day?.start.isCertain('hour') ? day : hour
  let time = !!clockAt || rep?.part !== undefined
  if (clockAt) {
    const c = clockAt.start.date()
    let h = c.getHours()
    // «каждый вечер в 8», «каждую ночь в 11».
    if (rep?.part && rep.part > 12 && h >= (rep.part === 22 ? 6 : 1) && h < 12) h += 12
    at.setHours(h, c.getMinutes(), 0, 0)
  } else if (rep?.part !== undefined) at.setHours(rep.part, 0, 0, 0)
  else {
    const part = day && PARTS.find(([p]) => p.test(day.text))
    if (part) time = true
    at.setHours(part ? part[1] : Number(dayTime.slice(0, 2)), part ? 0 : Number(dayTime.slice(3)), 0, 0)
  }

  // Время стояло отдельно, и chrono уже перевёл «вторник» на следующую неделю,
  // хотя сегодня вторник и этот час ещё впереди.
  if (day && hour && !day.start.isCertain('day')) {
    const week = new Date(at)
    week.setDate(week.getDate() - 7)
    if (week > now) at = week
  }

  const repeat = rep?.repeat ?? REPEAT.none
  if (at <= now) {
    if (!repeat) return null
    at = step(at, repeat)
    if (at <= now) return null
  }
  // Дальше формат `2026-12-30T19:00` не держит, и заметка не сохранилась бы.
  if (at.getFullYear() > 9999) return null

  if (rep) spans.push([rep.from, rep.to])
  // «во вторник»: предлог «во» chrono оставляет.
  for (const x of spans) x[0] -= /(?<!\p{L})во\s+$/iu.exec(text.slice(0, x[0]))?.[0].length ?? 0
  // Замена короче исходной фразы: убрать надо всю фразу.
  for (const [a, b] of subs) if (spans.some(([x, y]) => x < b && a < y)) spans.push([a, b])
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
