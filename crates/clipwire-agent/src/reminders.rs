//! Напоминания о пунктах заметок: когда сработает срок, когда следующий
//! повтор и что меняет ответ человека.
//!
//! Срок хранится местным временем ([`Due`]), поэтому момент срабатывания
//! каждое устройство считает по своим часам. Ответ («Готово», «Отложить») —
//! обычная правка заметки: на остальных устройствах напоминание гаснет, когда
//! она дойдёт.

use chrono::{DateTime, Datelike, Days, Local, Months, NaiveDateTime, NaiveTime, TimeZone};
use clipwire_core::note::{Due, Line, LineId, kind, line_ext, repeat};
use clipwire_core::{ExtList, NoteId};
use serde::{Deserialize, Serialize};

use crate::notes::View;

/// Сработавшее или будущее напоминание. Вместе с моментом срабатывания это
/// ещё и ключ: отложенный или перенесённый пункт — уже другое напоминание.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Key {
    pub fire_ms: i64,
    pub note: NoteId,
    pub line: LineId,
}

/// Ответ на напоминание.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Done,
    /// Отложить до этого момента, мс Unix.
    Until(i64),
}

/// `ЧЧ:ММ` из настроек; испорченное — 9:00.
pub fn day_time(s: &str) -> NaiveTime {
    NaiveTime::parse_from_str(s.trim(), "%H:%M")
        .unwrap_or_else(|_| NaiveTime::from_hms_opt(9, 0, 0).expect("верное время"))
}

/// Который час по местным часам.
pub fn now() -> NaiveDateTime {
    Local::now().naive_local()
}

/// Завтра в этот час, мс Unix.
pub fn tomorrow_ms(now: NaiveDateTime, day: NaiveTime) -> Option<i64> {
    local_ms(now.date().succ_opt()?.and_time(day))
}

const TEXT: &str = "%Y-%m-%dT%H:%M";

/// Срок для интерфейса: `2026-12-30T19:00`.
pub fn due_text(due: &Due) -> Option<String> {
    let at = DateTime::from_timestamp(due.minutes.checked_mul(60)?, 0)?;
    Some(at.naive_utc().format(TEXT).to_string())
}

/// Срок из интерфейса.
pub fn parse_due(at: &str, time: bool, repeat: u16) -> Option<Due> {
    let at = NaiveDateTime::parse_from_str(at, TEXT).ok()?;
    Some(Due {
        minutes: at.and_utc().timestamp() / 60,
        time,
        repeat,
        day: at.day() as u8,
    })
}

/// Местное время срабатывания. `None` — дата за пределами календаря.
fn moment(due: &Due, day: NaiveTime) -> Option<NaiveDateTime> {
    let at = DateTime::from_timestamp(due.minutes.checked_mul(60)?, 0)?.naive_utc();
    Some(if due.time {
        at
    } else {
        at.date().and_time(day)
    })
}

/// Местное время в мс Unix. Час, которого нет при переводе часов вперёд,
/// сдвигается на час; повторившийся берётся первый.
pub fn local_ms(at: NaiveDateTime) -> Option<i64> {
    let ms = |t: NaiveDateTime| Local.from_local_datetime(&t).earliest();
    ms(at)
        .or_else(|| ms(at + chrono::Duration::hours(1)))
        .map(|t| t.timestamp_millis())
}

/// Когда напомнить о строке, мс Unix. `None` — не напоминать.
pub fn fire_ms(l: &Line, day: NaiveTime) -> Option<i64> {
    if l.kind != kind::TASK || l.done {
        return None;
    }
    let due: Due = l.ext_get(line_ext::DUE)?;
    match l.ext_get(line_ext::SNOOZE) {
        Some(ms) => Some(ms),
        None => local_ms(moment(&due, day)?),
    }
}

/// Все напоминания заметок, ближайшие первыми.
pub fn collect(notes: &[View], day: NaiveTime) -> Vec<Key> {
    let mut out: Vec<Key> = notes
        .iter()
        .flat_map(|v| {
            v.note.lines.iter().filter_map(|l| {
                Some(Key {
                    fire_ms: fire_ms(l, day)?,
                    note: v.id,
                    line: l.id,
                })
            })
        })
        .collect();
    out.sort_unstable();
    out
}

type Step = fn(NaiveDateTime, u64) -> Option<NaiveDateTime>;

/// Следующий раз повторяющегося срока: первый после и нынешнего, и `now`.
/// `None` — срок не повторяется.
pub fn next(due: &Due, now: NaiveDateTime, day: NaiveTime) -> Option<Due> {
    let cur = moment(due, day)?;
    let after = cur.max(now);
    // Сколько шагов точно прошло; дальше по одному, их не больше двух.
    let (skip, step): (u64, Step) = match due.repeat {
        repeat::DAY => ((after - cur).num_days() as u64, |t, n| {
            t.checked_add_days(Days::new(n))
        }),
        repeat::WEEK => ((after - cur).num_weeks() as u64, |t, n| {
            t.checked_add_days(Days::new(n.checked_mul(7)?))
        }),
        repeat::MONTH => (months(cur, after), |t, n| {
            t.checked_add_months(Months::new(n.try_into().ok()?))
        }),
        repeat::YEAR => (months(cur, after) / 12, |t, n| {
            t.checked_add_months(Months::new(n.checked_mul(12)?.try_into().ok()?))
        }),
        _ => return None,
    };
    let start = DateTime::from_timestamp(due.minutes.checked_mul(60)?, 0)?.naive_utc();
    (skip.saturating_sub(1)..=skip + 2)
        .filter(|n| *n > 0)
        .filter_map(|n| {
            let mut at = step(start, n)?;
            if matches!(due.repeat, repeat::MONTH | repeat::YEAR) {
                // В коротком месяце число съехало: вернуть, если помещается.
                let day = (at.day()..=u32::from(due.day).min(31))
                    .rev()
                    .find_map(|d| at.with_day(d));
                at = day.unwrap_or(at);
            }
            Some(Due {
                minutes: at.and_utc().timestamp() / 60,
                ..*due
            })
        })
        .find(|d| moment(d, day).is_some_and(|m| m > after))
}

fn months(from: NaiveDateTime, to: NaiveDateTime) -> u64 {
    let n = |t: NaiveDateTime| i64::from(t.year()) * 12 + i64::from(t.month0());
    (n(to) - n(from)).max(0) as u64
}

/// Отмеченный повторяющийся пункт переходит на следующий раз и остаётся
/// несделанным. `true` — что-то поменялось.
pub fn roll(lines: &mut [Line], now: NaiveDateTime, day: NaiveTime) -> bool {
    let mut any = false;
    for l in lines.iter_mut().filter(|l| l.kind == kind::TASK && l.done) {
        let Some(due) = l.ext_get::<Due>(line_ext::DUE) else {
            continue;
        };
        if let Some(n) = next(&due, now, day) {
            l.done = false;
            l.ext_set(line_ext::DUE, &n);
            l.ext.retain(|e| e.tag != line_ext::SNOOZE);
            any = true;
        }
    }
    any
}

/// Записать ответ в строки заметки. `false` — такого напоминания уже нет:
/// на него ответили на другом устройстве или срок поменяли.
pub fn answer(
    lines: &mut [Line],
    key: &Key,
    how: Answer,
    now: NaiveDateTime,
    day: NaiveTime,
) -> bool {
    let Some(l) = lines
        .iter_mut()
        .find(|l| l.id == key.line && fire_ms(l, day) == Some(key.fire_ms))
    else {
        return false;
    };
    match how {
        Answer::Done => {
            l.done = true;
            l.ext.retain(|e| e.tag != line_ext::SNOOZE);
            roll(std::slice::from_mut(l), now, day);
        }
        Answer::Until(ms) => l.ext_set(line_ext::SNOOZE, &ms),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    fn due(s: &str, rep: u16) -> Due {
        let t = at(s);
        Due {
            minutes: t.and_utc().timestamp() / 60,
            time: true,
            repeat: rep,
            day: t.day() as u8,
        }
    }

    fn nine() -> NaiveTime {
        day_time("09:00")
    }

    fn next_at(d: Due, now: &str) -> String {
        let n = next(&d, at(now), nine()).unwrap();
        moment(&n, nine())
            .unwrap()
            .format("%Y-%m-%d %H:%M")
            .to_string()
    }

    #[test]
    fn repeats_land_after_now() {
        use repeat::*;
        let cases = [
            // Вовремя, заранее и после долгого простоя.
            (
                "2026-12-29 18:00",
                DAY,
                "2026-12-29 18:05",
                "2026-12-30 18:00",
            ),
            (
                "2026-12-29 18:00",
                DAY,
                "2026-12-29 10:00",
                "2026-12-30 18:00",
            ),
            (
                "2026-12-01 18:00",
                DAY,
                "2026-12-29 18:00",
                "2026-12-30 18:00",
            ),
            (
                "2026-12-01 18:00",
                DAY,
                "2026-12-29 17:59",
                "2026-12-29 18:00",
            ),
            (
                "2027-01-01 10:00",
                WEEK,
                "2027-01-01 10:01",
                "2027-01-08 10:00",
            ),
            (
                "2027-01-01 10:00",
                WEEK,
                "2027-01-20 00:00",
                "2027-01-22 10:00",
            ),
            // 31-е не съезжает насовсем.
            (
                "2027-01-31 10:00",
                MONTH,
                "2027-01-31 10:01",
                "2027-02-28 10:00",
            ),
            (
                "2027-01-31 10:00",
                MONTH,
                "2027-03-05 00:00",
                "2027-03-31 10:00",
            ),
            (
                "2027-01-15 10:00",
                MONTH,
                "2027-06-15 10:00",
                "2027-07-15 10:00",
            ),
            (
                "2028-02-29 10:00",
                YEAR,
                "2028-02-29 10:01",
                "2029-02-28 10:00",
            ),
            (
                "2028-02-29 10:00",
                YEAR,
                "2031-12-01 00:00",
                "2032-02-29 10:00",
            ),
        ];
        for (start, rep, now, want) in cases {
            assert_eq!(next_at(due(start, rep), now), want, "{start} {rep} {now}");
        }
        // Из съехавшего февраля март снова 31-е.
        let feb = next(
            &due("2027-01-31 10:00", MONTH),
            at("2027-02-01 00:00"),
            nine(),
        )
        .unwrap();
        assert_eq!(next_at(feb, "2027-02-28 10:01"), "2027-03-31 10:00");
        assert_eq!(
            next(
                &due("2027-01-01 10:00", NONE),
                at("2027-01-02 00:00"),
                nine()
            ),
            None
        );
        assert_eq!(
            next(&due("2027-01-01 10:00", 77), at("2027-01-02 00:00"), nine()),
            None
        );
    }

    #[test]
    fn day_without_time_uses_settings() {
        let mut d = due("2026-12-28 00:00", repeat::DAY);
        d.time = false;
        // Вчерашний отметили в 8:00: сегодняшний ещё впереди; в 10:00 — уже нет.
        assert_eq!(next_at(d, "2026-12-29 08:00"), "2026-12-29 09:00");
        assert_eq!(next_at(d, "2026-12-29 10:00"), "2026-12-30 09:00");
        assert_eq!(day_time("7:30").to_string(), "07:30:00");
        assert_eq!(day_time("ерунда"), nine());
    }

    #[test]
    fn text_roundtrip() {
        let d = parse_due("2026-12-30T19:00", true, repeat::WEEK).unwrap();
        assert_eq!(d, due("2026-12-30 19:00", repeat::WEEK));
        assert_eq!(due_text(&d).unwrap(), "2026-12-30T19:00");
        assert_eq!(parse_due("завтра", true, 0), None);
        assert_eq!(
            tomorrow_ms(at("2026-12-31 23:50"), nine()),
            local_ms(at("2027-01-01 09:00"))
        );
    }

    #[test]
    fn broken_dates_do_not_panic() {
        for minutes in [i64::MIN, i64::MAX, 1 << 50] {
            let d = Due {
                minutes,
                time: true,
                repeat: repeat::YEAR,
                day: 255,
            };
            assert_eq!(next(&d, at("2026-12-29 08:00"), nine()), None);
            assert_eq!(moment(&d, nine()), None);
        }
        // Очень старый срок с повтором догоняет сегодняшний день.
        let d = due("1900-01-01 10:00", repeat::DAY);
        assert_eq!(next_at(d, "2026-12-29 11:00"), "2026-12-30 10:00");
    }

    #[test]
    fn answers() {
        let now = at("2026-12-29 18:01");
        let mut l = Line::new(kind::TASK, "полить цветы").unwrap();
        assert_eq!(fire_ms(&l, nine()), None);
        l.ext_set(line_ext::DUE, &due("2026-12-29 18:00", repeat::WEEK));
        let key = |l: &Line| Key {
            fire_ms: fire_ms(l, nine()).unwrap(),
            note: NoteId([1; 16]),
            line: l.id,
        };
        let first = key(&l);
        assert_eq!(first.fire_ms, local_ms(at("2026-12-29 18:00")).unwrap());

        let mut lines = [l];
        assert!(answer(&mut lines, &first, Answer::Until(5), now, nine()));
        assert_eq!(fire_ms(&lines[0], nine()), Some(5));
        // Второй ответ на то же напоминание опоздал.
        assert!(!answer(&mut lines, &first, Answer::Done, now, nine()));

        let snoozed = key(&lines[0]);
        assert!(answer(&mut lines, &snoozed, Answer::Done, now, nine()));
        assert!(!lines[0].done);
        assert_eq!(fire_ms(&lines[0], nine()), local_ms(at("2027-01-05 18:00")));

        // Без повтора пункт просто сделан.
        lines[0].ext_set(line_ext::DUE, &due("2026-12-29 18:00", repeat::NONE));
        let once = key(&lines[0]);
        assert!(answer(&mut lines, &once, Answer::Done, now, nine()));
        assert!(lines[0].done);
        assert_eq!(fire_ms(&lines[0], nine()), None);
    }
}
