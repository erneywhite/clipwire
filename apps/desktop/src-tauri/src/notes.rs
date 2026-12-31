//! Заметки в интерфейсе: команды вкладки «Заметки» и откреплённые окна.
//!
//! Хранением, слиянием и обменом занимается `clipwire_agent::notes`. Здесь
//! заметка превращается в строки для редактора и обратно. Незнакомые метки
//! строк ходят через редактор непрозрачной строкой `ext`: правка старой
//! версией программы не должна их стереть.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;

use clipwire_agent::history::is_local_only;
use clipwire_agent::i18n::{tr, trf};
use clipwire_agent::notes::View;
use clipwire_agent::reminders;
use clipwire_core::item::SourceApp;
use clipwire_core::note::{Due, Line, LineId, MAX_NOTE_BYTES, NoteError, Snooze, kind, line_ext};
use clipwire_core::{Content, DeviceId, Ext, ExtList, NoteId};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Window};

use crate::AppState;
use crate::commands::{SourceAppDto, parse_id, png_url};
use crate::note_files::{self, AskDto, FileDto, Source};

/// Метка окна в `tauri.conf.json`; окно заметки — `note-<id>`.
const WINDOW: &str = "note";
const WINDOW_PREFIX: &str = "note-";
/// Где стояли откреплённые окна: после перезапуска (в том числе ради
/// обновления) они открываются снова.
const WINDOWS_FILE: &str = "note-windows.json";
/// Размер, до которого человек последний раз растянул окно заметки:
/// `[ширина, высота]` в логических пикселях. С ним открываются следующие.
const SIZE_FILE: &str = "note-window-size.json";
/// Длина заголовка и строки под ним в списке, символов.
const HEAD_CHARS: usize = 200;
/// Больше строк список не показывает, остальное находит поиск.
const MAX_ROWS: usize = 300;

type CmdResult<T> = Result<T, String>;

/// Строка заметки для редактора и обратно.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineDto {
    /// 16 hex.
    id: String,
    kind: u16,
    text: String,
    done: bool,
    /// Метки строки (postcard в base64), редактор их только возвращает.
    #[serde(default)]
    ext: String,
    /// Из какой программы вставка. Назад не читается: источник — в `ext`.
    #[serde(default, skip_deserializing)]
    app: Option<SourceAppDto>,
    /// Второй вариант строки, которую одновременно поменяли на двух
    /// устройствах: имя устройства. Вернулось пустым — пометку сняли.
    #[serde(default)]
    conflict: Option<String>,
    /// Срок пункта. Вернулся пустым — срок убрали.
    #[serde(default)]
    due: Option<DueDto>,
    /// До какого момента отложено напоминание, мс Unix.
    #[serde(default)]
    snooze: Option<i64>,
    /// Файл строки. Назад не читается: он в `ext`.
    #[serde(default, skip_deserializing)]
    file: Option<FileDto>,
}

/// Срок пункта в интерфейсе.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueDto {
    /// Местное время: `2026-12-30T19:00`.
    at: String,
    /// Время задано, а не только день.
    time: bool,
    /// См. `note::repeat`.
    repeat: u16,
}

impl DueDto {
    fn of(d: &Due) -> Option<Self> {
        Some(Self {
            at: reminders::due_text(d)?,
            time: d.time,
            repeat: d.repeat,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NoteDto {
    id: String,
    lines: Vec<LineDto>,
    /// Последняя правка есть на сервере группы.
    synced: bool,
}

/// Заметка в списке.
#[derive(Debug, Clone, Serialize)]
pub struct NoteRowDto {
    id: String,
    title: String,
    /// Первое несделанное, а без пунктов — следующая непустая строка.
    excerpt: String,
    done: usize,
    total: usize,
    /// Кто правил последним; пусто — это устройство.
    device: String,
    at_ms: i64,
    /// Ближайший срок несделанного пункта.
    due: Option<DueDto>,
    /// Папка; пусто — без папки.
    folder: String,
    /// Сколько в заметке файлов и картинок.
    files: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FolderDto {
    /// Пусто — заметки без папки.
    name: String,
    count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct NoteListDto {
    rows: Vec<NoteRowDto>,
    /// Все папки по алфавиту, последней — заметки без папки. Поиск на них
    /// не влияет.
    folders: Vec<FolderDto>,
    /// Показаны не все подходящие.
    more: bool,
}

/// Вставка из буфера для редактора.
#[derive(Debug, Clone, Serialize)]
pub struct ClipDto {
    /// `None` — последней скопировали не текст, а файл или картинку: их
    /// вкладывает `note_attach` из записи `entry`.
    line: Option<LineDto>,
    entry: String,
    /// Запись помечена «только здесь», а заметка уйдёт в группу.
    local_only: bool,
}

pub(crate) fn hex(b: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(b)
}

pub(crate) fn unhex<const N: usize>(s: &str) -> CmdResult<[u8; N]> {
    data_encoding::HEXLOWER
        .decode(s.as_bytes())
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| tr("Неверный id элемента").to_string())
}

pub(crate) fn note_id(s: &str) -> CmdResult<NoteId> {
    unhex(s).map(NoteId)
}

/// Имена устройств группы. Своего здесь может не быть.
fn names(state: &AppState) -> HashMap<DeviceId, String> {
    let Ok(Some(agent)) = state.paths.load() else {
        return HashMap::new();
    };
    clipwire_agent::devices::load_known(&state.paths, agent.invite.group_key.group_id())
        .into_iter()
        .map(|c| (c.device, c.name))
        .collect()
}

fn device_label(names: &HashMap<DeviceId, String>, id: &DeviceId) -> String {
    names
        .get(id)
        .cloned()
        .unwrap_or_else(|| tr("Другое устройство").into())
}

pub(crate) fn line_dto(l: &Line, names: &HashMap<DeviceId, String>) -> LineDto {
    let app: Option<SourceApp> = l.ext_get(line_ext::SOURCE_APP);
    let by: Option<DeviceId> = l.ext_get(line_ext::CONFLICT);
    LineDto {
        id: hex(&l.id.0),
        kind: l.kind,
        text: l.text.clone(),
        done: l.done,
        ext: if l.ext.is_empty() {
            String::new()
        } else {
            data_encoding::BASE64.encode(&postcard::to_stdvec(&l.ext).unwrap_or_default())
        },
        app: app.map(|a| SourceAppDto {
            icon: (!a.icon_png.is_empty()).then(|| png_url(&a.icon_png)),
            name: a.name,
        }),
        conflict: by.map(|d| device_label(names, &d)),
        due: l.ext_get::<Due>(line_ext::DUE).and_then(|d| DueDto::of(&d)),
        snooze: l
            .ext_get::<Snooze>(line_ext::SNOOZE)
            .filter(|s| Some(s.due) == l.ext_get::<Due>(line_ext::DUE).map(|d| d.minutes))
            .map(|s| s.until),
        file: l.file().as_ref().map(FileDto::from),
    }
}

fn line_from(d: LineDto) -> CmdResult<Line> {
    let mut ext: Vec<Ext> = if d.ext.is_empty() {
        Vec::new()
    } else {
        data_encoding::BASE64
            .decode(d.ext.as_bytes())
            .ok()
            .and_then(|b| postcard::from_bytes(&b).ok())
            .ok_or_else(|| tr("Строка заметки пришла повреждённой").to_string())?
    };
    if d.conflict.is_none() {
        ext.retain(|e| e.tag != line_ext::CONFLICT);
    }
    let mut l = Line {
        id: LineId(unhex(&d.id)?),
        kind: d.kind,
        text: d.text,
        done: d.done,
        ext,
    };
    // Нетронутые метки не переписывать: строка должна совпасть с сохранённой.
    let had: Option<Due> = l.ext_get(line_ext::DUE);
    match d.due {
        None => l.ext.retain(|e| e.tag != line_ext::DUE),
        Some(new) if had.and_then(|h| DueDto::of(&h)).as_ref() != Some(&new) => {
            let mut due = reminders::parse_due(&new.at, new.time, new.repeat)
                .ok_or_else(|| tr("Строка заметки пришла повреждённой").to_string())?;
            // Поменяли только время или повтор: 31-е, которое сейчас стоит на
            // 28 февраля, должно вернуться на 31-е.
            if let Some(h) =
                had.filter(|h| h.minutes.div_euclid(1440) == due.minutes.div_euclid(1440))
            {
                due.day = h.day;
            }
            l.ext_set(line_ext::DUE, &due);
        }
        Some(_) => {}
    }
    match d.snooze {
        // Метку о прошлом сроке редактор не видел, и пропавшей она не считается:
        // иначе `seen` разойдётся с сохранённым, и удалённая строка вернётся.
        None if l
            .ext_get::<Snooze>(line_ext::SNOOZE)
            .is_some_and(|s| had.is_some_and(|d| d.minutes == s.due)) =>
        {
            l.ext.retain(|e| e.tag != line_ext::SNOOZE);
        }
        None => {}
        Some(until) => {
            let old = l.ext_get::<Snooze>(line_ext::SNOOZE).map(|s| s.until);
            let due = l.ext_get::<Due>(line_ext::DUE).map(|d| d.minutes);
            if let Some(due) = due.filter(|_| old != Some(until)) {
                l.ext_set(line_ext::SNOOZE, &Snooze { until, due });
            }
        }
    }
    Ok(l)
}

fn note_dto(v: &View, names: &HashMap<DeviceId, String>) -> NoteDto {
    let mut lines: Vec<LineDto> = v.note.lines.iter().map(|l| line_dto(l, names)).collect();
    // Значок программы лежит в одной вставке на заметку ([`drop_icon`]).
    let icons: HashMap<String, String> = lines
        .iter()
        .filter_map(|l| l.app.as_ref())
        .filter_map(|a| Some((a.name.clone(), a.icon.clone()?)))
        .collect();
    for a in lines.iter_mut().filter_map(|l| l.app.as_mut()) {
        if a.icon.is_none() {
            a.icon = icons.get(&a.name).cloned();
        }
    }
    NoteDto {
        id: v.id.hex(),
        lines,
        synced: v.synced,
    }
}

/// Программы, значок которых в заметке уже есть.
fn icon_owners(lines: &[Line]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|l| l.ext_get::<SourceApp>(line_ext::SOURCE_APP))
        .filter(|a| !a.icon_png.is_empty())
        .map(|a| a.name)
        .collect()
}

/// Убрать из вставки значок, если он в заметке уже есть: в каждой строке он
/// съедал бы предел размера заметки.
fn drop_icon(l: &mut Line, have: &[String]) {
    if let Some(mut app) = l.ext_get::<SourceApp>(line_ext::SOURCE_APP)
        && have.contains(&app.name)
    {
        app.icon_png.clear();
        l.ext_set(line_ext::SOURCE_APP, &app);
    }
}

/// Первая непустая строка текста, обрезанная для списка.
fn head(text: &str) -> Option<String> {
    let l = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(l.chars().take(HEAD_CHARS).collect())
}

fn row(v: &View, me: DeviceId, names: &HashMap<DeviceId, String>) -> NoteRowDto {
    let lines = &v.note.lines;
    let title_at = lines.iter().position(|l| head(&l.text).is_some());
    let rest = &lines[title_at.map_or(lines.len(), |i| i + 1)..];
    let tasks = || lines.iter().filter(|l| l.kind == kind::TASK);
    let excerpt = rest
        .iter()
        .filter(|l| l.kind == kind::TASK && !l.done)
        .chain(rest)
        .find_map(|l| head(&l.text));
    // До входа в группу автор правок — нули.
    let mine = v.note.device == me || v.note.device == DeviceId([0; 32]);
    NoteRowDto {
        id: v.id.hex(),
        title: title_at
            .and_then(|i| head(&lines[i].text))
            .unwrap_or_default(),
        excerpt: excerpt.unwrap_or_default(),
        done: tasks().filter(|l| l.done).count(),
        total: tasks().count(),
        device: if mine {
            String::new()
        } else {
            device_label(names, &v.note.device)
        },
        at_ms: v.note.at_ms,
        due: tasks()
            .filter(|l| !l.done)
            .filter_map(|l| l.ext_get::<Due>(line_ext::DUE))
            .min_by_key(|d| d.minutes)
            .and_then(|d| DueDto::of(&d)),
        folder: v.folder.clone(),
        files: v.note.files().count(),
    }
}

/// Ошибка сохранения для человека.
pub(crate) fn save_error(e: anyhow::Error) -> String {
    match e.downcast_ref::<NoteError>() {
        Some(NoteError::TooLarge) => trf(
            "Заметка больше {kb} КБ, правка не сохранена",
            &[("kb", &(MAX_NOTE_BYTES / 1024))],
        ),
        _ => trf("Заметка не сохранилась: {e}", &[("e", &format!("{e:#}"))]),
    }
}

/// Сказать всем окнам, что заметка изменилась.
pub(crate) fn changed(app: &AppHandle) {
    let _ = app.emit("clipwire://notes-changed", ());
}

// Команды ниже ходят на диск, поэтому выполняются вне главного потока
// (`async`), хотя сами синхронные.

/// `folder`: `None` — все заметки, пустая строка — без папки.
#[tauri::command(async)]
pub fn notes_list(app: AppHandle, query: String, folder: Option<String>) -> NoteListDto {
    let state = app.state::<AppState>();
    let mut found = state.notes.find_in(folder.as_deref(), &query, MAX_ROWS + 1);
    let more = found.len() > MAX_ROWS;
    found.truncate(MAX_ROWS);
    let (me, names) = (state.notes.device(), names(&state));
    NoteListDto {
        rows: found.iter().map(|v| row(v, me, &names)).collect(),
        folders: (state.notes.folders().into_iter())
            .map(|(name, count)| FolderDto { name, count })
            .collect(),
        more,
    }
}

/// `None` — заметки уже нет.
#[tauri::command(async)]
pub fn note_get(app: AppHandle, id: String) -> CmdResult<Option<NoteDto>> {
    let state = app.state::<AppState>();
    let v = state.notes.get(&note_id(&id)?);
    Ok(v.map(|v| note_dto(&v, &names(&state))))
}

/// Сохранить правку. `id: None` — завести заметку в папке `folder`. `seen` — строки, с которых
/// редактор начал правку: если заметку тем временем поменяли, правки сливаются.
/// `None` — заметку удалили на другом устройстве, а здесь её не меняли.
#[tauri::command(async)]
pub fn note_save(
    app: AppHandle,
    id: Option<String>,
    seen: Vec<LineDto>,
    lines: Vec<LineDto>,
    folder: Option<String>,
) -> CmdResult<Option<NoteDto>> {
    let state = app.state::<AppState>();
    let parse = |v: Vec<LineDto>| v.into_iter().map(line_from).collect::<CmdResult<Vec<_>>>();
    let mut lines = parse(lines)?;
    let day = {
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        reminders::day_time(&s.remind_time)
    };
    reminders::roll(&mut lines, reminders::now(), day);
    let v = match id {
        None => (state.notes).create_in(folder.as_deref().unwrap_or_default(), lines),
        Some(id) => state.notes.save(&note_id(&id)?, &parse(seen)?, lines),
    }
    .map_err(save_error)?;
    // Окна заметок обновлению не мешают, а набор текста мешает.
    crate::updates::touch(&app);
    changed(&app);
    Ok((!v.note.deleted).then(|| note_dto(&v, &names(&state))))
}

/// Переложить заметку в папку, пустое имя — убрать из папки.
#[tauri::command(async)]
pub fn note_set_folder(app: AppHandle, id: String, folder: String) -> CmdResult<()> {
    let id = note_id(&id)?;
    let r = app.state::<AppState>().notes.set_folder(&id, &folder);
    changed(&app);
    r.map_err(save_error)
}

/// Завести пустую папку. Возвращает имя, под которым она теперь есть.
#[tauri::command(async)]
pub fn note_folder_create(app: AppHandle, name: String) -> CmdResult<String> {
    let r = app.state::<AppState>().notes.create_folder(&name);
    changed(&app);
    r.map_err(save_error)
}

/// Переименовать папку; `to: None` — убрать её, заметки останутся без папки.
#[tauri::command(async)]
pub fn note_folder_rename(app: AppHandle, from: String, to: Option<String>) -> CmdResult<()> {
    let notes = &app.state::<AppState>().notes;
    let r = match to {
        Some(to) => notes.rename_folder(&from, &to),
        None => notes.remove_folder(&from),
    };
    changed(&app);
    r.map_err(save_error)
}

#[tauri::command(async)]
pub fn note_delete(app: AppHandle, id: String) -> CmdResult<()> {
    let id = note_id(&id)?;
    app.state::<AppState>()
        .notes
        .delete(&id)
        .map_err(save_error)?;
    changed(&app);
    Ok(())
}

/// Текст записи истории строкой-вставкой.
fn clip_line(e: &clipwire_agent::history::Entry) -> CmdResult<Line> {
    let text = match &e.content {
        Content::Text(t) => t,
        Content::Rich { text, .. } => text,
        _ => return Err(tr("Эту запись в заметку не добавить").into()),
    };
    let text = text.replace("\r\n", "\n");
    let mut l =
        Line::new(kind::CLIP, text.trim_end_matches('\n')).map_err(|e| save_error(e.into()))?;
    if let Some(app) = e.source_app() {
        l.ext_set(line_ext::SOURCE_APP, &app);
    }
    Ok(l)
}

pub(crate) fn entry(state: &AppState, id: &str) -> CmdResult<clipwire_agent::history::Entry> {
    let id = parse_id(id)?;
    let h = state.history.lock().unwrap_or_else(|e| e.into_inner());
    h.get(id)
        .ok_or_else(|| tr("Элемента уже нет в истории").into())
}

/// Вставка в конец заметки. Под ней остаётся пустая строка, как после кнопки
/// «Из буфера»: иначе писать дальше некуда.
fn with_entry(mut lines: Vec<Line>, add: Vec<Line>) -> anyhow::Result<Vec<Line>> {
    let blank = |l: &Line| l.kind == kind::TEXT && l.text.is_empty();
    let last = match lines.pop_if(|l| blank(l)) {
        Some(l) => l,
        None => Line::new(kind::TEXT, "")?,
    };
    lines.extend(add);
    lines.push(last);
    Ok(lines)
}

/// Добавить запись истории в конец заметки (`note: None` — в новую).
/// В ответе — вопрос, на который надо сперва ответить (`confirmed`): запись
/// помечена «только здесь», а заметка уйдёт в группу, или файл больше предела.
#[tauri::command]
pub async fn note_add_entry(
    app: AppHandle,
    note: Option<String>,
    entry_id: String,
    confirmed: bool,
) -> CmdResult<Option<AskDto>> {
    let state = app.state::<AppState>();
    let e = entry(&state, &entry_id)?;
    let add = if matches!(e.content, Content::Files(_) | Content::Image { .. }) {
        match note_files::attach(&app, Source::Entry { id: entry_id }, confirmed).await? {
            Ok(lines) => lines,
            Err(ask) => return Ok(Some(ask)),
        }
    } else {
        let line = clip_line(&e)?;
        if is_local_only(&e.ext) && !confirmed {
            return Ok(Some(AskDto::local()));
        }
        vec![line]
    };
    let id = note.as_deref().map(note_id).transpose()?;
    if id.is_some_and(|id| state.notes.get(&id).is_none()) {
        return Err(tr("Этой заметки уже нет").into());
    }
    append(&state, id, Some(""), add).map_err(save_error)?;
    changed(&app);
    Ok(None)
}

/// Дописать строки в конец заметки, а если её нет — в новую в папке
/// `create`. `create: None` — новую не заводить. Возвращает, куда дописалось.
fn append(
    state: &AppState,
    id: Option<NoteId>,
    create: Option<&str>,
    mut add: Vec<Line>,
) -> anyhow::Result<Option<NoteId>> {
    let cur = id.and_then(|id| state.notes.get(&id));
    let Some(cur) = cur.filter(|v| !v.note.deleted) else {
        let Some(folder) = create else {
            return Ok(None);
        };
        let v = state.notes.create_in(folder, with_entry(vec![], add)?)?;
        return Ok(Some(v.id));
    };
    let lines = cur.note.lines.clone();
    for l in &mut add {
        drop_icon(l, &icon_owners(&lines));
    }
    state
        .notes
        .save(&cur.id, &cur.note.lines, with_entry(lines, add)?)?;
    Ok(Some(cur.id))
}

/// Дописать в заметку файлы, которые скопировались уже после того, как её
/// редактор закрыли. `create` — папка для новой заметки, если прежней нет;
/// `None` — её удалили намеренно. Возвращает id заметки с файлами.
#[tauri::command(async)]
pub fn note_add_lines(
    app: AppHandle,
    id: Option<String>,
    lines: Vec<LineDto>,
    create: Option<String>,
) -> CmdResult<Option<String>> {
    let id = id.as_deref().map(note_id).transpose()?;
    let add = lines.into_iter().map(line_from).collect::<CmdResult<_>>()?;
    let id = append(&app.state::<AppState>(), id, create.as_deref(), add).map_err(save_error)?;
    changed(&app);
    Ok(id.map(|id| hex(&id.0)))
}

/// Последнее скопированное — для кнопки «Из буфера». `have` — программы,
/// значок которых в заметке уже есть.
#[tauri::command(async)]
pub fn note_clip(app: AppHandle, have: Vec<String>) -> CmdResult<ClipDto> {
    use clipwire_agent::history::CardKind;
    let state = app.state::<AppState>();
    let e = {
        let h = state.history.lock().unwrap_or_else(|e| e.into_inner());
        let fits = |k: &CardKind| {
            use CardKind::*;
            matches!(k, Text | Rich | Image | Files)
        };
        (h.ids_where(1, |c| fits(&c.kind)).first()).and_then(|id| h.get(*id))
    }
    .ok_or(tr("В истории ещё ничего нет"))?;
    let (id, local_only) = (e.id.0.to_string(), is_local_only(&e.ext));
    if matches!(e.content, Content::Files(_) | Content::Image { .. }) {
        return Ok(ClipDto {
            line: None,
            entry: id,
            local_only,
        });
    }
    let mut l = clip_line(&e)?;
    let shown = line_dto(&l, &HashMap::new());
    drop_icon(&mut l, &have);
    Ok(ClipDto {
        // Показать значок надо и там, где он не хранится.
        line: Some(LineDto {
            app: shown.app,
            ..line_dto(&l, &HashMap::new())
        }),
        entry: id,
        local_only,
    })
}

/// Положить вставку из заметки в буфер (двойной щелчок в откреплённом окне:
/// окна, в которое вставлять, у него нет).
#[tauri::command(async)]
pub fn note_copy(app: AppHandle, text: String) -> CmdResult<()> {
    crate::popup::copy(&app, Content::Text(text), None)
}

// ── Откреплённые окна ──

/// Место окна: угол и внутренний размер в физических пикселях.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Place {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl Place {
    /// Видно ли верхнюю полоску окна на мониторе: монитор могли отключить.
    fn visible_on(&self, x: i32, y: i32, w: u32, h: u32) -> bool {
        const GRIP: i32 = 40;
        let (right, bottom) = (x + w as i32, y + h as i32);
        self.x + (self.w as i32) > x + GRIP
            && self.x < right - GRIP
            && self.y >= y
            && self.y < bottom - GRIP
    }
}

/// Открытые окна заметок и их места. `None` — ещё не прочитано с диска.
static PLACES: Mutex<Option<BTreeMap<String, Place>>> = Mutex::new(None);

fn places_file(app: &AppHandle) -> PathBuf {
    app.state::<AppState>().paths.dir.join(WINDOWS_FILE)
}

/// Поменять список окон и записать его.
fn places<R>(app: &AppHandle, f: impl FnOnce(&mut BTreeMap<String, Place>) -> R) -> R {
    let mut guard = PLACES.lock().unwrap_or_else(|e| e.into_inner());
    let list = guard.get_or_insert_with(|| {
        std::fs::read(places_file(app))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    });
    let before = list.clone();
    let r = f(list);
    if *list != before {
        let res = serde_json::to_vec(list)
            .map_err(anyhow::Error::from)
            .and_then(|b| clipwire_agent::state::write_atomic(&places_file(app), &b));
        if let Err(e) = res {
            tracing::warn!("места окон заметок не сохранились: {e:#}");
        }
    }
    r
}

/// Окно с этой меткой — откреплённая заметка.
pub fn is_window(label: &str) -> bool {
    label.starts_with(WINDOW_PREFIX)
}

/// Запомнить, где стоит окно: фокус ушёл или программа закрывается.
pub fn remember(window: &Window) {
    let (Ok(p), Ok(s)) = (window.outer_position(), window.inner_size()) else {
        return;
    };
    // Свёрнутое окно Windows ставит за край экрана.
    // Развёрнутое на весь экран — не выбранный размер.
    let full = window.is_maximized().unwrap_or(false) || window.is_fullscreen().unwrap_or(false);
    if full || window.is_minimized().unwrap_or(false) || s.width == 0 {
        return;
    }
    let place = Place {
        x: p.x,
        y: p.y,
        w: s.width,
        h: s.height,
    };
    let id = window.label().trim_start_matches(WINDOW_PREFIX).to_string();
    let resized = places(window.app_handle(), |l| {
        // Закрытое окно не возвращать.
        l.get_mut(&id).is_some_and(|old| {
            let resized = (old.w, old.h) != (place.w, place.h);
            *old = place;
            resized
        })
    });
    // Только если размер меняли: иначе окно, открытое раньше, вернуло бы свой.
    if resized {
        let s = s.to_logical::<f64>(window.scale_factor().unwrap_or(1.0));
        let file = size_file(window.app_handle());
        let res = serde_json::to_vec(&[s.width, s.height])
            .map_err(anyhow::Error::from)
            .and_then(|b| clipwire_agent::state::write_atomic(&file, &b));
        if let Err(e) = res {
            tracing::warn!("размер окна заметки не сохранился: {e:#}");
        }
    }
}

fn size_file(app: &AppHandle) -> std::path::PathBuf {
    app.state::<AppState>().paths.dir.join(SIZE_FILE)
}

/// Размер нового окна в физических пикселях: прошлый выбор или из конфига, но
/// не больше рабочей области `area`.
fn new_size(saved: Option<[f64; 2]>, conf: (u32, u32), scale: f64, area: (u32, u32)) -> (u32, u32) {
    let (w, h) = match saved {
        Some([w, h]) if w.is_finite() && h.is_finite() => {
            ((w * scale).round() as u32, (h * scale).round() as u32)
        }
        _ => conf,
    };
    (w.min(area.0), h.min(area.1))
}

/// Человек закрыл окно: после перезапуска его не открывать.
pub fn forget(window: &Window) {
    // Размер пригодится следующему окну.
    remember(window);
    let id = window.label().trim_start_matches(WINDOW_PREFIX).to_string();
    places(window.app_handle(), |l| l.remove(&id));
}

fn open_window(app: &AppHandle, id: &NoteId, focus: bool) -> CmdResult<()> {
    let (w, created) =
        crate::ensure_window_as(app, WINDOW, &format!("{WINDOW_PREFIX}{}", id.hex()))?;
    let mut put = None;
    if created {
        let saved = places(app, |l| l.get(&id.hex()).copied()).filter(|p| {
            app.available_monitors().is_ok_and(|m| {
                m.iter().any(|m| {
                    let a = m.work_area();
                    p.visible_on(a.position.x, a.position.y, a.size.width, a.size.height)
                })
            })
        });
        if let Some(p) = saved {
            let scale = w.scale_factor().unwrap_or(1.0);
            crate::place_window(&w, scale, (p.x, p.y), (p.w, p.h));
            put = Some(p);
        } else {
            // У курсора, но целиком на экране.
            let (monitor, cursor) = crate::cursor_monitor(app);
            if let (Some(m), Ok(s), Ok(scale)) = (monitor, w.inner_size(), w.scale_factor()) {
                let a = m.work_area();
                let last = std::fs::read(size_file(app))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok());
                // Окно создано на другом мониторе, масштаб там может быть свой.
                let k = m.scale_factor() / scale;
                let conf = (
                    (f64::from(s.width) * k).round() as u32,
                    (f64::from(s.height) * k).round() as u32,
                );
                let (width, height) =
                    new_size(last, conf, m.scale_factor(), (a.size.width, a.size.height));
                let fit = |c: f64, start: i32, len: u32, size: u32| {
                    (c as i32).min(start + len as i32 - size as i32).max(start)
                };
                let x = fit(cursor.x, a.position.x, a.size.width, width);
                let y = fit(cursor.y, a.position.y, a.size.height, height);
                crate::place_window(&w, m.scale_factor(), (x, y), (width, height));
                put = Some(Place {
                    x,
                    y,
                    w: width,
                    h: height,
                });
            }
        }
    }
    let _ = w.set_content_protected(crate::hide_from_capture(app));
    let _ = w.show();
    if focus {
        let _ = w.set_focus();
    }
    if let (Ok(p), Ok(s)) = (w.outer_position(), w.inner_size()) {
        let real = Place {
            x: p.x,
            y: p.y,
            w: s.width,
            h: s.height,
        };
        // macOS и GTK двигают окно позже, и здесь оно ещё старого размера: потеря
        // фокуса сочла бы новый размер выбором человека.
        let place = put.filter(|_| !cfg!(windows)).unwrap_or(real);
        places(app, |l| l.insert(id.hex(), place));
    }
    Ok(())
}

/// «Открепить»: заметка в маленьком окне поверх остальных.
#[tauri::command(async)]
pub fn note_detach(app: AppHandle, id: String) -> CmdResult<()> {
    let id = note_id(&id)?;
    open_window(&app, &id, true)?;
    crate::popup::hide(&app);
    Ok(())
}

/// «Вернуть в Clipwire»: окно вставки на этой заметке. Своё окно закрывает
/// страница.
#[tauri::command(async)]
pub fn note_open(app: AppHandle, id: String) -> CmdResult<()> {
    note_id(&id)?;
    crate::popup::show_note(&app, Some(id));
    Ok(())
}

/// Открыть окна, которые были откреплены до перезапуска.
pub fn restore_windows(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let notes = app.state::<AppState>().notes.clone();
        let ids = places(&app, |l| {
            // Заметку могли удалить на другом устройстве.
            l.retain(|id, _| note_id(id).is_ok_and(|id| notes.get(&id).is_some()));
            l.keys().cloned().collect::<Vec<_>>()
        });
        for id in ids.iter().filter_map(|id| note_id(id).ok()) {
            if let Err(e) = open_window(&app, &id, false) {
                tracing::warn!("окно заметки не открылось: {e}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipwire_core::Note;

    #[test]
    fn window_size() {
        let area = (2880, 1700);
        assert_eq!(new_size(None, (780, 900), 1.5, area), (780, 900));
        assert_eq!(
            new_size(Some([700.0, 500.0]), (780, 900), 1.5, area),
            (1050, 750)
        );
        assert_eq!(
            new_size(Some([700.0, 5000.0]), (780, 900), 1.5, area),
            (1050, 1700)
        );
        assert_eq!(
            new_size(Some([f64::NAN, 1.0]), (780, 900), 1.0, area),
            (780, 900)
        );
    }

    fn view(lines: Vec<Line>) -> View {
        View {
            id: NoteId([1; 16]),
            folder: String::new(),
            note: Note {
                lines,
                deleted: false,
                at_ms: 1,
                seq: 1,
                device: DeviceId([7; 32]),
                ext: vec![],
            },
            synced: true,
        }
    }

    fn line(k: u16, text: &str, done: bool) -> Line {
        Line {
            done,
            ..Line::new(k, text).unwrap()
        }
    }

    #[test]
    fn row_shows_title_next_task_and_count() {
        let v = view(vec![
            line(kind::TEXT, "  ", false),
            line(kind::TEXT, "Дела", false),
            line(kind::TASK, "сделано", true),
            line(kind::TEXT, "просто строка", false),
            line(kind::TASK, "дальше", false),
        ]);
        let r = row(&v, DeviceId([7; 32]), &HashMap::new());
        assert_eq!((&r.title[..], &r.excerpt[..]), ("Дела", "дальше"));
        assert_eq!((r.done, r.total), (1, 2));
        assert_eq!(r.device, "");
        // Заголовок из многострочной вставки — её первая непустая строка.
        let r = row(
            &view(vec![line(kind::CLIP, "\n\ndocker\npull", false)]),
            DeviceId([1; 32]),
            &HashMap::new(),
        );
        assert_eq!((&r.title[..], &r.excerpt[..]), ("docker", ""));
        assert!(!r.device.is_empty());
        let r = row(&view(vec![]), DeviceId([1; 32]), &HashMap::new());
        assert_eq!(r.title, "");
    }

    /// Незнакомые вид и метки проходят через редактор нетронутыми.
    #[test]
    fn unknown_line_survives_editor() {
        let mut l = line(77, "из новой версии", true);
        l.ext.push(Ext {
            tag: 900,
            data: vec![1, 2, 3],
        });
        l.ext_set(line_ext::CONFLICT, &DeviceId([3; 32]));
        let json = serde_json::to_string(&line_dto(&l, &HashMap::new())).unwrap();
        let back: LineDto = serde_json::from_str(&json).unwrap();
        assert_eq!(line_from(back.clone()).unwrap(), l);
        // Пометку второго варианта сняли, остальное на месте.
        let cleared = line_from(LineDto {
            conflict: None,
            ..back
        })
        .unwrap();
        assert_eq!(cleared.ext, l.ext[..1]);
    }

    /// «Отложить» о прошлом сроке (его слили с «Готово» другого устройства)
    /// проходит через редактор: иначе удалённая строка возвращалась бы.
    #[test]
    fn stale_snooze_survives_editor() {
        let mut l = line(kind::TASK, "полить цветы", false);
        let due = reminders::parse_due("2026-12-30T19:00", true, 1).unwrap();
        l.ext_set(line_ext::DUE, &due);
        let pass = |l: &Line| line_dto(l, &HashMap::new());
        let snooze = |due| Snooze { until: 5, due };
        l.ext_set(line_ext::SNOOZE, &snooze(due.minutes - 1440));
        assert_eq!(pass(&l).snooze, None);
        assert_eq!(line_from(pass(&l)).unwrap(), l);
        // Действующее проходит тоже, а снятое в редакторе пропадает.
        l.ext_set(line_ext::SNOOZE, &snooze(due.minutes));
        assert_eq!(pass(&l).snooze, Some(5));
        assert_eq!(line_from(pass(&l)).unwrap(), l);
        let off = line_from(LineDto {
            snooze: None,
            ..pass(&l)
        })
        .unwrap();
        assert_eq!(off.ext_get::<Snooze>(line_ext::SNOOZE), None);
    }

    /// Значок программы хранится в заметке один раз, а виден у всех вставок.
    #[test]
    fn app_icon_is_stored_once() {
        let clip = |name: &str| {
            let mut l = line(kind::CLIP, "текст", false);
            let app = SourceApp {
                name: name.into(),
                exe: String::new(),
                icon_png: vec![7; 2000],
            };
            l.ext_set(line_ext::SOURCE_APP, &app);
            l
        };
        let mut lines = vec![clip("Блокнот")];
        for name in ["Блокнот", "Терминал"] {
            let mut l = clip(name);
            drop_icon(&mut l, &icon_owners(&lines));
            lines.push(l);
        }
        let size = |l: &Line| l.ext.iter().map(|e| e.data.len()).sum::<usize>();
        assert!(size(&lines[1]) < 100 && size(&lines[2]) > 2000);
        let dto = note_dto(&view(lines), &HashMap::new());
        let app = |i: usize| dto.lines[i].app.as_ref().unwrap();
        assert_eq!(app(1).name, "Блокнот");
        assert_eq!(app(1).icon, app(0).icon);
        assert!(
            dto.lines
                .iter()
                .all(|l| l.app.as_ref().unwrap().icon.is_some())
        );
    }

    #[test]
    fn added_entry_leaves_room_to_write() {
        let kinds = |l: &[Line]| l.iter().map(|l| l.kind).collect::<Vec<_>>();
        let clip = || line(kind::CLIP, "ls", false);
        let one = with_entry(vec![], vec![clip()]).unwrap();
        assert_eq!(kinds(&one), [kind::CLIP, kind::TEXT]);
        let two = with_entry(one, vec![clip()]).unwrap();
        assert_eq!(kinds(&two), [kind::CLIP, kind::CLIP, kind::TEXT]);
    }

    #[test]
    fn lost_monitor_window_is_not_visible() {
        let p = Place {
            x: 2000,
            y: 100,
            w: 360,
            h: 400,
        };
        assert!(p.visible_on(1920, 0, 1920, 1080));
        assert!(!p.visible_on(0, 0, 1920, 1080));
    }
}
