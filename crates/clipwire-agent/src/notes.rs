//! Заметки на этом устройстве (`clipwire_core::note`, обмен с сервером —
//! `sync/note_engine.rs`).
//!
//! Заметки работают и без группы, и это данные человека, а не копия
//! серверных: [`Paths::reset`](crate::state::Paths::reset) их не удаляет,
//! нечитаемый файл не затирается. Каждая заметка лежит своим файлом
//! `notes/<id>.bin`, защищённым как `state.bin`, рядом [`INDEX_FILE`] с
//! курсором страниц сервера.
//!
//! У заметки хранятся две версии: `mine` — то, что видит человек, и `base` —
//! последняя, которую приняли на сервере. Они расходятся, пока правка не
//! ушла, отдельной очереди нет. Пришедшая версия сливается через
//! [`note::merge`](clipwire_core::note::merge).
//!
//! Смена ключа группы, вход в другую группу и новая база сервера выглядят
//! одинаково: у страниц другая метка (`epoch`). Номера правок тогда
//! сбрасываются, а `base` остаётся. Чего на сервере нет, каждое устройство
//! заливает под прежними id, и удалённое тоже, чтобы его не вернули другие.
//! Поэтому при смене ключа заметки отдельно не перешифровываются.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clipwire_core::note::{Line, MAX_NOTE_BYTES, NoteError, NoteFile, merge, note_ext};
use clipwire_core::{BlobId, DeviceId, ExtList, Note, NoteId};
use serde::{Deserialize, Serialize};

use crate::note_files::Used;

/// Папка заметок в каталоге данных.
pub const NOTES_DIR: &str = "notes";
const INDEX_FILE: &str = "index.bin";

/// Сколько помнить удалённую заметку: столько же, сколько сервер
/// (`NOTE_DELETED_KEEP`).
const DELETED_KEEP_MS: i64 = 90 * 24 * 3600 * 1000;
/// Как часто освежать записи папок: сервер чистит их по тому же сроку
/// ([`note_ext::FOLDER_KEEP`]).
const FOLDER_REFRESH_MS: i64 = 30 * 24 * 3600 * 1000;
/// Длина имени папки, символов.
const MAX_FOLDER_CHARS: usize = 40;

/// Что известно о сервере.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Index {
    /// Метка базы сервера (`ServerMsg::Notes::epoch`).
    epoch: Option<[u8; 16]>,
    /// Все правки сервера до этого `rev` уже здесь.
    cursor: u64,
    /// Случайный номер «знакомства» с сервером: `rev` в файле заметки
    /// действителен, только если записан с этим же номером. Так сброс не
    /// переписывает все файлы и не страшен обрыв посередине.
    generation: u64,
}

/// Файл заметки.
#[derive(Serialize, Deserialize)]
struct Stored {
    generation: u64,
    rev: u64,
    base: Option<Note>,
    mine: Note,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rec {
    /// `rev` заметки на сервере; 0 — там её нет или ещё не известно.
    rev: u64,
    /// Последняя версия, общая с сервером.
    base: Option<Note>,
    mine: Note,
}

impl Rec {
    /// Своя правка ещё не на сервере.
    fn edited(&self) -> bool {
        !self
            .base
            .as_ref()
            .is_some_and(|b| b.same_content(&self.mine))
    }

    /// Версия для отправки, если отправлять есть что.
    fn outgoing(&self) -> Option<Note> {
        if self.rev != 0 && !self.edited() {
            return None;
        }
        let mut n = self.mine.clone();
        if self.edited() {
            let base = self.base.as_ref().map_or(0, |b| b.seq);
            n.seq = n.seq.max(base.saturating_add(1));
        }
        Some(n)
    }

    /// Версия с сервера. `theirs: None` — она не открылась: нужен только
    /// `rev`, чтобы следующая своя правка прошла. Возвращает, поменялось ли
    /// то, что видит человек.
    fn receive(&mut self, rev: u64, theirs: Option<Note>) -> Result<bool, NoteError> {
        if rev <= self.rev {
            return Ok(false);
        }
        let first = self.rev == 0;
        let Some(theirs) = theirs else {
            self.rev = rev;
            return Ok(false);
        };
        let older = self.base.as_ref().is_some_and(|b| theirs.seq < b.seq);
        if older && !first {
            // Свою версию не меняем, она теперь отличается от `base` и уйдёт
            // поверх старой.
            tracing::warn!("сервер вернул старую версию заметки, отправлю свою заново");
            self.rev = rev;
            self.base = Some(theirs);
            return Ok(false);
        }
        // В новую группу заметку залило устройство, которое не видело нашу
        // `base`: общим предком она не служит, иначе её правки пропали бы.
        let fork = first
            && self
                .base
                .as_ref()
                .is_some_and(|b| theirs.seq <= b.seq && !b.same_content(&theirs));
        let next = if self.mine.same_content(&theirs) || (!fork && !self.edited()) {
            theirs.clone()
        } else {
            let base = self.base.as_ref().filter(|_| !fork);
            let m = merge(base, &self.mine, &theirs)?;
            if m.same_content(&theirs) {
                theirs.clone()
            } else {
                m
            }
        };
        let changed = next != self.mine;
        self.rev = rev;
        self.base = Some(theirs);
        self.mine = next;
        Ok(changed)
    }
}

/// Заметка для интерфейса.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub id: NoteId,
    /// Имя папки; пусто — без папки.
    pub folder: String,
    pub note: Note,
    /// Последняя правка уже на сервере.
    pub synced: bool,
}

/// Заметка с сервера: `note: None` — не открылась.
#[derive(Debug, Clone)]
pub(crate) struct Incoming {
    pub id: NoteId,
    pub rev: u64,
    pub note: Option<Note>,
}

fn refresh_folder(n: &mut Note, now: i64) {
    if n.folder_name().is_some() && n.at_ms < now - FOLDER_REFRESH_MS {
        n.ext_set(note_ext::FOLDER_KEEP, &now);
        n.at_ms = now;
    }
}

/// Чем кончился разбор страницы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    /// Метка базы другая: спросить страницы с начала.
    Restarted,
    Applied {
        cursor: u64,
        changed: bool,
    },
}

struct Book {
    index: Index,
    notes: BTreeMap<NoteId, Rec>,
    /// Автор правок; без группы — нули, как у записей истории.
    device: DeviceId,
}

/// Заметки устройства: память, файлы и будильник движка.
pub struct Notes {
    dir: PathBuf,
    book: Mutex<Book>,
    /// Файлы, которые не прочитались при запуске: перед записью поверх они
    /// откладываются в сторону.
    unreadable: Mutex<HashSet<PathBuf>>,
    /// Файлы и картинки заметок.
    pub files: crate::note_files::NoteFiles,
    /// Будит движок: появилась своя правка.
    pub(crate) wake: tokio::sync::Notify,
}

impl Notes {
    /// Заметки из каталога данных `data_dir`.
    pub fn open(data_dir: &Path) -> Result<Arc<Self>> {
        let dir = data_dir.join(NOTES_DIR);
        crate::state::ensure_private_dir(&dir)?;
        let mut unreadable = HashSet::new();
        let index = match read_file::<Index>(&dir.join(INDEX_FILE)) {
            Ok(Some(i)) => i,
            other => {
                if let Err(e) = other {
                    tracing::warn!("{INDEX_FILE} заметок не прочитался: {e:#}");
                }
                new_index(None)?
            }
        };
        let mut notes = BTreeMap::new();
        let now = crate::history::now_ms();
        let old = now - DELETED_KEEP_MS;
        for f in
            std::fs::read_dir(&dir).with_context(|| format!("нет доступа к {}", dir.display()))?
        {
            let path = f?.path();
            let Some(id) = note_id(&path) else { continue };
            match read_file::<Stored>(&path) {
                Ok(Some(s)) => {
                    let rev = if s.generation == index.generation {
                        s.rev
                    } else {
                        0
                    };
                    let mut rec = Rec {
                        rev,
                        base: s.base,
                        mine: s.mine,
                    };
                    if rec.mine.folder_name().is_some() {
                        refresh_folder(&mut rec.mine, now);
                        notes.insert(id, rec);
                        continue;
                    }
                    if rec.mine.deleted && !rec.edited() && rec.mine.at_ms < old {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    notes.insert(id, rec);
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("заметка {} не прочиталась: {e:#}", path.display());
                    unreadable.insert(path);
                }
            }
        }
        Ok(Arc::new(Self {
            files: crate::note_files::NoteFiles::open(&dir),
            dir,
            book: Mutex::new(Book {
                index,
                notes,
                device: DeviceId([0; 32]),
            }),
            unreadable: Mutex::new(unreadable),
            wake: tokio::sync::Notify::new(),
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Чьим именем подписывать правки.
    pub(crate) fn set_device(&self, device: DeviceId) {
        self.lock().device = device;
    }

    fn path(&self, id: &NoteId) -> PathBuf {
        self.dir.join(format!("{}.bin", id.hex()))
    }

    fn write(&self, id: &NoteId, generation: u64, rec: &Rec) -> Result<()> {
        let path = self.path(id);
        let mut bad = self.unreadable.lock().unwrap_or_else(|e| e.into_inner());
        if bad.contains(&path) {
            std::fs::rename(&path, path.with_extension("unread"))?;
            bad.remove(&path);
        }
        drop(bad);
        write_file(
            &path,
            &Stored {
                generation,
                rev: rec.rev,
                base: rec.base.clone(),
                mine: rec.mine.clone(),
            },
        )
    }

    /// Живые заметки, последние изменённые первыми.
    pub fn list(&self) -> Vec<View> {
        self.find("", usize::MAX)
    }

    /// До `limit` живых заметок, где в какой-нибудь строке есть все слова
    /// `query` без учёта регистра; последние изменённые первыми.
    pub fn find(&self, query: &str, limit: usize) -> Vec<View> {
        self.find_in(None, query, limit)
    }

    /// То же в одной папке; `Some("")` — заметки без папки, `None` — все.
    pub fn find_in(&self, folder: Option<&str>, query: &str, limit: usize) -> Vec<View> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let b = self.lock();
        let folders = Folders::of(&b);
        let mut found: Vec<(&NoteId, &Rec)> = b
            .notes
            .iter()
            .filter(|(_, r)| !r.mine.deleted)
            .filter(|(_, r)| folder.is_none_or(|f| folders.name(&r.mine) == f))
            .filter(|(_, r)| {
                words.is_empty()
                    || r.mine.lines.iter().any(|l| {
                        let t = l.text.to_lowercase();
                        words.iter().all(|w| t.contains(w))
                    })
            })
            .collect();
        found.sort_by(|a, b| b.1.mine.at_ms.cmp(&a.1.mine.at_ms).then(a.0.cmp(b.0)));
        found
            .into_iter()
            .take(limit)
            .map(|(id, r)| view(&folders, *id, r))
            .collect()
    }

    /// Чьим именем подписываются правки; без группы — нули.
    pub fn device(&self) -> DeviceId {
        self.lock().device
    }

    /// Живая заметка.
    pub fn get(&self, id: &NoteId) -> Option<View> {
        let b = self.lock();
        let r = b.notes.get(id).filter(|r| !r.mine.deleted)?;
        Some(view(&Folders::of(&b), *id, r))
    }

    /// Папки по алфавиту и сколько в каждой заметок, пустые тоже. Последней,
    /// с пустым именем, — заметки без папки.
    pub fn folders(&self) -> Vec<(String, usize)> {
        let b = self.lock();
        let folders = Folders::of(&b);
        let mut count: BTreeMap<&str, usize> =
            folders.names.values().map(|n| (n.as_str(), 0)).collect();
        let mut loose = 0;
        for r in b.notes.values().filter(|r| !r.mine.deleted) {
            match folders.name(&r.mine) {
                "" => loose += 1,
                name => *count.entry(name).or_default() += 1,
            }
        }
        let mut v: Vec<_> = count.into_iter().map(|(n, c)| (n.to_string(), c)).collect();
        v.sort_by_cached_key(|(n, _)| n.to_lowercase());
        v.push((String::new(), loose));
        v
    }

    /// Завести папку. Возвращает имя, под которым она теперь есть.
    pub fn create_folder(&self, name: &str) -> Result<String> {
        let mut b = self.lock();
        let id = self.folder(&mut b, name)?;
        Ok((id.and_then(|id| Folders::of(&b).names.remove(&id))).unwrap_or_default())
    }

    /// Переложить заметку в папку (новая заведётся), пустое имя — убрать из
    /// папки. Время правки остаётся: это не повод поднимать заметку в списке.
    pub fn set_folder(&self, id: &NoteId, name: &str) -> Result<()> {
        let mut b = self.lock();
        let live = |b: &Book| b.notes.get(id).filter(|r| !r.mine.deleted).cloned();
        live(&b).context("заметки уже нет")?;
        let folder = self.folder(&mut b, name)?;
        let mut rec = live(&b).context("заметки уже нет")?;
        if rec.mine.folder() != folder {
            rec.mine.set_folder(folder);
            self.commit(&mut b, *id, rec)?;
        }
        Ok(())
    }

    /// Переименовать папку. С именем другой папки они станут одной.
    pub fn rename_folder(&self, old: &str, new: &str) -> Result<()> {
        let new = tidy(new);
        anyhow::ensure!(!new.is_empty(), "пустое имя папки");
        self.name_folder(old, &new)
    }

    /// Убрать папку, заметки из неё останутся без папки.
    pub fn remove_folder(&self, name: &str) -> Result<()> {
        self.name_folder(name, "")
    }

    fn name_folder(&self, old: &str, new: &str) -> Result<()> {
        let mut b = self.lock();
        // Записей с одним именем может быть несколько: см. [`Folders`].
        let ids: Vec<NoteId> = (Folders::of(&b).names.into_iter())
            .filter(|(_, n)| !old.is_empty() && n == old)
            .map(|(id, _)| id)
            .collect();
        if new.is_empty() {
            // Отметку об убранной папке сервер хранит 90 дней. Устройство, не
            // бывшее на связи дольше, пришлёт папку снова, и заметки со старой
            // ссылкой опять оказались бы в ней.
            let inside: Vec<(NoteId, Rec)> = (b.notes.iter())
                .filter(|(_, r)| !r.mine.deleted)
                .filter(|(_, r)| r.mine.folder().is_some_and(|f| ids.contains(&f)))
                .map(|(id, r)| (*id, r.clone()))
                .collect();
            for (id, mut rec) in inside {
                rec.mine.set_folder(None);
                self.commit(&mut b, id, rec)?;
            }
        }
        for id in ids {
            let Some(mut rec) = b.notes.get(&id).cloned() else {
                continue;
            };
            if new.is_empty() {
                rec.mine.ext.clear();
            } else {
                rec.mine.ext_set(note_ext::FOLDER_NAME, &new);
            }
            rec.mine.at_ms = crate::history::now_ms();
            rec.mine.device = b.device;
            self.commit(&mut b, id, rec)?;
        }
        Ok(())
    }

    /// Запись папки с таким именем, при надобности новая. `None` — имя пустое.
    fn folder(&self, b: &mut Book, name: &str) -> Result<Option<NoteId>> {
        let name = tidy(name);
        if name.is_empty() {
            return Ok(None);
        }
        let low = name.to_lowercase();
        let same = |(_, n): &(NoteId, String)| n.to_lowercase() == low;
        if let Some((id, _)) = Folders::of(b).names.into_iter().find(same) {
            return Ok(Some(id));
        }
        let id = NoteId::random()?;
        let mut mine = Note {
            lines: Vec::new(),
            deleted: true,
            at_ms: crate::history::now_ms(),
            seq: 1,
            device: b.device,
            ext: Vec::new(),
        };
        mine.ext_set(note_ext::FOLDER_NAME, &name);
        let rec = Rec {
            rev: 0,
            base: None,
            mine,
        };
        self.commit(b, id, rec)?;
        Ok(Some(id))
    }

    /// Завести заметку.
    pub fn create(&self, lines: Vec<Line>) -> Result<View> {
        self.create_in("", lines)
    }

    /// Завести заметку в папке; пустое имя — без папки.
    pub fn create_in(&self, folder: &str, lines: Vec<Line>) -> Result<View> {
        let id = NoteId::random()?;
        let mut b = self.lock();
        let folder = self.folder(&mut b, folder)?;
        let mut rec = Rec {
            rev: 0,
            base: None,
            mine: Note {
                lines,
                deleted: false,
                at_ms: crate::history::now_ms(),
                seq: 1,
                device: b.device,
                ext: Vec::new(),
            },
        };
        rec.mine.set_folder(folder);
        self.commit(&mut b, id, rec)
    }

    /// Сохранить правку из редактора. `seen` — строки, с которых редактор
    /// начал правку: если заметку тем временем поменяли с другого устройства,
    /// правка сливается. Возвращает то, что получилось.
    pub fn save(&self, id: &NoteId, seen: &[Line], lines: Vec<Line>) -> Result<View> {
        let mut b = self.lock();
        let device = b.device;
        let cur = b.notes.get(id).context("заметки уже нет")?.clone();
        let mine = Note {
            lines,
            deleted: false,
            at_ms: crate::history::now_ms(),
            seq: cur.mine.seq,
            device,
            ext: cur.mine.ext.clone(),
        };
        let mine = if !cur.mine.deleted && cur.mine.lines == seen {
            mine
        } else {
            let base = Note {
                lines: seen.to_vec(),
                ..mine.clone()
            };
            merge(Some(&base), &mine, &cur.mine)?
        };
        if mine.same_content(&cur.mine) {
            return Ok(view(&Folders::of(&b), *id, &cur));
        }
        self.commit(&mut b, *id, Rec { mine, ..cur })
    }

    /// Удалить заметку на всех устройствах группы.
    pub fn delete(&self, id: &NoteId) -> Result<()> {
        let mut b = self.lock();
        let Some(cur) = b.notes.get(id).filter(|r| !r.mine.deleted).cloned() else {
            return Ok(());
        };
        let mine = Note {
            lines: Vec::new(),
            deleted: true,
            at_ms: crate::history::now_ms(),
            device: b.device,
            ext: Vec::new(),
            ..cur.mine
        };
        // Даже если на сервере заметки, кажется, нет: ответ на её отправку
        // мог ещё не прийти.
        self.commit(&mut b, *id, Rec { mine, ..cur })?;
        Ok(())
    }

    /// Записать свою правку: сначала на диск, потом в память.
    fn commit(&self, b: &mut Book, id: NoteId, rec: Rec) -> Result<View> {
        if rec.mine.sealed_len()? > MAX_NOTE_BYTES {
            return Err(NoteError::TooLarge.into());
        }
        self.write(&id, b.index.generation, &rec)?;
        let v = view(&Folders::of(b), id, &rec);
        self.keep(b, id, rec);
        self.wake.notify_one();
        Ok(v)
    }

    pub(crate) fn cursor(&self) -> u64 {
        self.lock().index.cursor
    }

    /// Свои правки для отправки: id, `base_rev` и заметка. Пропускаются те,
    /// на которые ещё нет ответа (`busy`), и те, что сервер в этом же виде
    /// уже не принял (`refused`).
    pub(crate) fn outgoing(
        &self,
        busy: &HashMap<NoteId, Note>,
        refused: &HashMap<NoteId, Note>,
        max: usize,
    ) -> Vec<(NoteId, u64, Note)> {
        self.lock()
            .notes
            .iter()
            .filter(|(id, _)| !busy.contains_key(id))
            .filter(|(id, r)| !refused.get(id).is_some_and(|n| n.same_content(&r.mine)))
            .filter_map(|(id, r)| Some((*id, r.rev, r.outgoing()?)))
            .take(max)
            .collect()
    }

    /// Сервер принял отправленную версию. `false` — номер правки не новее
    /// уже известных: база сервера откатилась, счёт начат заново.
    pub(crate) fn accepted(&self, id: &NoteId, rev: u64, sent: Note) -> bool {
        let mut b = self.lock();
        if rev <= b.index.cursor {
            self.restart(&mut b, None);
            return false;
        }
        if let Some(mut rec) = b.notes.get(id).cloned() {
            rec.rev = rec.rev.max(rev);
            if rec.mine.same_content(&sent) {
                rec.mine = sent.clone();
            }
            rec.base = Some(sent);
            self.store_remote(&mut b, *id, rec);
        }
        self.advance(&mut b, rev);
        true
    }

    /// Сервер отказал: заметка там другая. `false` — счёт начат заново.
    pub(crate) fn rejected(&self, id: &NoteId, current: Option<Incoming>) -> (bool, bool) {
        let mut b = self.lock();
        let Some(mut rec) = b.notes.get(id).cloned() else {
            return (true, false);
        };
        let Some(cur) = current else {
            // Запись там уже убрали. Удалённую заново не заводим, а папка
            // лежит такой же записью, и чистка по сроку её не отменяет.
            if rec.mine.deleted && rec.mine.folder_name().is_none() {
                b.notes.remove(id);
                let _ = std::fs::remove_file(self.path(id));
            } else {
                rec.rev = 0;
                self.store_remote(&mut b, *id, rec);
            }
            return (true, false);
        };
        if cur.rev < rec.rev {
            self.restart(&mut b, None);
            return (false, false);
        }
        (true, self.receive(&mut b, cur).unwrap_or(false))
    }

    /// Страница `Notes`.
    pub(crate) fn page(&self, epoch: [u8; 16], notes: Vec<Incoming>) -> Page {
        let mut b = self.lock();
        match b.index.epoch {
            Some(e) if e == epoch => {}
            None if b.index.cursor == 0 => b.index.epoch = Some(epoch),
            _ => {
                tracing::info!("заметки на сервере начались заново, забираю всё с начала");
                self.restart(&mut b, Some(epoch));
                return Page::Restarted;
            }
        }
        let last = notes.iter().map(|n| n.rev).max().unwrap_or(0);
        let (mut changed, mut saved) = (false, true);
        for n in notes {
            match self.receive(&mut b, n) {
                Some(c) => changed |= c,
                None => saved = false,
            }
        }
        b.index.cursor = b.index.cursor.max(last);
        // Что-то не записалось: на диске остаётся прежний курсор, и после
        // перезапуска страница придёт снова.
        if saved {
            self.save_index(&b);
        }
        Page::Applied {
            cursor: b.index.cursor,
            changed,
        }
    }

    /// Рассылка `NoteChanged`. Второе — пропущены ли правки перед ней.
    pub(crate) fn broadcast(&self, n: Incoming) -> (bool, bool) {
        let mut b = self.lock();
        let rev = n.rev;
        let res = self.receive(&mut b, n);
        let gap = if res.is_some() {
            self.advance(&mut b, rev)
        } else {
            false
        };
        (res.unwrap_or(false), gap)
    }

    /// Применить версию с сервера. `None` — не записалась на диск.
    fn receive(&self, b: &mut Book, n: Incoming) -> Option<bool> {
        let (rec, changed) = match (b.notes.get(&n.id).cloned(), n.note) {
            (Some(mut rec), note) => match rec.receive(n.rev, note) {
                Ok(c) => (rec, c),
                Err(e) => {
                    tracing::warn!("заметка не слилась: {e}");
                    return Some(false);
                }
            },
            (None, None) => return Some(false),
            (None, Some(note)) => {
                let changed = !note.deleted || note.folder_name().is_some();
                let rec = Rec {
                    rev: n.rev,
                    base: Some(note.clone()),
                    mine: note,
                };
                (rec, changed)
            }
        };
        if b.notes.get(&n.id) == Some(&rec) {
            return Some(false);
        }
        self.store_remote(b, n.id, rec).then_some(changed)
    }

    /// Записать пришедшее с сервера. Ошибка диска не мешает работать дальше.
    fn store_remote(&self, b: &mut Book, id: NoteId, rec: Rec) -> bool {
        let res = self.write(&id, b.index.generation, &rec);
        if let Err(e) = &res {
            tracing::warn!("заметка не сохранилась на диск: {e:#}");
        }
        self.keep(b, id, rec);
        res.is_ok()
    }

    fn keep(&self, b: &mut Book, id: NoteId, rec: Rec) {
        let new = blob_ids(&rec.mine);
        let base = rec.base.clone();
        let was = b.notes.insert(id, rec);
        let old = was.as_ref().map_or(Vec::new(), |r| blob_ids(&r.mine));
        self.files.note_changed(&old, &new);
        let Some(base) = base else { return };
        let (then, now) = (
            (was.and_then(|r| r.base)).map_or(Vec::new(), |n| blob_ids(&n)),
            blob_ids(&base),
        );
        if then != now || base.deleted {
            let mut returned: Vec<NoteFile> = base.files().collect();
            returned.retain(|f| !then.contains(&f.blob));
            self.files.base_changed(&id, base.deleted, &returned);
        }
    }

    /// Залить файл ещё раз после отказа.
    pub fn retry_file(&self, blob: BlobId) {
        self.files.retry(blob);
        self.wake.notify_one();
    }

    /// Освежить записи папок: сервер чистит их по сроку, как удалённые заметки
    /// ([`note_ext::FOLDER_KEEP`]). На диск ляжет, когда примет сервер.
    pub(crate) fn refresh_folders(&self, now: i64) {
        for rec in self.lock().notes.values_mut() {
            refresh_folder(&mut rec.mine, now);
        }
    }

    /// Файлы живых заметок. Файл, который остался только в версии сервера,
    /// тоже нужен: своя правка до него ещё не дошла и может не пройти.
    pub(crate) fn used_files(&self) -> BTreeMap<BlobId, Used> {
        let b = self.lock();
        let mut out = BTreeMap::new();
        for (id, r) in &b.notes {
            let base = r.base.as_ref().map(blob_ids).unwrap_or_default();
            let listed = r.rev != 0 && !base.is_empty() && self.files.is_listed(id, &base);
            for file in r.base.iter().chain([&r.mine]).flat_map(Note::files) {
                let listed = listed && base.contains(&file.blob);
                let u = out.entry(file.blob).or_insert(Used { file, listed });
                u.listed |= listed;
            }
        }
        out
    }

    /// Файл из заметок или только что вложенный.
    pub fn file(&self, blob: BlobId) -> Option<NoteFile> {
        let used = self.used_files().remove(&blob).map(|u| u.file);
        used.or_else(|| self.files.fresh(blob))
    }

    /// Удалить копии файлов, которые давно выпали из заметок. В группе это
    /// делает движок (`note_files::run`).
    pub fn sweep_files(&self) {
        (self.files).sweep(&self.used_files(), crate::history::now_ms());
    }

    /// Выход из группы: файлы, которые лежат только в её хранилище и рядом с
    /// оригиналом, снова хранятся копией.
    pub fn keep_file_copies(&self) {
        let used: Vec<NoteFile> = (self.used_files().into_values()).map(|u| u.file).collect();
        self.files.keep_copies(&used);
    }

    /// Заметки, список файлов которых сервер ещё не подтвердил: id, `rev` и
    /// список. Заметка со своей неотправленной правкой ждёт её приёма.
    pub(crate) fn unlisted(&self) -> Vec<(NoteId, u64, Vec<BlobId>)> {
        (self.lock().notes.iter())
            .filter(|(_, r)| r.rev != 0 && !r.mine.deleted && !r.edited())
            .map(|(id, r)| (*id, r.rev, blob_ids(&r.mine)))
            .filter(|(id, _, b)| !self.files.is_listed(id, b) && !self.files.is_refused(id, b))
            .collect()
    }

    /// Сдвинуть курсор на следующую по порядку правку. `true` — между ней и
    /// курсором есть пропуск, нужна страница.
    fn advance(&self, b: &mut Book, rev: u64) -> bool {
        if Some(rev) == b.index.cursor.checked_add(1) {
            b.index.cursor = rev;
            self.save_index(b);
        }
        rev > b.index.cursor
    }

    fn restart(&self, b: &mut Book, epoch: Option<[u8; 16]>) {
        match new_index(epoch) {
            Ok(i) => b.index = i,
            Err(e) => {
                tracing::warn!("{e:#}");
                b.index.generation = b.index.generation.wrapping_add(1);
                (b.index.epoch, b.index.cursor) = (epoch, 0);
            }
        }
        for r in b.notes.values_mut() {
            r.rev = 0;
        }
        self.files.server_restarted();
        self.save_index(b);
    }

    fn save_index(&self, b: &Book) {
        if let Err(e) = write_file(&self.dir.join(INDEX_FILE), &b.index) {
            tracing::warn!("{INDEX_FILE} заметок не сохранился: {e:#}");
        }
    }
}

/// Файлы заметки без повторов.
fn blob_ids(n: &Note) -> Vec<BlobId> {
    let mut v: Vec<BlobId> = n.files().map(|f| f.blob).collect();
    v.sort();
    v.dedup();
    v
}

/// Имя папки без лишних пробелов и переносов, не длиннее [`MAX_FOLDER_CHARS`].
fn tidy(name: &str) -> String {
    let s = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = s.chars().take(MAX_FOLDER_CHARS).collect();
    cut.trim_end().to_string()
}

/// Имена папок. Два устройства без связи могли завести папку с одним именем,
/// и для человека это одна папка: имя у обеих записей берётся от первой, даже
/// если регистр разный.
struct Folders {
    names: BTreeMap<NoteId, String>,
}

impl Folders {
    fn of(b: &Book) -> Self {
        let mut first: HashMap<String, String> = HashMap::new();
        let names = (b.notes.iter())
            .filter_map(|(id, r)| Some((*id, r.mine.folder_name()?)))
            .map(|(id, n)| (id, first.entry(n.to_lowercase()).or_insert(n).clone()))
            .collect();
        Self { names }
    }

    /// Папка заметки; пусто — без папки, или её убрали.
    fn name(&self, n: &Note) -> &str {
        (n.folder().and_then(|id| self.names.get(&id))).map_or("", String::as_str)
    }
}

fn view(folders: &Folders, id: NoteId, r: &Rec) -> View {
    View {
        id,
        folder: folders.name(&r.mine).to_string(),
        note: r.mine.clone(),
        synced: r.rev != 0 && !r.edited(),
    }
}

fn new_index(epoch: Option<[u8; 16]>) -> Result<Index> {
    let mut g = [0u8; 8];
    getrandom::fill(&mut g).map_err(|e| anyhow::anyhow!("нет случайных байтов: {e}"))?;
    Ok(Index {
        epoch,
        cursor: 0,
        generation: u64::from_le_bytes(g),
    })
}

/// Id из имени файла `<32 hex>.bin`.
fn note_id(path: &Path) -> Option<NoteId> {
    let name = path.file_name()?.to_str()?.strip_suffix(".bin")?;
    if name.len() != 32 || !name.is_ascii() {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&name[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(NoteId(id))
}

pub(crate) fn read_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let raw = match std::fs::read(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let plain = crate::secret::unprotect_file(path, &raw)?;
    Ok(Some(postcard::from_bytes(&plain)?))
}

pub(crate) fn write_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let plain = postcard::to_stdvec(value)?;
    crate::state::write_atomic(path, &crate::secret::protect(&plain)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipwire_core::note::{LineId, kind};

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("clipwire-notes-{}", uuid::Uuid::now_v7())))
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const E: [u8; 16] = [1; 16];

    fn line(id: u8, text: &str) -> Line {
        Line {
            id: LineId([id; 8]),
            ..Line::new(kind::TEXT, text).unwrap()
        }
    }

    fn note(seq: u64, lines: &[(u8, &str)]) -> Note {
        Note {
            lines: lines.iter().map(|(i, t)| line(*i, t)).collect(),
            deleted: false,
            at_ms: seq as i64,
            seq,
            device: DeviceId([9; 32]),
            ext: vec![],
        }
    }

    fn incoming(id: NoteId, rev: u64, note: Note) -> Incoming {
        Incoming {
            id,
            rev,
            note: Some(note),
        }
    }

    fn out(n: &Notes) -> Vec<(NoteId, u64, Note)> {
        n.outgoing(&HashMap::new(), &HashMap::new(), 100)
    }

    fn texts(n: &Notes, id: &NoteId) -> Vec<String> {
        let v = n.get(id).unwrap();
        v.note.lines.into_iter().map(|l| l.text).collect()
    }

    #[test]
    fn folders_stay_until_removed() {
        let d = Tmp::new();
        let n = Notes::open(&d.0).unwrap();
        let one = |name: &str, c| (name.to_string(), c);
        assert_eq!(
            n.create_folder("  Пустая\n папка ").unwrap(),
            "Пустая папка"
        );
        let a = n.create_in("Работа", vec![line(1, "сервер")]).unwrap();
        let b = n.create(vec![line(1, "сервер дома")]).unwrap();
        // Другой регистр — та же папка.
        n.set_folder(&b.id, "работа").unwrap();
        assert_eq!(
            n.folders(),
            [one("Пустая папка", 0), one("Работа", 2), one("", 0)]
        );
        assert_eq!(n.get(&b.id).unwrap().note.at_ms, b.note.at_ms);
        n.set_folder(&b.id, "Дом").unwrap();
        assert_eq!(n.find_in(Some("Дом"), "сервер", 9).len(), 1);
        assert_eq!(n.find("сервер", 9).len(), 2);
        // Правка текста папку не трогает.
        n.save(&b.id, &[line(1, "сервер дома")], vec![line(1, "x")])
            .unwrap();
        assert_eq!(n.get(&b.id).unwrap().folder, "Дом");
        // Переименование: свой регистр, потом слияние с соседней.
        n.rename_folder("Дом", "дом").unwrap();
        assert_eq!(n.get(&b.id).unwrap().folder, "дом");
        n.rename_folder("дом", "Работа").unwrap();
        assert_eq!(n.find_in(Some("Работа"), "", 9).len(), 2);
        assert!(n.rename_folder("Работа", " ").is_err());
        // Опустевшая остаётся, в том числе после перезапуска.
        n.set_folder(&a.id, "").unwrap();
        n.delete(&b.id).unwrap();
        drop(n);
        let n = Notes::open(&d.0).unwrap();
        assert_eq!(
            n.folders(),
            [one("Пустая папка", 0), one("Работа", 0), one("", 1)]
        );
        // Убранная папка заметки оставляет.
        n.set_folder(&a.id, "Работа").unwrap();
        n.remove_folder("Работа").unwrap();
        assert_eq!(n.folders(), [one("Пустая папка", 0), one("", 1)]);
        assert_eq!(n.find_in(Some(""), "", 9)[0].id, a.id);
        assert!(n.set_folder(&b.id, "Нет").is_err());
        assert_eq!(n.folders().len(), 2);
        let long = n.create_folder(&"я".repeat(200)).unwrap();
        assert_eq!(long.chars().count(), MAX_FOLDER_CHARS);
    }

    /// Папку убрали, пока другое устройство не было на связи больше 90 дней:
    /// сервер отметку уже вычистил, и папка приходит оттуда снова, но пустой.
    #[test]
    fn removed_folder_does_not_take_notes_back() {
        let d = Tmp::new();
        let n = Notes::open(&d.0).unwrap();
        let a = n.create_in("Дом", vec![line(1, "a")]).unwrap();
        let b = n.create_in("Работа", vec![line(1, "b")]).unwrap();
        let (id, folder) = {
            let book = n.lock();
            let mut all = book.notes.iter();
            let (id, r) = all
                .find(|(_, r)| r.mine.folder_name().as_deref() == Some("Дом"))
                .unwrap();
            (*id, r.mine.clone())
        };
        n.remove_folder("Дом").unwrap();
        let now = n.get(&a.id).unwrap();
        assert_eq!((now.note.folder(), now.note.at_ms), (None, a.note.at_ms));
        assert_eq!(n.get(&b.id).unwrap().folder, "Работа");

        n.lock().notes.remove(&id);
        n.broadcast(incoming(id, 5, folder));
        let one = |name: &str, c| (name.to_string(), c);
        assert_eq!(n.folders(), [one("Дом", 0), one("Работа", 1), one("", 1)]);

        // Правка текста с того устройства ссылку на папку не возвращает.
        let (seen, mut late) = (a.note.clone(), a.note.clone());
        late.lines = vec![line(1, "a2")];
        let m = merge(Some(&seen), &now.note, &late).unwrap();
        assert_eq!((m.folder(), m.lines[0].text.as_str()), (None, "a2"));
    }

    /// Папка уходит в группу записью об удалённой заметке, а сервер такие
    /// чистит: раз в месяц её надо послать снова.
    #[test]
    fn folder_reaches_group_and_is_refreshed() {
        let (d, e) = (Tmp::new(), Tmp::new());
        let n = Notes::open(&d.0).unwrap();
        n.create_folder("Дом").unwrap();
        let sent = out(&n);
        let (id, _, rec) = sent[0].clone();
        assert!(rec.deleted && rec.lines.is_empty());
        assert!(rec.sealed_len().unwrap() < 1024);
        assert!(n.accepted(&id, 1, rec.clone()));
        assert!(out(&n).is_empty());
        let other = Notes::open(&e.0).unwrap();
        other.create_folder("дом").unwrap();
        assert!(matches!(
            other.page([1; 16], vec![incoming(id, 1, rec.clone())]),
            Page::Restarted | Page::Applied { .. }
        ));
        other.broadcast(incoming(id, 1, rec.clone()));
        // Заведённые порознь «Дом» и «дом» — одна папка.
        assert_eq!(other.folders().len(), 2);
        // Прошло сто дней.
        let old = crate::history::now_ms() - 100 * 24 * 3600 * 1000;
        {
            let mut b = n.lock();
            let mut r = b.notes[&id].clone();
            r.mine.at_ms = old;
            r.base = Some(r.mine.clone());
            n.commit(&mut b, id, r).unwrap();
        }
        assert!(out(&n).is_empty());
        drop(n);
        let n = Notes::open(&d.0).unwrap();
        assert_eq!(n.folders()[0].0, "Дом");
        assert_eq!(out(&n).len(), 1);
        // Сервер успел вычистить запись: папка остаётся и уходит заново.
        assert_eq!(n.rejected(&id, None), (true, false));
        assert_eq!(n.folders()[0].0, "Дом");
        let again = out(&n);
        assert_eq!((again.len(), again[0].1), (1, 0));
        // Программу не перезапускали: освежает начало сессии.
        assert!(n.accepted(&id, 2, again[0].2.clone()));
        assert!(out(&n).is_empty());
        n.refresh_folders(crate::history::now_ms() + 2 * FOLDER_REFRESH_MS);
        assert_eq!(out(&n).len(), 1);
    }

    #[test]
    fn edits_survive_restart_until_accepted() {
        let t = Tmp::new();
        let n = Notes::open(&t.0).unwrap();
        let v = n.create(vec![line(1, "a")]).unwrap();
        drop(n);
        let n = Notes::open(&t.0).unwrap();
        assert_eq!(n.list(), std::slice::from_ref(&v));
        assert!(!v.synced);
        n.page(E, vec![]);
        let (id, rev, sent) = out(&n).remove(0);
        assert_eq!((id, rev), (v.id, 0));

        // Пока ответа нет, человек пишет дальше: новая правка уйдёт потом.
        n.save(&id, &v.note.lines, vec![line(1, "ab")]).unwrap();
        assert!(n.accepted(&id, 1, sent));
        assert_eq!(n.cursor(), 1);
        let (_, rev, second) = out(&n).remove(0);
        assert_eq!((rev, second.seq), (1, 2));
        assert!(n.accepted(&id, 2, second));
        assert!(out(&n).is_empty());

        // Принятое помнится и после перезапуска.
        let n = Notes::open(&t.0).unwrap();
        assert!(out(&n).is_empty());
        assert!(n.get(&id).unwrap().synced);
        assert_eq!(n.cursor(), 2);
    }

    #[test]
    fn editor_save_merges_with_arrived_change() {
        let t = Tmp::new();
        let n = Notes::open(&t.0).unwrap();
        let id = NoteId([1; 16]);
        n.page(E, vec![incoming(id, 1, note(1, &[(1, "a")]))]);
        let seen = n.get(&id).unwrap().note.lines;
        n.broadcast(incoming(id, 2, note(2, &[(1, "a"), (2, "там")])));
        n.save(&id, &seen, vec![line(1, "здесь")]).unwrap();
        assert_eq!(texts(&n, &id), ["здесь", "там"]);
        // Сохранение без изменений ничего не отправляет.
        let v = n.get(&id).unwrap();
        let before = out(&n);
        n.save(&id, &v.note.lines, v.note.lines.clone()).unwrap();
        assert_eq!(out(&n), before);

        // Удалили на другом устройстве: без правок здесь заметка пропадает,
        // с правкой возвращается.
        let seen = v.note.lines.clone();
        n.delete(&id).unwrap();
        assert!(n.save(&id, &seen, seen.clone()).unwrap().note.deleted);
        assert!(n.list().is_empty());
        n.save(&id, &seen, vec![line(1, "Нужна ещё")]).unwrap();
        assert_eq!(texts(&n, &id), ["Нужна ещё"]);
        assert_eq!(n.find("ещё НУЖНА", 5).len(), 1);
        assert!(n.find("нужна там", 5).is_empty());
    }

    #[test]
    fn new_group_keeps_and_uploads_everything() {
        let t = Tmp::new();
        let n = Notes::open(&t.0).unwrap();
        let (a, b, c) = (NoteId([1; 16]), NoteId([2; 16]), NoteId([3; 16]));
        n.page(
            E,
            vec![
                incoming(a, 1, note(1, &[(1, "a")])),
                incoming(b, 2, note(1, &[(1, "b")])),
                incoming(c, 3, note(7, &[(1, "наша"), (2, "x")])),
            ],
        );
        n.delete(&b).unwrap();
        // Другая метка: спросить с начала; перезапуск посередине не мешает.
        assert_eq!(n.page([2; 16], vec![]), Page::Restarted);
        let n = Notes::open(&t.0).unwrap();
        assert_eq!(n.cursor(), 0);
        // Заметку `c` туда залило отставшее устройство: ничьи строки не
        // теряются.
        n.page([2; 16], vec![incoming(c, 1, note(5, &[(1, "старая")]))]);
        assert_eq!(texts(&n, &c), ["старая", "наша", "x"]);
        let sent: Vec<_> = out(&n)
            .into_iter()
            .map(|(id, rev, n)| (id, rev, n.deleted))
            .collect();
        assert_eq!(sent, [(a, 0, false), (b, 0, true), (c, 1, false)]);
    }

    #[test]
    fn gaps_rollbacks_and_rejects() {
        let t = Tmp::new();
        let n = Notes::open(&t.0).unwrap();
        let id = NoteId([1; 16]);
        n.page(E, vec![incoming(id, 1, note(3, &[(1, "a")]))]);
        // Пропуск номера: курсор стоит, нужна страница.
        assert_eq!(
            n.broadcast(incoming(id, 3, note(4, &[(1, "b")]))),
            (true, true)
        );
        assert_eq!(n.cursor(), 1);
        n.page(E, vec![incoming(id, 3, note(4, &[(1, "b")]))]);
        assert_eq!(n.cursor(), 3);

        // Сервер вернул старую версию: здесь остаётся новая и уходит снова.
        n.broadcast(incoming(id, 4, note(3, &[(1, "a")])));
        assert_eq!(texts(&n, &id), ["b"]);
        let (_, rev, again) = out(&n).remove(0);
        assert_eq!((rev, &again.lines[0].text[..]), (4, "b"));

        // Записи на сервере больше нет: живая заводится заново, удалённая
        // забывается.
        assert_eq!(n.rejected(&id, None), (true, false));
        assert_eq!(out(&n)[0].1, 0);
        n.delete(&id).unwrap();
        n.rejected(&id, None);
        assert!(out(&n).is_empty());

        // Номер принятой правки меньше известных: база откатилась.
        let v = n.create(vec![line(1, "x")]).unwrap();
        assert!(!n.accepted(&v.id, 2, v.note.clone()));
        assert_eq!(n.cursor(), 0);
        assert_eq!(out(&n).len(), 1);
    }

    #[test]
    fn unreadable_file_is_kept_aside() {
        let t = Tmp::new();
        let id = NoteId([1; 16]);
        let n = Notes::open(&t.0).unwrap();
        let bad = n.path(&id);
        std::fs::write(&bad, b"broken").unwrap();
        let n = Notes::open(&t.0).unwrap();
        assert!(n.list().is_empty());
        n.page(E, vec![incoming(id, 1, note(1, &[(1, "a")]))]);
        assert_eq!(texts(&n, &id), ["a"]);
        assert_eq!(
            std::fs::read(bad.with_extension("unread")).unwrap(),
            b"broken"
        );
    }

    /// Сервер прислал наибольший номер правки: следующая не роняет движок.
    #[test]
    fn huge_rev_does_not_overflow() {
        let t = Tmp::new();
        let n = Notes::open(&t.0).unwrap();
        let id = NoteId([1; 16]);
        n.page(E, vec![incoming(id, u64::MAX, note(1, &[(1, "a")]))]);
        n.broadcast(incoming(id, 5, note(2, &[(1, "б")])));
        assert_eq!(n.cursor(), u64::MAX);
    }

    #[test]
    fn too_large_edit_is_refused_and_not_stored() {
        let t = Tmp::new();
        let n = Notes::open(&t.0).unwrap();
        let v = n.create(vec![line(1, "a")]).unwrap();
        let big = vec![line(1, &"x".repeat(MAX_NOTE_BYTES))];
        assert!(n.save(&v.id, &v.note.lines, big.clone()).is_err());
        assert!(n.create(big).is_err());
        assert_eq!(n.list().len(), 1);
        assert_eq!(texts(&n, &v.id), ["a"]);
    }
}
