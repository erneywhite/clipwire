//! Файлы и картинки заметок на этом устройстве.
//!
//! Файл заметки (`clipwire_core::note::NoteFile`) лежит в хранилище группы
//! под `blob`, здесь — копией в `notes/files/<blob>/<имя>`. Папка своя, а не
//! кэш истории: заметки переживают выход из группы, а тот кэш при выходе
//! удаляется. Вложенный файл сначала копируется: оригинал могут поправить или
//! удалить раньше, чем он уйдёт в группу. Когда файл в хранилище, копия,
//! которая совпадает с оригиналом, удаляется, и файл читается с места. Нет
//! больше и оригинала — скачивается. Без группы копия остаётся.
//!
//! Что нужно серверу, решает движок (`sync/note_engine.rs`: список файлов
//! заметки), а возит файлы [`run`]. Правило у него одно на все случаи: файл
//! есть здесь, а в хранилище, насколько известно, его нет — залить под тем же
//! `blob`. Так же файлы переезжают в новую группу при смене ключа и в новое
//! хранилище. Повторная заливка целого файла ничего не передаёт.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use clipwire_core::note::NoteFile;
use clipwire_core::{BlobId, FileRef, NoteId};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::blobs::{Blobs, SERVER_PLACE, cache_path, file_stamp};
use crate::i18n::tr;
use crate::notes::Notes;
use crate::pin_files::Bytes;

const FILES_DIR: &str = "files";
const STATE_FILE: &str = "files.bin";

/// Сколько хранить файл, который выпал из всех заметок: строку могут вернуть
/// отменой или слиянием правок.
const DROPPED_KEEP_MS: i64 = 7 * 24 * 3600 * 1000;
/// Картинки не больше этого скачиваются сами, чтобы были видны в заметке.
// shortcut: свой предел, а не «Автоматически загружать файлы до»: та настройка
// про отправку. Связать их, если кому-то станет мало.
const AUTO_IMAGE: u64 = crate::image::MAX_IMAGE_FILE;
/// Пауза перед заливкой файла, который вложило другое устройство: от и до.
/// Обычно его уже залили, а после смены ключа не лезут все разом.
const OTHERS_DELAY: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(60));
/// Первая пауза короткая: картинка приходит в заметке раньше, чем автор
/// успевает её залить.
const RETRY: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(600));

/// Откуда вложен файл.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Source {
    /// Пусто — картинка из буфера, оригинала нет.
    path: String,
    size: u64,
    modified_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    group: [u8; 32],
    /// Заметки, для которых сервер, возможно, держит файлы: пустой список
    /// нужно отправить только им.
    held: BTreeSet<NoteId>,
    /// Где файл лежит в хранилище группы: сервер ([`SERVER_PLACE`]) или
    /// внешнее хранилище (`Blobs::note_place`).
    sent: BTreeMap<BlobId, String>,
    /// Файлы, вложенные здесь.
    sources: BTreeMap<BlobId, Source>,
    /// Файлы, выпавшие из заметок, и когда.
    dropped: BTreeMap<BlobId, i64>,
}

/// Что видно в интерфейсе о файле.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileStatus {
    /// Где файл на этом устройстве.
    pub path: Option<PathBuf>,
    pub sent: bool,
    /// Почему не заливается; повтор — [`NoteFiles::retry`].
    pub error: Option<String>,
}

pub struct NoteFiles {
    dir: PathBuf,
    state_file: PathBuf,
    st: Mutex<State>,
    failed: Mutex<HashMap<BlobId, String>>,
    /// Вложенные с запуска: пока заметка не сохранена, в ней файла ещё нет.
    fresh: Mutex<HashMap<BlobId, NoteFile>>,
    /// Умеет ли сервер хранить файлы заметок; `None` — связи ещё не было.
    supported: Mutex<Option<bool>>,
    /// Списки файлов заметок, которые сервер подтвердил в этой сессии. На диск
    /// не пишутся: в начале каждой сессии списки сверяются заново, и сервер
    /// отвечает, каких файлов у него нет. Иначе файл, который выпал и вернулся,
    /// пока устройство было без связи, считался бы залитым и после чистки.
    listed: Mutex<HashMap<NoteId, Vec<BlobId>>>,
    /// Списки, которые сервер не принял, и почему. Повтор — [`Notes::retry_file`],
    /// новый список или новая сессия.
    refused: Mutex<HashMap<NoteId, (Vec<BlobId>, String)>>,
    /// Заметки в этой сессии сверены с сервером: до того файл, который вернули
    /// другие, выглядит здесь выпавшим.
    settled: AtomicBool,
    /// Растёт, когда [`run`] стоит проверить дела заново.
    changed: watch::Sender<u64>,
}

fn file_ref(f: &NoteFile) -> FileRef {
    FileRef {
        name: f.name.clone(),
        path: String::new(),
        size: f.size,
        is_dir: f.is_dir,
        width: f.width,
        height: f.height,
        modified_ms: 0,
        blob: Some(f.blob),
        blob_size: f.blob_size,
        p2p: false,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl NoteFiles {
    pub(crate) fn open(notes_dir: &Path) -> Self {
        let state_file = notes_dir.join(STATE_FILE);
        let st = crate::notes::read_file::<State>(&state_file).unwrap_or_else(|e| {
            tracing::warn!("{STATE_FILE} заметок не прочитался: {e:#}");
            None
        });
        Self {
            dir: notes_dir.join(FILES_DIR),
            state_file,
            st: Mutex::new(st.unwrap_or_default()),
            failed: Mutex::new(HashMap::new()),
            fresh: Mutex::new(HashMap::new()),
            supported: Mutex::new(None),
            listed: Mutex::new(HashMap::new()),
            refused: Mutex::new(HashMap::new()),
            settled: AtomicBool::new(false),
            changed: watch::Sender::new(0),
        }
    }

    fn edit<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        let r = f(&mut st);
        if let Err(e) = crate::notes::write_file(&self.state_file, &*st) {
            tracing::warn!("{STATE_FILE} заметок не сохранился: {e:#}");
        }
        r
    }

    fn read<R>(&self, f: impl FnOnce(&State) -> R) -> R {
        f(&self.st.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn wake(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Начало сессии с группой `group`.
    pub(crate) fn session(&self, group: [u8; 32], supported: bool) {
        *lock(&self.supported) = Some(supported);
        self.set_settled(false);
        lock(&self.failed).clear();
        lock(&self.refused).clear();
        lock(&self.listed).clear();
        if self.read(|s| s.group != group) {
            self.edit(|s| {
                s.group = group;
                s.held.clear();
                s.sent.clear();
            });
        }
    }

    /// База сервера новая или откатилась: файлов там может не быть.
    pub(crate) fn server_restarted(&self) {
        lock(&self.listed).clear();
        self.edit(|s| {
            s.held.clear();
            s.sent.retain(|_, p| p != SERVER_PLACE);
        });
    }

    /// Пришли ли все заметки группы.
    pub(crate) fn set_settled(&self, yes: bool) {
        self.settled.store(yes, Ordering::SeqCst);
        self.wake();
    }

    /// Поддерживает ли сервер файлы заметок. `None` — неизвестно.
    pub fn supported(&self) -> Option<bool> {
        *self.supported.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Подтвердил ли сервер этот список. Отказанный второй раз не шлётся.
    pub(crate) fn is_listed(&self, id: &NoteId, blobs: &[BlobId]) -> bool {
        match lock(&self.listed).get(id) {
            Some(l) => l == blobs,
            None => blobs.is_empty() && !self.read(|s| s.held.contains(id)),
        }
    }

    pub(crate) fn is_refused(&self, id: &NoteId, blobs: &[BlobId]) -> bool {
        lock(&self.refused).get(id).is_some_and(|(l, _)| l == blobs)
    }

    /// Непустые списки этих заметок уходят на сервер: ответ может и не дойти.
    pub(crate) fn listing(&self, ids: &[NoteId]) {
        if ids.iter().any(|id| !self.read(|s| s.held.contains(id))) {
            self.edit(|s| s.held.extend(ids));
        }
    }

    /// Сервер принял список, а файлов `missing` у него нет.
    pub(crate) fn set_listed(&self, id: NoteId, blobs: Vec<BlobId>, missing: &[BlobId]) {
        let lost = |s: &State, b: &BlobId| s.sent.get(b).is_some_and(|p| p == SERVER_PLACE);
        let empty = blobs.is_empty();
        if self.read(|s| (empty && s.held.contains(&id)) || missing.iter().any(|b| lost(s, b))) {
            self.edit(|s| {
                if empty {
                    s.held.remove(&id);
                }
                for b in missing {
                    if lost(s, b) {
                        s.sent.remove(b);
                    }
                }
            });
        }
        lock(&self.refused).remove(&id);
        lock(&self.listed).insert(id, blobs);
        self.wake();
    }

    pub(crate) fn set_refused(&self, id: NoteId, blobs: Vec<BlobId>, why: String) {
        lock(&self.refused).insert(id, (blobs, why));
    }

    /// Версия заметки на сервере поменялась: список к ней мог прислать и
    /// другой. `returned` — файлы, которых в прошлой версии не было: из
    /// внешнего хранилища их могли уже убрать.
    pub(crate) fn base_changed(&self, id: &NoteId, deleted: bool, returned: &[NoteFile]) {
        lock(&self.listed).remove(id);
        // Со снятой заметки сервер снимает и список.
        if deleted && self.read(|s| s.held.contains(id)) {
            self.edit(|s| s.held.remove(id));
        }
        // Без своей копии перезалить нечего, а место ещё пригодится при чистке.
        let again: Vec<BlobId> = (returned.iter())
            .filter(|f| {
                self.read(|s| s.sent.get(&f.blob).is_some_and(|p| p != SERVER_PLACE))
                    && self.local(f).is_some()
            })
            .map(|f| f.blob)
            .collect();
        if !again.is_empty() {
            self.edit(|s| s.sent.retain(|b, _| !again.contains(b)));
        }
        self.wake();
    }

    /// Заметка поменялась: `old` и `new` — её файлы до и после.
    pub(crate) fn note_changed(&self, old: &[BlobId], new: &[BlobId]) {
        if old == new {
            return;
        }
        let now = crate::history::now_ms();
        self.edit(|s| {
            for b in old.iter().filter(|b| !new.contains(b)) {
                s.dropped.entry(*b).or_insert(now);
            }
            for b in new {
                s.dropped.remove(b);
            }
        });
        self.wake();
    }

    fn copy_path(&self, f: &NoteFile) -> PathBuf {
        cache_path(&self.dir, f.blob, &f.name)
    }

    /// Оригинал, если он на месте и не менялся. Папку так не проверить (время
    /// правки файлов внутри не видно), у неё всегда своя копия.
    fn source(&self, f: &NoteFile) -> Option<PathBuf> {
        if f.is_dir {
            return None;
        }
        let s = self.read(|s| s.sources.get(&f.blob).cloned())?;
        let p = PathBuf::from(&s.path);
        let fits = !s.path.is_empty()
            && file_stamp(&p).is_ok_and(|stamp| stamp == (s.size, s.modified_ms));
        fits.then_some(p)
    }

    fn copy(&self, f: &NoteFile) -> Option<PathBuf> {
        let p = self.copy_path(f);
        let m = std::fs::metadata(&p).ok()?;
        let fits = if f.is_dir {
            m.is_dir()
        } else {
            m.is_file() && m.len() == f.size
        };
        fits.then_some(p)
    }

    /// Вложен ли файл на этом устройстве.
    pub fn is_own(&self, blob: BlobId) -> bool {
        self.read(|s| s.sources.contains_key(&blob))
    }

    /// Где файл на этом устройстве.
    pub fn local(&self, f: &NoteFile) -> Option<PathBuf> {
        self.copy(f).or_else(|| self.source(f))
    }

    pub fn status(&self, f: &NoteFile) -> FileStatus {
        FileStatus {
            path: self.local(f),
            sent: self.read(|s| s.sent.contains_key(&f.blob)),
            error: lock(&self.failed).get(&f.blob).cloned().or_else(|| {
                (lock(&self.refused).values())
                    .find(|(l, _)| l.contains(&f.blob))
                    .map(|(_, why)| why.clone())
            }),
        }
    }

    pub(crate) fn retry(&self, blob: BlobId) {
        lock(&self.failed).remove(&blob);
        lock(&self.refused).retain(|_, (l, _)| !l.contains(&blob));
        self.wake();
    }

    /// Скопировать файл или папку для заметки. `known` — `blob`, под которым
    /// файл уже ушёл в группу из истории: второй раз его не заливать. До
    /// появления в заметке файл считается выпавшим и со временем удалится.
    /// Блокирующая.
    pub fn attach(&self, path: &Path, known: Option<BlobId>) -> Result<NoteFile> {
        let name = path
            .file_name()
            .context(tr("у файла нет имени"))?
            .to_string_lossy()
            .into_owned();
        if std::fs::metadata(path)
            .context(tr("файл недоступен"))?
            .is_dir()
        {
            let blob = BlobId::random()?;
            let dest = cache_path(&self.dir, blob, &name);
            let (size, blob_size) = copy_dir(path, &dest).inspect_err(|_| self.discard(blob))?;
            let f = NoteFile {
                name,
                size,
                is_dir: true,
                width: 0,
                height: 0,
                blob,
                blob_size,
            };
            return Ok(self.attached(f, "", 0));
        }
        let (size, modified_ms) = file_stamp(path)?;
        let blob = known.map_or_else(BlobId::random, Ok)?;
        let dest = cache_path(&self.dir, blob, &name);
        if !dest.is_file() {
            let copied = copy_file(path, &dest).and_then(|()| {
                ensure!(
                    file_stamp(path)? == (size, modified_ms)
                        && std::fs::metadata(&dest)?.len() == size,
                    tr("файл изменился, пока копировался")
                );
                Ok(())
            });
            copied.inspect_err(|_| self.discard(blob))?;
        }
        let (width, height) = crate::image::file_dimensions(&dest)
            .filter(|_| size <= AUTO_IMAGE)
            .unwrap_or_default();
        let f = NoteFile {
            name,
            size,
            is_dir: false,
            width,
            height,
            blob,
            blob_size: size,
        };
        // Файл вырезали из заметки: оригинал лежит здесь же и через неделю
        // удалится, вместо копии он не годится.
        if self.is_inside(path) {
            return Ok(self.attached(f, "", 0));
        }
        Ok(self.attached(f, &path.to_string_lossy(), modified_ms))
    }

    fn is_inside(&self, path: &Path) -> bool {
        // Путь из буфера мог прийти в другом виде: регистр, короткие имена.
        match (path.canonicalize(), self.dir.canonicalize()) {
            (Ok(p), Ok(d)) => p.starts_with(d),
            _ => false,
        }
    }

    /// Картинка из буфера. Блокирующая.
    pub fn attach_png(&self, png: &[u8], name: &str) -> Result<NoteFile> {
        let blob = BlobId::random()?;
        let dest = cache_path(&self.dir, blob, name);
        std::fs::create_dir_all(dest.parent().context("нет папки")?)?;
        std::fs::write(&dest, png).inspect_err(|_| self.discard(blob))?;
        let (width, height) = crate::image::file_dimensions(&dest)
            .context(tr("картинка не читается"))
            .inspect_err(|_| self.discard(blob))?;
        let f = NoteFile {
            name: name.to_string(),
            size: png.len() as u64,
            is_dir: false,
            width,
            height,
            blob,
            blob_size: png.len() as u64,
        };
        Ok(self.attached(f, "", 0))
    }

    fn attached(&self, f: NoteFile, path: &str, modified_ms: u64) -> NoteFile {
        self.edit(|s| {
            let src = Source {
                path: path.to_string(),
                size: f.size,
                modified_ms,
            };
            s.sources.insert(f.blob, src);
            s.dropped.insert(f.blob, crate::history::now_ms());
        });
        let mut fresh = self.fresh.lock().unwrap_or_else(|e| e.into_inner());
        fresh.insert(f.blob, f.clone());
        f
    }

    pub(crate) fn fresh(&self, blob: BlobId) -> Option<NoteFile> {
        let fresh = self.fresh.lock().unwrap_or_else(|e| e.into_inner());
        fresh.get(&blob).cloned()
    }

    fn discard(&self, blob: BlobId) {
        let _ = std::fs::remove_dir_all(self.dir.join(blob.hex()));
    }

    /// Файл в хранилище группы: копия, которая повторяет оригинал, не нужна.
    fn mark_sent(&self, f: &NoteFile, place: String) {
        self.edit(|s| s.sent.insert(f.blob, place));
        if self.source(f).is_some() && self.copy(f).is_some() {
            self.discard(f.blob);
        }
    }

    /// Хранилища группы больше не будет (выход): вернуть копии файлов,
    /// которые читались с места. Блокирующая.
    pub fn keep_copies(&self, used: &[NoteFile]) {
        for f in used {
            if self.copy(f).is_none()
                && let Some(p) = self.source(f)
                && let Err(e) = copy_file(&p, &self.copy_path(f))
            {
                tracing::warn!("копия файла заметки не сделалась: {e:#}");
            }
        }
    }

    /// Удалить то, что давно выпало из заметок (`used` — что в них есть).
    /// Возвращает файлы, которые надо убрать и из внешнего хранилища: сервер
    /// свои чистит сам.
    pub(crate) fn sweep(&self, used: &BTreeMap<BlobId, Used>, now: i64) -> Vec<(BlobId, String)> {
        let old: Vec<BlobId> = self.read(|s| {
            (s.dropped.iter())
                .filter(|(_, t)| **t < now - DROPPED_KEEP_MS)
                .map(|(b, _)| *b)
                .collect()
        });
        if old.is_empty() {
            return Vec::new();
        }
        let gone: Vec<BlobId> = (old.iter().copied())
            .filter(|b| !used.contains_key(b))
            .collect();
        for b in &gone {
            self.discard(*b);
        }
        self.edit(|s| {
            s.dropped.retain(|b, _| !old.contains(b));
            gone.iter()
                .filter_map(|b| {
                    s.sources.remove(b);
                    Some((*b, s.sent.remove(b)?))
                })
                .filter(|(_, p)| p != SERVER_PLACE)
                .collect()
        })
    }
}

/// Копия папки через архив, как при передаче. Возвращает размер содержимого и
/// архива. Блокирующая.
pub fn copy_dir(from: &Path, dest: &Path) -> Result<(u64, u64)> {
    let scan = crate::folder::scan_dir(from).map_err(|e| anyhow::anyhow!("{e}"))?;
    let tar = crate::folder::with_suffix(dest, ".tar");
    std::fs::create_dir_all(dest.parent().context("нет папки")?)?;
    let res = crate::folder::build_archive(&scan.entries, &tar)
        .and_then(|size| crate::folder::unpack_archive(&tar, dest).map(|()| size));
    let _ = std::fs::remove_file(&tar);
    Ok((scan.bytes, res?))
}

/// Временное имя рядом с `dest`. Само имя `dest` в него не входит: длинное
/// русское вместе с добавкой не влезло бы в 255 байт.
fn temp_near(dest: &Path) -> PathBuf {
    dest.with_file_name(format!(".{}.tmp", uuid::Uuid::now_v7()))
}

/// Копия через временный файл: недописанная не выглядит готовой. Блокирующая.
pub fn copy_file(from: &Path, dest: &Path) -> Result<()> {
    // Имя случайное: рядом с выбранным в «Сохранить как…» лежит чужое.
    let tmp = temp_near(dest);
    std::fs::create_dir_all(dest.parent().context("нет папки")?)?;
    let res = std::fs::copy(from, &tmp).and_then(|_| std::fs::rename(&tmp, dest));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.with_context(|| tr("файл не скопировался").to_string())
}

/// Сохранить копию папки в `dest` как есть, без правил «не отправлять».
/// `foreign` — папку вложили не здесь: содержимое помечается пришедшим из
/// интернета. Блокирующая.
pub fn save_dir(from: &Path, dest: &Path, foreign: bool) -> Result<()> {
    // Системное окно на замену папки соглашается не везде, а стирать чужую
    // вместе с содержимым нельзя.
    ensure!(
        !dest.is_dir(),
        tr("такая папка уже есть, выберите другое имя")
    );
    let tmp = temp_near(dest);
    let res = copy_tree(from, &tmp, foreign).and_then(|()| {
        if dest.is_file() {
            std::fs::remove_file(dest)?;
        }
        std::fs::rename(&tmp, dest)
    });
    if res.is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    res.with_context(|| tr("папка не скопировалась").to_string())
}

fn copy_tree(from: &Path, to: &Path, foreign: bool) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for e in std::fs::read_dir(from)? {
        let (e, ty) = e.and_then(|e| e.file_type().map(|t| (e, t)))?;
        let dest = to.join(e.file_name());
        if ty.is_dir() {
            copy_tree(&e.path(), &dest, foreign)?;
        } else if ty.is_file() {
            std::fs::copy(e.path(), &dest)?;
            if foreign {
                crate::blobs::mark_from_internet(&dest);
            }
        }
    }
    if foreign && cfg!(target_os = "macos") {
        crate::blobs::mark_from_internet(to);
    }
    Ok(())
}

/// Файл, который есть хотя бы в одной заметке.
#[derive(Debug, Clone)]
pub(crate) struct Used {
    pub file: NoteFile,
    /// Сервер уже знает, что файл держит заметка: можно заливать.
    pub listed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Up,
    Down,
}

/// Что сделать с файлом.
enum Task {
    Up {
        file: NoteFile,
        bytes: Bytes,
        own: bool,
    },
    Down(NoteFile),
}

impl Task {
    fn file(&self) -> &NoteFile {
        match self {
            Self::Up { file, .. } | Self::Down(file) => file,
        }
    }
}

fn tasks(notes: &Notes, lane: Lane, place: &str) -> Vec<Task> {
    let files = &notes.files;
    let failed: Vec<BlobId> = (files.failed.lock().unwrap_or_else(|e| e.into_inner()))
        .keys()
        .copied()
        .collect();
    let mut out: Vec<Task> = (notes.used_files().into_values())
        .filter(|u| u.listed && !failed.contains(&u.file.blob))
        .filter_map(|Used { file, .. }| match (lane, files.local(&file)) {
            (Lane::Up, Some(p)) => {
                let (sent, own) = files.read(|s| {
                    let sent = s.sent.get(&file.blob);
                    (
                        sent.is_some_and(|p| p == SERVER_PLACE || p == place),
                        s.sources.contains_key(&file.blob),
                    )
                });
                let bytes = if p.starts_with(&files.dir) {
                    Bytes::Cache(p)
                } else {
                    Bytes::Source(p)
                };
                (!sent).then_some(Task::Up { file, bytes, own })
            }
            (Lane::Down, None)
                if file.width > 0
                    && !file.is_dir
                    && file.blob_size == file.size
                    && file.size <= AUTO_IMAGE =>
            {
                Some(Task::Down(file))
            }
            _ => None,
        })
        .collect();
    out.sort_by_key(|t| t.file().blob_size);
    out
}

/// Возить файлы заметок, пока идёт сессия. `changed` зовётся, когда у
/// какого-то файла поменялось состояние.
pub(crate) async fn run(
    notes: Arc<Notes>,
    blobs: Arc<Blobs>,
    changed: Arc<dyn Fn() + Send + Sync>,
) {
    tokio::join!(
        work(&notes, &blobs, Lane::Up, changed.as_ref()),
        work(&notes, &blobs, Lane::Down, changed.as_ref()),
    );
}

async fn work(
    notes: &Arc<Notes>,
    blobs: &Arc<Blobs>,
    lane: Lane,
    changed: &(dyn Fn() + Send + Sync),
) {
    let mut rx = notes.files.changed.subscribe();
    // Когда можно браться за файл и сколько раз он уже не вышел.
    let mut hold: HashMap<BlobId, (Instant, u32)> = HashMap::new();
    loop {
        rx.borrow_and_update();
        if lane == Lane::Up && notes.files.settled.load(Ordering::SeqCst) {
            let gone = blocking(notes, |n| {
                n.files.sweep(&n.used_files(), crate::history::now_ms())
            });
            for (blob, place) in gone.await.unwrap_or_default() {
                blobs.drop_note_file(blob, &place).await;
            }
        }
        let place = blobs.note_place();
        let todo = blocking(notes, move |n| tasks(n, lane, &place))
            .await
            .unwrap_or_default();
        let now = Instant::now();
        let mut next = now + Duration::from_secs(3600);
        let mut pick = None;
        for t in todo {
            let own = matches!(t, Task::Down(_) | Task::Up { own: true, .. });
            let at = hold.entry(t.file().blob).or_insert_with(|| {
                let wait = if own {
                    Duration::ZERO
                } else {
                    random(OTHERS_DELAY)
                };
                (now + wait, 0)
            });
            if at.0 <= now {
                pick = Some(t);
                break;
            }
            next = next.min(at.0);
        }
        let Some(task) = pick else {
            tokio::select! {
                _ = rx.changed() => {}
                () = tokio::time::sleep_until(next.into()) => {}
            }
            continue;
        };
        let file = task.file().clone();
        let mut gone = notes.files.changed.subscribe();
        let res = tokio::select! {
            r = carry(notes, blobs, task) => r,
            // Файл убрали из заметки: дальше его везти незачем.
            () = async {
                while gone.changed().await.is_ok() {
                    if !notes.used_files().contains_key(&file.blob) {
                        return;
                    }
                }
            } => continue,
        };
        match res {
            Ok(()) => {
                hold.remove(&file.blob);
            }
            Err(Failure::Final(why)) => {
                tracing::warn!(blob = %file.blob.hex(), "файл заметки не залился: {why}");
                let mut f = notes.files.failed.lock().unwrap_or_else(|e| e.into_inner());
                f.insert(file.blob, why);
                hold.remove(&file.blob);
            }
            Err(Failure::Later(why)) => {
                tracing::info!(blob = %file.blob.hex(), "файл заметки не передался, повторю: {why}");
                let h = hold.entry(file.blob).or_insert((now, 0));
                let wait = (RETRY.0 * 2u32.saturating_pow(h.1)).min(RETRY.1);
                *h = (Instant::now() + wait, h.1.saturating_add(1).min(10));
            }
        }
        changed();
    }
}

enum Failure {
    Later(String),
    Final(String),
}

async fn carry(notes: &Arc<Notes>, blobs: &Arc<Blobs>, task: Task) -> Result<(), Failure> {
    let (file, place) = match task {
        Task::Down(file) => {
            fetch(notes, blobs, &file).await.map_err(later)?;
            // Размер в заметке пишет любое устройство группы: с неверным файл
            // не считался бы скачанным и качался бы без конца.
            return match notes.files.local(&file) {
                Some(_) => Ok(()),
                None => Err(Failure::Final(tr("файл не того размера").into())),
            };
        }
        Task::Up { file, bytes, .. } => {
            let (r, want) = (file_ref(&file), file.blob_size);
            let outbox = blobs.outbox().to_path_buf();
            let job = tokio::task::spawn_blocking(move || {
                let job = crate::blobs::pin_job(&outbox, r.blob.context("нет blob")?, &r, &bytes)?;
                if job.size != want && job.outbox {
                    let _ = std::fs::remove_file(&job.path);
                }
                ensure!(job.size == want, tr("файл изменился после копирования"));
                anyhow::Ok(job)
            });
            let job = job
                .await
                .map_err(|e| Failure::Later(e.to_string()))?
                .map_err(|e| Failure::Final(format!("{e:#}")))?;
            let res = blobs.upload_note_file(&job).await;
            if job.outbox {
                let _ = std::fs::remove_file(&job.path);
            }
            let place = res.map_err(|e| {
                if e.retry() {
                    Failure::Later(e.to_string())
                } else {
                    Failure::Final(e.to_string())
                }
            })?;
            (file, place)
        }
    };
    let _ = blocking(notes, move |n| n.files.mark_sent(&file, place)).await;
    Ok(())
}

fn later(e: anyhow::Error) -> Failure {
    Failure::Later(format!("{e:#}"))
}

/// Скачать файл заметки, если его здесь нет. Возвращает, где он лежит.
pub async fn fetch(notes: &Arc<Notes>, blobs: &Arc<Blobs>, f: &NoteFile) -> Result<PathBuf> {
    if let Some(p) = notes.files.local(f) {
        return Ok(p);
    }
    // Размеры пишет любое устройство группы, а качается `blob_size`.
    ensure!(
        f.is_dir || f.blob_size == f.size,
        tr("файл не того размера")
    );
    let (path, place) = blobs
        .download_note_file(&file_ref(f), &notes.files.dir)
        .await?;
    let f = f.clone();
    let _ = blocking(notes, move |n| n.files.mark_sent(&f, place)).await;
    Ok(path)
}

/// Скачать перед сменой ключа или выходом из группы всё, чего здесь нет: потом
/// файлы группы будут недоступны. `blobs: None` — синхронизация не работает.
/// Возвращает имена того, что не скачалось.
pub async fn fetch_all(notes: &Arc<Notes>, blobs: Option<&Arc<Blobs>>) -> Vec<String> {
    let far = blocking(notes, |n| {
        let mut l: Vec<NoteFile> = n.used_files().into_values().map(|u| u.file).collect();
        l.retain(|f| n.files.local(f).is_none());
        l
    });
    let far = far.await.unwrap_or_default();
    // Без связи каждый файл ждал бы её отдельно. Обрыв замечается не сразу,
    // поэтому после двух долгих ожиданий подряд остальное не пробуется. Ответ
    // сервера и быстрый отказ не в счёт: иначе два битых файла, вложенных
    // исключаемым устройством, не дали бы скачать все остальные.
    let mut misses = 0;
    let blobs = match blobs {
        Some(b) if !far.is_empty() && b.can_download().await => Some(b),
        _ => None,
    };
    let mut lost = Vec::new();
    for f in far {
        let t0 = Instant::now();
        let res = match blobs.filter(|_| misses < 2) {
            Some(b) => fetch(notes, b, &f).await.map(|_| ()),
            None => Err(anyhow::anyhow!("{}", tr("нет связи с сервером"))),
        };
        let waited = |e: &anyhow::Error| {
            e.downcast_ref::<clipwire_core::proto::BlobFail>().is_none()
                && t0.elapsed() > Duration::from_secs(5)
        };
        match &res {
            Err(e) if waited(e) => misses += 1,
            // Дальше уже не пробуем, и сбрасывать счёт нельзя.
            Err(_) if misses >= 2 => {}
            _ => misses = 0,
        }
        if let Err(e) = res {
            tracing::warn!("файл заметки не скачался перед уходом из группы: {e:#}");
            lost.push(f.name);
        }
    }
    lost
}

async fn blocking<R: Send + 'static>(
    notes: &Arc<Notes>,
    f: impl FnOnce(&Notes) -> R + Send + 'static,
) -> Option<R> {
    let n = notes.clone();
    tokio::task::spawn_blocking(move || f(&n)).await.ok()
}

fn random((min, max): (Duration, Duration)) -> Duration {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    min + (max - min).mul_f64(f64::from(u32::from_le_bytes(b)) / f64::from(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipwire_core::note::Line;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup(tag: &str) -> (Tmp, Arc<Notes>) {
        let d = std::env::temp_dir().join(format!("clipwire-nf-{tag}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&d).unwrap();
        let notes = Notes::open(&d).unwrap();
        (Tmp(d), notes)
    }

    /// Своя копия переживает удаление оригинала, а после заливки не нужна,
    /// пока оригинал прежний.
    #[test]
    fn copy_until_sent_then_original() {
        let (t, notes) = setup("copy");
        let src = t.0.join("смета.txt");
        std::fs::write(&src, b"100").unwrap();
        let f = notes.files.attach(&src, None).unwrap();
        let copy = notes.files.local(&f).unwrap();
        assert_ne!(copy, src);

        notes.files.mark_sent(&f, SERVER_PLACE.into());
        assert!(!copy.exists());
        assert_eq!(notes.files.local(&f), Some(src.clone()));
        notes.files.keep_copies(std::slice::from_ref(&f));
        assert_eq!(notes.files.local(&f), Some(copy.clone()));
        notes.files.mark_sent(&f, SERVER_PLACE.into());
        std::fs::write(&src, b"1000").unwrap();
        assert_eq!(notes.files.local(&f), None);
    }

    /// Вырезанный из заметки и вставленный снова файл своей копии не теряет.
    #[test]
    fn cut_and_pasted_file_keeps_its_copy() {
        let (_t, notes) = setup("cut");
        let old = notes
            .files
            .attach_png(&crate::image::encode_png(1, 1, &[0; 4]).unwrap(), "к.png")
            .unwrap();
        let path = notes.files.local(&old).unwrap();
        let new = notes.files.attach(&path, None).unwrap();
        notes.files.mark_sent(&new, SERVER_PLACE.into());
        notes.files.discard(old.blob);
        assert!(notes.files.local(&new).is_some());
    }

    /// Папка копируется целиком и собирается в архив того же размера.
    #[test]
    fn folder_is_copied() {
        let (t, notes) = setup("dir");
        let src = t.0.join("чертежи");
        std::fs::create_dir_all(src.join("в")).unwrap();
        std::fs::write(src.join("a.txt"), b"abc").unwrap();
        std::fs::write(src.join("в").join("b.txt"), b"de").unwrap();
        let f = notes.files.attach(&src, None).unwrap();
        assert_eq!((f.is_dir, f.size), (true, 5));
        std::fs::remove_dir_all(&src).unwrap();
        let copy = notes.files.local(&f).unwrap();
        assert_eq!(std::fs::read(copy.join("в").join("b.txt")).unwrap(), b"de");
        let job =
            crate::blobs::pin_job(&t.0.join("out"), f.blob, &file_ref(&f), &Bytes::Cache(copy))
                .unwrap();
        assert_eq!(job.size, f.blob_size);
    }

    /// Выпавший из заметки файл ждёт неделю, а вернувшийся остаётся.
    #[test]
    fn dropped_files_wait_before_removal() {
        let (t, notes) = setup("drop");
        let src = t.0.join("a.txt");
        std::fs::write(&src, b"a").unwrap();
        let (a, b) = (
            notes.files.attach(&src, None).unwrap(),
            notes.files.attach(&src, None).unwrap(),
        );
        let lines = vec![Line::new_file(&a).unwrap(), Line::new_file(&b).unwrap()];
        let v = notes.create(lines.clone()).unwrap();
        notes.files.edit(|s| {
            assert!(s.dropped.is_empty());
            s.sent.insert(a.blob, "s3".into());
            s.sent.insert(b.blob, SERVER_PLACE.into());
        });
        notes.save(&v.id, &lines, vec![]).unwrap();
        let now = crate::history::now_ms();
        let later = now + DROPPED_KEEP_MS + 1000;
        assert_eq!(notes.files.sweep(&notes.used_files(), now), []);
        // Одну строку вернули.
        notes.save(&v.id, &[], vec![lines[1].clone()]).unwrap();
        let gone = notes.files.sweep(&notes.used_files(), later);
        assert_eq!(gone, [(a.blob, "s3".to_string())]);
        assert!(notes.files.copy(&a).is_none() && notes.files.copy(&b).is_some());
    }

    /// Другая группа и новая база сервера: списки и заливки считаются заново.
    #[test]
    fn new_group_and_server_forget_sent() {
        let (_t, notes) = setup("group");
        let f = &notes.files;
        let fill = || {
            f.edit(|s| {
                s.sent.insert(BlobId([1; 16]), SERVER_PLACE.into());
                s.sent.insert(BlobId([2; 16]), "s3".into());
            });
            f.listing(&[NoteId([1; 16])]);
        };
        f.session([1; 32], true);
        fill();
        f.session([1; 32], true);
        assert_eq!(f.read(|s| (s.sent.len(), s.held.len())), (2, 1));
        f.server_restarted();
        assert_eq!(f.read(|s| (s.sent.len(), s.held.len())), (1, 0));
        fill();
        f.session([2; 32], true);
        assert_eq!(f.read(|s| (s.sent.len(), s.held.len())), (0, 0));
    }

    fn arrive(notes: &Notes, id: NoteId, rev: u64, note: clipwire_core::Note) {
        notes.broadcast(crate::notes::Incoming {
            id,
            rev,
            note: Some(note),
        });
    }

    /// Сервер ответил, что файла у него нет: заливка считается несделанной.
    /// Внешнего хранилища ответ не касается.
    #[test]
    fn missing_on_server_is_sent_again() {
        let (_t, notes) = setup("missing");
        let (f, id) = (&notes.files, NoteId([1; 16]));
        let (a, b) = (BlobId([1; 16]), BlobId([2; 16]));
        f.edit(|s| {
            s.sent.insert(a, SERVER_PLACE.into());
            s.sent.insert(b, "s3".into());
        });
        f.listing(&[id]);
        f.set_listed(id, vec![a, b], &[a, b]);
        assert!(f.is_listed(&id, &[a, b]));
        assert_eq!(f.read(|s| s.sent.keys().copied().collect::<Vec<_>>()), [b]);
        // Новая сессия сверяет список заново, и пустой тоже: ответ на него мог
        // не дойти.
        f.session([0; 32], true);
        assert!(!f.is_listed(&id, &[a, b]) && !f.is_listed(&id, &[]));
        f.set_listed(id, vec![], &[]);
        f.session([0; 32], true);
        assert!(f.is_listed(&id, &[]));
    }

    /// Удалённая заметка ожила: сервер её файлы уже отпустил, список нужен
    /// заново, хотя он прежний.
    #[test]
    fn revived_note_is_listed_again() {
        let (t, notes) = setup("revive");
        let src = t.0.join("a.txt");
        std::fs::write(&src, b"a").unwrap();
        let f = notes.files.attach(&src, None).unwrap();
        let note = notes.create(vec![Line::new_file(&f).unwrap()]).unwrap();
        let (id, live) = (note.id, note.note);
        assert!(notes.accepted(&id, 1, live.clone()));
        assert_eq!(notes.unlisted(), [(id, 1, vec![f.blob])]);
        notes.files.listing(&[id]);
        notes.files.set_listed(id, vec![f.blob], &[]);
        assert_eq!(notes.unlisted(), []);

        let gone = clipwire_core::Note {
            lines: vec![],
            deleted: true,
            seq: live.seq + 1,
            ..live.clone()
        };
        arrive(&notes, id, 2, gone);
        assert_eq!(notes.unlisted(), []);
        let back = clipwire_core::Note {
            seq: live.seq + 2,
            ..live
        };
        arrive(&notes, id, 3, back);
        assert_eq!(notes.unlisted(), [(id, 3, vec![f.blob])]);
    }

    /// Отказ виден на карточке и повторяется только по просьбе.
    #[test]
    fn refused_list_is_shown_and_retried() {
        let (t, notes) = setup("refused");
        let src = t.0.join("a.txt");
        std::fs::write(&src, b"a").unwrap();
        let f = notes.files.attach(&src, None).unwrap();
        let v = notes.create(vec![Line::new_file(&f).unwrap()]).unwrap();
        notes.accepted(&v.id, 1, v.note);
        notes
            .files
            .set_refused(v.id, vec![f.blob], "нет места".into());
        assert_eq!(notes.unlisted(), []);
        assert_eq!(notes.files.status(&f).error.as_deref(), Some("нет места"));
        notes.retry_file(f.blob);
        assert_eq!(notes.unlisted().len(), 1);
        assert_eq!(notes.files.status(&f).error, None);
    }

    /// «Сохранить как…»: папка целиком, соседи и уже существующая не тронуты.
    #[test]
    fn saved_folder_keeps_everything_and_neighbours() {
        let (t, _notes) = setup("save");
        let (from, to) = (t.0.join("из"), t.0.join("Проект"));
        std::fs::create_dir_all(from.join("в")).unwrap();
        for n in [".gitignore", "a.log", "в/b.txt"] {
            std::fs::write(from.join(n), b"*.log").unwrap();
        }
        std::fs::write(t.0.join("Проект.tar"), b"tar").unwrap();
        save_dir(&from, &to, true).unwrap();
        for n in [".gitignore", "a.log", "в/b.txt"] {
            assert_eq!(std::fs::read(to.join(n)).unwrap(), b"*.log");
        }
        assert_eq!(std::fs::read(t.0.join("Проект.tar")).unwrap(), b"tar");
        #[cfg(windows)]
        assert!(std::fs::read(format!("{}:Zone.Identifier", to.join("a.log").display())).is_ok());
        assert!(save_dir(&from, &to, true).is_err());
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 4);
    }
}
