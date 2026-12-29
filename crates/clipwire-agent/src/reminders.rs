//! Напоминания о пунктах заметок: когда сработает срок, когда следующий
//! повтор и что меняет ответ человека.
//!
//! Срок хранится местным временем ([`Due`]), поэтому момент срабатывания
//! каждое устройство считает по своим часам. Ответ («Готово», «Отложить») —
//! обычная правка заметки: на остальных устройствах напоминание гаснет, когда
//! она дойдёт.

use chrono::{DateTime, Datelike, Days, Local, Months, NaiveDateTime, NaiveTime, TimeZone};
use clipwire_core::note::{Due, Line, LineId, Snooze, kind, line_ext, repeat};
use clipwire_core::{ExtList, NoteId};
use serde::{Deserialize, Serialize};

use crate::notes::View;

/// О чём напоминание: пункт и его раз. Каждое повторение, отложенный и
/// перенесённый срок — разные напоминания. Моментом срабатывания раз не назвать:
/// он меняется с часовым поясом и настройкой часа, и скрытое всплыло бы снова.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Id {
    pub note: NoteId,
    pub line: LineId,
    /// Минуты срока ([`Due::minutes`]) или момент, до которого отложено, мс Unix.
    pub at: i64,
}

/// Сработавшее или будущее напоминание.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub fire_ms: i64,
    pub id: Id,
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

/// Смещение местных часов от UTC, секунды.
pub fn utc_offset() -> i32 {
    Local::now().offset().local_minus_utc()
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
        .or_else(|| ms(at.checked_add_signed(chrono::Duration::hours(1))?))
        .map(|t| t.timestamp_millis())
}

/// Напоминание строки, которое уже сработало (не больше одного: неотвеченные
/// повторения сменяют друг друга), и следующее будущее: момент, мс Unix, и `Id::at`.
fn fires(l: &Line, now: NaiveDateTime, day: NaiveTime) -> [Option<(i64, i64)>; 2] {
    if l.kind != kind::TASK || l.done {
        return [None, None];
    }
    let Some(due) = l.ext_get::<Due>(line_ext::DUE) else {
        return [None, None];
    };
    let at = |d: Due| Some((local_ms(moment(&d, day)?)?, d.minutes));
    let last = last(&due, now, day);
    let coming = match last {
        None => at(due),
        Some(_) => next(&due, now, day).and_then(at),
    };
    let last = last.and_then(at);
    // Отложили прошлый срок, а его с тех пор перенесли: метка больше не о нём.
    let snooze = l
        .ext_get::<Snooze>(line_ext::SNOOZE)
        .filter(|s| s.due == due.minutes)
        .map(|s| (s.until, s.until));
    // Повторение новее отложенного важнее его.
    let cur = match (snooze, last) {
        (Some(s), Some(l)) if l.0 > s.0 => Some(l),
        (Some(s), _) => Some(s),
        (None, l) => l,
    };
    [cur, coming]
}

/// Срок, о котором напоминать сейчас: у повтора последнее наступившее
/// повторение, иначе сам срок.
pub fn current(due: &Due, now: NaiveDateTime, day: NaiveTime) -> Due {
    last(due, now, day).unwrap_or(*due)
}

/// Все напоминания заметок, ближайшие первыми. Когда наступает любое из
/// будущих, список надо собрать заново.
pub fn collect(notes: &[View], now: NaiveDateTime, day: NaiveTime) -> Vec<Key> {
    let mut out: Vec<Key> = notes
        .iter()
        .flat_map(|v| {
            v.note.lines.iter().flat_map(|l| {
                fires(l, now, day)
                    .into_iter()
                    .flatten()
                    .map(|(fire_ms, at)| Key {
                        fire_ms,
                        id: Id {
                            note: v.id,
                            line: l.id,
                            at,
                        },
                    })
            })
        })
        .collect();
    // Одновременные из одной заметки идут как в ней. Порядок самих заметок
    // постоянный: по времени правки строки менялись бы местами на глазах.
    out.sort_by_key(|k| (k.fire_ms, k.id.note));
    out
}

/// Срок через `n` повторений, `n` больше нуля.
fn nth(due: &Due, n: u64) -> Option<Due> {
    let start = DateTime::from_timestamp(due.minutes.checked_mul(60)?, 0)?.naive_utc();
    let months = |n: u64| start.checked_add_months(Months::new(n.try_into().ok()?));
    let mut at = match due.repeat {
        repeat::DAY => start.checked_add_days(Days::new(n))?,
        repeat::WEEK => start.checked_add_days(Days::new(n.checked_mul(7)?))?,
        repeat::MONTH => months(n)?,
        repeat::YEAR => months(n.checked_mul(12)?)?,
        _ => return None,
    };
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
}

/// Первое повторение позже `after` и его номер. `None` — срок не повторяется.
fn next_n(due: &Due, after: NaiveDateTime, day: NaiveTime) -> Option<(u64, Due)> {
    let cur = moment(due, day)?;
    // Сколько шагов точно прошло; дальше по одному, их не больше двух.
    let skip = match due.repeat {
        repeat::DAY => (after - cur).num_days() as u64,
        repeat::WEEK => (after - cur).num_weeks() as u64,
        repeat::MONTH => months(cur, after),
        repeat::YEAR => months(cur, after) / 12,
        _ => return None,
    };
    (skip.saturating_sub(1)..=skip + 2)
        .filter(|n| *n > 0)
        .filter_map(|n| Some((n, nth(due, n)?)))
        .find(|(_, d)| moment(d, day).is_some_and(|m| m > after))
}

/// Следующий раз повторяющегося срока: первый после и нынешнего, и `now`.
/// `None` — срок не повторяется.
pub fn next(due: &Due, now: NaiveDateTime, day: NaiveTime) -> Option<Due> {
    let after = moment(due, day)?.max(now);
    next_n(due, after, day).map(|(_, d)| d)
}

/// Последний наступивший раз. `None` — срок ещё впереди.
fn last(due: &Due, now: NaiveDateTime, day: NaiveTime) -> Option<Due> {
    if moment(due, day)? > now {
        return None;
    }
    match next_n(due, now, day) {
        Some((n, _)) if n > 1 => nth(due, n - 1),
        _ => Some(*due),
    }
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
    id: &Id,
    how: Answer,
    now: NaiveDateTime,
    day: NaiveTime,
) -> bool {
    let Some(l) = lines
        .iter_mut()
        .find(|l| l.id == id.line && fires(l, now, day)[0].is_some_and(|f| f.1 == id.at))
    else {
        return false;
    };
    match how {
        Answer::Done => {
            l.done = true;
            l.ext.retain(|e| e.tag != line_ext::SNOOZE);
            roll(std::slice::from_mut(l), now, day);
        }
        Answer::Until(until) => {
            if let Some(due) = l.ext_get::<Due>(line_ext::DUE).map(|d| d.minutes) {
                l.ext_set(line_ext::SNOOZE, &Snooze { until, due });
            }
        }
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

    fn task(d: Due) -> Line {
        let mut l = Line::new(kind::TASK, "полить цветы").unwrap();
        l.ext_set(line_ext::DUE, &d);
        l
    }

    /// Что сработало к этому времени: местное время и ключ.
    fn fired(l: &Line, now: &str) -> Option<(i64, Id)> {
        let (ms, at) = fires(l, at(now), nine())[0]?;
        Some((
            ms,
            Id {
                note: NoteId([1; 16]),
                line: l.id,
                at,
            },
        ))
    }

    fn ms(s: &str) -> i64 {
        local_ms(at(s)).unwrap()
    }

    #[test]
    fn answers() {
        let now = at("2026-12-29 18:01");
        let plain = Line::new(kind::TASK, "без срока").unwrap();
        assert_eq!(fires(&plain, now, nine()), [None, None]);
        let l = task(due("2026-12-29 18:00", repeat::WEEK));
        assert_eq!(fired(&l, "2026-12-29 17:59"), None);
        let (when, first) = fired(&l, "2026-12-29 18:01").unwrap();
        assert_eq!(when, ms("2026-12-29 18:00"));

        let mut lines = [l];
        let until = ms("2026-12-29 19:00");
        assert!(answer(
            &mut lines,
            &first,
            Answer::Until(until),
            now,
            nine()
        ));
        let (when, snoozed) = fired(&lines[0], "2026-12-29 18:01").unwrap();
        assert_eq!(when, until);
        // Второй ответ на то же напоминание опоздал.
        assert!(!answer(&mut lines, &first, Answer::Done, now, nine()));

        assert!(answer(&mut lines, &snoozed, Answer::Done, now, nine()));
        assert!(!lines[0].done);
        assert_eq!(fired(&lines[0], "2026-12-29 18:01"), None);
        assert_eq!(
            fires(&lines[0], now, nine())[1].unwrap().0,
            ms("2027-01-05 18:00")
        );

        // Без повтора пункт просто сделан.
        let mut lines = [task(due("2026-12-29 18:00", repeat::NONE))];
        let once = fired(&lines[0], "2026-12-29 18:01").unwrap().1;
        assert!(answer(&mut lines, &once, Answer::Done, now, nine()));
        assert!(lines[0].done);
        assert_eq!(fires(&lines[0], now, nine()), [None, None]);
    }

    #[test]
    fn unanswered_repeat_fires_again() {
        let mut l = task(due("2026-12-29 09:00", repeat::DAY));
        let (_, first) = fired(&l, "2026-12-29 10:00").unwrap();
        // Не ответили: назавтра это новое напоминание, а старого уже нет.
        let (when, second) = fired(&l, "2026-12-30 09:00").unwrap();
        assert_eq!(when, ms("2026-12-30 09:00"));
        assert_ne!(first, second);
        assert_eq!(
            fires(&l, at("2026-12-29 10:00"), nine())[1].unwrap().0,
            when
        );
        // Отложенное вчера сменяется сегодняшним, отложенное на потом — нет.
        let snooze = |l: &mut Line, s: &str| {
            let d: Due = l.ext_get(line_ext::DUE).unwrap();
            l.ext_set(
                line_ext::SNOOZE,
                &Snooze {
                    until: ms(s),
                    due: d.minutes,
                },
            );
        };
        snooze(&mut l, "2026-12-29 12:00");
        assert_eq!(
            fired(&l, "2026-12-29 13:00").unwrap().0,
            ms("2026-12-29 12:00")
        );
        assert_eq!(
            fired(&l, "2026-12-30 10:00").unwrap().0,
            ms("2026-12-30 09:00")
        );
        snooze(&mut l, "2026-12-30 11:00");
        assert_eq!(
            fired(&l, "2026-12-30 10:00").unwrap().0,
            ms("2026-12-30 11:00")
        );
        // «Готово» за позавчерашнее переносит на завтра, а не на вчера.
        let mut lines = [task(due("2026-12-27 09:00", repeat::DAY))];
        let id = fired(&lines[0], "2026-12-29 10:00").unwrap().1;
        assert!(answer(
            &mut lines,
            &id,
            Answer::Done,
            at("2026-12-29 10:00"),
            nine()
        ));
        let d: Due = lines[0].ext_get(line_ext::DUE).unwrap();
        assert_eq!(due_text(&d).unwrap(), "2026-12-30T09:00");
        // Конец месяца: последний раз был 28 февраля.
        let d = due("2027-01-31 09:00", repeat::MONTH);
        assert_eq!(
            due_text(&current(&d, at("2027-03-05 10:00"), nine())).unwrap(),
            "2027-02-28T09:00"
        );
    }

    /// Без связи на одном устройстве отложили, на другом ответили «Готово»:
    /// после слияния отложенного напоминания о сделанном нет.
    #[test]
    fn snooze_does_not_outlive_done() {
        use clipwire_core::{DeviceId, Note, note::merge};
        let now = at("2026-12-29 18:01");
        let note = |l: &Line, seq| Note {
            lines: vec![l.clone()],
            deleted: false,
            at_ms: seq as i64,
            seq,
            device: DeviceId([7; 32]),
            ext: vec![],
        };
        let base = note(&task(due("2026-12-29 18:00", repeat::WEEK)), 1);
        let id = fired(&base.lines[0], "2026-12-29 18:01").unwrap().1;
        let (mut a, mut b) = (base.clone(), base.clone());
        let until = Answer::Until(ms("2026-12-29 18:11"));
        assert!(answer(&mut a.lines, &id, until, now, nine()));
        assert!(answer(&mut b.lines, &id, Answer::Done, now, nine()));
        for (mine, theirs) in [(&a, &b), (&b, &a)] {
            let m = merge(Some(&base), mine, theirs).unwrap();
            assert_eq!(fired(&m.lines[0], "2026-12-29 19:00"), None);
            let next = fires(&m.lines[0], now, nine())[1].unwrap().0;
            assert_eq!(next, ms("2027-01-05 18:00"));
        }
    }
}
