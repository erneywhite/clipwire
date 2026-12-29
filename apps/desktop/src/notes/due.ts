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
// \b в JS кириллицу не знает, а просмотр назад — ошибка в WebKit старых
// macOS: не открылось бы ни одно окно. Поэтому символ перед словом захватывается.
const L = '(?:^|[^\\p{L}\\d])'
const R = '(?![\\p{L}\\d])'

type Match = string[] & { index: number }

/** Искать `src` отдельным словом. */
function re(src: string, end = R) {
  const rx = new RegExp(`(${L})${src}${end}`, 'iu')
  return {
    test: (s: string) => rx.test(s),
    exec(s: string): Match | null {
      const m = rx.exec(s)
      if (!m) return null
      const [all, pre, ...groups] = m
      return Object.assign([all.slice(pre.length), ...groups], { index: m.index + pre.length })
    },
  }
}

type Parts = { day: number; month: number; year?: number }

// После названий программ «3.12» — версия, а не дата.
const NUMBER_BEFORE =
  /(?:^|[^\p{L}])(?:верси\p{L}*|version|ver\.?|цен\p{L}*|price|сумм\p{L}*|итого|total|python|php|node(?:\.?js)?|ruby|rust|go|java|perl|postgres\p{L}*|mysql|redis|nginx|docker|ubuntu|debian|fedora|windows|macos|ios|android|kernel|clipwire|[$€£])\s*$/iu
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
    pattern: () => /(\d{1,2})\.(0[1-9]|1[0-2])(?:\.(\d{4}|\d{2}))?(?![\d.]*\d)/u,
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
    pattern: () => /(\d{1,2})(?:-?го)?\s+числ[ао](?!\p{L})/iu,
    extract: (ctx, m): Parts | null => {
      if (/[\d.,]/.test(ctx.text[(m.index ?? 0) - 1] ?? '')) return null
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
const PARTS: [ReturnType<typeof re>, number][] = [
  [re('(?:утром|morning)'), 9],
  [re('(?:дн[её]м|afternoon)'), 14],
  [re('(?:вечером|evening)'), 19],
  [re('(?:ночью|tonight|night)'), 22],
]

/** Слова, которые чаще значат другое, если стоят одни: «30 минут», «хороший день», «2 по 5». */
const UNITS = 'мин|час|сек|дн|день|недел|месяц|год|лет|min|hour|sec|day|week|month|year'
const AMBIGUOUS = new RegExp(`^(?:sun|sat|mon|may|march|now|second|сейчас|(?:\\d+\\s*)?(?:${UNITS})\\p{L}*|\\d+\\s*по\\s*\\d+)$`, 'iu')

const AFTER_UNIT = /^\s*(?:мин|сек|дн|недел|месяц|лет|min|sec|day|week|month|year)/iu

/** После отдельного «в 5»: конец, знак или предлог, а не то, что считают («в 5 магазин»). */
const HOUR_END = /^(?:\s*$|\s*[^\p{L}\d\s]|\s+(?:с|со|у|на|в|во|по|к|ко|для|и|от|из|with|for|and|in|on|to|from)(?!\p{L}))/iu

/** Можно ли считать «в 5» временем, если дальше идёт такой текст. Имя тоже подходит: «в 5 Васе». */
const hourEnds = (rest: string) => HOUR_END.test(rest) || /^\s+\p{Lu}/u.test(rest)

const PAST = /(?:^|[^\p{L}])(?:last|прошл\p{L}*)(?!\p{L})/iu

/** Чем дополнять замены. Не пробел: к «марта» chrono берёт все пробелы следом,
 * и «марта    » оказывается длиннее, чем «3 марта». */
const FILL = '·'

/** «5-го класса»: число считает предмет, а не дни. */
const COUNTED = /^\s+(?:класс|раз|сорт|этаж|мест|реб[её]н|разряд|уровн|поколен|подъезд|дом|корпус|отдел|тип|размер|поряд|курс|век)/iu

const MONTHS = '(?:янв|фев|мар|апр|ма[йя]|июн|июл|авг|сен|окт|ноя|дек)'

// День рядом с «в 8 часов»: тогда это время, а не длительность. Повторы и
// «днём» к этому месту уже закрыты заполнителем.
const NEAR_DAY = `(?:(?:после)?завтра|сегодня|утром|вечером|ночью|${[...DAYS, ...BY_DAYS].join('|')}|\\d{1,2}\\s+${MONTHS}\\p{L}*(?:\\s+\\d{4})?|\\d{1,2}-?го|числ[ао]|\\d{1,2}\\.\\d{2}(?:\\.\\d{2,4})?)`
const DAY_BEFORE = new RegExp(`(?:${L}${NEAR_DAY}[\\s${FILL}]+|${FILL}\\s*)в\\s+$`, 'iu')
const DAY_AFTER = new RegExp(`^\\s+(?:во?\\s+)?${NEAR_DAY}${R}`, 'iu')

/** Фразы, которые chrono не знает, — теми, которые знает, не длиннее. */
function known(s: string, now: Date): { text: string; subs: [number, number][] } {
  const subs: [number, number][] = []
  // `null` — не трогать, пустая строка — спрятать от chrono, но в тексте оставить.
  // `lead` — слово, которое должно стоять перед фразой, но меняться не должно.
  const put = (src: string, as: (m: string[], from: number, to: number) => string | null, lead = '') => {
    s = s.replace(new RegExp(`(${L}${lead})${src}${R}`, 'giu'), (all: string, pre: string, ...rest) => {
      const at = rest.findIndex((x) => typeof x === 'number')
      const m = [all.slice(pre.length), ...(rest.slice(0, at) as string[])]
      const from = (rest[at] as number) + pre.length
      const to = from + m[0].length
      const v = as(m, from, to)
      if (v === null || v.length > m[0].length) return all
      if (v) subs.push([from, to])
      return pre + v.padEnd(m[0].length, FILL)
    })
  }
  // К «марта» chrono берёт все пробелы следом и теряет число перед ним.
  s = s.replace(new RegExp(`(^|[^\\p{L}])(${MONTHS}\\p{L}*)(\\s{2,})`, 'giu'), (_, pre, w, sp) => pre + w + FILL.repeat(sp.length - 1) + ' ')
  put('((?:19|20)\\d{2})\\s*г(?:\\.|ода?)?', (m) => m[1])
  put('(\\d{1,2}\\.\\d{2}\\.\\d{2})\\s*г(?:\\.|ода?)?', (m) => m[1])
  put('полдень', () => '12:00')
  put('полночь', () => '0:00')
  put('12\\s+ночи', () => '0:00')
  put('12\\s+дня', () => '12:00', 'в\\s+')
  // От такого числа отказывается и свой разбор, но chrono прочёл бы его временем.
  put('\\d+(?:\\.\\d+)+', (m, from, to) =>
    !/\.\d{4}$/.test(m[0]) && (NUMBER_BEFORE.test(s.slice(0, from)) || NUMBER_AFTER.test(s.slice(to))) ? '' : null,
  )
  // «10 часов» и «30 минут» chrono считает сроком от этой минуты.
  put('(\\d{1,2})\\s*(?:час(?:ов|а)?|ч)(?:\\s+(\\d{1,2})\\s+мин\\p{L}*)?(?:\\s+(утра|дня|вечера|ночи))?', (m, from, to) => {
    // «уложиться в 2 часа», «8 часов сна» — длительность.
    const day = DAY_BEFORE.test(s.slice(0, from)) || DAY_AFTER.test(s.slice(to))
    if (!m[2] && !m[3] && !day && !/\d\s*ч$/iu.test(m[0]) && from > 3 && (Number(m[1]) < 7 || !hourEnds(s.slice(to)))) return null
    let h = Number(m[1])
    if (h > 23 || Number(m[2] ?? 0) > 59) return null
    if (h < 12 && (m[3] === 'дня' || m[3] === 'вечера')) h += 12
    else if (h === 12 && m[3] === 'ночи') h = 0
    const full = `${h}:${m[2]?.padStart(2, '0') ?? '00'}`
    return full.length > m[0].length ? String(h) : full
  }, 'в\\s+')
  put('полтора\\s+часа', () => '90 минут')
  put('29(?:-?го)?\\s+фев\\p{L}*(?!\\s+\\d{4})', () => '29.02')
  put('(?:29(?:th)?\\s+feb\\p{L}*|feb\\p{L}*\\s+29(?:th)?)(?![\\s,]+\\d{4})', () => '29.02')
  // «13-го» chrono читает как «в 13 часов». Дата это только рядом с месяцем, днём
  // недели, временем или в конце фразы: «5-го класса» и «с 1-го раза» — нет.
  put('(\\d{1,2})-(?:го|е)', (m, from, to) => {
    const rest = s.slice(to)
    if (new RegExp(`^\\s+${MONTHS}`, 'iu').test(rest)) return m[1].padEnd(m[0].length)
    if (/^\s+числ/iu.test(rest)) return null
    const before = s.slice(0, from)
    // «5-го и 10-го» — два дня: срок у пункта один, а chrono прочёл бы время.
    if (/^\s+и\s+\d/iu.test(rest) || /\d(?:-го)?\s+и\s+$/iu.test(before)) return ''
    const week = new RegExp(`(?:${DAYS.join('|')})\\s+$`, 'iu').test(before)
    const free =
      (/^(?:\s*$|\s*[,;!?]|\.(?!\d)|\s+в\s+\d|\s+(?:к|ко|у|на)\s)/u.test(rest) || (/^\s*(?:до\s+)?$/iu.test(before) && !COUNTED.test(rest))) &&
      !/(?:^|[^\p{L}])(?:(?:с|со|от|из|по)|(?:с|со|от)\s+\S+\s+до)\s+$/iu.test(before)
    const d = m[0].endsWith('го') && (week || free) ? nearestDay(Number(m[1]), now) : null
    return d ? `${m[1]}.${pad(d.getMonth() + 1)}` : ''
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
  /** «weekly report»: без дня и времени рядом это не срок. */
  weak?: boolean
}

// Таких повторов в формате нет, а половину фразы понять хуже, чем ничего.
const UNSUPPORTED = [
  re('кажд(?:ые|ых)\\s+(?:\\d+|дв\\p{L}*|тр\\p{L}*|четыр\\p{L}*|пят\\p{L}*|шест\\p{L}*|полгода|пару|несколько)'),
  re('кажд\\p{L}*\\s+(?:втор(?:ой|ую|ое)|трет\\p{L}*)'),
  re('every\\s+(?:\\d+|two|three|four|other|second|third|few)'),
  re(`(?:${DAYS.join('|')}|${BY_DAYS.join('|')})\\s*(?:,|и)\\s*(?:${DAYS.join('|')}|${BY_DAYS.join('|')})`),
]

function findRepeat(s: string): Repeat | null {
  const make = (m: Match, repeat: number, as: string, more: Partial<Repeat> = {}): Repeat => {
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
    ['(?:каждый\\s+день(?!\\s+рожд)|ежедневно|every\\s+day|everyday|daily)', REPEAT.day],
    ['(?:каждую\\s+неделю|еженедельно|every\\s+week|weekly)', REPEAT.week],
    ['(?:кажд(?:ый|ого)\\s+месяца?|ежемесячно|every\\s+month|monthly)', REPEAT.month],
    ['(?:каждый\\s+год|ежегодно|every\\s+year|yearly|annually)', REPEAT.year],
  ]
  for (const [src, repeat] of plain) {
    m = re(src).exec(s)
    if (m) return make(m, repeat, '', { anyDay: true, weak: /^(?:everyday|\w+ly)$/i.test(m[0]) })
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
  const all = [...parserRu.parse(s, now, opts), ...parserEn.parse(s, now, opts)].filter((r) => {
    const text = r.text.trimEnd()
    const [before, after] = [s.slice(0, r.index), s.slice(r.index + text.length)]
    // Кусок слова: «майонез», «июньский», «monday.com».
    if (/[\p{L}\d]$/u.test(before) && /^[\p{L}\d]/u.test(text)) return false
    if (/^(?:[\p{L}\d]|\.\p{L})/u.test(after)) return false
    // «окружающая среда», «среда обитания», «1/2 стакана», «10–15 минут».
    if (/^среда$/iu.test(text) && (/[ая]я\s+$/iu.test(before) || /^\s+обитания/iu.test(after))) return false
    if (/^\d\/\d$/.test(text) || (/\d$/.test(text) && AFTER_UNIT.test(after))) return false
    return !AMBIGUOUS.test(text) && !PAST.test(text) && !PAST.test(before.slice(-12))
  })
  const hasDay = (r: (typeof all)[0]) => r.start.isCertain('day') || r.start.isCertain('weekday')
  // Число точнее дня недели, дальше — самая подробная фраза.
  const rank = (r: (typeof all)[0]) => (r.start.isCertain('day') ? 1000 : 0) + r.text.trimEnd().length
  const best = (l: typeof all) => l.reduce<(typeof all)[0] | null>((a, b) => (a && rank(a) >= rank(b) ? a : b), null)
  const day = best(all.filter((r) => hasDay(r) || !r.start.isCertain('hour')))
  const hour = day?.start.isCertain('hour') ? null : best(
    all.filter((r) => {
      if (hasDay(r) || !r.start.isCertain('hour')) return false
      const text = r.text.trimEnd()
      const near = day && day.index < r.index && !s.slice(day.index + day.text.length, r.index).replaceAll(FILL, '').trim()
      return !day || near || !/^(?:(?:в|at)\s+)?\d{1,2}$/iu.test(text) || hourEnds(s.slice(r.index + text.length).replaceAll(FILL, ''))
    }),
  )
  // «в пятницу 13-го»: день недели рядом с числом тоже уходит из текста.
  const extra = all.filter((r) => day && r !== day && hasDay(r) && !s.slice(r.index + r.text.length, day.index).trim() && r.index < day.index)
  return { day, hour, spans: [day, hour, ...extra].flatMap((r) => (r ? [[r.index, r.index + r.text.trimEnd().length] as [number, number]] : [])) }
}

const MAX = 400

/** Найти срок в тексте. `null` — его нет или он уже прошёл. */
export function findDue(text: string, now = new Date()): Found | null {
  // Разбор идёт на каждое нажатие, а у chrono он на длинной строке медленный.
  if (text.length > MAX || UNSUPPORTED.some((x) => x.test(text))) return null
  const rep = findRepeat(text)
  let source = rep ? text.slice(0, rep.from) + rep.as + text.slice(rep.to) : text
  // «днём в 2», «завтра днём в 3»: этого слова chrono не знает.
  const noon = re('дн[её]м', '(?=\\s+в\\s+\\d{1,2}(?![\\d.]))').exec(source)
  if (noon) source = source.slice(0, noon.index) + FILL.repeat(noon[0].length) + source.slice(noon.index + noon[0].length)
  const { text: s, subs } = known(source, now)
  const { day, hour, spans } = parseWhen(s, now)
  if (!day && !hour && (!rep?.anyDay || rep.weak)) return null

  // Дня нет: у повтора первый раз сегодня, у времени chrono сам взял ближайшее.
  let at = day ? day.start.date() : rep?.anyDay ? new Date(now) : hour!.start.date()
  // «вечером», «завтра ночью»: у chrono ночь — это 0:00, утро — 6:00.
  const part = rep?.part ?? (noon ? 14 : null) ?? (day && PARTS.find(([p]) => p.test(day.text))?.[1])
  const words = !!day && part !== undefined && !/\d/.test(day.text)
  const clockAt = day?.start.isCertain('hour') && !words ? day : hour
  const time = !!clockAt || !!part
  if (clockAt) {
    const c = clockAt.start.date()
    let h = c.getHours()
    // «каждый вечер в 8», «каждую ночь в 11», «вечером позвонить в 7».
    if (part && part > 12 && h >= (part === 22 ? 6 : 1) && h < (part === 14 ? 8 : 12)) h += 12
    if (noon && !day) at = new Date(now)
    at.setHours(h, c.getMinutes(), 0, 0)
    if (noon && !day && at <= now) at.setDate(at.getDate() + 1)
  } else if (part) at.setHours(part, 0, 0, 0)
  else at.setHours(Number(dayTime.slice(0, 2)), Number(dayTime.slice(3)), 0, 0)

  // Назван только день недели, а время стояло отдельно: сегодня он или через
  // неделю, chrono решил по полудню.
  if (day?.start.isCertain('weekday') && !day.start.isCertain('day') && !/следующ|next/iu.test(day.text)) {
    const week = new Date(at)
    week.setDate(week.getDate() + (at > now ? -7 : 7))
    if (at <= now || (hour && week > now && week.toDateString() === now.toDateString())) at = week
  }

  const repeat = rep?.repeat ?? REPEAT.none
  if (at <= now) {
    if (!repeat) return null
    at = step(at, repeat)
    if (at <= now) return null
  }
  // Дальше формат `2026-12-30T19:00` не держит, и заметка не сохранилась бы.
  if (at.getFullYear() > 9999) return null

  for (const x of spans) {
    // «во вторник», «до пятницы»: предлог chrono оставляет. «Витамин С» — не предлог.
    const before = text.slice(0, x[0])
    const m =
      /(?:^|[^\p{L}])((?:в|во|до|к|ко|с|со|на|от|by|until|till|before)\s+)$/u.exec(before) ??
      /^\s*((?:Во?|До|Ко?|Со?|На|От|By|Until|Till|Before)\s+)$/u.exec(before)
    // «at noon», но не «look at tomorrow».
    if (!m && /^(?:noon|midnight|\d)/i.test(text.slice(x[0]))) x[0] -= /\bat\s+$/i.exec(before)?.[0].length ?? 0
    if (m && !(rep && x[0] >= rep.from && x[0] < rep.to)) x[0] -= m[1].length
  }
  if (rep) spans.push([rep.from, rep.to])
  if (noon) spans.push([noon.index, noon.index + noon[0].length])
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

/** Текст без слов о сроке. Пробелы и знаки правятся только на месте вырезанного. */
export function without(text: string, cut: [number, number][]): string {
  let out = text
  for (const [a, b] of [...cut].reverse()) {
    const left = out.slice(0, a).trimEnd()
    const right = out.slice(b).trimStart()
    if (!right) out = left.replace(/[,;:\s]+$/, '')
    else if (!left) out = right.replace(/^[,;:.]\s+/, '')
    else out = left + (/^[,.;:!?](?:\s|$)/.test(right) ? '' : ' ') + right
  }
  // От «tomorrow 5pm.» осталась бы одна точка.
  return /^[\s.,;:!?@]*$/.test(out) ? '' : out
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
