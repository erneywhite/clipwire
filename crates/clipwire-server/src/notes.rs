//! Правка заметки от устройства (`ClientMsg::NoteSet`, `clipwire/14`):
//! проверка размера, запись (`store/notes.rs`), ответ отправителю и рассылка
//! `NoteChanged` остальным соединениям группы по `clipwire/14`.

use std::sync::Arc;

use anyhow::Result;
use clipwire_core::note::MAX_NOTE_BYTES;
use clipwire_core::proto::{NoteFail, NoteFilesStatus, NoteRecord, ServerMsg};
use clipwire_core::{BlobId, GroupId, NoteId};

use crate::session::{Shared, now_ms};
use crate::store::{NoteFilesOutcome, NoteOutcome, NoteWrite};

/// Предел записи об удалённой заметке: в ней нет строк. Запас — на метки
/// будущих версий.
const MAX_DELETED_BYTES: usize = 1024;

/// Обработать `NoteSet`. Возвращает ответ отправителю (`None` — ключ группы
/// сменён, соединение и так закроется по `kick`).
pub fn set(
    shared: &Arc<Shared>,
    group: &GroupId,
    conn_id: u64,
    w: &NoteWrite<'_>,
) -> Result<Option<ServerMsg>> {
    let note_id = w.note_id;
    let failed = |reason| Ok(Some(ServerMsg::NoteFailed { note_id, reason }));
    let max = if w.live {
        MAX_NOTE_BYTES
    } else {
        MAX_DELETED_BYTES
    };
    if w.body.is_empty() {
        return failed(NoteFail::Invalid("пустая заметка".into()));
    }
    if w.body.len() > max {
        return failed(NoteFail::TooLarge { max: max as u64 });
    }
    let q = shared.note_quota();
    let (outcome, freed) = shared.store.set_note(group, w, now_ms(), q)?;
    remove(shared, group, freed);
    match outcome {
        NoteOutcome::Accepted { rev } => {
            let rec = NoteRecord {
                note_id,
                rev,
                live: w.live,
                body: w.body.to_vec(),
            };
            let n = shared
                .hub
                .broadcast_notes(group, conn_id, ServerMsg::NoteChanged(rec));
            tracing::debug!(receivers = n, rev, "заметка сохранена");
            Ok(Some(ServerMsg::NoteAccepted { note_id, rev }))
        }
        NoteOutcome::Stale(current) => Ok(Some(ServerMsg::NoteRejected { note_id, current })),
        NoteOutcome::TooMany => failed(NoteFail::TooMany { max: q.max_records }),
        NoteOutcome::NoSpace => failed(NoteFail::NoSpace { max: q.max_bytes }),
        NoteOutcome::ServerFull => failed(NoteFail::NoSpace {
            max: q.max_total_bytes,
        }),
        NoteOutcome::Rotated => Ok(None),
    }
}

/// Обработать `NoteFiles`. `None` — ключ группы сменён.
pub fn set_files(
    shared: &Arc<Shared>,
    group: &GroupId,
    note_id: NoteId,
    rev: u64,
    blobs: &[BlobId],
) -> Result<Option<ServerMsg>> {
    let q = shared.note_quota();
    let status = if blobs.len() > crate::pins::MAX_PIN_BLOBS {
        NoteFilesStatus::Failed(NoteFail::Invalid("у заметки слишком много файлов".into()))
    } else {
        let (out, freed) = shared
            .store
            .set_note_files(group, &note_id, rev, blobs, now_ms(), q)?;
        remove(shared, group, freed);
        match out {
            NoteFilesOutcome::Saved { missing } => NoteFilesStatus::Saved { missing },
            NoteFilesOutcome::Stale => NoteFilesStatus::Stale,
            NoteFilesOutcome::NoSpace => {
                NoteFilesStatus::Failed(NoteFail::NoSpace { max: q.pin_bytes })
            }
            NoteFilesOutcome::Rotated => return Ok(None),
        }
    };
    Ok(Some(ServerMsg::NoteFilesDone {
        note_id,
        rev,
        status,
    }))
}

/// Файлы, строк которых в базе уже нет, — с диска.
fn remove(shared: &Arc<Shared>, group: &GroupId, freed: Vec<BlobId>) {
    if !freed.is_empty() {
        tokio::spawn(crate::devices::remove_files(shared.clone(), *group, freed));
    }
}
