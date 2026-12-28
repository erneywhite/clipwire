//! Заметки группы (`clipwire/14`, `docs/architecture.md`): запечатаны ключом
//! группы, сервер видит `note_id`, номер правки, жива ли заметка и размер.
//! Срока у заметки нет. Удалённая остаётся короткой записью, чтобы о ней
//! узнали выключенные устройства, и чистится через [`NOTE_DELETED_KEEP`].
//!
//! Устроено как закрепы (`pins.rs`), но проще: содержимое одно и небольшое,
//! файлов нет. `rev` — свой счётчик группы (`groups.note_rev`). Метка базы
//! (`epoch`) общая с закрепами: она про базу, а не про вид записей.

use anyhow::{Context, Result};
use clipwire_core::proto::NoteRecord;
use clipwire_core::{GroupId, NoteId};
use rusqlite::{Connection, OptionalExtension, params};

use super::Store;

/// Место строки `notes` с индексами сверх самой заметки. Столбцов меньше, чем
/// у `pins`, поэтому берётся замеренное для них число.
pub const RECORD_OVERHEAD: u64 = super::pins::RECORD_OVERHEAD;

/// Сколько хранится удалённая заметка, как у снятого закрепа.
pub const NOTE_DELETED_KEEP: std::time::Duration = super::pins::PIN_UNPINNED_KEEP;

/// Предел страницы `Notes`.
pub const PAGE_RECORDS: usize = 256;
pub const PAGE_BYTES: usize = 4 * 1024 * 1024;

/// Таблица этой части. Вызывается из `Store::init`.
pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS notes (
             group_id    BLOB NOT NULL REFERENCES groups(group_id) ON DELETE CASCADE,
             note_id     BLOB NOT NULL,
             rev         INTEGER NOT NULL,
             live        INTEGER NOT NULL,
             body        BLOB NOT NULL,
             updated_ms  INTEGER NOT NULL,
             PRIMARY KEY (group_id, note_id)
         );
         CREATE INDEX IF NOT EXISTS notes_rev ON notes (group_id, rev);",
    )?;
    let has_rev: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('groups') WHERE name = 'note_rev'")?
        .exists([])?;
    if !has_rev {
        conn.execute_batch("ALTER TABLE groups ADD COLUMN note_rev INTEGER NOT NULL DEFAULT 0;")?;
    }
    Ok(())
}

/// Место записей заметок по условию на `notes`.
fn bytes(conn: &Connection, cond: &str, p: &[&dyn rusqlite::ToSql]) -> Result<u64> {
    let v: i64 = conn.query_row(
        &format!(
            "SELECT COALESCE(SUM(length(body) + {RECORD_OVERHEAD}), 0) FROM notes WHERE {cond}"
        ),
        p,
        |r| r.get(0),
    )?;
    Ok(v.max(0) as u64)
}

/// Место заметок всех групп сервера.
pub(super) fn all_bytes(conn: &Connection) -> Result<u64> {
    bytes(conn, "1", &[])
}

/// Пределы заметок.
#[derive(Debug, Clone, Copy)]
pub struct NoteQuota {
    /// Записей у группы вместе с удалёнными (`CLIPWIRE_NOTE_MAX`).
    pub max_records: u64,
    /// Байт у группы (`CLIPWIRE_NOTE_BYTES`).
    pub max_bytes: u64,
    /// Байт у всех групп сервера (`CLIPWIRE_NOTE_TOTAL_BYTES`).
    pub max_total_bytes: u64,
}

/// Правка заметки (`ClientMsg::NoteSet`), уже проверенная на размер.
pub struct NoteWrite<'a> {
    pub note_id: NoteId,
    pub base_rev: u64,
    pub live: bool,
    pub body: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub enum NoteOutcome {
    Accepted {
        rev: u64,
    },
    /// `base_rev` устарел; текущая запись (`None` — заметки нет).
    Stale(Option<NoteRecord>),
    /// Новая заметка сверх `max_records`.
    TooMany,
    /// Сверх `max_bytes`.
    NoSpace,
    /// Сверх `max_total_bytes`.
    ServerFull,
    /// Удаление заметки, которой нет.
    NoNote,
    /// Ключ группы сменён (или группы нет).
    Rotated,
}

impl Store {
    /// Записать заметку: сравнение `base_rev`, пределы и запись в одной
    /// транзакции. Удаление и правка, которая не увеличивает занятое,
    /// проходят и сверх пределов.
    pub fn set_note(
        &self,
        group: &GroupId,
        w: &NoteWrite<'_>,
        now_ms: i64,
        quota: NoteQuota,
    ) -> Result<NoteOutcome> {
        let g = &group.0[..];
        let id = &w.note_id.0[..];
        self.write(|conn| {
            let tx = conn.transaction()?;
            let rotated: Option<Option<i64>> = tx
                .query_row(
                    "SELECT rotated_ms FROM groups WHERE group_id = ?1",
                    params![g],
                    |r| r.get(0),
                )
                .optional()?;
            if !matches!(rotated, Some(None)) {
                return Ok(NoteOutcome::Rotated);
            }
            let current: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT rev, length(body) FROM notes WHERE group_id = ?1 AND note_id = ?2",
                    params![g, id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if w.base_rev != current.map_or(0, |c| c.0 as u64) {
                return Ok(NoteOutcome::Stale(record_in(&tx, group, &w.note_id)?));
            }
            if current.is_none() {
                if !w.live {
                    return Ok(NoteOutcome::NoNote);
                }
                let all: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM notes WHERE group_id = ?1",
                    params![g],
                    |r| r.get(0),
                )?;
                if all as u64 >= quota.max_records {
                    return Ok(NoteOutcome::TooMany);
                }
            }
            let before = current.map_or(0, |c| c.1.max(0) as u64 + RECORD_OVERHEAD);
            let after = w.body.len() as u64 + RECORD_OVERHEAD;
            if w.live && after > before {
                let over = |used: u64, max: u64| used.saturating_sub(before) + after > max;
                if over(bytes(&tx, "group_id = ?1", &[&g])?, quota.max_bytes) {
                    return Ok(NoteOutcome::NoSpace);
                }
                if over(all_bytes(&tx)?, quota.max_total_bytes) {
                    return Ok(NoteOutcome::ServerFull);
                }
            }
            tx.execute(
                "UPDATE groups SET note_rev = note_rev + 1 WHERE group_id = ?1",
                params![g],
            )?;
            let rev: i64 = tx.query_row(
                "SELECT note_rev FROM groups WHERE group_id = ?1",
                params![g],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO notes (group_id, note_id, rev, live, body, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (group_id, note_id) DO UPDATE SET
                     rev = excluded.rev, live = excluded.live, body = excluded.body,
                     updated_ms = excluded.updated_ms",
                params![g, id, rev, w.live, w.body, now_ms],
            )?;
            tx.commit()?;
            Ok(NoteOutcome::Accepted { rev: rev as u64 })
        })
    }

    /// Страница заметок с `rev > after_rev` по возрастанию. Второе — есть ли
    /// записи дальше.
    pub fn notes_since(&self, group: &GroupId, after_rev: u64) -> Result<(Vec<NoteRecord>, bool)> {
        self.read(|conn| {
            // На одну больше страницы: так видно, есть ли продолжение.
            let mut stmt = conn.prepare_cached(
                "SELECT note_id, rev, live, body FROM notes
                 WHERE group_id = ?1 AND rev > ?2 ORDER BY rev LIMIT ?3",
            )?;
            let mut rows = stmt.query(params![
                &group.0[..],
                after_rev as i64,
                PAGE_RECORDS as i64 + 1
            ])?;
            let mut out: Vec<NoteRecord> = Vec::new();
            let mut size = 0;
            while let Some(r) = rows.next()? {
                let rec = row_record(r)?;
                size += rec.body.len();
                if out.len() == PAGE_RECORDS || (!out.is_empty() && size > PAGE_BYTES) {
                    return Ok((out, true));
                }
                out.push(rec);
            }
            Ok((out, false))
        })
    }

    /// Сколько у группы живых заметок и сколько места заняли все записи.
    pub fn note_stats(&self, group: &GroupId) -> Result<(u64, u64)> {
        self.read(|conn| {
            let g = &group.0[..];
            let live: i64 = conn.query_row(
                "SELECT COUNT(*) FROM notes WHERE group_id = ?1 AND live = 1",
                params![g],
                |r| r.get(0),
            )?;
            Ok((live.max(0) as u64, bytes(conn, "group_id = ?1", &[&g])?))
        })
    }

    /// Удалить записи об удалённых заметках, которые не менялись с
    /// `before_ms`. Возвращает число удалённых.
    pub fn purge_deleted_notes(&self, before_ms: i64) -> Result<usize> {
        self.write(|conn| {
            Ok(conn.execute(
                "DELETE FROM notes WHERE live = 0 AND updated_ms < ?1",
                params![before_ms],
            )?)
        })
    }
}

fn record_in(conn: &Connection, group: &GroupId, note: &NoteId) -> Result<Option<NoteRecord>> {
    let mut stmt = conn.prepare_cached(
        "SELECT note_id, rev, live, body FROM notes WHERE group_id = ?1 AND note_id = ?2",
    )?;
    let mut rows = stmt.query(params![&group.0[..], &note.0[..]])?;
    rows.next()?.map(row_record).transpose()
}

fn row_record(r: &rusqlite::Row<'_>) -> Result<NoteRecord> {
    let id: Vec<u8> = r.get(0)?;
    Ok(NoteRecord {
        note_id: NoteId(id.try_into().ok().context("битый note_id в базе")?),
        rev: r.get::<_, i64>(1)? as u64,
        live: r.get(2)?,
        body: r.get(3)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipwire_core::{DeviceId, JoinSecret};

    const Q: NoteQuota = NoteQuota {
        max_records: 1000,
        max_bytes: 1 << 30,
        max_total_bytes: 1 << 30,
    };

    fn store_with(groups: &[u8]) -> Store {
        let s = Store::in_memory().unwrap();
        for g in groups {
            let dev = DeviceId([2; 32]);
            s.join(&GroupId([*g; 32]), &JoinSecret([1; 32]), &dev, 0, true, 10)
                .unwrap();
        }
        s
    }

    fn put(s: &Store, g: u8, n: u8, base: u64, body: Option<&[u8]>, q: NoteQuota) -> NoteOutcome {
        let w = NoteWrite {
            note_id: NoteId([n; 16]),
            base_rev: base,
            live: body.is_some(),
            body: body.unwrap_or(b"gone"),
        };
        s.set_note(&GroupId([g; 32]), &w, 1000, q).unwrap()
    }

    #[test]
    fn cas_paging_delete_and_purge() {
        let s = store_with(&[7]);
        let g = GroupId([7; 32]);
        assert_eq!(put(&s, 7, 1, 0, None, Q), NoteOutcome::NoNote);
        assert_eq!(
            put(&s, 7, 1, 0, Some(b"a"), Q),
            NoteOutcome::Accepted { rev: 1 }
        );
        assert_eq!(
            put(&s, 7, 2, 0, Some(b"b"), Q),
            NoteOutcome::Accepted { rev: 2 }
        );
        // Устаревший base_rev получает текущую запись, чужой id — ничего.
        match put(&s, 7, 1, 0, Some(b"x"), Q) {
            NoteOutcome::Stale(Some(r)) => assert_eq!((r.rev, &r.body[..]), (1, &b"a"[..])),
            o => panic!("{o:?}"),
        }
        assert_eq!(put(&s, 7, 3, 5, Some(b"x"), Q), NoteOutcome::Stale(None));
        assert_eq!(put(&s, 7, 1, 1, None, Q), NoteOutcome::Accepted { rev: 3 });

        let (recs, more) = s.notes_since(&g, 0).unwrap();
        assert!(!more);
        let got: Vec<_> = recs
            .iter()
            .map(|r| (r.note_id.0[0], r.rev, r.live))
            .collect();
        assert_eq!(got, [(2, 2, true), (1, 3, false)]);
        assert_eq!(s.notes_since(&g, 3).unwrap().0, []);
        assert_eq!(s.note_stats(&g).unwrap(), (1, 1 + 4 + 2 * RECORD_OVERHEAD));

        assert_eq!(s.purge_deleted_notes(1000).unwrap(), 0);
        assert_eq!(s.purge_deleted_notes(1001).unwrap(), 1);
        assert_eq!(s.notes_since(&g, 0).unwrap().0.len(), 1);
    }

    #[test]
    fn pages_by_count_and_size() {
        let s = store_with(&[7]);
        let g = GroupId([7; 32]);
        let big = vec![1u8; clipwire_core::note::MAX_NOTE_BYTES];
        for n in 0..20 {
            put(&s, 7, n, 0, Some(&big), Q);
        }
        let (page, more) = s.notes_since(&g, 0).unwrap();
        assert_eq!((page.len(), more), (PAGE_BYTES / big.len(), true));
        let (rest, more) = s.notes_since(&g, page.last().unwrap().rev).unwrap();
        assert_eq!((page.len() + rest.len(), more), (20, false));

        let s = store_with(&[7]);
        for n in 0..=PAGE_RECORDS as u32 {
            let mut id = [0u8; 16];
            id[..4].copy_from_slice(&n.to_le_bytes());
            let w = NoteWrite {
                note_id: NoteId(id),
                base_rev: 0,
                live: true,
                body: b"x",
            };
            s.set_note(&g, &w, 0, Q).unwrap();
        }
        let (page, more) = s.notes_since(&g, 0).unwrap();
        assert_eq!((page.len(), more), (PAGE_RECORDS, true));
    }

    #[test]
    fn quotas_allow_shrinking_and_delete() {
        let s = store_with(&[7, 8]);
        let body = [0u8; 100];
        let one = 100 + RECORD_OVERHEAD;
        let ok = |o| matches!(o, NoteOutcome::Accepted { .. });
        assert!(ok(put(&s, 7, 1, 0, Some(&body), Q)));

        let few = NoteQuota {
            max_records: 1,
            ..Q
        };
        assert_eq!(put(&s, 7, 2, 0, Some(b"x"), few), NoteOutcome::TooMany);
        let small = NoteQuota {
            max_bytes: one,
            ..Q
        };
        assert_eq!(put(&s, 7, 2, 0, Some(b"x"), small), NoteOutcome::NoSpace);
        let server = NoteQuota {
            max_total_bytes: one,
            ..Q
        };
        assert_eq!(
            put(&s, 8, 2, 0, Some(b"x"), server),
            NoteOutcome::ServerFull
        );

        // Предел уменьшили: расти нельзя, сократить и удалить можно.
        let none = NoteQuota {
            max_records: 0,
            max_bytes: 0,
            max_total_bytes: 0,
        };
        assert_eq!(
            put(&s, 7, 1, 1, Some(&[0; 101]), none),
            NoteOutcome::NoSpace
        );
        assert!(ok(put(&s, 7, 1, 1, Some(&[0; 50]), none)));
        assert!(ok(put(&s, 7, 1, 2, None, none)));
    }
}
