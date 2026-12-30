//! Заметки, общие для всех устройств группы (`clipwire/14`).
//!
//! Заметка — список строк ([`Line`]), у каждой свой случайный [`LineId`]:
//! по нему [`merge`] соединяет правки с разных устройств построчно. На
//! сервере это запись под случайным [`NoteId`], запечатанная подключом HKDF
//! `clipwire/v1/note`. В AAD входят id группы и заметки: сервер не может
//! подставить одну заметку вместо другой. От возврата старой версии той же
//! заметки защищает счётчик [`Note::seq`], как у закрепов (`pin.rs`).
//!
//! Старая версия программы правит и заметки, созданные новой, поэтому обязана
//! вернуть незнакомое нетронутым: вид строки — число, а не enum, всё новое
//! добавляется метками [`Ext`]. Структуры [`Note`] и [`Line`] не менять.

use std::collections::{BTreeMap, HashMap, HashSet};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::blob::BlobId;
use crate::crypto::{GroupId, GroupKey};
use crate::item::{DeviceId, Ext, ExtList};

const INFO_NOTE_KEY: &[u8] = b"clipwire/v1/note";
const AAD_NOTE: &[u8] = b"clipwire/v1/note\0";

/// Предел запечатанной заметки. Заметка всегда ходит целиком, поэтому предел
/// небольшой: рассылка кладёт её в очередь каждого соединения группы.
pub const MAX_NOTE_BYTES: usize = 256 * 1024;

const NONCE: usize = 24;
const TAG: usize = 16;

/// Виды строк ([`Line::kind`]). Незнакомый вид показывается как текст и
/// сохраняется как есть.
pub mod kind {
    /// Обычная строка.
    pub const TEXT: u16 = 0;
    /// Пункт с галкой ([`super::Line::done`]).
    pub const TASK: u16 = 1;
    /// Вставка из буфера или блок кода: текст с переносами.
    pub const CLIP: u16 = 2;
    /// Файл или картинка: [`super::NoteFile`] в метке `line_ext::FILE`, в
    /// тексте строки — имя (его видят версии, которые файлов не знают).
    pub const FILE: u16 = 3;
}

/// Метки [`Ext`] строки. Свои номера, с `item::ext` не связаны.
pub mod line_ext {
    /// Приложение, из которого скопирована вставка: `item::SourceApp`.
    pub const SOURCE_APP: u16 = 1;
    /// Строка — другой вариант соседней сверху: её текст одновременно
    /// поменяли два устройства. Значение — [`super::DeviceId`] автора варианта.
    pub const CONFLICT: u16 = 2;
    /// Срок пункта: [`super::Due`].
    pub const DUE: u16 = 3;
    /// Напоминание отложили: [`super::Snooze`]. Срок при этом остаётся прежним.
    pub const SNOOZE: u16 = 4;
    /// Файл строки: [`super::NoteFile`].
    pub const FILE: u16 = 5;
}

/// Метки [`Ext`] заметки целиком. Свои номера, с [`line_ext`] не связаны.
///
/// Папка — тоже запись [`Note`], с `deleted: true` и именем в [`FOLDER_NAME`].
/// Так её хранят и пересылают сервер и версии, которые о папках не знают, а в
/// списке заметок у них она не появляется. Убранная папка — та же запись без
/// имени, заметки со ссылкой на неё лежат без папки.
///
/// [`FOLDER_NAME`]: note_ext::FOLDER_NAME
pub mod note_ext {
    /// В какой папке заметка: [`super::NoteId`] записи папки.
    pub const FOLDER: u16 = 1;
    /// Имя папки, строка.
    pub const FOLDER_NAME: u16 = 2;
    /// Когда запись папки освежили, мс Unix. Записи об удалённом сервер
    /// чистит по сроку, и без правок папка пропала бы вместе с ними.
    pub const FOLDER_KEEP: u16 = 3;
}

/// Повторы ([`Due::repeat`]). Незнакомый повтор срабатывает один раз.
pub mod repeat {
    pub const NONE: u16 = 0;
    pub const DAY: u16 = 1;
    pub const WEEK: u16 = 2;
    pub const MONTH: u16 = 3;
    pub const YEAR: u16 = 4;
}

/// Срок пункта. Время местное, без пояса: «18:00» значит 18:00 по часам того
/// устройства, которое напоминает. Поля не добавлять (postcard их не
/// переживёт), новое — отдельной меткой [`line_ext`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Due {
    /// Минуты от 1970-01-01 00:00 по местным часам.
    pub minutes: i64,
    /// Время задано; иначе только день, а час — из настроек устройства.
    pub time: bool,
    /// Повтор, см. [`repeat`].
    pub repeat: u16,
    /// Число месяца, с которого начинался повтор: 31-е в феврале становится
    /// 28-м, а в марте снова 31-м.
    pub day: u8,
}

/// Отложенное напоминание (метка `line_ext::SNOOZE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snooze {
    /// До какого момента, мс Unix.
    pub until: i64,
    /// Какой срок отложили ([`Due::minutes`]). Метки сливаются по одной, и без
    /// этого «отложить» с одного устройства пережило бы «Готово» с другого.
    pub due: i64,
}

/// Файл заметки (метка `line_ext::FILE`). Сам файл лежит в хранилище группы
/// зашифрованным под `blob`, как файлы истории ([`crate::blob`]); ключ файла
/// выводится из ключа группы, поэтому после его смены файл заливают заново
/// под тем же `blob`, а заметка не меняется. Поля не добавлять (postcard их
/// не переживёт), новое — отдельной меткой [`line_ext`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteFile {
    pub name: String,
    /// Байты; у папки — сумма её файлов.
    pub size: u64,
    pub is_dir: bool,
    /// Размеры картинки в пикселях, иначе 0.
    pub width: u32,
    pub height: u32,
    pub blob: BlobId,
    /// Размер передаваемого потока: у папки это её архив.
    pub blob_size: u64,
}

/// Случайный id заметки.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NoteId(pub [u8; 16]);

impl NoteId {
    pub fn random() -> Result<Self, NoteError> {
        let mut b = [0u8; 16];
        getrandom::fill(&mut b).map_err(|_| NoteError::Random)?;
        Ok(Self(b))
    }

    pub fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl std::fmt::Debug for NoteId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NoteId({})", self.hex())
    }
}

/// Случайный id строки, уникален в пределах заметки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LineId(pub [u8; 8]);

impl LineId {
    pub fn random() -> Result<Self, NoteError> {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).map_err(|_| NoteError::Random)?;
        Ok(Self(b))
    }
}

/// Строка заметки.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub id: LineId,
    /// Вид строки, см. [`kind`].
    pub kind: u16,
    /// Исходный текст с разметкой Markdown.
    pub text: String,
    /// Галка пункта.
    pub done: bool,
    /// Дополнительные сведения, см. [`line_ext`].
    pub ext: Vec<Ext>,
}

impl Line {
    pub fn new(kind: u16, text: impl Into<String>) -> Result<Self, NoteError> {
        Ok(Self {
            id: LineId::random()?,
            kind,
            text: text.into(),
            done: false,
            ext: Vec::new(),
        })
    }

    /// Файл строки. Метка у строки другого вида не в счёт.
    pub fn file(&self) -> Option<NoteFile> {
        self.ext_get(line_ext::FILE)
            .filter(|_| self.kind == kind::FILE)
    }

    pub fn new_file(file: &NoteFile) -> Result<Self, NoteError> {
        let mut l = Self::new(kind::FILE, file.name.clone())?;
        l.ext_set(line_ext::FILE, file);
        Ok(l)
    }
}

impl ExtList for Line {
    fn ext_list(&self) -> &[Ext] {
        &self.ext
    }
    fn ext_list_mut(&mut self) -> &mut Vec<Ext> {
        &mut self.ext
    }
}

impl ExtList for Note {
    fn ext_list(&self) -> &[Ext] {
        &self.ext
    }
    fn ext_list_mut(&mut self) -> &mut Vec<Ext> {
        &mut self.ext
    }
}

/// Заметка целиком: то, что лежит внутри шифротекста.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub lines: Vec<Line>,
    /// Заметку удалили: строк нет, запись нужна выключенным устройствам.
    pub deleted: bool,
    /// Когда правили, мс Unix по часам правившего устройства. Для показа и
    /// порядка в списке, в слиянии не участвует.
    pub at_ms: i64,
    /// Номер правки: известный `seq` + 1. Заметку с меньшим `seq`, чем уже
    /// известный, устройство не применяет: сервер вернул старое.
    pub seq: u64,
    /// Какое устройство правило.
    pub device: DeviceId,
    /// Дополнительные сведения о заметке.
    pub ext: Vec<Ext>,
}

impl Note {
    /// Одинаково ли содержимое. Кто, когда и какой по счёту правкой его
    /// записал, не важно.
    pub fn same_content(&self, other: &Note) -> bool {
        self.deleted == other.deleted && self.lines == other.lines && self.ext == other.ext
    }

    /// Файлы заметки по порядку строк.
    pub fn files(&self) -> impl Iterator<Item = NoteFile> + '_ {
        self.lines.iter().filter_map(Line::file)
    }

    /// Папка, в которой лежит заметка. Самой папки может уже не быть.
    pub fn folder(&self) -> Option<NoteId> {
        self.ext_get(note_ext::FOLDER)
    }

    pub fn set_folder(&mut self, folder: Option<NoteId>) {
        match folder {
            Some(id) => self.ext_set(note_ext::FOLDER, &id),
            None => self.ext.retain(|e| e.tag != note_ext::FOLDER),
        }
    }

    /// Имя, если это запись папки, а не заметка.
    pub fn folder_name(&self) -> Option<String> {
        self.ext_get(note_ext::FOLDER_NAME)
            .filter(|n: &String| self.deleted && !n.is_empty())
    }

    /// Отличается ли содержимое не больше чем папкой.
    fn same_but_folder(&self, other: &Note) -> bool {
        let rest = |n: &Note| {
            let mut n = n.clone();
            n.set_folder(None);
            n
        };
        rest(self).same_content(&rest(other))
    }

    /// Сколько займёт запечатанная заметка (предел — [`MAX_NOTE_BYTES`]).
    pub fn sealed_len(&self) -> Result<usize, NoteError> {
        let plain = postcard::to_stdvec(self).map_err(|_| NoteError::Seal)?;
        Ok(plain.len() + NONCE + TAG)
    }

    fn check(&self) -> Result<(), NoteError> {
        let mut seen = HashSet::with_capacity(self.lines.len());
        if (self.deleted && !self.lines.is_empty()) || !self.lines.iter().all(|l| seen.insert(l.id))
        {
            return Err(NoteError::Invalid);
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NoteError {
    #[error("не удалось получить случайные байты от ОС")]
    Random,
    #[error("заметка не зашифровалась")]
    Seal,
    #[error("заметка не расшифровалась: чужой ключ или данные подменены")]
    Open,
    #[error("заметка расшифровалась, но не разобралась")]
    Decode,
    #[error("в заметке повторяются id строк или у удалённой остались строки")]
    Invalid,
    #[error("заметка больше допустимого размера")]
    TooLarge,
}

fn aad(group: &GroupId, note: &NoteId) -> Vec<u8> {
    [AAD_NOTE, &group.0, &note.0].concat()
}

impl GroupKey {
    fn note_key(&self) -> XChaCha20Poly1305 {
        let hk = Hkdf::<Sha256>::new(None, &self.0);
        let mut k = [0u8; 32];
        hk.expand(INFO_NOTE_KEY, &mut k)
            .expect("32 байта — допустимая длина для HKDF-SHA256");
        XChaCha20Poly1305::new_from_slice(&k).expect("ключ ровно 32 байта")
    }

    fn seal_note_in(
        &self,
        group: &GroupId,
        id: &NoteId,
        note: &Note,
    ) -> Result<Vec<u8>, NoteError> {
        note.check()?;
        let plain = postcard::to_stdvec(note).map_err(|_| NoteError::Seal)?;
        if plain.len() + NONCE + TAG > MAX_NOTE_BYTES {
            return Err(NoteError::TooLarge);
        }
        let mut nonce = [0u8; NONCE];
        getrandom::fill(&mut nonce).map_err(|_| NoteError::Random)?;
        let payload = Payload {
            msg: &plain,
            aad: &aad(group, id),
        };
        let ct = self
            .note_key()
            .encrypt(&XNonce::from(nonce), payload)
            .map_err(|_| NoteError::Seal)?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Запечатать заметку `id` для сервера.
    pub fn seal_note(&self, id: &NoteId, note: &Note) -> Result<Vec<u8>, NoteError> {
        self.seal_note_in(&self.group_id(), id, note)
    }

    /// Открыть заметку `id`, пришедшую с сервера.
    pub fn open_note(&self, id: &NoteId, sealed: &[u8]) -> Result<Note, NoteError> {
        if sealed.len() > MAX_NOTE_BYTES {
            return Err(NoteError::TooLarge);
        }
        if sealed.len() < NONCE + TAG {
            return Err(NoteError::Open);
        }
        let (nonce, ct) = sealed.split_at(NONCE);
        let nonce: [u8; NONCE] = nonce.try_into().expect("ровно 24 байта");
        let payload = Payload {
            msg: ct,
            aad: &aad(&self.group_id(), id),
        };
        let plain = self
            .note_key()
            .decrypt(&XNonce::from(nonce), payload)
            .map_err(|_| NoteError::Open)?;
        let note = match postcard::take_from_bytes::<Note>(&plain) {
            Ok((note, [])) => note,
            _ => return Err(NoteError::Decode),
        };
        note.check()?;
        Ok(note)
    }
}

/// Трёхстороннее слияние: `mine` — своя правка поверх `base`, `theirs` —
/// то, что тем временем приняли на сервере. `base: None` — общей версии нет.
/// Часы устройств не участвуют.
///
/// - Поле, которое менял кто-то один, берётся у него. Текст, который меняли
///   оба, остаётся у `theirs`, а свой вариант встаёт следующей строкой с
///   меткой [`line_ext::CONFLICT`]. По остальным полям выигрывает `theirs`.
/// - Удалённая одним и изменённая другим строка (и заметка) остаётся.
///
/// `seq` результата больше обоих, автор и время — из `mine`.
pub fn merge(base: Option<&Note>, mine: &Note, theirs: &Note) -> Result<Note, NoteError> {
    let mut out = Note {
        lines: Vec::new(),
        deleted: false,
        at_ms: mine.at_ms,
        seq: mine.seq.max(theirs.seq).saturating_add(1),
        device: mine.device,
        ext: Vec::new(),
    };
    if mine.deleted && theirs.deleted {
        // Так выглядят и папки: их метки сливаются по одной.
        out.deleted = true;
        out.ext = merge_ext(base.map_or(&[], |b| &b.ext), &mine.ext, &theirs.ext);
        return Ok(out);
    }
    if mine.deleted || theirs.deleted {
        let (gone, kept) = if mine.deleted {
            (mine, theirs)
        } else {
            (theirs, mine)
        };
        // Удаление проходит, если вторая сторона заметку с тех пор не меняла.
        // Перекладывание в папку не в счёт.
        let src = if base.is_some_and(|b| b.same_but_folder(kept)) {
            gone
        } else {
            kept
        };
        out.deleted = src.deleted;
        out.lines = src.lines.clone();
        out.ext = src.ext.clone();
        return Ok(out);
    }

    let by_id =
        |n: &Note| -> HashMap<LineId, Line> { n.lines.iter().map(|l| (l.id, l.clone())).collect() };
    let b = base.map(by_id).unwrap_or_default();
    let (m, t) = (by_id(mine), by_id(theirs));

    let mut merged: HashMap<LineId, Line> = HashMap::new();
    let mut variants: HashMap<LineId, Line> = HashMap::new();
    for (id, l) in &t {
        match (b.get(id), m.get(id)) {
            (base, Some(my)) => {
                let (line, variant) = merge_line(base, my, l, mine.device)?;
                merged.insert(*id, line);
                if let Some(v) = variant {
                    variants.insert(*id, v);
                }
            }
            // У себя строку удалили, а там не трогали.
            (Some(base), None) if base == l => {}
            (_, None) => {
                merged.insert(*id, l.clone());
            }
        }
    }
    for (id, l) in m.iter().filter(|(id, _)| !t.contains_key(id)) {
        // Там удалили, а у себя не трогали.
        if b.get(id) != Some(l) {
            merged.insert(*id, l.clone());
        }
    }

    for id in merge_order(base, mine, theirs) {
        out.lines.extend(merged.remove(&id));
        out.lines.extend(variants.remove(&id));
    }
    out.ext = merge_ext(base.map_or(&[], |b| &b.ext), &mine.ext, &theirs.ext);
    Ok(out)
}

/// Значение, которое менял кто-то один; если оба — `theirs`.
fn pick<T: PartialEq>(base: Option<T>, mine: T, theirs: T) -> T {
    if base.is_some_and(|b| b == theirs) {
        mine
    } else {
        theirs
    }
}

/// Слить строку. Второе — свой вариант текста, если его меняли оба.
fn merge_line(
    base: Option<&Line>,
    mine: &Line,
    theirs: &Line,
    device: DeviceId,
) -> Result<(Line, Option<Line>), NoteError> {
    let base_text = base.map(|b| b.text.as_str());
    let line = Line {
        id: theirs.id,
        kind: pick(base.map(|b| b.kind), mine.kind, theirs.kind),
        text: pick(base_text, &mine.text, &theirs.text).to_string(),
        done: pick(base.map(|b| b.done), mine.done, theirs.done),
        ext: merge_ext(base.map_or(&[], |b| &b.ext), &mine.ext, &theirs.ext),
    };
    let conflict = mine.text != theirs.text
        && base_text != Some(mine.text.as_str())
        && base_text != Some(theirs.text.as_str());
    if !conflict {
        return Ok((line, None));
    }
    let mut variant = Line {
        id: LineId::random()?,
        text: mine.text.clone(),
        ..line.clone()
    };
    variant.ext_set(line_ext::CONFLICT, &device);
    // Напоминание остаётся у одной строки: с двух оно сработало бы дважды.
    variant
        .ext
        .retain(|e| !matches!(e.tag, line_ext::DUE | line_ext::SNOOZE));
    Ok((line, Some(variant)))
}

/// Слить метки: каждая метка — отдельное поле, незнакомые тоже.
fn merge_ext(base: &[Ext], mine: &[Ext], theirs: &[Ext]) -> Vec<Ext> {
    fn by_tag(list: &[Ext]) -> BTreeMap<u16, Vec<&Ext>> {
        let mut m: BTreeMap<u16, Vec<&Ext>> = BTreeMap::new();
        for e in list {
            m.entry(e.tag).or_default().push(e);
        }
        m
    }
    if mine == theirs {
        return theirs.to_vec();
    }
    let (b, m, t) = (by_tag(base), by_tag(mine), by_tag(theirs));
    let tags: std::collections::BTreeSet<u16> = m.keys().chain(t.keys()).copied().collect();
    let mut out = Vec::new();
    for tag in tags {
        let (m, t) = (m.get(&tag), t.get(&tag));
        // Общей версии у метки нет: добавленное одной стороной не удаление.
        let v = match (b.get(&tag), m, t) {
            (None, Some(_), None) => m,
            (b, m, t) => pick(Some(b), m, t),
        };
        out.extend(v.into_iter().flatten().map(|e| (*e).clone()));
    }
    out
}

/// Порядок всех строк обеих сторон (и удалённых). Основа — `theirs`, а если
/// переставлял строки только `mine`, то он.
fn merge_order(base: Option<&Note>, mine: &Note, theirs: &Note) -> Vec<LineId> {
    let ids = |n: &Note| -> Vec<LineId> { n.lines.iter().map(|l| l.id).collect() };
    let b = base.map(ids).unwrap_or_default();
    // Удалённые строки возвращаются на свои места: по ним видно, где стояли
    // соседи, даже если общих живых строк у сторон не осталось.
    let (m, t) = (weave(&ids(mine), &b), weave(&ids(theirs), &b));
    let in_base: HashSet<LineId> = b.iter().copied().collect();
    let theirs_moved = !t.iter().filter(|i| in_base.contains(i)).eq(b.iter());
    if base.is_some() && !theirs_moved {
        weave(&m, &t)
    } else {
        weave(&t, &m)
    }
}

/// `main`, в который вставлены строки `other`, которых в нём нет: каждая
/// после своего прежнего соседа.
fn weave(main: &[LineId], other: &[LineId]) -> Vec<LineId> {
    let main_set: HashSet<LineId> = main.iter().copied().collect();
    let other_set: HashSet<LineId> = other.iter().copied().collect();
    // Новые строки `other` под общей строкой, после которой они стоят
    // (`None` — в начале).
    let mut after: HashMap<Option<LineId>, Vec<LineId>> = HashMap::new();
    let mut anchor = None;
    for id in other {
        if main_set.contains(id) {
            anchor = Some(*id);
        } else {
            after.entry(anchor).or_default().push(*id);
        }
    }
    let mut out = Vec::with_capacity(main.len() + other.len());
    let mut waiting = after.remove(&None).unwrap_or_default();
    for id in main {
        // Обе стороны дописали в одно место: сначала строки `main`.
        if other_set.contains(id) {
            out.append(&mut waiting);
            waiting = after.remove(&Some(*id)).unwrap_or_default();
        }
        out.push(*id);
    }
    out.append(&mut waiting);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: DeviceId = DeviceId([1; 32]);
    const B: DeviceId = DeviceId([2; 32]);

    fn line(id: u8, text: &str) -> Line {
        Line {
            id: LineId([id; 8]),
            kind: kind::TASK,
            text: text.into(),
            done: false,
            ext: vec![],
        }
    }

    fn note(device: DeviceId, seq: u64, lines: &[(u8, &str)]) -> Note {
        Note {
            lines: lines.iter().map(|(i, t)| line(*i, t)).collect(),
            deleted: false,
            at_ms: 1_798_000_000_000,
            seq,
            device,
            ext: vec![],
        }
    }

    fn texts(n: &Note) -> Vec<&str> {
        n.lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn seal_roundtrip_and_binding() {
        let key = GroupKey::generate().unwrap();
        let (id, other) = (NoteId::random().unwrap(), NoteId::random().unwrap());
        let mut n = note(A, 1, &[(1, "убраться в комнате")]);
        // Незнакомые вид строки и метка доходят как есть.
        n.lines[0].kind = 900;
        n.lines[0].ext.push(Ext {
            tag: 901,
            data: vec![1, 2, 3],
        });
        let s = key.seal_note(&id, &n).unwrap();
        assert_eq!(key.open_note(&id, &s).unwrap(), n);
        let needle = "убраться".as_bytes();
        assert!(!s.windows(needle.len()).any(|w| w == needle));

        assert_eq!(key.open_note(&other, &s), Err(NoteError::Open));
        let foreign = key.seal_note_in(&GroupId([9; 32]), &id, &n).unwrap();
        assert_eq!(key.open_note(&id, &foreign), Err(NoteError::Open));
        assert_eq!(
            GroupKey::generate().unwrap().open_note(&id, &s),
            Err(NoteError::Open)
        );
        assert_eq!(key.open_note(&id, &s[..10]), Err(NoteError::Open));
        let mut bad = s.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(key.open_note(&id, &bad), Err(NoteError::Open));
    }

    #[test]
    fn size_and_shape_limits() {
        let key = GroupKey::generate().unwrap();
        let id = NoteId::random().unwrap();
        let big = "x".repeat(MAX_NOTE_BYTES);
        assert_eq!(
            key.seal_note(&id, &note(A, 1, &[(1, &big)])),
            Err(NoteError::TooLarge)
        );
        assert_eq!(
            key.open_note(&id, &vec![0; MAX_NOTE_BYTES + 1]),
            Err(NoteError::TooLarge)
        );
        assert_eq!(
            key.seal_note(&id, &note(A, 1, &[(1, "a"), (1, "b")])),
            Err(NoteError::Invalid)
        );
        let mut gone = note(A, 1, &[(1, "a")]);
        gone.deleted = true;
        assert_eq!(key.seal_note(&id, &gone), Err(NoteError::Invalid));
    }

    #[test]
    fn independent_edits_merge() {
        let base = note(A, 1, &[(1, "сервер"), (2, "уборка")]);
        let mut mine = note(A, 2, &[(1, "обновить сервер"), (2, "уборка")]);
        mine.ext.push(Ext {
            tag: 7,
            data: vec![7],
        });
        let mut theirs = note(B, 5, &[(1, "сервер"), (2, "уборка"), (3, "плед")]);
        theirs.lines[0].done = true;
        theirs.lines[0].ext.push(Ext {
            tag: 8,
            data: vec![8],
        });
        let r = merge(Some(&base), &mine, &theirs).unwrap();
        assert_eq!(texts(&r), ["обновить сервер", "уборка", "плед"]);
        assert!(r.lines[0].done);
        assert_eq!(r.lines[0].ext[0].tag, 8);
        assert_eq!(r.ext, mine.ext);
        assert_eq!((r.seq, r.device), (6, A));
    }

    #[test]
    fn same_line_edited_twice_keeps_both() {
        let base = note(A, 1, &[(1, "настолка"), (2, "плед")]);
        let mine = note(A, 2, &[(1, "настолка и кофе"), (2, "плед")]);
        let theirs = note(B, 2, &[(1, "настолка на четверых"), (2, "плед")]);
        let r = merge(Some(&base), &mine, &theirs).unwrap();
        assert_eq!(
            texts(&r),
            ["настолка на четверых", "настолка и кофе", "плед"]
        );
        assert_eq!(r.lines[1].ext_get(line_ext::CONFLICT), Some(A));
        assert_ne!(r.lines[0].id, r.lines[1].id);
        // Срок поменяли там, текст — оба: срок остаётся у одной строки.
        let due = Due {
            minutes: 29_700_000,
            time: true,
            repeat: repeat::NONE,
            day: 0,
        };
        let mut dated = theirs.clone();
        dated.lines[0].ext_set(line_ext::DUE, &due);
        let d = merge(Some(&base), &mine, &dated).unwrap();
        assert_eq!(d.lines[0].ext_get(line_ext::DUE), Some(due));
        assert_eq!(d.lines[1].ext_get::<Due>(line_ext::DUE), None);
        // Повторное слияние того же результата новых вариантов не плодит.
        let again = merge(Some(&theirs), &r, &theirs).unwrap();
        assert_eq!(again.lines, r.lines);
        // Одинаковая правка на обоих — не конфликт.
        let r = merge(Some(&base), &mine, &mine).unwrap();
        assert_eq!(r.lines, mine.lines);
        // Без общей версии разные тексты тоже остаются оба.
        assert_eq!(merge(None, &mine, &theirs).unwrap().lines.len(), 3);
    }

    #[test]
    fn deleted_line_survives_only_if_edited() {
        let base = note(A, 1, &[(1, "a"), (2, "b"), (3, "c"), (4, "d")]);
        // Свои удаления: 1 (там не трогали) и 2 (там поменяли).
        let mine = note(A, 2, &[(3, "c"), (4, "d2")]);
        // Чужие удаления: 3 (у себя не трогали) и 4 (у себя поменяли).
        let theirs = note(B, 2, &[(1, "a"), (2, "b2")]);
        let r = merge(Some(&base), &mine, &theirs).unwrap();
        assert_eq!(texts(&r), ["b2", "d2"]);
    }

    #[test]
    fn order_follows_the_side_that_moved() {
        let base = note(A, 1, &[(1, "a"), (2, "b"), (3, "c")]);
        let moved = note(A, 2, &[(3, "c"), (1, "a"), (2, "b")]);
        let added = note(B, 2, &[(1, "a"), (9, "new"), (2, "b"), (3, "c")]);
        let want = ["c", "a", "new", "b"];
        assert_eq!(
            texts(&merge(Some(&base), &moved, &added).unwrap()),
            want,
            "переставил я"
        );
        assert_eq!(
            texts(&merge(Some(&base), &added, &moved).unwrap()),
            want,
            "переставили там"
        );
        // Оба дописали в конец и в начало: ничего не теряется.
        let m = note(A, 2, &[(4, "m0"), (1, "a"), (2, "b"), (3, "c"), (5, "m1")]);
        let t = note(B, 2, &[(6, "t0"), (1, "a"), (2, "b"), (3, "c"), (7, "t1")]);
        assert_eq!(
            texts(&merge(Some(&base), &m, &t).unwrap()),
            ["m0", "t0", "a", "b", "c", "m1", "t1"]
        );
    }

    #[test]
    fn deleted_note_comes_back_only_if_edited() {
        let base = note(A, 1, &[(1, "a")]);
        let mut gone = note(B, 2, &[]);
        gone.deleted = true;
        assert!(merge(Some(&base), &base, &gone).unwrap().deleted);
        assert!(merge(Some(&base), &gone, &base).unwrap().deleted);
        let edited = note(A, 2, &[(1, "a2")]);
        for (m, t) in [(&edited, &gone), (&gone, &edited)] {
            let r = merge(Some(&base), m, t).unwrap();
            assert!(!r.deleted);
            assert_eq!(texts(&r), ["a2"]);
        }
        assert!(merge(Some(&base), &gone, &gone).unwrap().deleted);
    }

    #[test]
    fn ext_removal_wins_over_untouched() {
        let e = |tag, v| Ext { tag, data: vec![v] };
        let base = [e(1, 1), e(2, 1)];
        // Одну метку сняли у себя, вторую поменяли там.
        assert_eq!(merge_ext(&base, &[e(2, 1)], &[e(1, 1), e(2, 2)]), [e(2, 2)]);
        assert_eq!(merge_ext(&[], &[e(1, 1)], &[e(2, 1)]), [e(1, 1), e(2, 1)]);
    }

    /// Файл переживает правку из версии, которая вида строки не знает: она
    /// вернёт вид и метки как есть, а поменять может только текст.
    #[test]
    fn file_line_survives_unknown_editor() {
        let f = NoteFile {
            name: "план.png".into(),
            size: 10,
            is_dir: false,
            width: 4,
            height: 3,
            blob: BlobId([5; 16]),
            blob_size: 10,
        };
        let mut l = Line::new_file(&f).unwrap();
        assert_eq!(l.text, "план.png");
        l.text = "другое имя".into();
        assert_eq!(l.file(), Some(f));
        l.kind = kind::TEXT;
        assert_eq!(l.file(), None);
    }

    #[test]
    fn folder_merges_apart_from_text() {
        let work = Some(NoteId([9; 16]));
        let base = note(A, 1, &[(1, "a")]);
        let mut moved = base.clone();
        moved.set_folder(work);
        let mut typed = base.clone();
        typed.lines[0].text = "b".into();
        for (m, t) in [(&moved, &typed), (&typed, &moved)] {
            let r = merge(Some(&base), m, t).unwrap();
            assert_eq!((texts(&r), r.folder()), (vec!["b"], work));
        }
        // Удалённую заметку перекладывание не возвращает, а правка возвращает.
        let gone = Note {
            deleted: true,
            lines: vec![],
            ..base.clone()
        };
        assert!(merge(Some(&base), &moved, &gone).unwrap().deleted);
        assert!(merge(Some(&base), &gone, &moved).unwrap().deleted);
        moved.lines[0].text = "d".into();
        let r = merge(Some(&base), &moved, &gone).unwrap();
        assert_eq!((r.deleted, r.folder()), (false, work));
    }

    /// Одно устройство переименовало папку, другое в это время её освежило.
    #[test]
    fn folder_record_keeps_new_name() {
        let mut base = note(A, 1, &[]);
        base.deleted = true;
        base.ext_set(note_ext::FOLDER_NAME, &"Дом");
        let mut named = base.clone();
        named.ext_set(note_ext::FOLDER_NAME, &"Дача");
        let mut fresh = base.clone();
        fresh.ext_set(note_ext::FOLDER_KEEP, &5i64);
        for (m, t) in [(&named, &fresh), (&fresh, &named)] {
            let r = merge(Some(&base), m, t).unwrap();
            assert_eq!(r.folder_name().as_deref(), Some("Дача"));
            assert_eq!(r.ext_get(note_ext::FOLDER_KEEP), Some(5i64));
        }
    }
}
