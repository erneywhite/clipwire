//! Заметки в движке: страницы `NotesSince`, рассылка `NoteChanged`, отправка
//! своих правок с CAS по `rev`. Что с чем сливать, решает `crate::notes`,
//! здесь только обмен с сервером.
//!
//! Правка уходит не сразу, а через [`QUIET`] после последней: человек
//! печатает, и каждая буква иначе становилась бы правкой группы. При
//! остановке движка всё неотправленное уходит без паузы.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use clipwire_core::note::NoteError;
use clipwire_core::proto::io::write_msg;
use clipwire_core::proto::{ClientMsg, NoteFail, NoteFilesStatus, NoteRecord, ServerMsg};
use clipwire_core::{BlobId, GroupKey, Note, NoteId};

use super::{Engine, Event};
use crate::i18n::{tr, trf};
use crate::notes::{Incoming, Notes, Page};

/// Сколько ждать тишины перед отправкой правки.
const QUIET: Duration = Duration::from_secs(2);
/// Сколько правок может ждать ответа одновременно.
const MAX_BUSY: usize = 64;
/// После стольких отказов подряд правка ждёт следующей сессии: это уже не
/// гонка устройств, а ошибка.
const MAX_REJECTS: u32 = 5;

/// Заметки в одной сессии.
#[derive(Default)]
pub(super) struct NoteSession {
    /// Спрошена страница, ответа ещё нет.
    pulling: bool,
    /// Первые страницы сессии пришли: можно слать свои правки.
    pub(super) ready: bool,
    /// Когда отправлять свои правки.
    pub(super) due: Option<Instant>,
    /// Отправлено и ещё без ответа.
    busy: HashMap<NoteId, Note>,
    /// Сервер не принял в таком виде: повторять, только если заметку
    /// поменяют.
    refused: HashMap<NoteId, Note>,
    rejects: HashMap<NoteId, u32>,
    /// Сервер хранит файлы заметок (`clipwire/15`).
    files: bool,
    /// Отправленные списки файлов (`NoteFiles`), ответа ещё нет или правка устарела.
    lists: HashMap<NoteId, (u64, Vec<BlobId>)>,
    /// Сообщения сервера, ещё не разобранные: разбор пишет на диск.
    inbox: VecDeque<ServerMsg>,
    out: Vec<ClientMsg>,
}

pub(super) fn is_note_msg(m: &ServerMsg) -> bool {
    matches!(
        m,
        ServerMsg::Notes { .. }
            | ServerMsg::NoteChanged(_)
            | ServerMsg::NoteAccepted { .. }
            | ServerMsg::NoteRejected { .. }
            | ServerMsg::NoteFailed { .. }
            | ServerMsg::NoteFilesDone { .. }
    )
}

/// Почему заметка не ушла в группу, для человека.
fn fail_text(reason: &NoteFail) -> String {
    let mb = |b: u64| format!("{:.0}", b as f64 / (1024.0 * 1024.0));
    match reason {
        NoteFail::TooMany { max } => trf(
            "На сервере уже {max} заметок группы, больше нельзя: заметка осталась только здесь",
            &[("max", max)],
        ),
        NoteFail::NoSpace { max } => trf(
            "Заметки заняли всё место на сервере ({mb} МБ): правка осталась только здесь",
            &[("mb", &mb(*max))],
        ),
        NoteFail::TooLarge { max } => trf(
            "Заметка больше {kb} КБ: правка осталась только здесь",
            &[("kb", &(max / 1024))],
        ),
        NoteFail::Invalid(e) => trf("Сервер не принял заметку: {e}", &[("e", e)]),
    }
}

fn open(key: &GroupKey, r: NoteRecord) -> Incoming {
    let note = match key.open_note(&r.note_id, &r.body) {
        // Открытый признак обязан совпадать с запечатанным.
        Ok(n) if n.deleted != r.live => Some(n),
        Ok(_) => {
            tracing::warn!(note = ?r.note_id, "признак удаления заметки подменён, пропускаю");
            None
        }
        Err(e) => {
            tracing::warn!(note = ?r.note_id, "заметка не открылась: {e}");
            None
        }
    };
    Incoming {
        id: r.note_id,
        rev: r.rev,
        note,
    }
}

impl Engine {
    /// Синхронизировать заметки группы.
    pub fn with_notes(mut self, notes: Arc<Notes>) -> Self {
        notes.set_device(self.device);
        self.notes = Some(notes);
        self
    }

    /// Работа с файлами заметок — вне потока движка.
    async fn on_notes<R: Send + 'static>(
        &self,
        f: impl FnOnce(&Notes) -> R + Send + 'static,
    ) -> Option<R> {
        let notes = self.notes.clone()?;
        tokio::task::spawn_blocking(move || f(&notes)).await.ok()
    }

    /// Начало сессии: спросить страницы с курсора.
    pub(super) fn notes_start(&mut self, supported: bool, files: bool) {
        self.ns = NoteSession {
            files,
            ..Default::default()
        };
        if let Some(n) = &self.notes {
            let group = self.state.invite.group_key.group_id();
            n.files.session(group.0, files);
            n.refresh_folders(crate::history::now_ms());
        }
        if supported && self.notes.is_some() {
            self.note_pull();
        }
    }

    fn note_pull(&mut self) {
        if let Some(n) = &self.notes
            && !std::mem::replace(&mut self.ns.pulling, true)
        {
            let rev = n.cursor();
            self.ns.out.push(ClientMsg::NotesSince { rev });
        }
    }

    /// Появилась своя правка: отправить после паузы.
    pub(super) fn note_edited(&mut self) {
        self.ns.due = Some(Instant::now() + QUIET);
    }

    pub(super) fn note_inbox(&mut self, m: ServerMsg) {
        self.ns.inbox.push_back(m);
    }

    /// Разобрать пришедшее, отправить собранное и, если пора (`now` — не
    /// ждать паузы), свои правки.
    pub(super) async fn note_send(
        &mut self,
        key: &GroupKey,
        send: &mut iroh::endpoint::SendStream,
        now: bool,
    ) -> Result<()> {
        while let Some(m) = self.ns.inbox.pop_front() {
            self.note_msg(key, m).await;
        }
        if self.ns.ready && (now || self.ns.due.is_some_and(|t| t <= Instant::now())) {
            self.ns.due = None;
            self.note_flush(key).await;
        }
        for m in std::mem::take(&mut self.ns.out) {
            write_msg(send, &m).await?;
        }
        Ok(())
    }

    /// Счёт правок начат заново: сессия тоже. Ответы на уже отправленное
    /// придут к заметкам, которых в `busy` нет, и пропустятся.
    fn note_restart(&mut self) {
        if let Some(n) = &self.notes {
            n.files.set_settled(false);
        }
        let inbox = std::mem::take(&mut self.ns.inbox);
        self.ns = NoteSession {
            inbox,
            files: self.ns.files,
            ..Default::default()
        };
        self.note_pull();
    }

    async fn note_msg(&mut self, key: &GroupKey, m: ServerMsg) {
        match m {
            ServerMsg::Notes {
                epoch,
                records,
                more,
            } => {
                self.ns.pulling = false;
                let more = more && !records.is_empty();
                let key = key.clone();
                let page = self
                    .on_notes(move |n| {
                        let list = records.into_iter().map(|r| open(&key, r)).collect();
                        n.page(epoch, list)
                    })
                    .await;
                match page {
                    Some(Page::Restarted) => self.note_restart(),
                    Some(Page::Applied { changed, .. }) => {
                        self.notes_changed(changed);
                        if more {
                            self.note_pull();
                        } else {
                            self.ns.ready = true;
                            self.on_notes(|n| n.files.set_settled(true)).await;
                            self.ns.due = Some(Instant::now());
                        }
                    }
                    None => {}
                }
            }
            ServerMsg::NoteChanged(rec) => {
                self.times.mark_received();
                let key = key.clone();
                let res = self.on_notes(move |n| n.broadcast(open(&key, rec))).await;
                if let Some((changed, gap)) = res {
                    self.notes_changed(changed);
                    if gap {
                        self.note_pull();
                    }
                    // Правка могла слиться со своей ещё не отправленной.
                    self.ns.due.get_or_insert_with(Instant::now);
                }
            }
            ServerMsg::NoteAccepted { note_id, rev } => {
                self.ns.rejects.remove(&note_id);
                let Some(sent) = self.ns.busy.remove(&note_id) else {
                    return;
                };
                let ok = self
                    .on_notes(move |n| n.accepted(&note_id, rev, sent))
                    .await;
                if ok == Some(false) {
                    self.note_restart();
                    return;
                }
                // Заметка стала «на сервере».
                self.notes_changed(true);
                self.note_answered();
            }
            ServerMsg::NoteRejected { note_id, current } => {
                let Some(sent) = self.ns.busy.remove(&note_id) else {
                    return;
                };
                let tries = self.ns.rejects.entry(note_id).or_default();
                *tries += 1;
                let stop = *tries >= MAX_REJECTS;
                let key = key.clone();
                let res = self
                    .on_notes(move |n| n.rejected(&note_id, current.map(|r| open(&key, r))))
                    .await;
                match res {
                    Some((false, _)) => {
                        self.note_restart();
                        return;
                    }
                    Some((true, changed)) => self.notes_changed(changed),
                    None => {}
                }
                if stop {
                    tracing::warn!(note = ?note_id, "сервер всё время отказывает заметке, жду новой правки");
                    let now = self.notes.as_ref().and_then(|n| n.get(&note_id));
                    self.ns
                        .refused
                        .insert(note_id, now.map_or(sent, |v| v.note));
                    self.ns.rejects.remove(&note_id);
                }
                self.note_answered();
            }
            ServerMsg::NoteFailed { note_id, reason } => {
                let Some(sent) = self.ns.busy.remove(&note_id) else {
                    return;
                };
                self.note_refused(note_id, sent, &reason);
                self.note_answered();
            }
            ServerMsg::NoteFilesDone {
                note_id,
                rev,
                status,
            } => {
                if self.ns.lists.get(&note_id).is_none_or(|l| l.0 != rev) {
                    return;
                }
                let blobs = (self.ns.lists.remove(&note_id)).map_or(Vec::new(), |l| l.1);
                match status {
                    NoteFilesStatus::Saved { missing } => {
                        self.on_notes(move |n| n.files.set_listed(note_id, blobs, &missing))
                            .await;
                        // Пока ждали ответа, заметку могли поменять ещё раз.
                        self.note_answered();
                    }
                    // Новая правка уже в пути, список уйдёт к ней.
                    NoteFilesStatus::Stale => {
                        self.ns.lists.insert(note_id, (rev, blobs));
                    }
                    NoteFilesStatus::Failed(why) => {
                        tracing::warn!(note = ?note_id, "сервер не принял файлы заметки: {why}");
                        let text = match &why {
                            NoteFail::NoSpace { .. } => tr("На сервере не хватило места под файлы заметки: они остались только здесь").to_string(),
                            why => fail_text(why),
                        };
                        let why = text.clone();
                        self.on_notes(move |n| n.files.set_refused(note_id, blobs, why))
                            .await;
                        self.emit(Event::NoteFailed(text));
                        self.notes_changed(true);
                    }
                }
            }
            _ => {}
        }
    }

    /// Место в очереди освободилось. Паузу перед новой правкой не сокращает:
    /// `due` уже стоит, если человек печатает.
    fn note_answered(&mut self) {
        self.ns.due.get_or_insert_with(Instant::now);
    }

    fn notes_changed(&self, changed: bool) {
        if changed {
            self.emit(Event::NotesChanged);
        }
    }

    fn note_refused(&mut self, id: NoteId, sent: Note, reason: &NoteFail) {
        tracing::warn!(note = ?id, "заметка не ушла в группу: {reason}");
        self.emit(Event::NoteFailed(fail_text(reason)));
        self.ns.refused.insert(id, sent);
    }

    async fn note_flush(&mut self, key: &GroupKey) {
        let Some(notes) = self.notes.clone() else {
            return;
        };
        let free = MAX_BUSY.saturating_sub(self.ns.busy.len());
        for (id, base_rev, note) in notes.outgoing(&self.ns.busy, &self.ns.refused, free) {
            let body = match key.seal_note(&id, &note) {
                Ok(b) => b,
                Err(e) => {
                    // Слились две большие правки, и вместе они не влезли.
                    let reason = match e {
                        NoteError::TooLarge => NoteFail::TooLarge {
                            max: clipwire_core::note::MAX_NOTE_BYTES as u64,
                        },
                        e => NoteFail::Invalid(e.to_string()),
                    };
                    self.note_refused(id, note, &reason);
                    continue;
                }
            };
            self.ns.out.push(ClientMsg::NoteSet {
                note_id: id,
                base_rev,
                live: !note.deleted,
                body,
            });
            self.ns.busy.insert(id, note);
        }
        if !self.ns.files {
            return;
        }
        let lists = notes.unlisted();
        let held: Vec<NoteId> = (lists.iter().filter(|l| !l.2.is_empty()))
            .map(|l| l.0)
            .collect();
        self.on_notes(move |n| n.files.listing(&held)).await;
        for (note_id, rev, blobs) in lists {
            let l = (rev, blobs);
            if self.ns.busy.contains_key(&note_id) || self.ns.lists.get(&note_id) == Some(&l) {
                continue;
            }
            self.ns.out.push(ClientMsg::NoteFiles {
                note_id,
                rev,
                blobs: l.1.clone(),
            });
            self.ns.lists.insert(note_id, l);
        }
    }
}
