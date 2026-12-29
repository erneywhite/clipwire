//! Напоминания о пунктах заметок: планировщик, окно в углу экрана и
//! системные уведомления. Когда что сработает, считает
//! `clipwire_agent::reminders`.
//!
//! Окно одно, сколько бы напоминаний ни сработало. Оно не принимает фокус
//! (`focusable: false`): печать в другой программе не прервётся, а Enter не
//! нажмёт в нём кнопку. Показывает его страница, когда нарисовалась и знает
//! свою высоту (`reminders_fit`).

use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use clipwire_agent::history::now_ms;
use clipwire_agent::i18n::{tr, trf};
use clipwire_agent::reminders::{self as core, Answer, Id, Key};
use clipwire_core::note::{Due, line_ext};
use clipwire_core::{ExtList, NoteId};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Listener, Manager};

use crate::AppState;

pub const WINDOW: &str = "reminder";
const FILE: &str = "reminders.json";
/// Ширина окна и отступ от края рабочей области, логические пиксели.
const WIDTH: f64 = 360.0;
const MARGIN: f64 = 12.0;
/// Дольше не спать: часы могли перевести, компьютер мог проснуться.
const NAP: Duration = Duration::from_secs(20);
/// Больше системных уведомлений разом не показывать, одно общее.
const MAX_TOASTS: usize = 3;

/// То, что переживает перезапуск.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    /// О сроках раньше этого момента устройство не напоминает: заметки могли
    /// прийти из группы уже со старыми сроками.
    since_ms: i64,
    /// Напоминания, скрытые на этом устройстве.
    hidden: BTreeSet<Id>,
}

struct State {
    store: Store,
    keys: Vec<Key>,
    /// Заметки или настройки поменялись, `keys` устарели.
    dirty: bool,
    /// Когда и при каком смещении от UTC собраны `keys`.
    built_ms: i64,
    offset: i32,
    /// Что сейчас в окне.
    shown: Vec<Key>,
    /// Когда запустилась программа: сработавшее раньше пропущено.
    start_ms: i64,
}

pub struct Reminders {
    state: Mutex<State>,
    wake: Condvar,
}

impl Reminders {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn changed(&self) {
        self.lock().dirty = true;
        self.wake.notify_all();
    }
}

fn file(app: &AppHandle) -> PathBuf {
    app.state::<AppState>().paths.dir.join(FILE)
}

fn save(app: &AppHandle, store: &Store) {
    let res = serde_json::to_vec(store)
        .map_err(anyhow::Error::from)
        .and_then(|b| clipwire_agent::state::write_atomic(&file(app), &b));
    if let Err(e) = res {
        tracing::warn!("состояние напоминаний не сохранилось: {e:#}");
    }
}

fn settings(app: &AppHandle) -> clipwire_agent::settings::Settings {
    let state = app.state::<AppState>();
    let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
    s.clone()
}

/// Системными уведомлениями или своим окном. На Wayland без XWayland
/// программа не выбирает место окна, поэтому по умолчанию там уведомления.
fn system(choice: Option<bool>) -> bool {
    #[cfg(target_os = "linux")]
    let auto = std::env::var_os("WAYLAND_DISPLAY").is_some() && !crate::popup::on_xwayland();
    #[cfg(not(target_os = "linux"))]
    let auto = false;
    choice.unwrap_or(auto)
}

/// Впереди сам Clipwire, и баннер системного уведомления не всплывёт: macOS
/// молча кладёт уведомления активной программы в Центр уведомлений.
fn in_front() -> bool {
    #[cfg(target_os = "macos")]
    return objc2_app_kit::NSRunningApplication::currentApplication().isActive();
    #[cfg(not(target_os = "macos"))]
    false
}

/// Показать своё окно вместо системного уведомления. Уже открытое так окно
/// остаётся до ответа, даже если человек ушёл в другую программу.
fn instead(any: bool, shown: bool, in_front: impl Fn() -> bool) -> bool {
    cfg!(target_os = "macos") && any && (shown || in_front())
}

/// Пора собрать список заново: наступило одно из будущих напоминаний (у
/// повтора за ним стоит следующее) или часы перевели назад.
fn stale(keys: &[Key], built: i64, now: i64) -> bool {
    now < built || keys.iter().any(|k| k.fire_ms > built && k.fire_ms <= now)
}

/// Что должно быть на экране.
fn active(keys: &[Key], store: &Store, now: i64) -> Vec<Key> {
    keys.iter()
        .filter(|k| (store.since_ms..=now).contains(&k.fire_ms) && !store.hidden.contains(&k.id))
        .copied()
        .collect()
}

pub fn spawn(app: &AppHandle) {
    let now = now_ms();
    let mut store: Store = std::fs::read(file(app))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| {
            let s = Store {
                since_ms: now,
                ..Store::default()
            };
            save(app, &s);
            s
        });
    // В первый запуск часы могли убежать вперёд: не молчать до той даты.
    store.since_ms = store.since_ms.min(now);
    app.manage(Reminders {
        state: Mutex::new(State {
            store,
            keys: vec![],
            dirty: true,
            built_ms: 0,
            offset: 0,
            shown: vec![],
            start_ms: now,
        }),
        wake: Condvar::new(),
    });
    for event in ["clipwire://notes-changed", "clipwire://settings-changed"] {
        let handle = app.clone();
        app.listen(event, move |_| handle.state::<Reminders>().changed());
    }
    let app = app.clone();
    let run = move || {
        loop {
            // Без напоминаний до перезапуска хуже, чем одна запись в журнале.
            let nap = std::panic::catch_unwind(AssertUnwindSafe(|| tick(&app))).unwrap_or(NAP);
            let r = app.state::<Reminders>();
            let g = r.lock();
            if !g.dirty {
                drop(r.wake.wait_timeout(g, nap));
            }
        }
    };
    if let Err(e) = std::thread::Builder::new()
        .name("reminders".into())
        .spawn(run)
    {
        tracing::error!("напоминания не запустились: {e}");
    }
}

/// Один проход: пересчитать, показать новое. Возвращает, сколько спать.
fn tick(app: &AppHandle) -> Duration {
    let r = app.state::<Reminders>();
    let s = settings(app);
    let (now, offset) = (now_ms(), core::utc_offset());
    let rebuild = {
        let mut g = r.lock();
        std::mem::take(&mut g.dirty)
            || stale(&g.keys, g.built_ms, now)
            // Другой часовой пояс: «9:00» теперь в другой момент.
            || g.offset != offset
    };
    if rebuild {
        let keys = core::collect(
            &app.state::<AppState>().notes.list(),
            core::now(),
            core::day_time(&s.remind_time),
        );
        let mut g = r.lock();
        let g = &mut *g;
        // Ответили, перенесли или удалили: помнить больше нечего.
        let before = g.store.hidden.len();
        let known: BTreeSet<Id> = keys.iter().map(|k| k.id).collect();
        g.store.hidden.retain(|id| known.contains(id));
        if g.store.hidden.len() != before {
            save(app, &g.store);
        }
        g.keys = keys;
        (g.built_ms, g.offset) = (now, offset);
    }

    let mut g = r.lock();
    let st = &mut *g;
    let act = if s.remind_here {
        active(&st.keys, &st.store, now)
    } else {
        vec![]
    };
    let nap = st.keys.iter().find(|k| k.fire_ms > now).map_or(NAP, |k| {
        Duration::from_millis((k.fire_ms - now) as u64).min(NAP)
    });
    if system(s.remind_system) && !instead(!act.is_empty(), !st.shown.is_empty(), in_front) {
        // Уведомление живёт само, второй раз о том же не напоминать.
        st.store.hidden.extend(act.iter().map(|k| k.id));
        let had = !std::mem::take(&mut st.shown).is_empty();
        if !act.is_empty() {
            save(app, &st.store);
        }
        drop(g);
        if had {
            close(app);
        }
        toasts(app, &act, s.sound_on_remind);
        return nap;
    }
    if act == st.shown {
        return nap;
    }
    let new = act.iter().any(|k| st.shown.iter().all(|s| s.id != k.id));
    st.shown = act;
    let empty = st.shown.is_empty();
    drop(g);
    if empty {
        close(app);
        return nap;
    }
    match crate::ensure_window(app, WINDOW) {
        Ok(_) => {
            let _ = app.emit_to(WINDOW, "clipwire://reminders", ());
            if new && s.sound_on_remind {
                crate::sound::play(crate::sound::Sound::Remind);
            }
        }
        Err(e) => tracing::warn!("окно напоминания не открылось: {e}"),
    }
    nap
}

fn close(app: &AppHandle) {
    crate::destroy_window_if(app, WINDOW, |_| {
        app.state::<Reminders>().lock().shown.is_empty()
    });
}

fn toasts(app: &AppHandle, keys: &[Key], sound: bool) {
    use tauri_plugin_notification::NotificationExt;
    if keys.is_empty() {
        return;
    }
    if sound {
        crate::sound::play(crate::sound::Sound::Remind);
    }
    let show = |title: &str, body: &str| {
        let b = app.notification().builder().title(title).body(body);
        if let Err(e) = b.show() {
            tracing::warn!("напоминание не показалось: {e}");
        }
    };
    let items = items(app, keys);
    if items.len() > MAX_TOASTS {
        let text: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
        let title = trf("Напоминания: {n}", &[("n", &items.len())]);
        return show(&title, &text.join("\n"));
    }
    for i in items {
        let title = if i.title.is_empty() {
            tr("Напоминание")
        } else {
            &i.title
        };
        show(title, &i.text);
    }
}

/// Напоминание в окне.
#[derive(Debug, Clone, Serialize)]
pub struct ReminderDto {
    /// `Id::at`: вместе с note и line — ключ напоминания.
    key: i64,
    note: String,
    line: String,
    text: String,
    /// Первая строка заметки; пусто, если это сам пункт.
    title: String,
    /// Срок: `2026-12-30T19:00`.
    at: String,
    time: bool,
    repeat: u16,
    /// Следующий раз, если срок повторяется.
    next: Option<String>,
    /// Сработало, пока программа не работала.
    missed: bool,
}

fn items(app: &AppHandle, keys: &[Key]) -> Vec<ReminderDto> {
    let day = core::day_time(&settings(app).remind_time);
    let start = app.state::<Reminders>().lock().start_ms;
    let notes = &app.state::<AppState>().notes;
    let item = |k: &Key| {
        let v = notes.get(&k.id.note)?;
        let l = v.note.lines.iter().find(|l| l.id == k.id.line)?;
        let due = core::current(&l.ext_get::<Due>(line_ext::DUE)?, core::now(), day);
        let title = v.note.lines.iter().find(|l| !l.text.trim().is_empty());
        Some(ReminderDto {
            key: k.id.at,
            note: k.id.note.hex(),
            line: crate::notes::hex(&k.id.line.0),
            text: l.text.clone(),
            title: title
                .filter(|t| t.id != l.id)
                .map(|t| t.text.clone())
                .unwrap_or_default(),
            at: core::due_text(&due)?,
            time: due.time,
            repeat: due.repeat,
            next: core::next(&due, core::now(), day).and_then(|d| core::due_text(&d)),
            missed: k.fire_ms < start,
        })
    };
    keys.iter().filter_map(item).collect()
}

/// Что выбрано, пока человек не выбирал сам.
#[tauri::command]
pub fn reminders_system_default() -> bool {
    system(None)
}

#[tauri::command(async)]
pub fn reminders_list(app: AppHandle) -> Vec<ReminderDto> {
    let keys = app.state::<Reminders>().lock().shown.clone();
    items(&app, &keys)
}

/// Страница нарисовалась, ей нужна такая высота: поставить окно в угол и
/// показать.
#[tauri::command(async)]
pub fn reminders_fit(window: tauri::WebviewWindow, height: f64) -> Result<(), String> {
    if window.label() != WINDOW {
        return Err("не то окно".into());
    }
    if window.state::<Reminders>().lock().shown.is_empty() {
        return Ok(());
    }
    let monitor = window
        .primary_monitor()
        .ok()
        .flatten()
        .or_else(|| window.available_monitors().ok()?.into_iter().next())
        .ok_or("нет монитора")?;
    let (scale, area) = (monitor.scale_factor(), monitor.work_area());
    let p = place(
        (area.position.x, area.position.y),
        (area.size.width, area.size.height),
        scale,
        height,
        cfg!(target_os = "macos"),
    );
    let err = |e: tauri::Error| e.to_string();
    // GTK не делает окно неизменяемого размера ниже 200 px, и под одним
    // напоминанием оставалась пустая полоса: размер держат границы.
    #[cfg(target_os = "linux")]
    {
        let size = tauri::PhysicalSize::new(p.2, p.3);
        let _ = window.set_resizable(true);
        let _ = window.set_min_size(Some(size));
        let _ = window.set_max_size(Some(size));
    }
    crate::resize_to(&window, scale, p.2, p.3);
    crate::move_to(&window, scale, p.0, p.1);
    if !window.is_visible().unwrap_or(false) {
        // Перед самым показом: на Windows этот вызов сам показывает окно.
        let _ = window.set_content_protected(crate::hide_from_capture(window.app_handle()));
        window.show().map_err(err)?;
    }
    Ok(())
}

/// Место окна (x, y, ширина, высота) в правом углу рабочей области: `top` —
/// в верхнем, там свои уведомления показывает macOS.
fn place(
    pos: (i32, i32),
    size: (u32, u32),
    scale: f64,
    height: f64,
    top: bool,
) -> (i32, i32, u32, u32) {
    let px = |v: f64| (v * scale).round() as i32;
    let gap = px(MARGIN);
    let max = (size.1 as i32 - 2 * gap).max(1);
    let (w, h) = (px(WIDTH), px(height.clamp(1.0, 4000.0)).min(max));
    let y = if top {
        pos.1 + gap
    } else {
        pos.1 + size.1 as i32 - gap - h
    };
    (pos.0 + size.0 as i32 - gap - w, y, w as u32, h as u32)
}

#[derive(Debug, Clone, Deserialize)]
pub struct KeyDto {
    key: i64,
    note: String,
    line: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerDto {
    Done,
    TenMinutes,
    Hour,
    Tomorrow,
    /// Убрать с экрана на этом устройстве, срок остаётся.
    Hide,
}

/// Ответ на напоминания из окна.
#[tauri::command(async)]
pub fn reminders_answer(
    app: AppHandle,
    keys: Vec<KeyDto>,
    answer: AnswerDto,
) -> Result<(), String> {
    let keys = keys
        .into_iter()
        .map(|k| {
            Ok(Id {
                at: k.key,
                note: crate::notes::note_id(&k.note)?,
                line: clipwire_core::note::LineId(crate::notes::unhex(&k.line)?),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let day = core::day_time(&settings(&app).remind_time);
    let now = core::now();
    let how = match answer {
        AnswerDto::Hide => {
            let r = app.state::<Reminders>();
            let mut g = r.lock();
            g.store.hidden.extend(&keys);
            save(&app, &g.store);
            drop(g);
            r.changed();
            return Ok(());
        }
        AnswerDto::Done => Answer::Done,
        AnswerDto::TenMinutes => Answer::Until(now_ms() + 10 * 60_000),
        AnswerDto::Hour => Answer::Until(now_ms() + 60 * 60_000),
        AnswerDto::Tomorrow => Answer::Until(core::tomorrow_ms(now, day).ok_or("нет такого дня")?),
    };
    let ids: BTreeSet<NoteId> = keys.iter().map(|k| k.note).collect();
    let mut result = Ok(());
    for id in ids {
        let notes = &app.state::<AppState>().notes;
        let Some(v) = notes.get(&id) else { continue };
        let mut lines = v.note.lines.clone();
        for k in keys.iter().filter(|k| k.note == id) {
            // Уже ответили на другом устройстве: менять нечего.
            core::answer(&mut lines, k, how, now, day);
        }
        if let Err(e) = notes.save(&id, &v.note.lines, lines) {
            result = Err(crate::notes::save_error(e));
        }
    }
    crate::notes::changed(&app);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipwire_core::note::LineId;

    #[test]
    fn active_skips_old_hidden_and_future() {
        let k = |fire_ms| Key {
            fire_ms,
            id: Id {
                note: NoteId([1; 16]),
                line: LineId([1; 8]),
                at: fire_ms,
            },
        };
        let store = Store {
            since_ms: 100,
            hidden: [k(150).id].into(),
        };
        let keys = [k(50), k(100), k(150), k(200), k(300)];
        assert_eq!(active(&keys, &store, 200), [k(100), k(200)]);
        assert!(!stale(&keys, 200, 250));
        assert!(stale(&keys, 200, 300));
        assert!(stale(&keys, 200, 199), "часы перевели назад");
        // Скрытое переживает запись на диск.
        let json = serde_json::to_vec(&store).unwrap();
        let back: Store = serde_json::from_slice(&json).unwrap();
        assert_eq!(back.hidden, store.hidden);
    }

    #[test]
    fn window_stays_in_the_corner() {
        // Панель задач снизу, масштаб 150 %.
        assert_eq!(
            place((0, 0), (1920, 1032), 1.5, 120.0, false),
            (1362, 834, 540, 180)
        );
        // Второй монитор слева, верхний угол, высота больше экрана.
        assert_eq!(
            place((-1000, 25), (1000, 700), 1.0, 5000.0, true),
            (-372, 37, 360, 676)
        );
    }
}
