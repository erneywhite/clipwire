//! Заметки группы: движки против настоящего сервера (`clipwire/14`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clipwire_agent::blobs::Blobs;
use clipwire_agent::devices::{Control, Controller};
use clipwire_agent::note_files;
use clipwire_agent::notes::{Notes, View};
use clipwire_agent::state::{AgentState, random_key};
use clipwire_agent::storage::{ObjectStore, dir::DirStore, external};
use clipwire_agent::sync::{Engine, Event, Outgoing, Status};
use clipwire_core::device::{DeviceCard, device_id};
use clipwire_core::note::{Line, NoteFile, kind};
use clipwire_core::{AdminKey, GroupKey, Invite, NoteId, ServerInfo};
use clipwire_server::{Config, Guards};
use tokio::sync::mpsc;

const T: Duration = Duration::from_secs(30);
/// Лежит в каталоге данных сервера, с ним движок создаёт группу.
const ADMIN: AdminKey = AdminKey([42; 32]);

fn temp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("clipwire-notes-{name}-{}", uuid::Uuid::now_v7()))
}

async fn start_server(guards: Guards) -> Result<(clipwire_server::Running, ServerInfo)> {
    start_server_with(guards, 64 * 1024 * 1024).await
}

async fn start_server_with(
    guards: Guards,
    blob_quota: u64,
) -> Result<(clipwire_server::Running, ServerInfo)> {
    let config = Config {
        data_dir: temp("server"),
        public_url: "http://unused".into(),
        self_relay_url: "http://127.0.0.1:0".into(),
        relay_bind: "127.0.0.1:0".parse()?,
        quic_bind: "127.0.0.1:0".parse()?,
        relay_token: Some("tok".into()),
        max_item_bytes: 1024 * 1024,
        history_len: 10,
        ttl: Duration::from_secs(3600),
        max_file_bytes: 8 * 1024 * 1024,
        blob_quota,
        blob_total_quota: u64::MAX,
        blob_stall: Duration::from_secs(10),
    };
    std::fs::create_dir_all(&config.data_dir)?;
    std::fs::write(config.data_dir.join("admin.key"), ADMIN.0)?;
    let server = clipwire_server::start_with(&config, &guards).await?;
    tokio::time::timeout(T, server.endpoint().online()).await?;
    let port = server.relay_addr().context("нет relay")?.port();
    let mut info = server.info.clone();
    info.relay_url = format!("http://localhost:{port}");
    Ok((server, info))
}

/// Устройство: ключ и папка заметок переживают перезапуск движка.
struct Dev {
    name: &'static str,
    device_key: [u8; 32],
    dir: PathBuf,
    key: GroupKey,
    info: ServerInfo,
    notes: Arc<Notes>,
    blobs: Arc<Blobs>,
    /// Внешнее хранилище группы вместо сервера.
    store: Option<PathBuf>,
    known: Vec<DeviceCard>,
    failed: Vec<String>,
    local: Option<mpsc::Sender<Outgoing>>,
    events: mpsc::UnboundedReceiver<Event>,
    ctl: Controller,
    task: Option<tokio::task::JoinHandle<Result<()>>>,
}

impl Dev {
    fn new(name: &'static str, info: &ServerInfo, key: &GroupKey) -> Result<Self> {
        let device_key = random_key()?;
        let dir = temp(name);
        let (ctx, _) = mpsc::channel::<Control>(1);
        Ok(Self {
            name,
            device_key,
            notes: Notes::open(&dir)?,
            blobs: Blobs::new(key.clone(), &dir, Arc::new(|_| {})),
            store: None,
            dir,
            key: key.clone(),
            info: info.clone(),
            known: Vec::new(),
            failed: Vec::new(),
            local: None,
            events: mpsc::unbounded_channel().1,
            ctl: Controller::new(ctx, key.clone(), device_id(&device_key)),
            task: None,
        })
    }

    async fn start(&mut self) -> Result<()> {
        self.notes = Notes::open(&self.dir)?;
        self.blobs = Blobs::new(self.key.clone(), &self.dir, Arc::new(|_| {}));
        if let Some(d) = &self.store {
            let store = Arc::new(DirStore::new(d));
            self.blobs.storage().use_store(5, store);
        }
        let state = AgentState {
            invite: Invite {
                server: self.info.clone(),
                group_key: self.key.clone(),
            },
            device_key: self.device_key,
        };
        let (etx, events) = mpsc::unbounded_channel();
        let (local, lrx) = mpsc::channel(16);
        let (ctx, crx) = mpsc::channel::<Control>(4);
        let engine = Engine::new(state, self.name.into(), None, etx, Arc::new(|| {}))
            .with_admin_key(Some(ADMIN))
            .with_control(crx)
            .with_known_devices(self.known.clone())
            .with_blobs(self.blobs.clone())
            .with_notes(self.notes.clone());
        self.ctl = Controller::new(ctx, self.key.clone(), engine.device());
        self.task = Some(tokio::spawn(engine.run(lrx)));
        self.events = events;
        self.local = Some(local);
        self.wait(|e| matches!(e, Event::Status(Status::Online)).then_some(()))
            .await
    }

    async fn stop(&mut self) -> Result<()> {
        self.local.take();
        if let Some(t) = self.task.take() {
            tokio::time::timeout(T, t).await???;
        }
        self.drain();
        Ok(())
    }

    fn seen(&mut self, e: &Event) {
        match e {
            Event::KnownDevices(c) => self.known = c.clone(),
            Event::NoteFailed(why) => self.failed.push(why.clone()),
            _ => {}
        }
    }

    fn drain(&mut self) {
        while let Ok(e) = self.events.try_recv() {
            self.seen(&e);
        }
    }

    async fn wait<V>(&mut self, mut f: impl FnMut(&Event) -> Option<V>) -> Result<V> {
        tokio::time::timeout(T, async {
            loop {
                let e = self.events.recv().await.context("движок остановился")?;
                self.seen(&e);
                if let Some(v) = f(&e) {
                    return Ok(v);
                }
            }
        })
        .await
        .with_context(|| format!("{}: не дождались события", self.name))?
    }

    async fn until(&mut self, what: &str, mut f: impl FnMut(&Self) -> bool) -> Result<()> {
        let t0 = std::time::Instant::now();
        while !f(self) {
            if t0.elapsed() > T {
                bail!("{}: не дождались — {what}", self.name);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.drain();
        }
        Ok(())
    }

    /// Все заметки здесь такие и уже на сервере.
    async fn has(&mut self, want: &[&[&str]]) -> Result<()> {
        let mut want: Vec<Vec<String>> = want
            .iter()
            .map(|n| n.iter().map(|s| s.to_string()).collect())
            .collect();
        want.sort();
        self.until(&format!("{want:?}"), |d| {
            let list = d.notes.list();
            let mut got: Vec<_> = list.iter().map(texts).collect();
            got.sort();
            got == want && list.iter().all(|v| v.synced)
        })
        .await
        .with_context(|| format!("сейчас: {:?}", self.notes.list()))
    }

    /// Дождаться карточек обоих устройств: без них ключ не сменить.
    async fn both_cards(&mut self) -> Result<()> {
        let t0 = std::time::Instant::now();
        while t0.elapsed() < T {
            let list = self.ctl.list_devices().await.unwrap_or_default();
            self.drain();
            if list.iter().filter(|d| d.card.is_some()).count() == 2 {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        bail!("{}: нет карточек", self.name)
    }

    async fn sent(&mut self, files: &[&NoteFile]) -> Result<()> {
        self.until("файлы в хранилище", |d| {
            files.iter().all(|f| d.notes.files.status(f).sent)
        })
        .await
        .with_context(|| {
            format!(
                "{:?}",
                files
                    .iter()
                    .map(|f| self.notes.files.status(f))
                    .collect::<Vec<_>>()
            )
        })
    }

    /// Картинка пришла сама, файл скачивается по просьбе.
    async fn gets(&mut self, png: &NoteFile, file: &NoteFile, bytes: &[u8]) -> Result<()> {
        self.until("картинка", |d| d.notes.files.local(png).is_some())
            .await?;
        assert!(self.notes.files.local(file).is_none());
        let p = note_files::fetch(&self.notes, &self.blobs, file).await?;
        assert_eq!(std::fs::read(p)?, bytes);
        Ok(())
    }

    /// Файл скачивается, пусть и не с первого раза: его заливают заново.
    async fn can_get(&mut self, f: &NoteFile, bytes: &[u8]) -> Result<()> {
        let t0 = std::time::Instant::now();
        loop {
            match note_files::fetch(&self.notes, &self.blobs, f).await {
                Ok(p) => {
                    assert_eq!(std::fs::read(p)?, bytes);
                    return Ok(());
                }
                Err(e) if t0.elapsed() > T => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    }

    fn append(&self, id: &NoteId, text: &str) -> Result<()> {
        let v = self.notes.get(id).context("нет заметки")?;
        let mut lines = v.note.lines.clone();
        lines.push(Line::new(kind::TEXT, text)?);
        self.notes.save(id, &v.note.lines, lines)?;
        Ok(())
    }
}

impl Drop for Dev {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn texts(v: &View) -> Vec<String> {
    v.note.lines.iter().map(|l| l.text.clone()).collect()
}

fn text(s: &str) -> Result<Vec<Line>> {
    Ok(vec![Line::new(kind::TEXT, s)?])
}

/// Правки в обе стороны, одновременная правка без связи, удаление.
#[tokio::test(flavor = "multi_thread")]
async fn edits_merge_and_delete_reaches_everyone() -> Result<()> {
    let (server, info) = start_server(Guards::default()).await?;
    let key = GroupKey::generate()?;
    let mut a = Dev::new("A", &info, &key)?;
    let mut b = Dev::new("B", &info, &key)?;
    // Заметка до входа в группу уходит после входа.
    let id = a.notes.create(text("дела")?)?.id;
    a.start().await?;
    b.start().await?;
    b.has(&[&["дела"]]).await?;
    b.append(&id, "плед")?;
    a.has(&[&["дела", "плед"]]).await?;

    // Оба правят без связи.
    a.stop().await?;
    b.stop().await?;
    a.append(&id, "от A")?;
    b.append(&id, "от B")?;
    a.start().await?;
    a.has(&[&["дела", "плед", "от A"]]).await?;
    b.start().await?;
    let both: &[&str] = &["дела", "плед", "от B", "от A"];
    b.has(&[both]).await?;
    a.has(&[both]).await?;

    // Удалили, пока B выключен: он узнаёт после входа.
    b.stop().await?;
    a.notes.delete(&id)?;
    // Остановка отправляет правку, не дожидаясь паузы.
    a.stop().await?;
    b.start().await?;
    b.has(&[]).await?;
    b.stop().await?;
    server.shutdown().await
}

/// Смена ключа: заметки переходят в новую группу сами, без дублей, правка
/// выключенного устройства не пропадает, удалённое не возвращается.
#[tokio::test(flavor = "multi_thread")]
async fn notes_move_to_new_key() -> Result<()> {
    let (server, info) = start_server(Guards::default()).await?;
    let key = GroupKey::generate()?;
    let mut a = Dev::new("A", &info, &key)?;
    let mut b = Dev::new("B", &info, &key)?;
    a.start().await?;
    let id = a.notes.create(text("переживёт")?)?.id;
    let gone = a.notes.create(text("удалят")?)?.id;
    b.start().await?;
    b.has(&[&["переживёт"], &["удалят"]]).await?;
    for d in [&mut a, &mut b] {
        d.both_cards().await?;
    }
    // B выключен: A удаляет заметку и меняет ключ, B тем временем правит.
    b.stop().await?;
    a.notes.delete(&gone)?;
    a.has(&[&["переживёт"]]).await?;
    b.append(&id, "без связи")?;

    let ids = a.ctl.list_devices().await.map_err(anyhow::Error::msg)?;
    let confirmed = ids.iter().map(|d| d.device).collect();
    let new = a.ctl.rekey(Vec::new(), confirmed).await;
    let new = new.map_err(anyhow::Error::msg)?.key;
    // B приходит в новую группу первым.
    a.stop().await?;
    b.key = new.clone();
    b.start().await?;
    b.until("правка в новой группе", |d| {
        d.notes.list().iter().all(|v| v.synced)
    })
    .await?;
    a.key = new;
    a.start().await?;
    for d in [&mut a, &mut b] {
        d.has(&[&["переживёт", "без связи"]]).await?;
        assert!(d.failed.is_empty(), "{:?}", d.failed);
    }
    a.stop().await?;
    b.stop().await?;
    server.shutdown().await
}

/// Отказ по месту: человек узнаёт один раз, заметка остаётся здесь и уходит,
/// когда её сократили.
#[tokio::test(flavor = "multi_thread")]
async fn refused_note_stays_local_until_shortened() -> Result<()> {
    let guards = Guards {
        note_bytes: 1000,
        ..Guards::default()
    };
    let (server, info) = start_server(guards).await?;
    let key = GroupKey::generate()?;
    let mut a = Dev::new("A", &info, &key)?;
    let v = a.notes.create(text(&"x".repeat(2000))?)?;
    a.start().await?;
    a.until("отказ", |d| !d.failed.is_empty()).await?;
    assert!(!a.notes.get(&v.id).context("заметка пропала")?.synced);
    let mut lines = v.note.lines.clone();
    lines[0].text = "короткая".into();
    a.notes.save(&v.id, &v.note.lines, lines)?;
    a.has(&[&["короткая"]]).await?;
    assert_eq!(a.failed.len(), 1);
    a.stop().await?;
    server.shutdown().await
}

fn png() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(3, 2)
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("png");
    out.into_inner()
}

/// Файлы доходят до другого устройства, а после смены ключа их заливает
/// заново тот, у кого они есть, без правки заметки.
#[tokio::test(flavor = "multi_thread")]
async fn files_reach_group_and_new_key() -> Result<()> {
    let (server, info) = start_server(Guards::default()).await?;
    let key = GroupKey::generate()?;
    let mut a = Dev::new("A", &info, &key)?;
    let mut b = Dev::new("B", &info, &key)?;
    let src = a.dir.join("смета.txt");
    let bytes = vec![7u8; 1_500_000];
    std::fs::write(&src, &bytes)?;
    // Вложено без связи: уйдёт после входа.
    let pic = a.notes.files.attach_png(&png(), "Картинка.png")?;
    let doc = a.notes.files.attach(&src, None)?;
    assert_eq!((pic.width, pic.height, doc.width), (3, 2, 0));
    let id = a
        .notes
        .create(vec![Line::new_file(&pic)?, Line::new_file(&doc)?])?
        .id;
    a.start().await?;
    a.sent(&[&pic, &doc]).await?;
    b.start().await?;
    b.gets(&pic, &doc, &bytes).await?;
    for d in [&mut a, &mut b] {
        d.both_cards().await?;
    }
    b.stop().await?;
    std::fs::remove_file(&src)?;
    assert!(a.notes.files.local(&doc).is_none());

    assert!(
        note_files::fetch_all(&a.notes, Some(&a.blobs))
            .await
            .is_empty()
    );
    let ids = a.ctl.list_devices().await.map_err(anyhow::Error::msg)?;
    let confirmed = ids.iter().map(|d| d.device).collect();
    let new = a.ctl.rekey(Vec::new(), confirmed).await;
    a.stop().await.ok();
    a.key = new.map_err(anyhow::Error::msg)?.key;
    a.start().await?;
    a.sent(&[&pic, &doc]).await?;
    let mut c = Dev::new("C", &info, &a.key)?;
    c.start().await?;
    c.gets(&pic, &doc, &bytes).await?;

    // Строку убрали и вернули: файл на месте.
    let lines = c.notes.get(&id).context("нет заметки")?.note.lines;
    c.notes.save(&id, &lines, vec![lines[0].clone()])?;
    a.has(&[&["Картинка.png"]]).await?;
    a.notes.save(&id, &lines[..1], lines.clone())?;
    c.has(&[&["Картинка.png", "смета.txt"]]).await?;
    for d in [&mut a, &mut c] {
        assert!(d.failed.is_empty(), "{:?}", d.failed);
        d.stop().await?;
    }
    server.shutdown().await
}

/// Сервер стёр файл убранной строки (места под обычные файлы нет, и срока у
/// него не было), а строку вернули; заметку удалили, а она ожила правкой с
/// другого устройства. Оба раза файл заливается заново.
#[tokio::test(flavor = "multi_thread")]
async fn returned_file_is_uploaded_again() -> Result<()> {
    let (server, info) = start_server_with(Guards::default(), 0).await?;
    let key = GroupKey::generate()?;
    let mut a = Dev::new("A", &info, &key)?;
    let mut b = Dev::new("B", &info, &key)?;
    let src = a.dir.join("смета.txt");
    std::fs::write(&src, b"abc")?;
    let doc = a.notes.files.attach(&src, None)?;
    let id = a.notes.create(vec![Line::new_file(&doc)?])?.id;
    a.start().await?;
    b.start().await?;
    a.sent(&[&doc]).await?;
    b.has(&[&["смета.txt"]]).await?;

    // Убрали и вернули. У B копии нет, залить может только A.
    let lines = a.notes.get(&id).context("нет заметки")?.note.lines;
    a.notes.save(&id, &lines, text("пусто")?)?;
    b.has(&[&["пусто"]]).await?;
    // Список без файла уходит следом за правкой.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let now = a.notes.get(&id).context("нет заметки")?.note.lines;
    a.notes.save(&id, &now, lines.clone())?;
    b.has(&[&["смета.txt"]]).await?;
    b.can_get(&doc, b"abc").await?;
    std::fs::remove_dir_all(b.dir.join("notes").join("files").join(doc.blob.hex()))?;

    // B правит без связи, A удаляет: правка возвращает заметку с файлом.
    b.stop().await?;
    b.append(&id, "от B")?;
    a.notes.delete(&id)?;
    a.has(&[]).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    b.start().await?;
    a.has(&[&["смета.txt", "от B"]]).await?;
    b.can_get(&doc, b"abc").await?;
    for d in [&mut a, &mut b] {
        assert!(d.failed.is_empty(), "{:?}", d.failed);
        d.stop().await?;
    }
    server.shutdown().await
}

/// Внешнее хранилище: файлы заметок лежат в соседней папке, и чистка по
/// сроку, которая о них не знает (версии до 0.15), их не трогает.
#[tokio::test(flavor = "multi_thread")]
async fn files_survive_old_cleanup_in_external_store() -> Result<()> {
    let (server, info) = start_server(Guards::default()).await?;
    let key = GroupKey::generate()?;
    let bucket = temp("bucket");
    let mut a = Dev::new("A", &info, &key)?;
    let mut b = Dev::new("B", &info, &key)?;
    for d in [&mut a, &mut b] {
        d.store = Some(bucket.clone());
    }
    let src = a.dir.join("a.txt");
    std::fs::write(&src, b"abc")?;
    let pic = a.notes.files.attach_png(&png(), "Картинка.png")?;
    let doc = a.notes.files.attach(&src, None)?;
    a.notes
        .create(vec![Line::new_file(&pic)?, Line::new_file(&doc)?])?;
    a.start().await?;
    a.sent(&[&pic, &doc]).await?;

    let store = DirStore::new(&bucket);
    let g = key.group_id();
    let old = external::blob_dir(&g, pic.blob);
    store.put(&format!("{old}/meta"), vec![1]).await?;
    let year = clipwire_agent::history::now_ms() as u64 + 365 * 24 * 3600 * 1000;
    let gone = external::cleanup_at(&store, &g, 24, year, &Default::default()).await?;
    assert_eq!(gone, 1);
    b.start().await?;
    b.gets(&pic, &doc, b"abc").await?;
    for d in [&mut a, &mut b] {
        d.stop().await?;
    }
    let _ = std::fs::remove_dir_all(&bucket);
    server.shutdown().await
}
