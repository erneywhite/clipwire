//! Буфер обмена ОС: слежение за изменениями и запись.
//!
//! Windows: отдельный поток со скрытым окном (message-only) и своим циклом
//! сообщений получает `WM_CLIPBOARDUPDATE` через `AddClipboardFormatListener`,
//! без опроса. Поток не зависит от GUI-фреймворка приложения, поэтому один и
//! тот же код работает и в Tauri, и в консольном агенте.
//!
//! macOS: опрос `changeCount` у `NSPasteboard`, см. [`mac`].
//!
//! Linux: X11 (`XFixes`) или Wayland data-control, см. [`linux`].

#[cfg(any(windows, target_os = "macos"))]
use crate::i18n::tr;
use anyhow::Result;

/// Записать текст в буфер ОС.
#[cfg(windows)]
pub fn write_text(text: &str) -> Result<()> {
    use anyhow::Context;
    with_retry(|c| c.set_text(text)).context(tr("не удалось записать в буфер"))?;
    Ok(())
}

/// Записать текст в буфер ОС.
#[cfg(target_os = "macos")]
pub fn write_text(text: &str) -> Result<()> {
    mac::write_text(text)
}

/// Записать картинку (PNG) в буфер ОС. `width` и `height` — размеры из
/// элемента: PNG с другими настоящими размерами не пишем.
#[cfg(windows)]
pub fn write_image(png: &[u8], width: u32, height: u32) -> Result<()> {
    use anyhow::Context;
    let img = crate::image::decode_png_sized(png, width, height)?;
    let (w, h) = img.dimensions();
    let raw = img.into_raw();
    with_retry(|c| {
        c.set_image(arboard::ImageData {
            width: w as usize,
            height: h as usize,
            bytes: std::borrow::Cow::Borrowed(&raw),
        })
    })
    .context(tr("не удалось записать картинку в буфер"))?;
    Ok(())
}

/// Записать картинку (PNG) в буфер ОС. `width` и `height` — размеры из
/// элемента: PNG с другими настоящими размерами не пишем.
#[cfg(target_os = "macos")]
pub fn write_image(png: &[u8], width: u32, height: u32) -> Result<()> {
    crate::image::decode_png_sized(png, width, height)?;
    mac::write_image(png)
}

/// Записать текст в буфер ОС.
#[cfg(target_os = "linux")]
pub fn write_text(text: &str) -> Result<()> {
    linux::write(&clipwire_core::Content::Text(text.to_string()))
}

/// Записать картинку (PNG) в буфер ОС. `width` и `height` — размеры из
/// элемента: PNG с другими настоящими размерами не пишем.
#[cfg(target_os = "linux")]
pub fn write_image(png: &[u8], width: u32, height: u32) -> Result<()> {
    linux::write(&clipwire_core::Content::Image {
        png: png.to_vec(),
        width,
        height,
    })
}

/// Записать в буфер любое содержимое.
#[cfg(target_os = "linux")]
pub fn write(content: &clipwire_core::Content) -> Result<()> {
    linux::write(content)
}

/// Записать в буфер любое содержимое.
#[cfg(any(windows, target_os = "macos"))]
pub fn write(content: &clipwire_core::Content) -> Result<()> {
    match content {
        clipwire_core::Content::Text(t) => write_text(t),
        clipwire_core::Content::Image { png, width, height } => write_image(png, *width, *height),
        #[cfg(windows)]
        clipwire_core::Content::Rich { text, html, rtf } => {
            win::write_rich(text, html.as_deref(), rtf.as_deref())
        }
        #[cfg(target_os = "macos")]
        clipwire_core::Content::Rich { text, html, rtf } => {
            mac::write_rich(text, html.as_deref(), rtf.as_deref())
        }
        #[cfg(windows)]
        clipwire_core::Content::Files(files) => win::write_files(files),
        #[cfg(target_os = "macos")]
        clipwire_core::Content::Files(files) => mac::write_files(files),
        #[allow(unreachable_patterns)]
        _ => anyhow::bail!(tr("этот тип пока не записывается в буфер")),
    }
}

/// Прочитать картинку из буфера ОС, если там картинка.
#[cfg(target_os = "linux")]
pub fn read_image() -> Option<clipwire_core::Content> {
    linux::read().filter(|c| matches!(c, clipwire_core::Content::Image { .. }))
}

/// Файлы, которые сейчас лежат в буфере ОС.
pub fn read_files() -> Option<Vec<clipwire_core::FileRef>> {
    #[cfg(windows)]
    return win::read_files();
    #[cfg(target_os = "macos")]
    return mac::read_files(&objc2_app_kit::NSPasteboard::generalPasteboard());
    #[cfg(target_os = "linux")]
    return match linux::read()? {
        clipwire_core::Content::Files(f) => Some(f),
        _ => None,
    };
}

/// Текст из буфера ОС (у форматированного — его простой текст).
#[cfg(target_os = "linux")]
pub fn read_text() -> Option<String> {
    match linux::read()? {
        clipwire_core::Content::Text(t) | clipwire_core::Content::Rich { text: t, .. } => Some(t),
        _ => None,
    }
}

/// Прочитать картинку из буфера ОС, если там картинка.
#[cfg(any(windows, target_os = "macos"))]
pub fn read_image() -> Option<clipwire_core::Content> {
    let img = match with_retry(|c| c.get_image()) {
        Ok(img) => img,
        Err(e) => {
            tracing::debug!("в буфере нет картинки, которую можно прочитать: {e}");
            return None;
        }
    };
    match crate::image::content_from_rgba(img.width as u32, img.height as u32, &img.bytes) {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::info!("картинку из буфера не взяли: {e:#}");
            None
        }
    }
}

/// Выполнить чтение буфера, повторяя, пока он занят другой программой.
/// В момент копирования буфер одновременно читают все менеджеры буфера
/// (история Windows, Ditto, другой Clipwire), и первая попытка часто
/// натыкается на «занято» — это не значит, что данных нет.
#[cfg(any(windows, target_os = "macos"))]
fn with_retry<T>(
    mut f: impl FnMut(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, arboard::Error> {
    let mut last = arboard::Error::ClipboardOccupied;
    for attempt in 0..8 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        match arboard::Clipboard::new().and_then(|mut c| f(&mut c)) {
            Err(arboard::Error::ClipboardOccupied) => last = arboard::Error::ClipboardOccupied,
            other => return other,
        }
    }
    Err(last)
}

#[cfg(any(windows, target_os = "macos"))]
pub fn read_text() -> Option<String> {
    match with_retry(|c| c.get_text()) {
        Ok(t) => Some(t),
        Err(arboard::Error::ContentNotAvailable) => {
            tracing::debug!("в буфере нет текста");
            None
        }
        Err(e) => {
            tracing::warn!("текст из буфера не прочитался: {e}");
            None
        }
    }
}

/// Сколько раз перечитывать буфер, если он менялся во время чтения.
const CONSISTENT_ATTEMPTS: usize = 3;

/// Прочитать буфер согласованно: номер версии буфера (`seq`) до чтения и
/// после должен совпасть, иначе части результата могут относиться к разному
/// содержимому. До [`CONSISTENT_ATTEMPTS`] попыток, потом `None` — пропустить.
/// Вторым значением — номер версии, к которой относится прочитанное.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn read_consistent<T>(
    mut seq: impl FnMut() -> u32,
    mut read: impl FnMut() -> T,
) -> Option<(T, u32)> {
    for _ in 0..CONSISTENT_ATTEMPTS {
        let before = seq();
        let v = read();
        if seq() == before {
            return Some((v, before));
        }
    }
    None
}

/// Что делать с прочитанным буфером, когда программа могла «досдать» его.
///
/// Проводник кладёт скопированное живым объектом, а закрывая окно,
/// переписывает буфер насовсем (`OleFlushClipboard`). Windows шлёт об этом
/// два уведомления: сначала то же содержимое с тем же владельцем, через
/// десятки миллисекунд — то же содержимое без владельца. Без проверки каждое
/// звучало как копирование, а первое ещё и уходило в группу заново.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flush {
    /// Обычное изменение: отдать дальше.
    Deliver,
    /// Досдача: то же содержимое без владельца. Пропустить.
    Skip,
    /// То же содержимое с владельцем: подождать, не придёт ли досдача.
    Settle,
}

/// `same` — содержимое совпадает с последним отданным; `has_owner` — у
/// буфера есть владелец; `settled` — это изменение уже выждало паузу.
#[cfg_attr(not(windows), allow(dead_code))]
fn flush_verdict(same: bool, has_owner: bool, settled: bool) -> Flush {
    match (same, has_owner, settled) {
        (false, ..) => Flush::Deliver,
        (true, false, _) => Flush::Skip,
        (true, true, false) => Flush::Settle,
        (true, true, true) => Flush::Deliver,
    }
}

/// Добавлять ли к картинке в буфере виртуальный PNG-файл для Проводника
/// (настройка «Картинку из буфера вставлять в Проводник файлом»). Только
/// Windows; на других ОС ничего не меняет.
static IMAGE_AS_FILE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Включить или выключить виртуальный файл к картинке (Windows).
pub fn set_image_as_file(on: bool) {
    IMAGE_AS_FILE.store(on, std::sync::atomic::Ordering::Relaxed);
}

#[cfg_attr(not(windows), allow(dead_code))]
fn image_as_file() -> bool {
    IMAGE_AS_FILE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Что брать из буфера Windows по набору форматов в нём.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    /// Список путей `CF_HDROP` (Проводник).
    Files,
    /// Картинка, хотя рядом лежит и обещание файла `FileGroupDescriptorW`:
    /// так копирует картинку Firefox и Thunderbird. Человек копировал
    /// изображение, и вставлять его надо как изображение.
    Image,
    /// Виртуальные файлы без пути на диске (вложения и письма Outlook).
    Virtual,
    /// Текст с форматированием или картинка, по обычным правилам.
    Other,
}

/// Порядок разбора буфера. `avail` — есть ли формат с таким номером,
/// `descriptor` и `png` — номера зарегистрированных форматов
/// `FileGroupDescriptorW` и `PNG` (0 — не зарегистрировались).
///
/// Виртуальные файлы проверяются раньше текста: Outlook при копировании
/// письма из списка кладёт рядом текст с отправителем и темой, а при
/// копировании вложения — его имя. Картинки у Outlook рядом с описанием
/// файлов нет, поэтому вложение и письмо остаются файлами.
#[cfg_attr(not(windows), allow(dead_code))]
fn pick(avail: impl Fn(u32) -> bool, descriptor: u32, png: u32) -> Pick {
    const CF_HDROP: u32 = 15;
    const CF_DIB: u32 = 8;
    const CF_DIBV5: u32 = 17;
    if avail(CF_HDROP) {
        return Pick::Files;
    }
    if descriptor == 0 || !avail(descriptor) {
        return Pick::Other;
    }
    let image = avail(CF_DIB) || avail(CF_DIBV5) || (png != 0 && avail(png));
    if image { Pick::Image } else { Pick::Virtual }
}

/// Очерёдность чтений виртуальных файлов в потоке слежения: какой буфер
/// уже забран и какой ждёт, пока закончится прошлое чтение. Номера — версии
/// буфера (`GetClipboardSequenceNumber`).
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default)]
struct VirtualQueue {
    /// Буфер, который уже забран или забирается: повторное уведомление о
    /// нём файлы не дублирует.
    taken: u32,
    /// Буфер с виртуальными файлами, пришедший во время чтения прошлого.
    pending: Option<u32>,
}

/// Что делать, когда чтение закончилось.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
struct VirtualDone {
    /// Отдать забранные файлы дальше (в историю и группу).
    deliver: bool,
    /// Перечитать буфер: в нём всё ещё то, что ждало очереди.
    reread: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl VirtualQueue {
    /// Читать ли буфер `seq`.
    fn wants(&self, seq: u32) -> bool {
        seq != self.taken
    }

    /// Чтение буфера `seq` началось.
    fn started(&mut self, seq: u32) {
        self.taken = seq;
        self.pending = None;
    }

    /// Буфер `seq` не начали читать: идёт прошлое чтение.
    fn busy(&mut self, seq: u32) {
        self.pending = Some(seq);
    }

    /// Чтение буфера `seq` закончилось, сейчас в буфере версия `now`.
    /// Если буфер с тех пор сменился, новое содержимое уже ушло (или уйдёт)
    /// своим путём, и старые файлы поверх него ставить нельзя.
    fn finished(&mut self, seq: u32, now: u32) -> VirtualDone {
        VirtualDone {
            deliver: seq == now,
            reread: self.pending.take() == Some(now),
        }
    }
}

/// Каталог забранных «виртуальных» файлов (вложения Outlook и т. п.):
/// `<state dir>/virtual`.
pub fn virtual_dir(state_dir: &std::path::Path) -> std::path::PathBuf {
    state_dir.join("virtual")
}

/// Проверка владельца буфера перед чтением виртуальных файлов и перед
/// подменой картинки картинкой с файлом.
pub type AcceptOwner = Box<dyn Fn(Option<&str>) -> bool + Send>;

/// Виртуальные файлы, дочитанные уже после того, как буфер сменился:
/// содержимое, путь exe владельца и время начала чтения (мс Unix). Их место
/// в истории, но не наверху и не в буфере: текущее содержимое уже другое.
/// `false` — не взяли (пауза, сервис снят): папку с файлами удалить.
pub type OnLateVirtual = Box<dyn FnMut(clipwire_core::Content, Option<String>, i64) -> bool + Send>;

/// Настройки слежения за буфером, кроме колбэка.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct WatchOptions {
    /// Куда забирать «виртуальные» файлы (вложения Outlook и т. п.), см.
    /// `virtual_files`. Обычно `<state dir>/virtual`.
    pub virtual_dir: std::path::PathBuf,
    /// Порог загрузки файлов из настроек: он же предел общего размера
    /// виртуальных файлов (0 — `virtual_files::FALLBACK_LIMIT_MB`).
    pub limit_mb: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Брать ли виртуальные файлы от этой программы (путь exe владельца
    /// буфера): проверяется до чтения, чтобы не писать на диск то, что всё
    /// равно не уйдёт (пауза, игнорируемая программа). Та же проверка —
    /// перед тем как добавить к картинке виртуальный файл (Windows): буфер
    /// из игнорируемой программы и на паузе Clipwire не трогает.
    pub accept_owner: AcceptOwner,
    /// Куда деть виртуальные файлы, дочитанные после смены буфера.
    pub on_late_virtual: OnLateVirtual,
}

/// Описание локального файла или папки для элемента буфера: имя, размер,
/// время изменения, у картинок — размеры в пикселях.
pub fn local_file_ref(p: &std::path::Path) -> clipwire_core::FileRef {
    let meta = std::fs::metadata(p).ok();
    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
    let (width, height) = if is_dir {
        (0, 0)
    } else {
        crate::image::file_dimensions(p).unwrap_or((0, 0))
    };
    clipwire_core::FileRef {
        name: p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.to_string_lossy().into_owned()),
        path: p.to_string_lossy().into_owned(),
        size: if is_dir {
            0
        } else {
            meta.as_ref().map_or(0, |m| m.len())
        },
        is_dir,
        width,
        height,
        modified_ms: meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64),
        // Хранилище назначает сервис, когда решает отправлять файл.
        blob: None,
        blob_size: 0,
        p2p: false,
    }
}

#[cfg(windows)]
pub(crate) mod image_offer;
#[cfg(windows)]
pub use win::Watcher;
#[cfg(windows)]
pub(crate) use win::window_exe;

#[cfg(target_os = "macos")]
pub(crate) mod mac;
#[cfg(target_os = "macos")]
pub use mac::{Watcher, front_pid};

#[cfg(windows)]
mod win {
    use crate::i18n::{tr, trf};
    use std::sync::mpsc as std_mpsc;

    use anyhow::{Context, Result, anyhow};
    use clipwire_core::Content;
    use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
        RemoveClipboardFormatListener,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
        GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, KillTimer, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, SetTimer, SetWindowLongPtrW, TranslateMessage,
        WINDOW_EX_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_TIMER, WNDCLASSW, WS_OVERLAPPED,
    };
    use windows::core::{HSTRING, w};

    const WM_STOP: u32 = WM_APP + 7;
    /// Поток чтения виртуальных файлов закончил: результат в `Ctx::virt_rx`.
    const WM_VIRTUAL_DONE: u32 = WM_APP + 8;
    const READ_TIMER: usize = 1;
    const READ_DELAY_MS: u32 = 60;
    /// Буфер занят другой программой или менялся во время чтения: сколько
    /// раз перечитать и через сколько мс. Проводник по Ctrl+C держит буфер
    /// дольше, и первое чтение может не открыть его; второе, по журналу,
    /// проходит почти всегда, поэтому пауза короткая.
    const READ_RETRIES: u8 = 10;
    const RETRY_DELAY_MS: u32 = 40;
    /// Сколько ждать досдачи буфера после того же содержимого (см.
    /// [`super::Flush`]). По наблюдению вторая часть приходит через ~60 мс.
    const SETTLE_MS: u32 = 300;

    /// Колбэк получает содержимое и полный путь exe программы-владельца
    /// буфера, если удалось узнать.
    type Callback = Box<dyn FnMut(Content, Option<String>)>;

    /// Результат чтения виртуальных файлов: забранное, владелец, номер
    /// версии буфера, который читался, и время начала чтения (мс Unix).
    type VirtualResult = (
        Result<crate::virtual_files::Captured>,
        Option<String>,
        u32,
        i64,
    );

    struct Ctx {
        formats: ExclusionFormats,
        on_change: Callback,
        opts: super::WatchOptions,
        /// Идёт чтение виртуальных файлов.
        virt_busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
        virt_tx: std_mpsc::Sender<VirtualResult>,
        virt_rx: std_mpsc::Receiver<VirtualResult>,
        /// Какой буфер с виртуальными файлами забран и какой ждёт очереди.
        virt: super::VirtualQueue,
        /// OLE в потоке слежения запустился: можно класть свой объект в буфер.
        ole: bool,
        /// Свой объект «картинка с файлом», положенный в буфер последним.
        offered: Option<windows::Win32::System::Com::IDataObject>,
        /// Сколько раз подряд этот буфер не прочитался (см. `READ_RETRIES`).
        retries: u8,
        /// Хэш последнего отданного содержимого: с ним сверяется досдача.
        last_hash: Option<[u8; 32]>,
        /// Версия буфера, которая уже выждала паузу [`SETTLE_MS`].
        settle_seq: Option<u32>,
    }

    /// Следит за буфером, пока жив. Колбэк вызывается в потоке слежения на
    /// каждое изменение с текстом, кроме содержимого, помеченного как приватное.
    pub struct Watcher {
        hwnd: isize,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Watcher {
        pub fn start(
            opts: super::WatchOptions,
            on_change: impl FnMut(Content, Option<String>) + Send + 'static,
        ) -> Result<Self> {
            let (tx, rx) = std_mpsc::channel::<Result<isize>>();
            let thread = std::thread::Builder::new()
                .name("clipboard-watch".into())
                .spawn(move || {
                    let (virt_tx, virt_rx) = std_mpsc::channel();
                    // OLE нужен для своего объекта в буфере (картинка с
                    // файлом, см. `image_offer`): его вызовы идут через цикл
                    // сообщений этого потока.
                    let ole = unsafe { OleInitialize(None) }.is_ok();
                    if !ole {
                        tracing::info!("OLE в потоке слежения не запустился: картинка без файла");
                    }
                    let ctx = Box::new(Ctx {
                        formats: ExclusionFormats::register(),
                        on_change: Box::new(on_change),
                        opts,
                        virt_busy: Default::default(),
                        virt_tx,
                        virt_rx,
                        virt: Default::default(),
                        ole,
                        offered: None,
                        retries: 0,
                        last_hash: None,
                        settle_seq: None,
                    });
                    let hwnd = match create_window(ctx) {
                        Ok(h) => h,
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    };
                    if let Err(e) = unsafe { AddClipboardFormatListener(hwnd) } {
                        let _ = tx.send(Err(anyhow!("AddClipboardFormatListener: {e}")));
                        return;
                    }
                    let _ = tx.send(Ok(hwnd.0 as isize));
                    // Что уже лежит в буфере — как последнее отданное: досдача
                    // буфера после перезапуска (скопировали в прошлом запуске,
                    // окно Проводника закрыли в этом) не звучит копированием.
                    remember_current(hwnd);
                    let mut msg = MSG::default();
                    unsafe {
                        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        let _ = RemoveClipboardFormatListener(hwnd);
                        flush_offer(hwnd);
                        drop_ctx(hwnd);
                        let _ = DestroyWindow(hwnd);
                        if ole {
                            OleUninitialize();
                        }
                    }
                })
                .context("не запустился поток слежения за буфером")?;
            let hwnd = rx.recv().context("поток слежения упал на старте")??;
            Ok(Self {
                hwnd,
                thread: Some(thread),
            })
        }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            let hwnd = HWND(self.hwnd as *mut _);
            let _ = unsafe { PostMessageW(Some(hwnd), WM_STOP, WPARAM(0), LPARAM(0)) };
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            // Программы кладут данные в буфер в несколько шагов (очистить,
            // записать, закрыть), и на каждый шаг Windows шлёт уведомление.
            // Читать сразу — значит иногда застать буфер пустым. Поэтому ждём
            // тишины READ_DELAY_MS и читаем один раз: таймер перезапускается
            // каждым новым уведомлением.
            WM_CLIPBOARDUPDATE => {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Ctx;
                // SAFETY: как в WM_TIMER.
                if let Some(ctx) = unsafe { ptr.as_mut() } {
                    ctx.retries = 0;
                }
                unsafe { SetTimer(Some(hwnd), READ_TIMER, READ_DELAY_MS, None) };
                LRESULT(0)
            }
            WM_TIMER if wp.0 == READ_TIMER => {
                let _ = unsafe { KillTimer(Some(hwnd), READ_TIMER) };
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Ctx;
                // SAFETY: указатель положен в create_window и живёт до drop_ctx;
                // всё в одном потоке, поэтому &mut без гонок.
                if let Some(ctx) = unsafe { ptr.as_mut() } {
                    // Метки, содержимое и владельца читаем несколькими
                    // открытиями буфера. Если между ними буфер сменился (менеджер
                    // паролей положил пароль сразу после обычного текста),
                    // метки могли относиться к одному содержимому, а прочитали
                    // другое. Поэтому сверяем номер версии буфера до и после.
                    let seq = || unsafe { GetClipboardSequenceNumber() };
                    let read = super::read_consistent(seq, || snapshot(ctx, hwnd));
                    let retry = match &read {
                        Some((Snapshot::Busy(why), _)) => Some(*why),
                        None => Some("буфер менялся во время чтения"),
                        _ => None,
                    };
                    if let Some(why) = retry {
                        if ctx.retries < READ_RETRIES {
                            ctx.retries += 1;
                            tracing::debug!(attempt = ctx.retries, "{why}, перечитаю");
                            unsafe { SetTimer(Some(hwnd), READ_TIMER, RETRY_DELAY_MS, None) };
                        } else {
                            tracing::warn!(
                                "буфер не прочитался за {} попыток, пропускаю: {why}",
                                READ_RETRIES + 1
                            );
                            ctx.retries = 0;
                        }
                        return LRESULT(0);
                    }
                    if ctx.retries > 0 {
                        tracing::info!(attempts = ctx.retries + 1, "буфер прочитался не сразу");
                    }
                    ctx.retries = 0;
                    match read {
                        Some((Snapshot::Content(content, owner), seq)) => {
                            let hash = content.hash();
                            let has_owner = unsafe {
                                windows::Win32::System::DataExchange::GetClipboardOwner()
                            }
                            .is_ok_and(|w| !w.0.is_null());
                            match super::flush_verdict(
                                ctx.last_hash == Some(hash),
                                has_owner,
                                ctx.settle_seq == Some(seq),
                            ) {
                                super::Flush::Skip => {
                                    tracing::debug!(
                                        "программа досдала буфер при закрытии, пропускаю"
                                    );
                                    ctx.settle_seq = None;
                                    return LRESULT(0);
                                }
                                super::Flush::Settle => {
                                    ctx.settle_seq = Some(seq);
                                    unsafe { SetTimer(Some(hwnd), READ_TIMER, SETTLE_MS, None) };
                                    return LRESULT(0);
                                }
                                super::Flush::Deliver => ctx.settle_seq = None,
                            }
                            ctx.last_hash = Some(hash);
                            tracing::info!(kind = content_kind(&content), "скопировано");
                            // Картинку — ещё и виртуальным файлом для
                            // Проводника. Решение по форматам буфера — в
                            // `image_offer::offer`, здесь — настройка,
                            // пауза и игнорируемые программы.
                            let png = match &content {
                                Content::Image { png, .. }
                                    if ctx.ole
                                        && super::image_as_file()
                                        && (ctx.opts.accept_owner)(owner.as_deref()) =>
                                {
                                    Some(png.clone())
                                }
                                _ => None,
                            };
                            (ctx.on_change)(content, owner);
                            if let Some(png) = png
                                && let Some(obj) = super::image_offer::offer(hwnd, &png, seq)
                            {
                                ctx.offered = Some(obj);
                            }
                        }
                        Some((Snapshot::Virtual(owner), _)) => start_virtual(ctx, hwnd, owner),
                        Some((Snapshot::Excluded, _)) => {
                            tracing::info!("буфер помечен как приватный, пропускаю");
                        }
                        Some((Snapshot::Ours, _)) => {
                            tracing::debug!("в буфере своя картинка с файлом, пропускаю");
                        }
                        Some((Snapshot::Empty, _)) => {}
                        Some((Snapshot::Busy(_), _)) | None => {}
                    }
                }
                LRESULT(0)
            }
            WM_VIRTUAL_DONE => {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Ctx;
                // SAFETY: как в WM_TIMER.
                if let Some(ctx) = unsafe { ptr.as_mut() } {
                    while let Ok((res, owner, seq, started_ms)) = ctx.virt_rx.try_recv() {
                        let now = unsafe { GetClipboardSequenceNumber() };
                        let done = ctx.virt.finished(seq, now);
                        match res {
                            Ok(got) if done.deliver => {
                                let files: Vec<_> =
                                    got.tops.iter().map(|p| super::local_file_ref(p)).collect();
                                (ctx.on_change)(Content::Files(files), owner);
                            }
                            Ok(got) => {
                                // Пока файлы читались, скопировали другое: оно
                                // уже ушло, и старые файлы его бы перекрыли.
                                // Прочитанное не выбрасываем: в историю на
                                // время начала чтения, без отправки в группу.
                                tracing::info!(
                                    "виртуальные файлы дочитаны после смены буфера: только в историю"
                                );
                                let files: Vec<_> =
                                    got.tops.iter().map(|p| super::local_file_ref(p)).collect();
                                if !(ctx.opts.on_late_virtual)(
                                    Content::Files(files),
                                    owner,
                                    started_ms,
                                ) {
                                    got.discard();
                                }
                            }
                            Err(e) => {
                                tracing::info!("виртуальные файлы из буфера пропущены: {e:#}")
                            }
                        }
                        if done.reread {
                            // Ждавший очереди буфер всё ещё на месте: прочитать
                            // его обычным путём, с проверкой меток и владельца.
                            unsafe { SetTimer(Some(hwnd), READ_TIMER, READ_DELAY_MS, None) };
                        }
                    }
                }
                LRESULT(0)
            }
            WM_STOP => {
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    /// Запомнить хэш текущего содержимого буфера, ничего не отдавая.
    fn remember_current(hwnd: HWND) {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Ctx;
        // SAFETY: как в WM_TIMER: указатель живёт до drop_ctx, поток тот же.
        if let Some(ctx) = unsafe { ptr.as_mut() }
            && let Snapshot::Content(content, _) = snapshot(ctx, hwnd)
        {
            ctx.last_hash = Some(content.hash());
        }
    }

    /// Что лежит в буфере.
    enum Snapshot {
        /// Содержимое и путь exe владельца буфера.
        Content(Content, Option<String>),
        /// Виртуальные файлы (FileGroupDescriptorW без CF_HDROP): их читает
        /// отдельный поток. Путь exe владельца буфера.
        Virtual(Option<String>),
        /// Помечено как приватное (или метку не удалось прочитать).
        Excluded,
        /// Своя подмена: картинка, уже отданная, теперь с виртуальным файлом.
        Ours,
        /// Ничего, что мы умеем брать.
        Empty,
        /// Не прочиталось, хотя что-то есть: буфер занят другой программой.
        /// Причина для журнала; чтение повторится.
        Busy(&'static str),
    }

    /// Вид содержимого для журнала. Само содержимое в журнал не пишется.
    fn content_kind(c: &Content) -> String {
        match c {
            Content::Text(_) => "текст".into(),
            Content::Image { .. } => "картинка".into(),
            Content::Rich { .. } => "форматированный текст".into(),
            Content::Files(f) => format!("файлы ({})", f.len()),
            _ => "другое".into(),
        }
    }

    /// Один проход чтения буфера: метки исключения, содержимое, владелец.
    fn snapshot(ctx: &Ctx, hwnd: HWND) -> Snapshot {
        // Раньше остальных проверок: метки истории в своём объекте выглядят
        // как приватные, а чтение их данных зря дёргало бы свой же объект.
        if raw_available(ctx.formats.image_file) {
            return Snapshot::Ours;
        }
        match ctx.formats.excluded(hwnd) {
            Some(true) => return Snapshot::Excluded,
            Some(false) => {}
            None => return Snapshot::Busy("метка приватности не прочиталась"),
        }
        // Порядок форматов и почему он такой — в `super::pick`.
        let pick = super::pick(
            raw_available,
            crate::virtual_files::descriptor_format(),
            png_format(),
        );
        let content = if pick == super::Pick::Files {
            // Проводник кладёт файлы списком путей (CF_HDROP). Не прочитались —
            // буфер занят: не подменять файлы текстом или картинкой рядом.
            match read_files() {
                Some(files) => Content::Files(files),
                None => return Snapshot::Busy("список файлов не прочитался"),
            }
        } else if pick == super::Pick::Virtual {
            // Outlook и другие источники без файлов на диске.
            return Snapshot::Virtual(owner_exe());
        } else if pick == super::Pick::Image
            && let Some(img) = super::read_image()
        {
            // Картинка вместе с обещанием файла (Firefox, Thunderbird).
            img
        } else if let Some(text) = super::read_text()
            && !text.is_empty()
        {
            // Если в буфере и текст, и картинка (Excel, редакторы),
            // берём текст: он и есть то, что человек копировал.
            // Рядом с текстом бывает HTML и RTF — забираем и их.
            let (html, rtf) = read_rich();
            if html.is_some() || rtf.is_some() {
                Content::Rich { text, html, rtf }
            } else {
                Content::Text(text)
            }
        } else if let Some(img) = super::read_image() {
            img
        } else {
            return Snapshot::Empty;
        };
        Snapshot::Content(content, owner_exe())
    }

    fn raw_available(format: u32) -> bool {
        format != 0 && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
    }

    /// Номер формата `PNG` (так кладут картинки браузеры и редакторы).
    fn png_format() -> u32 {
        unsafe { RegisterClipboardFormatW(w!("PNG")) }
    }

    /// Начать чтение виртуальных файлов в отдельном потоке. Результат придёт
    /// сообщением WM_VIRTUAL_DONE в поток слежения, и колбэк вызовется там.
    fn start_virtual(ctx: &mut Ctx, hwnd: HWND, owner: Option<String>) {
        let seq = unsafe { GetClipboardSequenceNumber() };
        if !ctx.virt.wants(seq) {
            tracing::debug!("виртуальные файлы этого буфера уже забраны");
            return;
        }
        if !(ctx.opts.accept_owner)(owner.as_deref()) {
            return;
        }
        let limit = ctx.opts.limit_mb.load(std::sync::atomic::Ordering::Relaxed);
        let max_bytes = crate::virtual_files::limit_bytes(limit);
        let (tx, hwnd_raw) = (ctx.virt_tx.clone(), hwnd.0 as isize);
        let started_ms = crate::history::now_ms();
        let started = crate::virtual_files::spawn_read(
            &ctx.virt_busy,
            ctx.opts.virtual_dir.clone(),
            max_bytes,
            seq,
            move |res| {
                if tx.send((res, owner, seq, started_ms)).is_ok() {
                    let hwnd = HWND(hwnd_raw as *mut _);
                    let _ =
                        unsafe { PostMessageW(Some(hwnd), WM_VIRTUAL_DONE, WPARAM(0), LPARAM(0)) };
                }
            },
        );
        if started {
            ctx.virt.started(seq);
        } else {
            // Прочитаем, когда закончится прошлое (если буфер к тому времени
            // не сменится): см. WM_VIRTUAL_DONE.
            tracing::debug!("виртуальные файлы ждут: прошлое чтение ещё не закончилось");
            ctx.virt.busy(seq);
        }
    }

    fn create_window(ctx: Box<Ctx>) -> Result<HWND> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = w!("ClipwireClipboardWatcher");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                w!("Clipwire clipboard"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance.into()),
                None,
            )?;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(ctx) as isize);
            Ok(hwnd)
        }
    }

    /// Перед выходом: если в буфере всё ещё своя картинка с файлом, оставить
    /// в нём картинку без файла и отдать данные системе (`OleFlushClipboard`).
    /// Без этого буфер опустеет, когда поток с объектом закончится. Почему
    /// без файла — в `image_offer::without_file`.
    unsafe fn flush_offer(hwnd: HWND) {
        use windows::Win32::System::Ole::{OleFlushClipboard, OleSetClipboard};
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Ctx;
        // SAFETY: как в wndproc; цикл сообщений уже закончился.
        let Some(ctx) = (unsafe { ptr.as_mut() }) else {
            return;
        };
        // `OleIsCurrentClipboard` в windows-rs отдаёт Result и путает S_OK
        // с S_FALSE, поэтому смотрим на метку: она бывает только у своего
        // объекта.
        let Some(obj) = ctx.offered.take() else {
            return;
        };
        if !raw_available(ctx.formats.image_file) {
            return;
        }
        // Не вышло собрать картинку без файла — сбросить как есть: вставка в
        // Проводник после выхода не сработает, зато картинка не пропадёт.
        if let Some(plain) = super::image_offer::without_file(&obj)
            && let Err(e) = unsafe { OleSetClipboard(&plain) }
        {
            tracing::info!("картинка без файла не положилась в буфер: {e}");
        }
        match unsafe { OleFlushClipboard() } {
            Ok(()) => tracing::debug!("картинка оставлена в буфере"),
            Err(e) => tracing::warn!("картинка не сбросилась в буфер: {e}"),
        }
    }

    unsafe fn drop_ctx(hwnd: HWND) {
        let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut Ctx;
        if !ptr.is_null() {
            drop(unsafe { Box::from_raw(ptr) });
        }
    }

    /// Сколько раз пытаться открыть буфер, пока его держит другая программа
    /// (clipboard-win ждёт между попытками).
    const OPEN_ATTEMPTS: usize = 10;

    fn formats() -> (Option<u32>, Option<u32>) {
        use clipboard_win::raw::register_format;
        (
            register_format("HTML Format").map(|f| f.get()),
            register_format("Rich Text Format").map(|f| f.get()),
        )
    }

    /// HTML-фрагмент и RTF из буфера, если они там есть. Пустые — как нет.
    fn read_rich() -> (Option<String>, Option<Vec<u8>>) {
        use clipboard_win::raw;
        let (html_f, rtf_f) = formats();
        let Ok(_clip) = clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS) else {
            tracing::debug!("буфер занят, форматирование не прочиталось");
            return (None, None);
        };
        let html = html_f.filter(|&f| raw::is_format_avail(f)).and_then(|f| {
            let mut out = Vec::new();
            raw::get_html(f, &mut out).ok()?;
            let s = String::from_utf8(out).ok()?;
            (!s.trim().is_empty()).then_some(s)
        });
        let rtf = rtf_f.filter(|&f| raw::is_format_avail(f)).and_then(|f| {
            let mut out = Vec::new();
            raw::get_vec(f, &mut out).ok()?;
            // RTF в буфере обычно с завершающим нулём.
            while out.last() == Some(&0) {
                out.pop();
            }
            (!out.is_empty()).then_some(out)
        });
        (html, rtf)
    }

    /// Файлы из буфера (CF_HDROP): имена, размеры, у картинок — размеры в пикселях.
    pub(super) fn read_files() -> Option<Vec<clipwire_core::FileRef>> {
        use clipboard_win::raw;
        const CF_HDROP: u32 = 15;
        if !raw::is_format_avail(CF_HDROP) {
            return None;
        }
        let paths = {
            let _clip = clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS).ok()?;
            let mut out = Vec::new();
            raw::get_file_list_path(&mut out).ok()?;
            out
        };
        let files: Vec<_> = paths.iter().map(|p| super::local_file_ref(p)).collect();
        (!files.is_empty()).then_some(files)
    }

    /// Положить файлы в буфер так же, как Проводник: их можно вставить в папку,
    /// в мессенджер или в письмо. Пропавшие файлы — ошибка с их именами.
    pub fn write_files(files: &[clipwire_core::FileRef]) -> Result<()> {
        use clipboard_win::options::DoClear;
        let missing: Vec<&str> = files
            .iter()
            .filter(|f| !std::path::Path::new(&f.path).exists())
            .map(|f| f.name.as_str())
            .collect();
        anyhow::ensure!(
            missing.is_empty(),
            trf(
                "файлов уже нет на месте: {files}",
                &[("files", &missing.join(", "))]
            )
        );
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        let _clip = clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS)
            .map_err(|e| anyhow!(trf("буфер не открылся: {e}", &[("e", &e)])))?;
        clipboard_win::raw::set_file_list_with(&paths, DoClear)
            .map_err(|e| anyhow!(trf("файлы не записались в буфер: {e}", &[("e", &e)])))?;
        Ok(())
    }

    /// Положить текст вместе с HTML и RTF одним заходом: вставляющая программа
    /// сама выберет самый богатый понятный ей формат.
    pub fn write_rich(text: &str, html: Option<&str>, rtf: Option<&[u8]>) -> Result<()> {
        use clipboard_win::options::{DoClear, NoClear};
        use clipboard_win::raw;
        let err = |what: &str, e: clipboard_win::ErrorCode| {
            anyhow!(trf("буфер: {what}: {e}", &[("what", &what), ("e", &e)]))
        };
        let (html_f, rtf_f) = formats();
        let _clip = clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS)
            .map_err(|e| err(tr("не открылся"), e))?;
        raw::set_string_with(text, DoClear).map_err(|e| err(tr("текст"), e))?;
        if let (Some(f), Some(h)) = (html_f, html) {
            raw::set_html_with(f, h, NoClear).map_err(|e| err("HTML", e))?;
        }
        if let (Some(f), Some(r)) = (rtf_f, rtf) {
            let mut bytes = r.to_vec();
            bytes.push(0);
            raw::set_without_clear(f, &bytes).map_err(|e| err("RTF", e))?;
        }
        Ok(())
    }

    /// Форматы, которыми менеджеры паролей и другие программы просят не
    /// отслеживать и не синхронизировать содержимое буфера.
    /// <https://learn.microsoft.com/windows/win32/dataxchg/clipboard-formats#cloud-clipboard-and-clipboard-history-formats>
    struct ExclusionFormats {
        exclude_monitor: u32,
        viewer_ignore: u32,
        can_history: u32,
        can_cloud: u32,
        /// Метка своего объекта «картинка с файлом» (`image_offer`).
        image_file: u32,
    }

    impl ExclusionFormats {
        fn register() -> Self {
            let reg = |name: &str| unsafe { RegisterClipboardFormatW(&HSTRING::from(name)) };
            Self {
                exclude_monitor: reg("ExcludeClipboardContentFromMonitorProcessing"),
                viewer_ignore: reg("Clipboard Viewer Ignore"),
                can_history: reg("CanIncludeInClipboardHistory"),
                can_cloud: reg("CanUploadToCloudClipboard"),
                image_file: super::image_offer::marker_format(),
            }
        }

        /// `Some(true)` — приватное, `None` — буфер занят и метку не
        /// прочитать: перечитать позже.
        fn excluded(&self, hwnd: HWND) -> Option<bool> {
            let available = |f: u32| f != 0 && unsafe { IsClipboardFormatAvailable(f) }.is_ok();
            if available(self.exclude_monitor) || available(self.viewer_ignore) {
                return Some(true);
            }
            // Эти два формата — DWORD: 0 означает «нельзя». Метка есть, но
            // данных нет — считаем содержимое приватным: лучше не отправить,
            // чем отправить пароль.
            for f in [self.can_history, self.can_cloud] {
                if available(f) && read_dword(hwnd, f)?.is_none_or(|v| v == 0) {
                    return Some(true);
                }
            }
            Some(false)
        }
    }

    /// Полный путь exe программы, которая положила данные в буфер (владелец
    /// буфера). Не все назначают владельца: скриншот окна по Alt+PrintScreen
    /// кладёт в буфер сама система. Тогда берётся программа активного окна —
    /// для Alt+PrintScreen это как раз снятое окно.
    fn owner_exe() -> Option<String> {
        use windows::Win32::System::DataExchange::GetClipboardOwner;
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        unsafe {
            GetClipboardOwner()
                .ok()
                .and_then(|w| window_exe(w))
                .or_else(|| window_exe(GetForegroundWindow()))
        }
    }

    /// Полный путь exe процесса, которому принадлежит окно.
    pub(crate) unsafe fn window_exe(hwnd: HWND) -> Option<String> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        };
        use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
        use windows::core::PWSTR;
        if hwnd.0.is_null() {
            return None;
        }
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return None;
            }
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let res = QueryFullProcessImageNameW(
                h,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            );
            let _ = CloseHandle(h);
            res.ok()?;
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        }
    }

    /// `None` — буфер не открылся, `Some(None)` — данных нет.
    fn read_dword(hwnd: HWND, format: u32) -> Option<Option<u32>> {
        unsafe {
            // Буфер может быть занят другой программой — несколько коротких попыток.
            let opened = (0..5).any(|_| {
                let ok = OpenClipboard(Some(hwnd)).is_ok();
                if !ok {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                ok
            });
            if !opened {
                return None;
            }
            let res = (|| {
                let h: HANDLE = GetClipboardData(format).ok()?;
                let hg = HGLOBAL(h.0);
                if GlobalSize(hg) < 4 {
                    return None;
                }
                let p = GlobalLock(hg) as *const u32;
                if p.is_null() {
                    return None;
                }
                let v = p.read_unaligned();
                let _ = GlobalUnlock(hg);
                Some(v)
            })();
            let _ = CloseClipboard();
            Some(res)
        }
    }
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Backend, Watcher, backend};

/// Известна ли программа, из которой скопировано: от этого зависят значок
/// источника и список «не синхронизировать из программ». На Wayland буфер
/// приходит без владельца (на GNOME — через мост XWayland от имени оболочки).
pub fn knows_source_app() -> bool {
    #[cfg(target_os = "linux")]
    {
        backend() == Some(Backend::X11) && std::env::var_os("WAYLAND_DISPLAY").is_none()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn explorer_flush_is_skipped_and_real_recopy_waits() {
        use super::{Flush, flush_verdict};
        assert_eq!(
            flush_verdict(false, true, false),
            Flush::Deliver,
            "новое — сразу"
        );
        assert_eq!(
            flush_verdict(false, false, false),
            Flush::Deliver,
            "новое без владельца — тоже"
        );
        assert_eq!(
            flush_verdict(true, true, false),
            Flush::Settle,
            "то же с владельцем — выждать"
        );
        assert_eq!(
            flush_verdict(true, false, false),
            Flush::Skip,
            "то же без владельца — досдача"
        );
        assert_eq!(
            flush_verdict(true, false, true),
            Flush::Skip,
            "и после паузы"
        );
        assert_eq!(
            flush_verdict(true, true, true),
            Flush::Deliver,
            "выждало — настоящий повтор"
        );
    }

    use super::*;
    use std::cell::Cell;

    #[test]
    fn consistent_read_retries_while_clipboard_changes() {
        // Буфер не менялся — первое чтение.
        let reads = Cell::new(0);
        let got = read_consistent(
            || 7,
            || {
                reads.set(reads.get() + 1);
                "a"
            },
        );
        assert_eq!((got, reads.get()), (Some(("a", 7)), 1));

        // Сменился во время первого чтения — второе чтение берётся.
        let n = Cell::new(0u32);
        let seq = || {
            n.set(n.get() + 1);
            // 1 (до) и 2 (после) — не совпали; 3 и 3 — совпали.
            if n.get() <= 2 { n.get() } else { 3 }
        };
        let reads = Cell::new(0);
        let got = read_consistent(seq, || {
            reads.set(reads.get() + 1);
            reads.get()
        });
        assert_eq!(got, Some((2, 3)));

        // Меняется всё время — после трёх попыток пропускаем.
        let n = Cell::new(0u32);
        let reads = Cell::new(0);
        let got = read_consistent(
            || {
                n.set(n.get() + 1);
                n.get()
            },
            || reads.set(reads.get() + 1),
        );
        assert_eq!((got, reads.get()), (None, 3));
    }

    /// Номера форматов для проверки порядка: как в Windows, кроме
    /// зарегистрированных — у них номера условные.
    const HDROP: u32 = 15;
    const TEXT: u32 = 13;
    const DIB: u32 = 8;
    const DIBV5: u32 = 17;
    const DESC: u32 = 0xC0A0;
    const CONTENTS: u32 = 0xC0A1;
    const HTML: u32 = 0xC0A2;
    const PNG: u32 = 0xC0A3;

    fn pick_of(formats: &[u32]) -> Pick {
        pick(|f| formats.contains(&f), DESC, PNG)
    }

    #[test]
    fn image_with_file_promise_stays_image() {
        // Firefox «Копировать изображение»: картинка, HTML и обещание файла.
        assert_eq!(pick_of(&[DESC, CONTENTS, DIBV5, HTML]), Pick::Image);
        assert_eq!(pick_of(&[DESC, CONTENTS, DIB]), Pick::Image);
        assert_eq!(pick_of(&[DESC, CONTENTS, PNG, TEXT]), Pick::Image);
        // Вложение и письмо Outlook: описание, содержимое, рядом текст.
        assert_eq!(pick_of(&[DESC, CONTENTS]), Pick::Virtual);
        assert_eq!(pick_of(&[DESC, CONTENTS, TEXT]), Pick::Virtual);
        // Проводник кладёт и пути, и описание: берём пути.
        assert_eq!(pick_of(&[HDROP, DESC, CONTENTS, DIB]), Pick::Files);
        // Без описания — обычные правила текста и картинки.
        assert_eq!(pick_of(&[TEXT, DIB, HTML]), Pick::Other);
        assert_eq!(pick_of(&[DIB]), Pick::Other);
        // Формат не зарегистрировался (0) — описания будто нет.
        assert_eq!(pick(|_| true, 0, 0), Pick::Files);
        assert_eq!(pick(|f| f != HDROP, 0, 0), Pick::Other);
    }

    #[test]
    fn late_virtual_result_does_not_override_newer_copy() {
        let mut q = VirtualQueue::default();
        assert!(q.wants(10));
        q.started(10);
        assert!(!q.wants(10));
        // Буфер не менялся — файлы отдаём.
        let d = q.finished(10, 10);
        assert_eq!(
            d,
            VirtualDone {
                deliver: true,
                reread: false
            }
        );

        // Пока читались файлы, скопировали текст (11): файлы не отдаём,
        // перечитывать нечего.
        q.started(20);
        assert_eq!(
            q.finished(20, 21),
            VirtualDone {
                deliver: false,
                reread: false
            }
        );
    }

    #[test]
    fn virtual_copy_during_read_is_read_afterwards() {
        let mut q = VirtualQueue::default();
        q.started(1);
        // Второе вложение скопировано, пока читалось первое.
        assert!(q.wants(2));
        q.busy(2);
        let d = q.finished(1, 2);
        assert!(!d.deliver);
        assert!(d.reread, "ждавший буфер должен перечитаться");
        // Перечитали и начали.
        assert!(q.wants(2));
        q.started(2);
        assert!(!q.finished(2, 2).reread);

        // Ждавший буфер сменился ещё раз (текст) — не перечитываем: текст
        // ушёл своим путём.
        q.started(5);
        q.busy(6);
        assert_eq!(
            q.finished(5, 7),
            VirtualDone {
                deliver: false,
                reread: false
            }
        );
    }
}
