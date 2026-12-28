//! Правка заметки от устройства (`ClientMsg::NoteSet`, `clipwire/14`):
//! проверка размера, запись (`store/notes.rs`), ответ отправителю и рассылка
//! `NoteChanged` остальным соединениям группы по `clipwire/14`.

use anyhow::Result;
use clipwire_core::GroupId;
use clipwire_core::note::MAX_NOTE_BYTES;
use clipwire_core::proto::{NoteFail, NoteRecord, ServerMsg};

use crate::session::{Shared, now_ms};
use crate::store::{NoteOutcome, NoteWrite};

/// Предел записи об удалённой заметке: в ней нет строк. Запас — на метки
/// будущих версий.
const MAX_DELETED_BYTES: usize = 1024;

/// Обработать `NoteSet`. Возвращает ответ отправителю (`None` — ключ группы
/// сменён, соединение и так закроется по `kick`).
pub fn set(
    shared: &Shared,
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
    let q = shared.limits().note_quota;
    match shared.store.set_note(group, w, now_ms(), q)? {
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
        NoteOutcome::NoNote => failed(NoteFail::Invalid("такой заметки на сервере нет".into())),
        NoteOutcome::Rotated => Ok(None),
    }
}
