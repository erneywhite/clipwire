//! Окно вставки у курсора: показ, позиционирование, предпросмотр и вставка.

use clipwire_agent::i18n::{tr, trf};
use std::sync::Mutex;

use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

use crate::AppState;

/// Ширина панели предпросмотра в логических пикселях.
const PREVIEW_WIDTH: f64 = 420.0;
/// Отступ окна от курсора и от краёв рабочей области.
const GAP: f64 = 8.0;

/// Состояние окна вставки между показами.
#[derive(Default)]
pub struct PopupState {
    /// Окно, которое было активным до показа, — туда вставляем.
    #[cfg(windows)]
    prev_window: Mutex<isize>,
    /// PID программы, которая была активной до показа (macOS).
    #[cfg(target_os = "macos")]
    prev_pid: Mutex<Option<i32>>,
    /// Окно X11, которое было активным до показа (Linux, сессия Xorg).
    #[cfg(target_os = "linux")]
    prev_x11: Mutex<Option<u32>>,
    /// Где окно стоит без предпросмотра (физические пиксели) и куда раскрыт предпросмотр.
    base: Mutex<Option<Base>>,
}

#[derive(Clone, Copy)]
struct Base {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    scale: f64,
    /// Границы рабочей области монитора.
    area_x: i32,
    area_w: u32,
}

#[cfg(target_os = "linux")]
pub mod global_shortcuts;
#[cfg(target_os = "linux")]
pub mod gnome_shortcut;
#[cfg(target_os = "linux")]
pub mod kde_shortcut;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod portal;
#[cfg(target_os = "linux")]
pub use linux::{on_xwayland, use_xwayland};
#[cfg(target_os = "linux")]
pub use portal::Portal;

/// Может ли окно вставки само вставить в прежнее окно. Нет — на Wayland:
/// там элемент только кладётся в буфер.
pub fn can_paste_into_active() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::can_paste()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Где открывается окно вставки.
// На Windows и macOS всегда у курсора, остальное — для Linux на Wayland.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// У курсора мыши (Windows, macOS, Xorg).
    Cursor,
    /// В углу у панели, со стороны трея: GNOME и KDE на Wayland. Курсора там
    /// не видно, а окна Clipwire идут через XWayland (см.
    /// `linux::use_xwayland`), где место окна задаёт программа.
    Tray,
    /// По центру: остальные Wayland-оболочки, место выбирает сама оболочка.
    Center,
}

fn placement() -> Placement {
    #[cfg(target_os = "linux")]
    {
        if linux::can_paste() {
            Placement::Cursor
        } else if linux::on_xwayland() {
            Placement::Tray
        } else {
            Placement::Center
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Placement::Cursor
    }
}

/// Угол у панели: панель — это полоса, на которую рабочая область меньше
/// экрана. Окно встаёт у неё, справа (там трей); у боковой панели — внизу.
/// Панели не видно (скрывается сама) — справа сверху. Возвращает точку, от
/// которой окно отходит внутрь рабочей области.
fn tray_corner(area: (i32, i32, i32, i32), screen: (i32, i32, i32, i32)) -> (i32, i32) {
    let (ax, ay, aw, ah) = area;
    let (sx, sy, sw, sh) = screen;
    let (right, bottom) = (ax + aw, ay + ah);
    if ay > sy {
        (right, ay)
    } else if bottom < sy + sh {
        (right, bottom)
    } else if ax > sx {
        (ax, bottom)
    } else if right < sx + sw {
        (right, bottom)
    } else {
        (right, ay)
    }
}

fn window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("popup")
}

/// Зарегистрировать глобальную клавишу из настроек. Старую снимает.
pub fn register_hotkey(app: &AppHandle) -> Result<(), String> {
    let (hotkey, note_hotkey) = {
        let state = app.state::<AppState>();
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        (s.popup_hotkey.clone(), s.note_hotkey.clone())
    };
    // GNOME на Wayland: то же сочетание — в системные, на `clipwire --popup`.
    #[cfg(target_os = "linux")]
    {
        let accel = hotkey.clone();
        std::thread::spawn(move || gnome_shortcut::sync(&accel));
        // KDE — через свою службу сочетаний, Hyprland и другие — через портал.
        kde_shortcut::sync(app, &hotkey);
        global_shortcuts::sync(app, &hotkey);
    }
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    gs.on_shortcut(hotkey.as_str(), |app, _sc, ev| {
        tracing::debug!(state = ?ev.state, "горячая клавиша окна вставки");
        if ev.state == ShortcutState::Pressed {
            toggle(app);
        }
    })
    .map_err(|e| {
        trf(
            "Сочетание {hotkey} не зарегистрировалось: {e}",
            &[("hotkey", &hotkey), ("e", &e)],
        )
    })?;
    tracing::info!("окно вставки: {hotkey}");
    // shortcut: на Wayland это сочетание в систему не прописывается, там его
    // назначают руками на `clipwire --note`; сделать, если попросят.
    if !note_hotkey.is_empty() {
        gs.on_shortcut(note_hotkey.as_str(), |app, _sc, ev| {
            if ev.state == ShortcutState::Pressed {
                show_note(app, None);
            }
        })
        .map_err(|e| {
            trf(
                "Сочетание {hotkey} не зарегистрировалось: {e}",
                &[("hotkey", &note_hotkey), ("e", &e)],
            )
        })?;
    }
    Ok(())
}

pub fn toggle(app: &AppHandle) {
    tracing::debug!("переключаю окно вставки");
    match window(app) {
        // Повторное нажатие закрывает окно, только если оно в фокусе. Видимое,
        // но без фокуса (фокус увели) — показываем заново у курсора.
        Some(w) if w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false) => hide(app),
        Some(_) => show(app),
        None => {}
    }
}

pub fn hide(app: &AppHandle) {
    if let Some(w) = window(app) {
        let _ = w.hide();
    }
}

/// Показать окно на вкладке «Заметки»: на заметке `id` или на новой.
pub fn show_note(app: &AppHandle, id: Option<String>) {
    show_at(app, Opened { note: true, id });
}

/// Что показать в открытом окне (`popup://opened`).
#[derive(Clone, Default, serde::Serialize)]
pub struct Opened {
    /// Вкладка «Заметки»; иначе история.
    note: bool,
    /// Какая заметка; нет — новая.
    id: Option<String>,
}

/// Страница окна подписалась на `popup://opened`.
static PAGE_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Показ, который случился раньше: при запуске с `--note` страница ещё
/// грузится и событие пропустила бы.
static MISSED: Mutex<Option<Opened>> = Mutex::new(None);

/// Страница готова; возвращает показ, который она пропустила.
#[tauri::command]
pub fn popup_ready() -> Option<Opened> {
    PAGE_READY.store(true, std::sync::atomic::Ordering::SeqCst);
    MISSED.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Показать окно у курсора, прижав к рабочей области монитора под курсором.
pub fn show(app: &AppHandle) {
    show_at(app, Opened::default());
}

fn show_at(app: &AppHandle, opened: Opened) {
    let Some(w) = window(app) else { return };
    let state = app.state::<PopupState>();

    #[cfg(windows)]
    {
        // Окно вставки, предпросмотр и редактор вставку не принимают: если
        // впереди они (сочетание нажали ещё раз), цель остаётся прежней.
        // Откреплённая заметка и настройки — обычные окна, вставлять можно.
        let front = win::foreground();
        let ours = ["popup", "preview", "editor"].iter().any(|l| {
            app.get_webview_window(l)
                .and_then(|w| w.hwnd().ok())
                .is_some_and(|h| h.0 as isize == front)
        });
        if !ours {
            *state.prev_window.lock().unwrap_or_else(|e| e.into_inner()) = front;
        }
    }
    #[cfg(target_os = "macos")]
    {
        *state.prev_pid.lock().unwrap_or_else(|e| e.into_inner()) =
            clipwire_agent::clipboard::front_pid();
    }
    #[cfg(target_os = "linux")]
    {
        *state.prev_x11.lock().unwrap_or_else(|e| e.into_inner()) = linux::foreground();
    }

    let (lw, lh) = {
        let s = app
            .state::<AppState>()
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        (
            s.popup_width.clamp(300, 720) as f64,
            s.popup_height.clamp(320, 900) as f64,
        )
    };

    let place = placement();
    let (under, cursor) = crate::cursor_monitor(app);
    // У трея — на главном мониторе: там панель со значком.
    let monitor = if place == Placement::Tray {
        app.primary_monitor().ok().flatten().or(under)
    } else {
        under
    };
    let Some(monitor) = monitor else {
        tracing::debug!("окно вставки: монитор не найден, показываю как есть");
        let _ = w.center();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let (w_px, h_px) = ((lw * scale) as i32, (lh * scale) as i32);
    let gap = (GAP * scale) as i32;
    let (ax, ay) = (area.position.x, area.position.y);
    let (aw, ah) = (area.size.width as i32, area.size.height as i32);

    // У курсора — справа-снизу от него; если не влезает — по другую сторону.
    // У трея и по центру — та же формула от нужной точки.
    let (cx, cy) = match place {
        Placement::Cursor => (cursor.x as i32, cursor.y as i32),
        Placement::Tray => {
            let m = (monitor.position(), monitor.size());
            tray_corner(
                (ax, ay, aw, ah),
                (m.0.x, m.0.y, m.1.width as i32, m.1.height as i32),
            )
        }
        Placement::Center => (ax + (aw - w_px) / 2 - gap, ay + (ah - h_px) / 2 - gap),
    };
    let mut x = if cx + gap + w_px <= ax + aw {
        cx + gap
    } else {
        cx - gap - w_px
    };
    let mut y = if cy + gap + h_px <= ay + ah {
        cy + gap
    } else {
        cy - gap - h_px
    };
    x = x.clamp(ax + gap, (ax + aw - w_px - gap).max(ax + gap));
    y = y.clamp(ay + gap, (ay + ah - h_px - gap).max(ay + gap));

    *state.base.lock().unwrap_or_else(|e| e.into_inner()) = Some(Base {
        x,
        y,
        w: w_px as u32,
        h: h_px as u32,
        scale,
        area_x: ax,
        area_w: aw as u32,
    });
    let size = (w_px as u32, h_px as u32);
    if !cfg!(target_os = "linux") || place == Placement::Center {
        crate::resize_to(&w, scale, size.0, size.1);
    }
    match place {
        // Wayland: окно ставит оболочка, просьба лишь подсказка.
        Placement::Center => {
            let _ = w.center();
        }
        Placement::Cursor | Placement::Tray if cfg!(target_os = "linux") => {
            crate::place_window(&w, scale, (x, y), size);
        }
        Placement::Cursor | Placement::Tray => {
            crate::move_to(&w, scale, x, y);
        }
    }
    let protect = app
        .state::<AppState>()
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .hide_from_capture;
    let _ = w.set_content_protected(protect);
    let _ = w.show();
    let _ = w.set_focus();
    #[cfg(target_os = "linux")]
    if matches!(place, Placement::Cursor | Placement::Tray) {
        let win = w.clone();
        let _ = w.run_on_main_thread(move || {
            if let Some(xid) = linux::xid(&win) {
                std::thread::spawn(move || linux::raise(xid));
            }
        });
    }
    tracing::debug!(x, y, w = w_px, h = h_px, "окно вставки показано");
    if !PAGE_READY.load(std::sync::atomic::Ordering::SeqCst) {
        *MISSED.lock().unwrap_or_else(|e| e.into_inner()) = Some(opened.clone());
    }
    let _ = app.emit_to("popup", "popup://opened", opened);
}

/// Раскрыть или свернуть предпросмотр. Возвращает сторону: "right" или "left".
#[tauri::command]
pub fn popup_preview(app: AppHandle, open: bool) -> String {
    let Some(w) = window(&app) else {
        return "right".into();
    };
    let state = app.state::<PopupState>();
    let Some(b) = *state.base.lock().unwrap_or_else(|e| e.into_inner()) else {
        return "right".into();
    };
    if !open {
        if cfg!(target_os = "linux") {
            crate::place_window(&w, b.scale, (b.x, b.y), (b.w, b.h));
        } else {
            crate::resize_to(&w, b.scale, b.w, b.h);
            crate::move_to(&w, b.scale, b.x, b.y);
        }
        return "right".into();
    }
    let extra = (PREVIEW_WIDTH * b.scale) as i32;
    let right_room = b.area_x + b.area_w as i32 - (b.x + b.w as i32);
    let (side, x) = if right_room >= extra {
        ("right", b.x)
    } else {
        ("left", b.x - extra)
    };
    let (x, width) = (x.max(b.area_x), b.w + extra as u32);
    if cfg!(target_os = "linux") {
        crate::place_window(&w, b.scale, (x, b.y), (width, b.h));
    } else {
        crate::move_to(&w, b.scale, x, b.y);
        crate::resize_to(&w, b.scale, width, b.h);
    }
    side.into()
}

#[tauri::command]
pub fn popup_hide(app: AppHandle) {
    hide(&app);
}

/// Вставить элемент истории по id. `plain` — без форматирования (Shift+Enter);
/// не задано — как в настройке «всегда без форматирования». `files` — номера
/// файлов записи, если вставить нужно только часть.
#[tauri::command]
pub async fn popup_paste(
    app: AppHandle,
    id: String,
    into_active: Option<bool>,
    plain: Option<bool>,
    files: Option<Vec<usize>>,
) -> Result<(), String> {
    tracing::debug!(%id, ?into_active, ?plain, "вставка из окна");
    let plain = plain.unwrap_or_else(|| {
        app.state::<AppState>()
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .always_plain_text
    });
    let id: clipwire_core::ItemId = id
        .parse()
        .map(clipwire_core::ItemId)
        .map_err(|_| tr("Неверный id элемента").to_string())?;
    let entry = {
        let state = app.state::<AppState>();
        let h = state.history.lock().unwrap_or_else(|e| e.into_inner());
        match h.get(id) {
            Some(e) => e,
            None => return Err(tr("Элемента уже нет в истории").into()),
        }
    };
    // Наверх истории поднимается исходная запись целиком: если отдать туда
    // выбранное подмножество, add() перезапишет запись с тем же id, и
    // невыбранные файлы пропадут из истории.
    let full = entry.clone();
    let (entry, partial) = select_files(entry, files.as_deref())?;
    // Файлы: в буфер всегда идут пути на этом компьютере, чего здесь нет —
    // скачивается в кэш. Если хоть один путь не исходный (чужая запись или
    // свой файл пропал с места и взят из кэша), кладём тихо и поднимаем
    // запись: в историю и группу запись с подменёнными путями не уходит, это
    // та же запись, она есть у всех.
    if let clipwire_core::Content::Files(orig) = &entry.content {
        let paste = into_active.unwrap_or_else(|| paste_into_active(&app));
        let files = crate::files::fetch_for_paste(&app, &entry).await?;
        // Часть записи тоже кладём тихо: иначе подмножество стало бы новой
        // записью в истории и ушло бы в группу с новыми файлами.
        if entry.local && !partial && !crate::files::paths_replaced(orig, &files) {
            // Свои файлы на месте — как обычное копирование.
            let source = entry.source_app();
            let extra = ai_ext(&entry);
            return paste_content(&app, entry.content, source, extra, Some(paste)).await;
        }
        // Скачивание могло идти долго: пользователь мог закрыть окно и уйти
        // работать в другую программу. Тогда Ctrl+V туда нельзя, а буфер не
        // трогаем: файлы уже в кэше, вставить их можно ещё раз из окна.
        if !still_open(&app) {
            tracing::info!("окно вставки закрыли, пока шло скачивание: файлы только в кэше");
            return Ok(());
        }
        put_quietly(&app, &clipwire_core::Content::Files(files))?;
        crate::files::bump(&app, &full);
        return_and_paste(&app, "popup", paste).await;
        return Ok(());
    }
    // Картинка в Проводник, Finder или файловый менеджер Linux: картинку из
    // буфера они не вставляют, поэтому кладём её PNG-файлом. Тихо, как файлы
    // из кэша: в историю и группу уходит не файл, а поднимается сама запись.
    if let clipwire_core::Content::Image { png, .. } = &entry.content
        && into_active.unwrap_or_else(|| paste_into_active(&app))
        && prev_is_file_manager(&app)
    {
        let dir = app.state::<AppState>().paths.dir.clone();
        let png = png.clone();
        let file = tauri::async_runtime::spawn_blocking(move || {
            clipwire_agent::image_file::write_png(&dir, &png)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| {
            trf(
                "Картинка не записалась файлом: {e}",
                &[("e", &format!("{e:#}"))],
            )
        })?;
        tracing::debug!(path = %file.path, "картинка вставляется файлом");
        put_quietly(&app, &clipwire_core::Content::Files(vec![file]))?;
        crate::files::bump(&app, &full);
        return_and_paste(&app, "popup", true).await;
        return Ok(());
    }
    // Источник и метка ИИ остаются теми же: элемент уходит в группу с ними.
    let source = entry.source_app();
    let extra = ai_ext(&entry);
    let content = if plain {
        entry.content.plain()
    } else {
        entry.content
    };
    paste_content(&app, content, source, extra, into_active).await
}

/// Метка «добавлено ИИ» записи (`ext::AI_ORIGIN`), если есть: вставка
/// такой записи из истории её не теряет ни у себя, ни в группе.
fn ai_ext(entry: &clipwire_agent::history::Entry) -> Vec<clipwire_core::Ext> {
    entry
        .ext
        .iter()
        .filter(|x| x.tag == clipwire_core::item::ext::AI_ORIGIN)
        .cloned()
        .collect()
}

/// Оставить в записи с файлами только выбранные (по номерам, в исходном
/// порядке). Второе значение — выбрана часть, а не все файлы.
fn select_files(
    mut entry: clipwire_agent::history::Entry,
    only: Option<&[usize]>,
) -> Result<(clipwire_agent::history::Entry, bool), String> {
    let (clipwire_core::Content::Files(all), Some(only)) = (&mut entry.content, only) else {
        return Ok((entry, false));
    };
    if only.is_empty() {
        return Err(tr("Не выбрано ни одного файла").into());
    }
    if let Some(&bad) = only.iter().find(|&&i| i >= all.len()) {
        return Err(trf("В записи нет файла №{n}", &[("n", &(bad + 1))]));
    }
    let total = all.len();
    let mut i = 0;
    all.retain(|_| {
        let keep = only.contains(&i);
        i += 1;
        keep
    });
    let partial = all.len() < total;
    Ok((entry, partial))
}

/// Окно, которое было активным до показа окна вставки, — файловый менеджер:
/// Проводник или рабочий стол (Windows), Finder (macOS), файловый менеджер
/// по `WM_CLASS` (Linux, Xorg). На Wayland активное окно не узнать — `false`.
fn prev_is_file_manager(app: &AppHandle) -> bool {
    let state = app.state::<PopupState>();
    #[cfg(windows)]
    {
        let prev = *state.prev_window.lock().unwrap_or_else(|e| e.into_inner());
        clipwire_agent::image_file::window_is_file_manager(prev)
    }
    #[cfg(target_os = "macos")]
    {
        let prev = *state.prev_pid.lock().unwrap_or_else(|e| e.into_inner());
        mac::is_finder(prev)
    }
    #[cfg(target_os = "linux")]
    {
        let prev = *state.prev_x11.lock().unwrap_or_else(|e| e.into_inner());
        prev.is_some_and(linux::is_file_manager)
    }
}

/// Окно вставки всё ещё на экране и в фокусе: пользователь ждёт вставку.
fn still_open(app: &AppHandle) -> bool {
    window(app).is_some_and(|w| ready_to_paste(w.is_visible().ok(), w.is_focused().ok()))
}

/// Вставлять, только если окно точно видно и в фокусе. Не узнали — не вставляем:
/// лишний Ctrl+V в чужое окно хуже, чем вставка, которую придётся повторить.
fn ready_to_paste(visible: Option<bool>, focused: Option<bool>) -> bool {
    visible == Some(true) && focused == Some(true)
}

/// Вставить произвольный текст: изменённый в предпросмотре вариант.
#[tauri::command]
pub async fn popup_paste_text(
    app: AppHandle,
    text: String,
    into_active: Option<bool>,
) -> Result<(), String> {
    paste_content(
        &app,
        clipwire_core::Content::Text(text),
        None,
        Vec::new(),
        into_active,
    )
    .await
}

/// Положить содержимое в буфер (оно уходит и в группу, и наверх истории) и,
/// если включено, вставить в окно, которое было активным до показа.
async fn paste_content(
    app: &AppHandle,
    content: clipwire_core::Content,
    source: Option<clipwire_core::SourceApp>,
    extra: Vec<clipwire_core::Ext>,
    into_active: Option<bool>,
) -> Result<(), String> {
    let paste = into_active.unwrap_or_else(|| paste_into_active(app));
    copy_marked(app, content, source, extra)?;
    return_and_paste(app, "popup", paste).await;
    Ok(())
}

/// Настройка «вставлять в активное окно».
pub fn paste_into_active(app: &AppHandle) -> bool {
    app.state::<AppState>()
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .paste_into_active
}

/// Скопировать как пользователь: буфер, история, группа. `source` —
/// приложение-источник, если оно известно (у вставки из истории — из записи).
pub fn copy(
    app: &AppHandle,
    content: clipwire_core::Content,
    source: Option<clipwire_core::SourceApp>,
) -> Result<(), String> {
    copy_marked(app, content, source, Vec::new())
}

/// [`copy`] с дополнительными метками записи (`extra`, например
/// `ext::AI_ORIGIN`): они остаются в истории и уходят в группу.
pub fn copy_marked(
    app: &AppHandle,
    content: clipwire_core::Content,
    source: Option<clipwire_core::SourceApp>,
    extra: Vec<clipwire_core::Ext>,
) -> Result<(), String> {
    let state = app.state::<AppState>();
    // Копирование здесь — часть вставки из окна: если у вставки свой звук,
    // щелчок копирования не должен его перебить.
    if state
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sound_on_paste
    {
        crate::sound::mark_paste();
    }
    let svc = state.service.lock().unwrap_or_else(|e| e.into_inner());
    match svc.as_ref() {
        Some(s) => s.copy_marked(content, source, extra),
        // Сервис ещё не поднялся: хотя бы в буфер.
        None => clipwire_agent::clipboard::write(&content),
    }
    .map_err(|e| format!("{e:#}"))
}

/// Положить в буфер без отправки в группу и без записи в историю.
fn put_quietly(app: &AppHandle, content: &clipwire_core::Content) -> Result<(), String> {
    let state = app.state::<AppState>();
    let svc = state.service.lock().unwrap_or_else(|e| e.into_inner());
    match svc.as_ref() {
        Some(s) => s.put_content_quietly(content),
        None => clipwire_agent::clipboard::write(content),
    }
    .map_err(|e| format!("{e:#}"))
}

/// Спрятать окно `label` и, если `paste`, вернуть фокус окну, которое было
/// активным до окна вставки, и нажать там Ctrl+V.
pub async fn return_and_paste(app: &AppHandle, label: &str, paste: bool) {
    // Сюда приходят все вставки из окна и редактора: запись уже в буфере.
    if app
        .state::<AppState>()
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sound_on_paste
    {
        crate::sound::play(crate::sound::Sound::Paste);
    }
    // Порядок важен: вернуть фокус прежнему окну, пока наше ещё активно.
    // Если сначала спрятать окно, Windows отдаст фокус кому-то ещё, и
    // SetForegroundWindow из фонового процесса молча откажет.
    #[cfg(windows)]
    let target = paste
        .then(|| {
            *app.state::<PopupState>()
                .prev_window
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        })
        .filter(|&prev| win::focus(prev));
    // На macOS окно прячет `mac::return_and_paste`: без разрешения на вставку оно
    // остаётся и объясняет, как его дать.
    #[cfg(not(target_os = "macos"))]
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.hide();
    }
    #[cfg(windows)]
    if let Some(prev) = target {
        // Окну нужно мгновение, чтобы принять фокус, иначе Ctrl+V уйдёт в никуда.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        // За это время вперёд могло выйти другое окно, а в буфере может быть
        // пароль: вставляем только в то, откуда пришли.
        let mut tries = 0;
        while win::foreground() != prev && tries < 20 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            tries += 1;
        }
        if win::foreground() == prev {
            win::send_paste();
        } else {
            tracing::warn!("впереди другое окно, вставка только в буфер");
        }
    }
    #[cfg(target_os = "macos")]
    mac::return_and_paste(app, label, paste).await;
    #[cfg(target_os = "linux")]
    {
        let prev = *app
            .state::<PopupState>()
            .prev_x11
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Wayland: через портал, если человек его включил.
        let portal = paste
            && !linux::can_paste()
            && app
                .state::<AppState>()
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .portal_paste;
        if portal && let Err(e) = app.state::<Portal>().paste().await {
            tracing::warn!("вставка через портал не удалась: {e}");
        }
        if let (true, Some(prev)) = (paste && linux::can_paste(), prev) {
            // Если сочетание окна вставки совпадает с нажатием вставки (в
            // терминалах это Ctrl+Shift+V), захват отдал бы нажатие нам. На время
            // вставки сочетание снимается. Библиотека отправляет отмену захвата
            // X-серверу только при следующем запросе с ответом — его даёт
            // регистрация безобидного сочетания.
            let gs = app.global_shortcut();
            let _ = gs.unregister_all();
            let _ = gs.register("Control+Alt+Shift+F24");
            match tokio::task::spawn_blocking(move || linux::focus_and_paste(prev)).await {
                Ok(Err(e)) => tracing::warn!("вставка в прежнее окно не удалась: {e}"),
                Err(e) => tracing::warn!("вставка в прежнее окно не удалась: {e}"),
                Ok(Ok(())) => {}
            }
            if let Err(e) = register_hotkey(app) {
                tracing::warn!("{e}");
            }
        }
    }
}

/// macOS: может ли Clipwire нажимать клавиши в чужих окнах. На других ОС
/// такого разрешения нет.
#[tauri::command]
pub fn paste_allowed() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::trusted()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Открыть раздел «Универсальный доступ» в Системных настройках. В интерфейсе
/// раздел не называем: на macOS 27 у него другое имя.
#[tauri::command]
pub fn open_accessibility_settings(app: AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use tauri_plugin_opener::OpenerExt;
        mac::request_access();
        app.opener()
            .open_url(mac::ACCESSIBILITY_URL, None::<&str>)
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventTapLocation};
    use objc2_foundation::{NSDictionary, NSNumber, NSString};
    use tauri::{AppHandle, Emitter, Manager};

    pub const ACCESSIBILITY_URL: &str =
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

    /// Что сделать после выбора элемента (он уже в буфере).
    #[derive(Debug, PartialEq, Eq)]
    pub enum Action {
        /// Спрятать окно и вернуть прежнюю программу.
        Return,
        /// То же и нажать там Cmd+V.
        ReturnAndPaste,
        /// Нет разрешения «Универсальный доступ»: окно остаётся и объясняет,
        /// как его дать. Элемент уже в буфере, вставить можно руками.
        AskAccess,
    }

    /// `trusted` — есть разрешение на синтез нажатий. Объяснение показывает
    /// только окно вставки; остальные окна (редактор) просто возвращают
    /// прежнюю программу: вставить можно руками.
    pub fn action(paste: bool, trusted: bool, label: &str) -> Action {
        match (paste, trusted) {
            (false, _) => Action::Return,
            (true, true) => Action::ReturnAndPaste,
            (true, false) if label == "popup" => Action::AskAccess,
            (true, false) => Action::Return,
        }
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXIsProcessTrustedWithOptions(options: *const std::ffi::c_void) -> u8;
    }

    pub fn trusted() -> bool {
        // SAFETY: функция без аргументов, только читает состояние.
        unsafe { AXIsProcessTrusted() != 0 }
    }

    /// Попросить систему добавить программу в список «Универсального
    /// доступа». Свой запрос macOS показывает не всегда (на 27 не показала ни
    /// разу), а фокус при этом забирает, и окно вставки прячется. Поэтому
    /// зовётся только с кнопки, которая и так ведёт в настройки.
    pub fn request_access() {
        let dict = NSDictionary::from_slices(
            &[&*NSString::from_str("AXTrustedCheckOptionPrompt")],
            &[&*NSNumber::new_bool(true)],
        );
        // SAFETY: NSDictionary бесплатно мостится в CFDictionary и живёт до
        // конца вызова.
        unsafe { AXIsProcessTrustedWithOptions(objc2::rc::Retained::as_ptr(&dict).cast()) };
    }

    pub async fn return_and_paste(app: &AppHandle, label: &str, paste: bool) {
        let prev = *app
            .state::<super::PopupState>()
            .prev_pid
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let act = action(paste, trusted(), label);
        tracing::debug!(?act, ?prev, "вставка в прежнюю программу");
        if act == Action::AskAccess {
            let _ = app.emit_to(label, "clipwire://need-accessibility", ());
            return;
        }
        if let Some(w) = app.get_webview_window(label) {
            let _ = w.hide();
        }
        let Some(pid) = prev.filter(|&p| p != std::process::id() as i32) else {
            return;
        };
        if !activate(pid) {
            tracing::warn!(
                pid,
                "прежняя программа не активировалась, вставка только в буфер"
            );
            return;
        }
        if act != Action::ReturnAndPaste {
            return;
        }
        // Дождаться, пока программа на самом деле станет активной, иначе
        // Cmd+V уйдёт в никуда.
        let mut focused = false;
        for _ in 0..25 {
            if clipwire_agent::clipboard::front_pid() == Some(pid) {
                focused = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Фокус не вернулся: Cmd+V ушёл бы в чужое окно (в буфере может быть
        // пароль). Оставляем вставку только в буфер.
        if !focused {
            tracing::warn!(
                pid,
                "прежняя программа не стала активной, вставка только в буфер"
            );
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        send_paste();
    }

    /// Программа с этим PID — Finder.
    pub fn is_finder(pid: Option<i32>) -> bool {
        pid.and_then(NSRunningApplication::runningApplicationWithProcessIdentifier)
            .and_then(|a| a.bundleIdentifier())
            .is_some_and(|b| clipwire_agent::image_file::is_mac_file_manager(&b.to_string()))
    }

    fn activate(pid: i32) -> bool {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            .is_some_and(|a| a.activateWithOptions(NSApplicationActivationOptions::empty()))
    }

    /// Нажать Cmd+V. shortcut: код клавиши V раскладки QWERTY (9); с русской
    /// раскладкой Cmd+клавиша всё равно даёт латиницу, а на Dvorak вставка
    /// не сработает.
    fn send_paste() {
        const KEY_V: u16 = 9;
        for down in [true, false] {
            let ev = CGEvent::new_keyboard_event(None, KEY_V, down);
            CGEvent::set_flags(ev.as_deref(), CGEventFlags::MaskCommand);
            CGEvent::post(CGEventTapLocation::HIDEventTap, ev.as_deref());
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn paste_needs_accessibility() {
            assert_eq!(action(false, false, "popup"), Action::Return);
            assert_eq!(action(false, true, "popup"), Action::Return);
            assert_eq!(action(true, true, "popup"), Action::ReturnAndPaste);
            assert_eq!(action(true, true, "editor"), Action::ReturnAndPaste);
            assert_eq!(action(true, false, "popup"), Action::AskAccess);
            assert_eq!(action(true, false, "editor"), Action::Return);
        }
    }
}

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
        VIRTUAL_KEY, VK_CONTROL, VK_V,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, IsWindow, SetForegroundWindow,
    };

    pub fn foreground() -> isize {
        unsafe { GetForegroundWindow().0 as isize }
    }

    fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    /// Вернуть фокус окну, которое было активным до показа.
    pub fn focus(prev: isize) -> bool {
        let hwnd = HWND(prev as *mut _);
        if prev == 0 || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return false;
        }
        let ok = unsafe { SetForegroundWindow(hwnd) }.as_bool();
        if !ok {
            tracing::warn!("Windows не дала вернуть фокус прежнему окну, вставка только в буфер");
        }
        ok
    }

    /// Нажать Ctrl+V в активном окне.
    pub fn send_paste() {
        let inputs = [
            key(VK_CONTROL, false),
            key(VK_V, false),
            key(VK_V, true),
            key(VK_CONTROL, true),
        ];
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tray_corner_follows_panel() {
        use super::tray_corner;
        let screen = (0, 0, 1920, 1080);
        // GNOME: панель сверху 32 px.
        assert_eq!(tray_corner((0, 32, 1920, 1048), screen), (1920, 32));
        // KDE: панель снизу 44 px.
        assert_eq!(tray_corner((0, 0, 1920, 1036), screen), (1920, 1036));
        // Панель слева.
        assert_eq!(tray_corner((60, 0, 1860, 1080), screen), (60, 1080));
        // Панели нет.
        assert_eq!(tray_corner((0, 0, 1920, 1080), screen), (1920, 0));
    }

    use super::{ready_to_paste, select_files};
    use clipwire_agent::history::local_entry;
    use clipwire_core::{Content, DeviceId, FileRef};

    fn files(names: &[&str]) -> clipwire_agent::history::Entry {
        let f = |n: &&str| FileRef {
            name: n.to_string(),
            path: format!("C:\\{n}"),
            size: 1,
            is_dir: false,
            width: 0,
            height: 0,
            modified_ms: 0,
            blob: None,
            blob_size: 0,
            p2p: false,
        };
        local_entry(
            DeviceId([1; 32]),
            "ПК",
            Content::Files(names.iter().map(f).collect()),
        )
    }

    fn names(e: &clipwire_agent::history::Entry) -> Vec<String> {
        match &e.content {
            Content::Files(f) => f.iter().map(|f| f.name.clone()).collect(),
            _ => vec![],
        }
    }

    #[test]
    fn picks_selected_files_in_original_order() {
        let (e, partial) = select_files(files(&["a", "b", "c"]), Some(&[2, 0])).unwrap();
        assert_eq!(names(&e), ["a", "c"]);
        assert!(partial);
        let (e, partial) = select_files(files(&["a", "b"]), Some(&[0, 1])).unwrap();
        assert_eq!(names(&e), ["a", "b"]);
        assert!(!partial);
        let (_, partial) = select_files(files(&["a"]), None).unwrap();
        assert!(!partial);
        assert!(select_files(files(&["a"]), Some(&[])).is_err());
        assert!(select_files(files(&["a"]), Some(&[1])).is_err());
        // Не файлы — выбор не применяется.
        let text = local_entry(DeviceId([1; 32]), "ПК", Content::Text("x".into()));
        assert!(!select_files(text, Some(&[0])).unwrap().1);
    }

    #[test]
    fn pastes_only_into_open_focused_popup() {
        assert!(ready_to_paste(Some(true), Some(true)));
        // Окно спрятали или фокус ушёл в другую программу — Ctrl+V не жмём.
        assert!(!ready_to_paste(Some(false), Some(true)));
        assert!(!ready_to_paste(Some(true), Some(false)));
        // Система не ответила — тоже не жмём.
        assert!(!ready_to_paste(None, Some(true)));
        assert!(!ready_to_paste(Some(true), None));
    }
}
