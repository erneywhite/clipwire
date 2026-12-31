//! Файлы и картинки заметок в интерфейсе: вложить, открыть, сохранить.
//!
//! Хранит и возит их `clipwire_agent::note_files`. Команды принимают `blob`
//! файла, а не путь: открыть можно только то, что есть в заметках.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clipwire_agent::blobs::Blobs;
use clipwire_agent::history::{Entry, is_local_only};
use clipwire_agent::i18n::{tr, trf};
use clipwire_agent::notes::Notes;
use clipwire_core::note::{Line, NoteFile};
use clipwire_core::{BlobId, Content, FileRef};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tauri_plugin_opener::OpenerExt;

use crate::AppState;
use crate::notes::{LineDto, entry, line_dto, save_error};

type CmdResult<T> = Result<T, String>;

/// Открыто системное окно выбора файла: окно вставки теряет из-за него фокус,
/// но прятаться не должно.
static DIALOG: AtomicBool = AtomicBool::new(false);

pub fn dialog_open() -> bool {
    DIALOG.load(Ordering::SeqCst)
}

/// Файл строки для редактора.
#[derive(Debug, Clone, Serialize)]
pub struct FileDto {
    blob: String,
    name: String,
    size: u64,
    is_dir: bool,
    /// Размеры картинки; 0 — не картинка.
    width: u32,
    height: u32,
}

impl From<&NoteFile> for FileDto {
    fn from(f: &NoteFile) -> Self {
        Self {
            blob: f.blob.hex(),
            // Имя пишет любое устройство группы. На диск файл ложится под этим
            // же: невидимые символы прятали бы настоящее расширение.
            name: clipwire_agent::blobs::sanitize_name(&f.name),
            size: f.size,
            is_dir: f.is_dir,
            width: f.width,
            height: f.height,
        }
    }
}

/// Откуда взять файлы.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "from", rename_all = "lowercase")]
pub enum Source {
    Paths {
        paths: Vec<PathBuf>,
    },
    /// Буфер обмена. `names` — имена файлов, которые в нём видит страница.
    Clipboard {
        names: Vec<String>,
    },
    Entry {
        id: String,
    },
}

/// Что спросить, прежде чем вложить.
#[derive(Debug, Clone, Serialize)]
pub struct AskDto {
    /// Запись «только здесь», а заметка видна группе.
    pub local_only: bool,
    /// Файл больше предела из настроек; `None` — предел ни при чём.
    big: Option<BigDto>,
}

#[derive(Debug, Clone, Serialize)]
struct BigDto {
    name: String,
    size: u64,
}

impl AskDto {
    pub fn local() -> Self {
        Self {
            local_only: true,
            big: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AttachDto {
    lines: Vec<LineDto>,
    ask: Option<AskDto>,
}

fn blobs(state: &AppState) -> Option<Arc<Blobs>> {
    let svc = state.service.lock().unwrap_or_else(|e| e.into_inner());
    svc.as_ref().and_then(|s| s.blobs())
}

fn file(notes: &Notes, blob: &str) -> CmdResult<NoteFile> {
    BlobId::from_hex(blob)
        .and_then(|b| notes.file(b))
        .ok_or_else(|| tr("Этого файла в заметках уже нет").into())
}

async fn blocking<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> CmdResult<R> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())
}

fn err(e: anyhow::Error) -> String {
    format!("{e:#}")
}

/// Подходит ли запись истории к тому, что страница видит в буфере. Копию
/// могли не записать в историю (пауза, исключение), и тогда последняя запись
/// — это не то, что вставляет человек.
fn is_pasted(files: &[FileRef], names: &[String]) -> bool {
    !names.is_empty() && names.iter().all(|n| files.iter().any(|f| f.name == *n))
}

/// Те ли файлы в буфере, что в записи истории. Своя запись сверяется по путям:
/// одноимённый файл из другой папки — уже другой. Файлы чужой записи лежат
/// здесь в кэше `dir`, свой одноимённый с ними не путается.
fn is_same(entry: &[FileRef], own: bool, now: &[FileRef], dir: &Path) -> bool {
    let at = |f: &FileRef| {
        clipwire_agent::pin_files::local_bytes(f, own, dir).map(|b| b.path().to_path_buf())
    };
    entry.len() == now.len()
        && (entry.iter().zip(now)).all(|(a, b)| {
            a.path == b.path || (!own && at(a).as_deref() == Some(Path::new(&b.path)))
        })
}

enum Found {
    Files(Vec<FileRef>, Option<Entry>),
    Image(Vec<u8>),
}

fn find(state: &AppState, source: Source) -> CmdResult<(Found, bool)> {
    let of = |e: Entry| {
        let local_only = is_local_only(&e.ext);
        match &e.content {
            Content::Files(f) => Some((Found::Files(f.clone(), Some(e)), local_only)),
            Content::Image { png, .. } => Some((Found::Image(png.clone()), local_only)),
            _ => None,
        }
    };
    let none = || tr("В буфере нет ни файла, ни картинки").to_string();
    match source {
        Source::Paths { paths } => {
            let files = paths
                .iter()
                .map(|p| clipwire_agent::clipboard::local_file_ref(p))
                .collect();
            Ok((Found::Files(files, None), false))
        }
        Source::Entry { id } => of(entry(state, &id)?).ok_or_else(none),
        Source::Clipboard { names } => {
            let last = {
                let h = state.history.lock().unwrap_or_else(|e| e.into_inner());
                h.ids_where(1, |_| true).first().and_then(|id| h.get(*id))
            };
            let last = last.and_then(of);
            // В истории их может не быть (пауза, исключение), но человек
            // вставляет их сам.
            if let Some(f) = clipwire_agent::clipboard::read_files() {
                let same = matches!(&last, Some((Found::Files(l, Some(e)), _))
                    if is_same(l, e.local, &f, &clipwire_agent::blobs::files_dir(&state.paths.dir)));
                return match last {
                    Some(l) if same => Ok(l),
                    _ => Ok((Found::Files(f, None), false)),
                };
            }
            if let Some((Found::Files(f, _), _)) = &last
                && is_pasted(f, &names)
            {
                return last.ok_or_else(none);
            }
            // Снимок экрана и картинка из программы.
            if let Some(Content::Image { png, .. }) = clipwire_agent::clipboard::read_image() {
                let local = matches!(last, Some((Found::Image(_), true)));
                return Ok((Found::Image(png), local));
            }
            last.filter(|l| matches!(l.0, Found::Image(_)))
                .ok_or_else(none)
        }
    }
}

/// Размер файла или содержимого папки.
fn size_of(f: &FileRef, path: &Path) -> u64 {
    if !path.is_dir() {
        return std::fs::metadata(path).map_or(f.size, |m| m.len());
    }
    clipwire_agent::folder::scan_dir(path).map_or(f.size, |s| s.bytes)
}

/// Самый большой файл из тех, что больше предела `limit_mb`.
fn too_big(sizes: &[(String, u64)], limit_mb: u64) -> Option<BigDto> {
    let limit = limit_mb.saturating_mul(1024 * 1024);
    (sizes.iter().filter(|(_, n)| *n > limit))
        .max_by_key(|(_, n)| *n)
        .map(|(name, size)| BigDto {
            name: name.clone(),
            size: *size,
        })
}

/// Строки с файлами из `source` или вопрос, на который надо сперва ответить.
/// `confirmed` — человек уже согласился.
pub async fn attach(
    app: &AppHandle,
    source: Source,
    confirmed: bool,
) -> CmdResult<Result<Vec<Line>, AskDto>> {
    let a = app.clone();
    let (found, local_only) = blocking(move || find(&a.state::<AppState>(), source)).await??;
    let state = app.state::<AppState>();
    let grouped = blobs(&state).is_some();
    let limit = state.upload_limit_mb.load(Ordering::Relaxed);
    let mut ask = AskDto {
        local_only,
        big: None,
    };
    let notes = state.notes.clone();
    let made = match found {
        Found::Image(png) => {
            let name =
                clipwire_agent::image_file::file_name(&clipwire_agent::image_file::local_now());
            if grouped {
                ask.big = too_big(&[(name.clone(), png.len() as u64)], limit);
            }
            if !confirmed && (ask.local_only || ask.big.is_some()) {
                return Ok(Err(ask));
            }
            blocking(move || notes.files.attach_png(&png, &name).map(|f| vec![f])).await?
        }
        Found::Files(files, from) => {
            if grouped && !confirmed {
                let list = files.clone();
                let sizes = blocking(move || {
                    let size = |f: &FileRef| (f.name.clone(), size_of(f, Path::new(&f.path)));
                    list.iter().map(size).collect::<Vec<_>>()
                });
                ask.big = too_big(&sizes.await?, limit);
            }
            if !confirmed && (ask.local_only || ask.big.is_some()) {
                return Ok(Err(ask));
            }
            let dir = clipwire_agent::blobs::files_dir(&state.paths.dir);
            let own = from.as_ref().is_some_and(|e| e.local);
            // Чего нет на этом компьютере, сначала скачивается.
            let here = match &from {
                Some(e) => crate::files::fetch_for_paste(app, e).await?,
                None => files.clone(),
            };
            blocking(move || {
                let one = |(orig, f): (&FileRef, &FileRef)| {
                    let path = Path::new(&f.path);
                    // Под своим `blob` файл годится, только пока он тот самый:
                    // исправленный после копирования — уже другой файл.
                    let same = clipwire_agent::pin_files::local_bytes(orig, own, &dir)
                        .is_some_and(|b| b.path() == path);
                    let known = orig.blob.filter(|_| same && !orig.is_dir);
                    notes.files.attach(path, known)
                };
                files
                    .iter()
                    .zip(&here)
                    .map(one)
                    .collect::<anyhow::Result<Vec<_>>>()
            })
            .await?
        }
    };
    let made = made.map_err(|e| trf("Файл не добавился: {e}", &[("e", &err(e))]))?;
    let lines = made.iter().map(Line::new_file).collect::<Result<_, _>>();
    lines.map(Ok).map_err(|e| save_error(e.into()))
}

#[tauri::command]
pub async fn note_attach(app: AppHandle, source: Source, confirmed: bool) -> CmdResult<AttachDto> {
    Ok(match attach(&app, source, confirmed).await? {
        Ok(lines) => AttachDto {
            lines: (lines.iter())
                .map(|l| line_dto(l, &Default::default()))
                .collect(),
            ask: None,
        },
        Err(ask) => AttachDto {
            lines: Vec::new(),
            ask: Some(ask),
        },
    })
}

/// Показать системное окно выбора и вернуть фокус окну заметки.
async fn dialog<R: Send + 'static>(
    window: &WebviewWindow,
    show: impl FnOnce(tauri_plugin_dialog::FileDialogBuilder<tauri::Wry>) -> R + Send + 'static,
) -> CmdResult<R> {
    if DIALOG.swap(true, Ordering::SeqCst) {
        return Err(tr("Окно выбора файла уже открыто").into());
    }
    let builder = window.dialog().file().set_parent(window);
    let res = blocking(move || show(builder)).await;
    let _ = window.set_focus();
    DIALOG.store(false, Ordering::SeqCst);
    res
}

/// Кнопка «Файл»: пути выбранного, пусто — передумали.
#[tauri::command]
pub async fn note_pick_files(window: WebviewWindow) -> CmdResult<Vec<PathBuf>> {
    let picked = dialog(&window, |d| d.blocking_pick_files()).await?;
    Ok((picked.unwrap_or_default().into_iter())
        .filter_map(|p| p.into_path().ok())
        .collect())
}

/// Что с файлом на этом устройстве.
#[derive(Debug, Clone, Serialize)]
pub struct FileStateDto {
    blob: String,
    here: bool,
    /// Есть в хранилище группы.
    sent: bool,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FilesStateDto {
    /// `local` — без группы, `old` — сервер ещё не хранит файлы заметок,
    /// `group` — всё в порядке.
    mode: &'static str,
    files: Vec<FileStateDto>,
}

#[tauri::command(async)]
pub fn note_files_state(app: AppHandle, blobs: Vec<String>) -> FilesStateDto {
    let state = app.state::<AppState>();
    let mode = match (self::blobs(&state).is_some(), state.notes.files.supported()) {
        (false, _) => "local",
        (true, Some(false)) => "old",
        _ => "group",
    };
    let files = (blobs.into_iter())
        .filter_map(|blob| {
            let s = state.notes.files.status(&file(&state.notes, &blob).ok()?);
            Some(FileStateDto {
                blob,
                here: s.path.is_some(),
                sent: s.sent,
                error: s.error,
            })
        })
        .collect();
    FilesStateDto { mode, files }
}

/// Файл на этом устройстве, при нужде скачанный.
async fn local(app: &AppHandle, blob: &str) -> CmdResult<(NoteFile, PathBuf)> {
    let state = app.state::<AppState>();
    let notes = state.notes.clone();
    let f = file(&notes, blob)?;
    if let Some(p) = notes.files.local(&f) {
        return Ok((f, p));
    }
    let blobs =
        blobs(&state).ok_or(tr("Файл остался в группе, из которой это устройство вышло"))?;
    let p = clipwire_agent::note_files::fetch(&notes, &blobs, &f)
        .await
        .map_err(err)?;
    crate::notes::changed(app);
    Ok((f, p))
}

#[tauri::command]
pub async fn note_file_get(app: AppHandle, blob: String) -> CmdResult<()> {
    local(&app, &blob).await.map(|_| ())
}

#[tauri::command(async)]
pub fn note_file_retry(app: AppHandle, blob: String) -> CmdResult<()> {
    let notes = &app.state::<AppState>().notes;
    notes.retry_file(file(notes, &blob)?.blob);
    crate::notes::changed(&app);
    Ok(())
}

/// Миниатюра картинки (data URL). `None` — картинки здесь ещё нет.
#[tauri::command]
pub async fn note_file_thumb(app: AppHandle, blob: String) -> CmdResult<Option<String>> {
    let notes = app.state::<AppState>().notes.clone();
    let f = file(&notes, &blob)?;
    let Some(p) = notes.files.local(&f) else {
        return Ok(None);
    };
    let png = blocking(move || clipwire_agent::image::thumbnail_file(&p)).await?;
    Ok(Some(crate::commands::png_url(&png.map_err(err)?)))
}

/// Картинка целиком (data URL).
#[tauri::command]
pub async fn note_file_image(app: AppHandle, blob: String) -> CmdResult<String> {
    let (f, p) = local(&app, &blob).await?;
    let mime = clipwire_agent::image::image_mime(&f.name)
        .filter(|_| f.size <= clipwire_agent::image::MAX_IMAGE_FILE)
        .ok_or(tr("картинка не читается"))?;
    let raw = blocking(move || std::fs::read(p))
        .await?
        .map_err(|e| trf("Файл не открылся: {e}", &[("e", &e)]))?;
    Ok(format!(
        "data:{mime};base64,{}",
        data_encoding::BASE64.encode(&raw)
    ))
}

/// Файл, который система не покажет, а выполнит. Его мог прислать кто угодно в
/// группе, поэтому щелчок по нему открывает папку, а запуск остаётся человеку.
fn runs(name: &str) -> bool {
    let ext = name.trim_end_matches(['.', ' ']).rsplit_once('.');
    let ext = ext.map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    #[rustfmt::skip]
    const RUNS: &[&str] = &[
        "exe", "com", "bat", "pyc", "pyo", "pyzw", "ahk", "au3", "rdp", "appref-ms", "wsb", "psc1",
        "diagcab", "theme", "themepack", "deskthemepack", "msu", "cmd", "scr", "pif", "cpl", "msi", "msix", "msixbundle", "appx",
        "appxbundle", "appinstaller", "msp", "mst", "msc", "ps1", "psm1", "vbs", "vbe", "js",
        "jse", "wsf", "wsh", "wsc", "sct", "hta", "chm", "reg", "inf", "lnk", "url", "website",
        "scf", "library-ms", "search-ms", "settingcontent-ms", "application", "gadget", "jar",
        "jnlp", "py", "pyw", "pyz", "rb", "pl", "xll", "iso", "img", "vhd", "vhdx",
        "app", "command", "tool", "action", "workflow", "scpt", "scptd", "applescript", "terminal",
        "fileloc", "inetloc", "webloc", "pkg", "mpkg", "dmg", "prefpane", "saver",
        "qlgenerator", "mobileconfig", "shortcut", "sparseimage", "sparsebundle", "afploc",
        "vncloc", "webarchive",
        "sh", "bash", "zsh", "csh", "ksh", "fish", "run", "bin", "desktop", "appimage", "deb", "rpm",
        "flatpakref", "flatpakrepo", "snap",
    ];
    RUNS.contains(&ext.as_str())
}

/// То же по файлу на диске. Смотреть только на имя из заметки нельзя: на диск
/// он ложится под очищенным, а вложенный здесь открывается с места, и карточку
/// могло переименовать другое устройство.
fn is_program(name: &str, path: &Path) -> bool {
    let real = path.file_name().unwrap_or_default().to_string_lossy();
    if runs(name) || runs(&real) {
        return true;
    }
    #[cfg(windows)]
    if let Some(ext) = path.extension() {
        let ext = windows::core::HSTRING::from(format!(".{}", ext.to_string_lossy()));
        // SAFETY: строка с нулём на конце живёт до конца вызова.
        return unsafe { windows::Win32::UI::Shell::AssocIsDangerous(&ext) }.as_bool();
    }
    false
}

/// Открыть файл в программе по умолчанию, папку — в файловом менеджере.
#[tauri::command]
pub async fn note_file_open(app: AppHandle, blob: String) -> CmdResult<()> {
    let (f, p) = local(&app, &blob).await?;
    // Каталог «Отчёт.app» на macOS — тоже программа.
    let show = is_program(&f.name, &p) || (f.is_dir && cfg!(target_os = "macos"));
    let res = if show {
        app.opener().reveal_item_in_dir(&p)
    } else {
        app.opener().open_path(p.to_string_lossy(), None::<&str>)
    };
    res.map_err(|e| trf("Файл не открылся: {e}", &[("e", &e)]))
}

#[tauri::command]
pub async fn note_file_reveal(app: AppHandle, blob: String) -> CmdResult<()> {
    let (_, p) = local(&app, &blob).await?;
    (app.opener().reveal_item_in_dir(&p)).map_err(|e| trf("Файл не открылся: {e}", &[("e", &e)]))
}

#[tauri::command]
pub async fn note_file_copy(app: AppHandle, blob: String) -> CmdResult<()> {
    let (_, p) = local(&app, &blob).await?;
    let f = clipwire_agent::clipboard::local_file_ref(&p);
    blocking(move || crate::popup::copy(&app, Content::Files(vec![f]), None)).await?
}

/// «Сохранить как…». `false` — передумали.
#[tauri::command]
pub async fn note_file_save(
    window: WebviewWindow,
    app: AppHandle,
    blob: String,
) -> CmdResult<bool> {
    let name = file(&app.state::<AppState>().notes, &blob)?.name;
    let name = clipwire_agent::blobs::sanitize_name(&name);
    let picked = dialog(&window, move |d| d.set_file_name(name).blocking_save_file()).await?;
    let Some(to) = picked.and_then(|p: FilePath| p.into_path().ok()) else {
        return Ok(false);
    };
    let (f, from) = local(&app, &blob).await?;
    let foreign = !app.state::<AppState>().notes.files.is_own(f.blob);
    let res = blocking(move || {
        if f.is_dir {
            clipwire_agent::note_files::save_dir(&from, &to, foreign)
        } else {
            clipwire_agent::note_files::copy_file(&from, &to)
        }
    });
    res.await?
        .map_err(|e| trf("Файл не сохранился: {e}", &[("e", &err(e))]))?;
    Ok(true)
}

/// Скачать всё, чего здесь нет: после смены ключа сервер удалит файлы прежней
/// группы, а после выхода до них не добраться. Возвращает имена того, что скачать не вышло.
#[tauri::command]
pub async fn note_files_fetch(app: AppHandle) -> Vec<String> {
    let state = app.state::<AppState>();
    let notes = state.notes.clone();
    let blobs = blobs(&state);
    clipwire_agent::note_files::fetch_all(&notes, blobs.as_ref()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executables_are_shown_not_run() {
        for n in ["a.exe", "a.EXE", "отчёт.pdf.lnk", "x.command", "y.exe. "] {
            assert!(runs(n), "{n}");
        }
        for n in ["смета.pdf", "exe", "фото.jpg", "a.docx", ".bashrc"] {
            assert!(!runs(n), "{n}");
        }
    }

    /// Имя в заметке и файл на диске расходятся: решает и то и другое.
    #[test]
    fn hidden_extension_does_not_run() {
        for name in ["смета.p\u{200B}y", "отчёт.ex:e", "a.cm|d"] {
            let disk = clipwire_agent::blobs::sanitize_name(name);
            assert!(!runs(name) && is_program(name, Path::new(&disk)), "{name}");
        }
        assert!(is_program("deploy.txt", Path::new("C:/x/deploy.bat")));
        assert!(!is_program("смета.pdf", Path::new("C:/x/смета.pdf")));
    }

    #[test]
    fn clipboard_files_are_told_from_history() {
        let f = |name: &str, dir: &str| FileRef {
            name: name.into(),
            path: format!("{dir}/{name}"),
            ..clipwire_agent::clipboard::local_file_ref(Path::new("x"))
        };
        let dir = Path::new("cache");
        let same = |own, a: &str, b: &str| is_same(&[f("a.pdf", a)], own, &[f("a.pdf", b)], dir);
        assert!(same(true, "old", "old") && !same(true, "old", "new"));
        assert!(!same(false, "far", "mine"));
    }

    #[test]
    fn asks_about_the_biggest_file_over_limit() {
        let mb = 1024 * 1024;
        let sizes = [
            ("a".into(), 5 * mb),
            ("b".into(), 30 * mb),
            ("c".into(), 20 * mb),
        ];
        assert_eq!(too_big(&sizes, 10).map(|b| b.name), Some("b".into()));
        assert!(too_big(&sizes, 30).is_none());
    }

    #[test]
    fn pasted_entry_must_match_page() {
        let f = |name: &str| FileRef {
            name: name.into(),
            ..clipwire_agent::clipboard::local_file_ref(Path::new("x"))
        };
        assert!(!is_pasted(&[f("a.txt")], &[]));
        assert!(!is_pasted(&[f("a.txt")], &["a.txt".into(), "b.txt".into()]));
        assert!(is_pasted(&[f("a.txt"), f("b.txt")], &["b.txt".into()]));
        assert!(!is_pasted(&[f("a.txt")], &["image.png".into()]));
    }
}
