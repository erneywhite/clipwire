//! Сквозной тест: настоящий сервер со встроенным relay на 127.0.0.1 и
//! несколько клиентов, которые ходят к нему только через relay.
//!
//! Клиенты знают relay как `http://localhost:<port>`, а сам сервер подключён к
//! нему как `http://127.0.0.1:<port>`. Так проверяется схема из продакшена:
//! клиенты идут через публичный адрес, сервер — через локальный.

use std::time::Duration;

use anyhow::{Context, Result};
use clipwire_core::blob::{CHUNK, OVERHEAD, chunk_count, chunk_len, sealed_size};
use clipwire_core::proto::io::{read_msg, write_msg};
use clipwire_core::proto::{
    ALPN, BlobChunk, BlobFail, BlobReply, BlobRequest, ClientMsg, ServerMsg,
};
use clipwire_core::{AdminKey, BlobId, Content, DeviceId, GroupKey, Item, SealedItem, ServerInfo};
use clipwire_server::{Config, Guards};
use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, PublicKey, RelayMap, RelayMode, RelayUrl};

const T: Duration = Duration::from_secs(20);

/// Ключ администратора тестового сервера: тест кладёт его в каталог данных
/// до запуска (`admin.key`), и сервер берёт его вместо случайного.
const ADMIN: AdminKey = AdminKey([42; 32]);

struct Client {
    _ep: Endpoint,
    conn: Connection,
    device: DeviceId,
    send: SendStream,
    recv: RecvStream,
}

impl Client {
    async fn connect(info: &ServerInfo, relay_url: &str, token: &str) -> Result<Self> {
        let ep = endpoint(relay_url, token).await?;
        Self::connect_on(ep, info, relay_url).await
    }

    /// Новое соединение с уже готового эндпоинта: то же устройство.
    async fn connect_on(ep: Endpoint, info: &ServerInfo, relay_url: &str) -> Result<Self> {
        let url: RelayUrl = relay_url.parse()?;
        let addr = EndpointAddr::new(PublicKey::from_bytes(&info.server_id)?).with_relay_url(url);
        let conn = tokio::time::timeout(T, ep.connect(addr, ALPN))
            .await
            .context("таймаут подключения")??;
        let (send, recv) = conn.open_bi().await?;
        let device = DeviceId(*ep.id().as_bytes());
        Ok(Self {
            _ep: ep,
            conn,
            device,
            send,
            recv,
        })
    }

    /// Войти с ключом администратора (группа создастся, если её нет) и
    /// дочитать историю группы.
    async fn join(&mut self, key: &GroupKey) -> Result<Vec<(SealedItem, bool)>> {
        self.join_msg(&join_as_admin(key)).await
    }

    /// Войти обычным `Join`, без токена: только в существующую группу.
    async fn join_plain(&mut self, key: &GroupKey) -> Result<Vec<(SealedItem, bool)>> {
        self.join_msg(&ClientMsg::Join {
            group_id: key.group_id(),
            join_secret: key.join_secret(),
        })
        .await
    }

    async fn join_msg(&mut self, msg: &ClientMsg) -> Result<Vec<(SealedItem, bool)>> {
        write_msg(&mut self.send, msg).await?;
        match self.next().await? {
            ServerMsg::Joined => {}
            other => anyhow::bail!("ждали Joined, пришло {other:?}"),
        }
        let mut history = Vec::new();
        loop {
            match self.next().await? {
                ServerMsg::History { item, backfill } => history.push((item, backfill)),
                ServerMsg::HistoryEnd => return Ok(history),
                other => anyhow::bail!("ждали историю, пришло {other:?}"),
            }
        }
    }

    async fn next(&mut self) -> Result<ServerMsg> {
        tokio::time::timeout(T, read_msg(&mut self.recv))
            .await
            .context("таймаут чтения")??
            .context("сервер закрыл поток")
    }

    async fn push_text(&mut self, key: &GroupKey, text: &str) -> Result<Item> {
        let item = Item::new(self.device, Content::Text(text.into()));
        write_msg(&mut self.send, &ClientMsg::Push(key.seal(&item)?)).await?;
        Ok(item)
    }
}

async fn endpoint(relay_url: &str, token: &str) -> Result<Endpoint> {
    let url: RelayUrl = relay_url.parse()?;
    Ok(Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(
            RelayMap::from_iter([url]).with_auth_token(token.to_string()),
        ))
        .bind()
        .await?)
}

async fn start_server() -> Result<(clipwire_server::Running, String)> {
    start_server_with(|_| {}).await
}

async fn start_server_with(
    tune: impl FnOnce(&mut Config),
) -> Result<(clipwire_server::Running, String)> {
    start_server_guarded(tune, Guards::default()).await
}

async fn start_server_guarded(
    tune: impl FnOnce(&mut Config),
    guards: Guards,
) -> Result<(clipwire_server::Running, String)> {
    let dir = std::env::temp_dir().join(format!("clipwire-e2e-{}", uuid::Uuid::now_v7()));
    let mut config = Config {
        data_dir: dir,
        public_url: "http://unused".into(),
        self_relay_url: "http://127.0.0.1:0".into(),
        relay_bind: "127.0.0.1:0".parse()?,
        quic_bind: "127.0.0.1:0".parse()?,
        relay_token: Some("test-token".into()),
        max_item_bytes: 4096,
        history_len: 10,
        ttl: Duration::from_secs(3600),
        max_file_bytes: 8 * 1024 * 1024,
        blob_quota: 64 * 1024 * 1024,
        blob_total_quota: u64::MAX,
        blob_stall: Duration::from_secs(10),
    };
    tune(&mut config);
    std::fs::create_dir_all(&config.data_dir)?;
    std::fs::write(config.data_dir.join("admin.key"), ADMIN.0)?;
    let server = clipwire_server::start_with(&config, &guards).await?;
    tokio::time::timeout(T, server.endpoint().online())
        .await
        .context("сервер не подключился к своему relay")?;
    let port = server.relay_addr().context("нет адреса relay")?.port();
    Ok((server, format!("http://localhost:{port}")))
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_between_devices() -> Result<()> {
    let (server, relay) = start_server().await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;

    let mut a = Client::connect(&info, &relay, "test-token").await?;
    let mut b = Client::connect(&info, &relay, "test-token").await?;
    assert!(a.join(&key).await?.is_empty());
    assert!(b.join(&key).await?.is_empty());

    // A копирует — B получает и расшифровывает.
    let sent = a.push_text(&key, "пароль от wifi").await?;
    match b.next().await? {
        ServerMsg::Deliver(sealed) => assert_eq!(key.open(&sealed)?, sent),
        other => panic!("ждали Deliver, пришло {other:?}"),
    }

    // Отправителю его же элемент не возвращается.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(500),
            read_msg::<_, ServerMsg>(&mut a.recv)
        )
        .await
        .is_err()
    );

    // Старый элемент из локальной истории A: B получает его как Backfill.
    let old = Item::backdated(
        a.device,
        Content::Text("скопировано без группы".into()),
        1_000,
    );
    write_msg(&mut a.send, &ClientMsg::Backfill(key.seal(&old)?)).await?;
    match b.next().await? {
        ServerMsg::Backfill(sealed) => assert_eq!(key.open(&sealed)?, old),
        other => panic!("ждали Backfill, пришло {other:?}"),
    }

    // Устройство, подключившееся позже, получает историю по времени и с пометками.
    let mut c = Client::connect(&info, &relay, "test-token").await?;
    let history = c.join(&key).await?;
    assert_eq!(history.len(), 2);
    assert_eq!(key.open(&history[0].0)?, old);
    assert!(history[0].1);
    assert_eq!(key.open(&history[1].0)?, sent);
    assert!(!history[1].1);

    // Чужой секрет к существующей группе не пускают.
    let mut evil = Client::connect(&info, &relay, "test-token").await?;
    write_msg(
        &mut evil.send,
        &ClientMsg::Join {
            group_id: key.group_id(),
            join_secret: GroupKey::generate()?.join_secret(),
        },
    )
    .await?;
    assert!(matches!(evil.next().await?, ServerMsg::Error(_)));

    // Элемент от чужого имени (origin другого устройства) рвёт соединение.
    let forged = Item::new(a.device, Content::Text("подделка".into()));
    write_msg(&mut c.send, &ClientMsg::Push(key.seal(&forged)?)).await?;
    assert!(c.next().await.is_err());

    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_rejects_wrong_token() -> Result<()> {
    let (server, relay) = start_server().await?;
    let res = tokio::time::timeout(
        Duration::from_secs(8),
        Client::connect(&server.info, &relay, "wrong-token"),
    )
    .await;
    assert!(
        !matches!(res, Ok(Ok(_))),
        "с чужим токеном подключиться не должно"
    );
    server.shutdown().await
}

/// Неизвестных устройств в relay одновременно не больше
/// `CLIPWIRE_RELAY_GUESTS`. Гость, который вошёл в группу, места больше не
/// держит; участник проходит всегда.
#[tokio::test(flavor = "multi_thread")]
async fn relay_limits_unknown_devices() -> Result<()> {
    let guards = Guards {
        relay_guests: 1,
        ..Guards::default()
    };
    let (server, relay) = start_server_guarded(|_| {}, guards).await?;
    let key = GroupKey::generate()?;
    // Первое устройство — гость, входит в группу и становится участником.
    let mut a = Client::connect(&server.info, &relay, "test-token").await?;
    a.join(&key).await?;
    // Место гостя освобождается для следующего неизвестного.
    let _b = Client::connect(&server.info, &relay, "test-token").await?;
    // Третьему неизвестному места нет.
    let res = tokio::time::timeout(
        Duration::from_secs(8),
        Client::connect(&server.info, &relay, "test-token"),
    )
    .await;
    assert!(
        !matches!(res, Ok(Ok(_))),
        "сверх предела гостей подключиться не должно"
    );
    // Участник по-прежнему на связи.
    a.push_text(&key, "ещё здесь").await?;
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_item_is_dropped() -> Result<()> {
    let (server, relay) = start_server().await?;
    let key = GroupKey::generate()?;
    let mut a = Client::connect(&server.info, &relay, "test-token").await?;
    let mut b = Client::connect(&server.info, &relay, "test-token").await?;
    a.join(&key).await?;
    b.join(&key).await?;

    a.push_text(&key, &"x".repeat(10_000)).await?; // лимит в тесте 4096
    let small = a.push_text(&key, "маленький").await?;
    match b.next().await? {
        ServerMsg::Deliver(sealed) => assert_eq!(key.open(&sealed)?, small),
        other => panic!("ждали Deliver, пришло {other:?}"),
    }
    server.shutdown().await
}

// ---------- файлы ----------

/// Один поток файла: открыть, отправить запрос.
struct BlobStream {
    send: SendStream,
    recv: RecvStream,
}

impl BlobStream {
    async fn open(conn: &Connection, req: BlobRequest) -> Result<Self> {
        let (mut send, recv) = conn.open_bi().await?;
        write_msg(&mut send, &req).await?;
        Ok(Self { send, recv })
    }

    async fn next(&mut self) -> Result<Option<BlobReply>> {
        Ok(tokio::time::timeout(T, read_msg(&mut self.recv))
            .await
            .context("таймаут чтения потока файла")??)
    }

    async fn reply(&mut self) -> Result<BlobReply> {
        self.next().await?.context("сервер закрыл поток файла")
    }

    async fn chunk(
        &mut self,
        key: &GroupKey,
        blob: BlobId,
        size: u64,
        index: u64,
        data: &[u8],
    ) -> Result<()> {
        let last = index + 1 == chunk_count(size);
        let start = index as usize * CHUNK;
        let plain = &data[start..start + chunk_len(size, index)];
        let sealed = key.blob_key(blob).seal(index, last, plain)?;
        write_msg(
            &mut self.send,
            &BlobChunk {
                index,
                data: sealed,
            },
        )
        .await?;
        Ok(())
    }
}

/// Узнаваемое содержимое, чтобы перепутанные части было видно.
fn sample(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 + i / 7) as u8).collect()
}

/// Загрузить файл целиком (с того места, которое вернул сервер).
async fn upload(conn: &Connection, key: &GroupKey, blob: BlobId, data: &[u8]) -> Result<u64> {
    let size = data.len() as u64;
    let mut s = BlobStream::open(conn, BlobRequest::Put { blob, size }).await?;
    let have = match s.reply().await? {
        BlobReply::PutReady { have } => have,
        other => anyhow::bail!("ждали PutReady, пришло {other:?}"),
    };
    for i in have..chunk_count(size) {
        s.chunk(key, blob, size, i, data).await?;
    }
    s.send.finish()?;
    match s.reply().await? {
        BlobReply::Stored => Ok(have),
        other => anyhow::bail!("ждали Stored, пришло {other:?}"),
    }
}

/// Прочитать части после GetReady и расшифровать их.
async fn read_chunks(
    s: &mut BlobStream,
    key: &GroupKey,
    blob: BlobId,
    size: u64,
    from: u64,
) -> Result<Vec<u8>> {
    let count = chunk_count(size);
    let bk = key.blob_key(blob);
    let mut out = Vec::new();
    for i in from..count {
        match s.reply().await? {
            BlobReply::Chunk(c) => {
                assert_eq!(c.index, i);
                assert_eq!(c.data.len(), chunk_len(size, i) + OVERHEAD);
                out.extend(bk.open(i, i + 1 == count, &c.data)?);
            }
            other => anyhow::bail!("ждали часть {i}, пришло {other:?}"),
        }
    }
    assert!(
        s.next().await?.is_none(),
        "после последней части поток закрывается"
    );
    Ok(out)
}

async fn download(conn: &Connection, key: &GroupKey, blob: BlobId) -> Result<Vec<u8>> {
    let mut s = BlobStream::open(conn, BlobRequest::Get { blob, from: 0 }).await?;
    let size = match s.reply().await? {
        BlobReply::GetReady {
            size,
            have,
            complete,
        } => {
            assert_eq!(have, chunk_count(size));
            assert!(complete);
            size
        }
        other => anyhow::bail!("ждали GetReady, пришло {other:?}"),
    };
    read_chunks(&mut s, key, blob, size, 0).await
}

async fn expect_fail(s: &mut BlobStream) -> Result<BlobFail> {
    match s.reply().await? {
        BlobReply::Error(f) => Ok(f),
        other => anyhow::bail!("ждали ошибку, пришло {other:?}"),
    }
}

async fn joined(info: &ServerInfo, relay: &str, key: &GroupKey) -> Result<Client> {
    let mut c = Client::connect(info, relay, "test-token").await?;
    c.join(key).await?;
    Ok(c)
}

#[tokio::test(flavor = "multi_thread")]
async fn file_upload_and_download() -> Result<()> {
    let (server, relay) = start_server().await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;
    let b = joined(&server.info, &relay, &key).await?;

    // Два с половиной МиБ — три части, последняя неполная.
    let data = sample(CHUNK * 5 / 2);
    let blob = BlobId::random()?;
    assert_eq!(upload(&a.conn, &key, blob, &data).await?, 0);
    assert_eq!(download(&b.conn, &key, blob).await?, data);

    // Пустой файл — одна пустая часть.
    let empty = BlobId::random()?;
    upload(&a.conn, &key, empty, &[]).await?;
    assert!(download(&b.conn, &key, empty).await?.is_empty());

    // Повторный Put загруженного файла: сервер сразу говорит, что всё есть.
    assert_eq!(upload(&a.conn, &key, blob, &data).await?, 3);

    // Скачивание с середины.
    let mut s = BlobStream::open(&b.conn, BlobRequest::Get { blob, from: 2 }).await?;
    assert!(matches!(
        s.reply().await?,
        BlobReply::GetReady { have: 3, .. }
    ));
    assert_eq!(
        read_chunks(&mut s, &key, blob, data.len() as u64, 2).await?,
        data[2 * CHUNK..]
    );

    // Чужая группа файла не видит.
    let other = GroupKey::generate()?;
    let c = joined(&server.info, &relay, &other).await?;
    let mut s = BlobStream::open(&c.conn, BlobRequest::Get { blob, from: 0 }).await?;
    assert_eq!(expect_fail(&mut s).await?, BlobFail::NotFound);

    // Несколько файлов параллельно на одном соединении, больше предела в 8 потоков.
    let blobs: Vec<_> = (0..12)
        .map(|_| BlobId::random())
        .collect::<Result<_, _>>()?;
    let small = sample(1000);
    let mut ups = tokio::task::JoinSet::new();
    for &id in &blobs {
        let (conn, key, small) = (a.conn.clone(), key.clone(), small.clone());
        ups.spawn(async move { upload(&conn, &key, id, &small).await });
    }
    while let Some(r) = ups.join_next().await {
        r??;
    }
    for &id in &blobs {
        assert_eq!(download(&b.conn, &key, id).await?, small);
    }
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn file_upload_resumes_after_disconnect() -> Result<()> {
    let (server, relay) = start_server().await?;
    let key = GroupKey::generate()?;
    let data = sample(CHUNK * 5 / 2);
    let size = data.len() as u64;
    let blob = BlobId::random()?;

    let a = joined(&server.info, &relay, &key).await?;
    let mut put = BlobStream::open(&a.conn, BlobRequest::Put { blob, size }).await?;
    assert_eq!(put.reply().await?, BlobReply::PutReady { have: 0 });
    put.chunk(&key, blob, size, 0, &data).await?;
    // Дожидаемся, что сервер записал часть: она приходит в Get.
    let mut get = BlobStream::open(&a.conn, BlobRequest::Get { blob, from: 0 }).await?;
    assert!(matches!(
        get.reply().await?,
        BlobReply::GetReady {
            complete: false,
            ..
        }
    ));
    assert!(matches!(
        get.reply().await?,
        BlobReply::Chunk(BlobChunk { index: 0, .. })
    ));
    a.conn.close(0u32.into(), b"bye");
    drop(a);

    let a2 = joined(&server.info, &relay, &key).await?;
    assert_eq!(upload(&a2.conn, &key, blob, &data).await?, 1);
    assert_eq!(download(&a2.conn, &key, blob).await?, data);
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn file_download_while_uploading() -> Result<()> {
    let (server, relay) = start_server().await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;
    let b = joined(&server.info, &relay, &key).await?;
    let data = sample(CHUNK * 5 / 2);
    let size = data.len() as u64;
    let blob = BlobId::random()?;

    let mut put = BlobStream::open(&a.conn, BlobRequest::Put { blob, size }).await?;
    assert_eq!(put.reply().await?, BlobReply::PutReady { have: 0 });

    // Скачивание начинается раньше, чем пришла хоть одна часть.
    let mut get = BlobStream::open(&b.conn, BlobRequest::Get { blob, from: 0 }).await?;
    assert_eq!(
        get.reply().await?,
        BlobReply::GetReady {
            size,
            have: 0,
            complete: false
        }
    );
    let reader = {
        let key = key.clone();
        tokio::spawn(async move { read_chunks(&mut get, &key, blob, size, 0).await })
    };
    for i in 0..chunk_count(size) {
        put.chunk(&key, blob, size, i, &data).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    put.send.finish()?;
    assert_eq!(put.reply().await?, BlobReply::Stored);
    assert_eq!(reader.await??, data);
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn file_limits_and_errors() -> Result<()> {
    let max = 4000u64;
    let (server, relay) = start_server_with(|c| {
        c.max_file_bytes = max;
        c.blob_quota = sealed_size(3000) + sealed_size(500);
    })
    .await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;
    let put = |blob, size| BlobStream::open(&a.conn, BlobRequest::Put { blob, size });

    // Больше предела сервера.
    let mut s = put(BlobId::random()?, max + 1).await?;
    assert_eq!(expect_fail(&mut s).await?, BlobFail::TooLarge { max });

    // Первый файл влезает, второй такой же уже нет.
    let first = BlobId::random()?;
    upload(&a.conn, &key, first, &sample(3000)).await?;
    let mut s = put(BlobId::random()?, 3000).await?;
    assert_eq!(expect_fail(&mut s).await?, BlobFail::QuotaExceeded);

    // Тот же id с другим размером.
    let mut s = put(first, 3001).await?;
    assert_eq!(expect_fail(&mut s).await?, BlobFail::SizeMismatch);

    // Часть не по порядку и часть не той длины.
    let size = 100u64;
    let blob = BlobId::random()?;
    let mut s = put(blob, size).await?;
    assert_eq!(s.reply().await?, BlobReply::PutReady { have: 0 });
    write_msg(
        &mut s.send,
        &BlobChunk {
            index: 1,
            data: vec![0; 100 + OVERHEAD],
        },
    )
    .await?;
    assert!(matches!(expect_fail(&mut s).await?, BlobFail::Protocol(_)));
    let mut s = put(blob, size).await?;
    assert_eq!(s.reply().await?, BlobReply::PutReady { have: 0 });
    write_msg(
        &mut s.send,
        &BlobChunk {
            index: 0,
            data: vec![0; 99 + OVERHEAD],
        },
    )
    .await?;
    assert!(matches!(expect_fail(&mut s).await?, BlobFail::Protocol(_)));

    // Файла нет.
    let mut s = BlobStream::open(
        &a.conn,
        BlobRequest::Get {
            blob: BlobId::random()?,
            from: 0,
        },
    )
    .await?;
    assert_eq!(expect_fail(&mut s).await?, BlobFail::NotFound);

    // Основной поток после всего этого жив.
    let mut b = joined(&server.info, &relay, &key).await?;
    let mut a = a;
    let sent = a.push_text(&key, "после файлов").await?;
    match b.next().await? {
        ServerMsg::Deliver(sealed) => assert_eq!(key.open(&sealed)?, sent),
        other => panic!("ждали Deliver, пришло {other:?}"),
    }
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn file_download_stalls_when_upload_stops() -> Result<()> {
    let (server, relay) = start_server_with(|c| c.blob_stall = Duration::from_secs(1)).await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;
    let b = joined(&server.info, &relay, &key).await?;
    let data = sample(CHUNK + 10);
    let size = data.len() as u64;
    let blob = BlobId::random()?;

    let mut put = BlobStream::open(&a.conn, BlobRequest::Put { blob, size }).await?;
    assert_eq!(put.reply().await?, BlobReply::PutReady { have: 0 });
    put.chunk(&key, blob, size, 0, &data).await?;

    let mut get = BlobStream::open(&b.conn, BlobRequest::Get { blob, from: 0 }).await?;
    assert!(matches!(get.reply().await?, BlobReply::GetReady { .. }));
    let started = std::time::Instant::now();
    assert!(matches!(
        get.reply().await?,
        BlobReply::Chunk(BlobChunk { index: 0, .. })
    ));
    assert_eq!(expect_fail(&mut get).await?, BlobFail::Stalled);
    assert!(started.elapsed() >= Duration::from_millis(900));
    // Загрузчик тоже молчал дольше blob_stall — его поток сервер закрывает.
    assert_eq!(expect_fail(&mut put).await?, BlobFail::Stalled);
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn file_reserve_then_get_waits_for_parts() -> Result<()> {
    let (server, relay) = start_server_with(|c| {
        c.max_file_bytes = 4 * 1024 * 1024;
        c.blob_quota = sealed_size(CHUNK as u64 * 2) + sealed_size(10);
    })
    .await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;
    let b = joined(&server.info, &relay, &key).await?;
    let data = sample(CHUNK * 3 / 2);
    let size = data.len() as u64;
    let blob = BlobId::random()?;

    let mut r = BlobStream::open(&a.conn, BlobRequest::Reserve { blob, size }).await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);
    assert!(
        r.next().await?.is_none(),
        "после Reserved поток закрывается"
    );
    // Повторный Reserve того же файла — как докачка: всё в порядке.
    let mut r = BlobStream::open(&a.conn, BlobRequest::Reserve { blob, size }).await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);
    // Другой размер того же id и превышение предела — те же отказы, что у Put.
    let mut r = BlobStream::open(&a.conn, BlobRequest::Reserve { blob, size: 5 }).await?;
    assert_eq!(expect_fail(&mut r).await?, BlobFail::SizeMismatch);
    let mut r = BlobStream::open(
        &a.conn,
        BlobRequest::Reserve {
            blob: BlobId::random()?,
            size: 4 * 1024 * 1024 + 1,
        },
    )
    .await?;
    assert!(matches!(
        expect_fail(&mut r).await?,
        BlobFail::TooLarge { .. }
    ));
    // Зарезервированный файл уже занимает квоту группы.
    let mut r = BlobStream::open(
        &a.conn,
        BlobRequest::Reserve {
            blob: BlobId::random()?,
            size: CHUNK as u64,
        },
    )
    .await?;
    assert_eq!(expect_fail(&mut r).await?, BlobFail::QuotaExceeded);

    // Get до первой части: сервер не говорит NotFound, а ждёт.
    let mut get = BlobStream::open(&b.conn, BlobRequest::Get { blob, from: 0 }).await?;
    assert_eq!(
        get.reply().await?,
        BlobReply::GetReady {
            size,
            have: 0,
            complete: false
        }
    );
    let reader = {
        let key = key.clone();
        tokio::spawn(async move { read_chunks(&mut get, &key, blob, size, 0).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!reader.is_finished());
    // Загрузка зарезервированного начинается с нуля.
    assert_eq!(upload(&a.conn, &key, blob, &data).await?, 0);
    assert_eq!(tokio::time::timeout(T, reader).await???, data);
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn file_abort_wakes_waiting_get_and_frees_quota() -> Result<()> {
    let (server, relay) =
        start_server_with(|c| c.blob_quota = sealed_size(CHUNK as u64 * 2)).await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;
    let b = joined(&server.info, &relay, &key).await?;
    let data = sample(CHUNK * 2);
    let size = data.len() as u64;
    let blob = BlobId::random()?;

    let mut r = BlobStream::open(&a.conn, BlobRequest::Reserve { blob, size }).await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);
    // Первая часть ушла, потом загрузчик бросил поток (файл изменился).
    let mut put = BlobStream::open(&a.conn, BlobRequest::Put { blob, size }).await?;
    assert_eq!(put.reply().await?, BlobReply::PutReady { have: 0 });
    put.chunk(&key, blob, size, 0, &data).await?;

    let mut get = BlobStream::open(&b.conn, BlobRequest::Get { blob, from: 0 }).await?;
    assert!(matches!(get.reply().await?, BlobReply::GetReady { .. }));
    assert!(matches!(
        get.reply().await?,
        BlobReply::Chunk(BlobChunk { index: 0, .. })
    ));
    put.send.finish()?;
    drop(put);

    let started = std::time::Instant::now();
    let mut ab = BlobStream::open(&a.conn, BlobRequest::Abort { blob }).await?;
    assert_eq!(ab.reply().await?, BlobReply::Aborted);
    // Ждущий получает Cancelled сразу, а не через blob_stall (10 с в тесте).
    assert_eq!(expect_fail(&mut get).await?, BlobFail::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));

    // Файла больше нет, место свободно для нового такого же.
    let mut g = BlobStream::open(&b.conn, BlobRequest::Get { blob, from: 0 }).await?;
    assert_eq!(expect_fail(&mut g).await?, BlobFail::NotFound);
    let other = BlobId::random()?;
    let mut r = BlobStream::open(&a.conn, BlobRequest::Reserve { blob: other, size }).await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);
    // Отмена неизвестного файла — тоже Aborted.
    let mut ab = BlobStream::open(
        &a.conn,
        BlobRequest::Abort {
            blob: BlobId::random()?,
        },
    )
    .await?;
    assert_eq!(ab.reply().await?, BlobReply::Aborted);
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn file_total_quota_covers_all_groups() -> Result<()> {
    let (server, relay) = start_server_with(|c| {
        c.blob_quota = 64 * 1024 * 1024;
        c.blob_total_quota = sealed_size(3000) + sealed_size(500);
    })
    .await?;
    let (k1, k2) = (GroupKey::generate()?, GroupKey::generate()?);
    let a = joined(&server.info, &relay, &k1).await?;
    let b = joined(&server.info, &relay, &k2).await?;
    upload(&a.conn, &k1, BlobId::random()?, &sample(3000)).await?;
    // У второй группы своя квота свободна, но общее место сервера кончилось.
    let mut s = BlobStream::open(
        &b.conn,
        BlobRequest::Put {
            blob: BlobId::random()?,
            size: 3000,
        },
    )
    .await?;
    assert_eq!(expect_fail(&mut s).await?, BlobFail::QuotaExceeded);
    upload(&b.conn, &k2, BlobId::random()?, &sample(500)).await?;
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn file_stream_rejects_oversized_frames() -> Result<()> {
    let (server, relay) = start_server().await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;

    // Запрос с префиксом длины 16 МиБ: сервер отвечает сразу, тела не ждёт
    // (и буфер под него не выделяет).
    let (mut send, recv) = a.conn.open_bi().await?;
    send.write_all(&(16u32 * 1024 * 1024).to_be_bytes()).await?;
    let mut s = BlobStream { send, recv };
    match expect_fail(&mut s).await? {
        BlobFail::Protocol(m) => assert!(m.contains("допустимого 256"), "{m}"),
        other => panic!("ждали Protocol, пришло {other:?}"),
    }

    // Часть файла длиннее предела кадра части.
    let size = 100u64;
    let mut s = BlobStream::open(
        &a.conn,
        BlobRequest::Put {
            blob: BlobId::random()?,
            size,
        },
    )
    .await?;
    assert_eq!(s.reply().await?, BlobReply::PutReady { have: 0 });
    let too_long = (CHUNK + OVERHEAD + 65) as u32;
    s.send.write_all(&too_long.to_be_bytes()).await?;
    match expect_fail(&mut s).await? {
        BlobFail::Protocol(m) => assert!(m.contains("больше допустимого"), "{m}"),
        other => panic!("ждали Protocol, пришло {other:?}"),
    }
    server.shutdown().await
}

/// Ждущие частей `Get` занимают только свои пропуска: `Reserve`, `Abort` и
/// `Put` того же соединения, того же источника и другой группы проходят.
#[tokio::test(flavor = "multi_thread")]
async fn file_waiting_gets_do_not_block_other_streams() -> Result<()> {
    let (server, relay) = start_server_with(|c| c.blob_stall = Duration::from_secs(60)).await?;
    let (k1, k2) = (GroupKey::generate()?, GroupKey::generate()?);
    let a = joined(&server.info, &relay, &k1).await?;
    let b = joined(&server.info, &relay, &k1).await?;
    let c = joined(&server.info, &relay, &k1).await?;
    let other = joined(&server.info, &relay, &k2).await?;
    let data = sample(CHUNK + 10);
    let size = data.len() as u64;
    let blob = BlobId::random()?;

    let mut r = BlobStream::open(&a.conn, BlobRequest::Reserve { blob, size }).await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);
    // По 10 Get на двух соединениях: на каждом 8 обслуживаются (весь пул
    // соединения) и 2 ждут; у группы заняты все 16 мест под Get.
    let mut gets = Vec::new();
    for conn in [&b.conn, &c.conn] {
        for _ in 0..10 {
            gets.push(BlobStream::open(conn, BlobRequest::Get { blob, from: 0 }).await?);
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    // То же соединение: Reserve и Abort пропусков Get не ждут.
    let mut r = BlobStream::open(
        &b.conn,
        BlobRequest::Reserve {
            blob: BlobId::random()?,
            size: 10,
        },
    )
    .await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);
    let mut ab = BlobStream::open(
        &c.conn,
        BlobRequest::Abort {
            blob: BlobId::random()?,
        },
    )
    .await?;
    assert_eq!(ab.reply().await?, BlobReply::Aborted);
    // Другая группа: и Reserve, и Put.
    let mut r = BlobStream::open(
        &other.conn,
        BlobRequest::Reserve {
            blob: BlobId::random()?,
            size: 10,
        },
    )
    .await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);
    let ob = BlobId::random()?;
    upload(&other.conn, &k2, ob, &sample(500)).await?;
    assert_eq!(download(&other.conn, &k2, ob).await?, sample(500));
    // Источник той же группы загружает файл, которого ждут все Get.
    assert_eq!(upload(&a.conn, &k1, blob, &data).await?, 0);
    for mut g in gets {
        match g.reply().await? {
            BlobReply::GetReady { size: s, .. } => assert_eq!(s, size),
            other => anyhow::bail!("ждали GetReady, пришло {other:?}"),
        }
        assert_eq!(read_chunks(&mut g, &k1, blob, size, 0).await?, data);
    }
    server.shutdown().await
}

// ---------- защита от злоупотреблений ----------

/// Отправить первое сообщение и дождаться отказа: текст ошибки.
async fn join_error(c: &mut Client, msg: &ClientMsg) -> Result<String> {
    write_msg(&mut c.send, msg).await?;
    match c.next().await? {
        ServerMsg::Error(e) => Ok(e),
        other => anyhow::bail!("ждали Error, пришло {other:?}"),
    }
}

fn join_as_admin(key: &GroupKey) -> ClientMsg {
    ClientMsg::JoinAsAdmin {
        group_id: key.group_id(),
        join_secret: key.join_secret(),
        admin_key: ADMIN,
    }
}

fn join_with_token(key: &GroupKey, token: &str) -> ClientMsg {
    ClientMsg::JoinWithToken {
        group_id: key.group_id(),
        join_secret: key.join_secret(),
        token: token.into(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn new_group_needs_admin_key() -> Result<()> {
    let (server, relay) = start_server().await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;
    let plain = ClientMsg::Join {
        group_id: key.group_id(),
        join_secret: key.join_secret(),
    };

    // Без токена группа не создаётся.
    let mut c = Client::connect(&info, &relay, "test-token").await?;
    let e = join_error(&mut c, &plain).await?;
    assert!(e.contains("группы нет"), "{e}");

    // С неверным токеном тоже.
    let mut c = Client::connect(&info, &relay, "test-token").await?;
    let e = join_error(&mut c, &join_with_token(&key, "wrong-token")).await?;
    assert!(e.contains("код сервера"), "{e}");

    // С верным токеном relay, но без ключа администратора — тоже нет: так
    // входят старые клиенты и устройства с кодом приглашения.
    let mut c = Client::connect(&info, &relay, "test-token").await?;
    let e = join_error(&mut c, &join_with_token(&key, "test-token")).await?;
    assert!(e.contains("кодом сервера администратора"), "{e}");

    // С неверным ключом администратора — отказ.
    let mut c = Client::connect(&info, &relay, "test-token").await?;
    let mut bad = join_as_admin(&key);
    if let ClientMsg::JoinAsAdmin { admin_key, .. } = &mut bad {
        admin_key.0[0] ^= 1;
    }
    write_msg(&mut c.send, &bad).await?;
    assert_eq!(
        c.next().await?,
        ServerMsg::AdminFailed(clipwire_core::admin::AdminFail::BadKey)
    );

    // С ключом администратора создаётся; дальше пускает и обычный Join, и
    // вход с токеном relay, как у старых клиентов (/3–/8).
    let mut a = Client::connect(&info, &relay, "test-token").await?;
    assert!(a.join(&key).await?.is_empty());
    let mut b = Client::connect(&info, &relay, "test-token").await?;
    assert!(b.join_plain(&key).await?.is_empty());
    let mut old = Client::connect(&info, &relay, "test-token").await?;
    assert!(
        old.join_msg(&join_with_token(&key, "test-token"))
            .await?
            .is_empty()
    );
    let sent = a.push_text(&key, "привет").await?;
    match b.next().await? {
        ServerMsg::Deliver(s) => assert_eq!(key.open(&s)?, sent),
        other => anyhow::bail!("ждали Deliver, пришло {other:?}"),
    }

    // Чужой секрет к существующей группе не пускает и с токеном.
    let mut evil = Client::connect(&info, &relay, "test-token").await?;
    let mut wrong = join_with_token(&key, "test-token");
    if let ClientMsg::JoinWithToken { join_secret, .. } = &mut wrong {
        *join_secret = GroupKey::generate()?.join_secret();
    }
    let e = join_error(&mut evil, &wrong).await?;
    assert!(e.contains("секрет"), "{e}");
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn max_groups_limits_new_groups() -> Result<()> {
    let guards = Guards {
        max_groups: 2,
        ..Guards::default()
    };
    let (server, relay) = start_server_guarded(|_| {}, guards).await?;
    let keys = [
        GroupKey::generate()?,
        GroupKey::generate()?,
        GroupKey::generate()?,
    ];
    joined(&server.info, &relay, &keys[0]).await?;
    joined(&server.info, &relay, &keys[1]).await?;
    let mut c = Client::connect(&server.info, &relay, "test-token").await?;
    let e = join_error(&mut c, &join_as_admin(&keys[2])).await?;
    assert!(e.contains("предельное число групп"), "{e}");
    // В существующие группы входить можно.
    joined(&server.info, &relay, &keys[0]).await?;
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn max_devices_limits_new_devices_in_group() -> Result<()> {
    let guards = Guards {
        max_devices: 2,
        ..Guards::default()
    };
    let (server, relay) = start_server_guarded(|_| {}, guards).await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;
    let b = joined(&server.info, &relay, &key).await?;
    // Третье новое устройство группа не берёт, с понятной причиной.
    let mut c = Client::connect(&server.info, &relay, "test-token").await?;
    let e = join_error(&mut c, &join_with_token(&key, "test-token")).await?;
    assert!(e.contains("предельное число устройств"), "{e}");
    // Вход уже известных устройств покрыт тестом хранилища
    // (`new_devices_stop_at_max_devices_but_known_ones_return`): здесь у
    // каждого соединения свой ключ iroh, то есть новое устройство.
    drop((a, b));
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_first_frame_is_rejected() -> Result<()> {
    let (server, relay) = start_server().await?;
    let key = GroupKey::generate()?;

    // Длинный токен: кадр больше 512 байт.
    let mut c = Client::connect(&server.info, &relay, "test-token").await?;
    let e = join_error(&mut c, &join_with_token(&key, &"x".repeat(1000))).await?;
    assert!(e.contains("слишком большое"), "{e}");

    // Префикс длины 16 МиБ без тела: отказ сразу, тело сервер не ждёт.
    let mut c = Client::connect(&server.info, &relay, "test-token").await?;
    c.send
        .write_all(&(16u32 * 1024 * 1024).to_be_bytes())
        .await?;
    match c.next().await? {
        ServerMsg::Error(e) => assert!(e.contains("слишком большое"), "{e}"),
        other => anyhow::bail!("ждали Error, пришло {other:?}"),
    }
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn history_over_16_mib_is_sent_item_by_item() -> Result<()> {
    let (server, relay) = start_server_with(|c| c.max_item_bytes = 7 * 1024 * 1024).await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;
    let mut a = joined(&info, &relay, &key).await?;
    let mut b = joined(&info, &relay, &key).await?;
    // Три элемента по 6 МиБ: вместе больше предела одного кадра (16 МиБ).
    let big = "ж".repeat(3 * 1024 * 1024);
    let mut sent = Vec::new();
    for i in 0..3 {
        sent.push(a.push_text(&key, &format!("{i}{big}")).await?);
    }
    // B получил все три: значит, сервер их сохранил.
    for want in &sent {
        match b.next().await? {
            ServerMsg::Deliver(s) => assert_eq!(&key.open(&s)?, want),
            other => anyhow::bail!("ждали Deliver, пришло {other:?}"),
        }
    }
    let mut c = Client::connect(&info, &relay, "test-token").await?;
    let history = c.join_plain(&key).await?;
    assert_eq!(history.len(), 3);
    for ((item, _), want) in history.iter().zip(&sent) {
        assert_eq!(&key.open(item)?, want);
    }
    server.shutdown().await
}

/// Кадр пришёл не целиком, а отправителю в это время рассылают чужой элемент:
/// уже прочитанное начало не теряется.
#[tokio::test(flavor = "multi_thread")]
async fn broadcast_does_not_break_a_half_read_frame() -> Result<()> {
    let (server, relay) = start_server().await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;
    let mut a = joined(&info, &relay, &key).await?;
    let mut b = joined(&info, &relay, &key).await?;

    let item = Item::new(a.device, Content::Text("длинное".repeat(100)));
    let frame = clipwire_core::proto::encode_frame(&ClientMsg::Push(key.seal(&item)?))?;
    let (head, tail) = frame.split_at(frame.len() / 2);
    a.send.write_all(head).await?;
    // Сервер успел начать читать кадр.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let other = b.push_text(&key, "встречное").await?;
    match a.next().await? {
        ServerMsg::Deliver(s) => assert_eq!(key.open(&s)?, other),
        m => anyhow::bail!("ждали Deliver, пришло {m:?}"),
    }
    a.send.write_all(tail).await?;
    match b.next().await? {
        ServerMsg::Deliver(s) => assert_eq!(key.open(&s)?, item),
        m => anyhow::bail!("ждали Deliver, пришло {m:?}"),
    }
    server.shutdown().await
}

/// Элемент пришёл, пока новое соединение ещё качает историю, и id у него
/// меньше уже отданных: он уходит следом за историей.
#[tokio::test(flavor = "multi_thread")]
async fn item_pushed_during_join_history_is_delivered() -> Result<()> {
    let (server, relay) = start_server_with(|c| c.max_item_bytes = 7 * 1024 * 1024).await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;
    let mut a = joined(&info, &relay, &key).await?;
    let mut b = joined(&info, &relay, &key).await?;
    // Больше окна QUIC: пока C не читает, сервер стоит посреди истории.
    let big = "ж".repeat(3 * 1024 * 1024);
    for i in 0..3 {
        a.push_text(&key, &format!("{i}{big}")).await?;
        b.next().await?;
    }
    let mut c = Client::connect(&info, &relay, "test-token").await?;
    write_msg(&mut c.send, &join_as_admin(&key)).await?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    let late = Item::backdated(a.device, Content::Text("позже".into()), now - 60_000);
    write_msg(&mut a.send, &ClientMsg::Push(key.seal(&late)?)).await?;
    // Сервер его принял.
    b.next().await?;

    assert_eq!(c.next().await?, ServerMsg::Joined);
    loop {
        match c.next().await? {
            ServerMsg::History { .. } => {}
            ServerMsg::HistoryEnd => break,
            m => anyhow::bail!("ждали историю, пришло {m:?}"),
        }
    }
    match c.next().await? {
        ServerMsg::Deliver(s) => assert_eq!(key.open(&s)?, late),
        m => anyhow::bail!("ждали Deliver, пришло {m:?}"),
    }
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn item_from_the_future_is_dropped() -> Result<()> {
    let (server, relay) = start_server().await?;
    let key = GroupKey::generate()?;
    let mut a = joined(&server.info, &relay, &key).await?;
    let mut b = joined(&server.info, &relay, &key).await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    // Дальше суток вперёд — отбрасывается.
    let future = Item::backdated(
        a.device,
        Content::Text("из будущего".into()),
        now + 25 * 3_600_000,
    );
    write_msg(&mut a.send, &ClientMsg::Push(key.seal(&future)?)).await?;
    write_msg(&mut a.send, &ClientMsg::Backfill(key.seal(&future)?)).await?;
    // Соединение не рвётся, следующий нормальный элемент доходит первым.
    let normal = a.push_text(&key, "сейчас").await?;
    match b.next().await? {
        ServerMsg::Deliver(s) => assert_eq!(key.open(&s)?, normal),
        other => anyhow::bail!("ждали Deliver, пришло {other:?}"),
    }
    // Часы спешат на час: элемент принимается, копирование не теряется.
    let ahead = Item::backdated(
        a.device,
        Content::Text("часы спешат".into()),
        now + 3_600_000,
    );
    write_msg(&mut a.send, &ClientMsg::Push(key.seal(&ahead)?)).await?;
    match b.next().await? {
        ServerMsg::Deliver(s) => assert_eq!(key.open(&s)?, ahead),
        other => anyhow::bail!("ждали Deliver, пришло {other:?}"),
    }
    // Элемента дальше суток нет и в истории.
    let mut c = Client::connect(&server.info, &relay, "test-token").await?;
    let history = c.join_plain(&key).await?;
    assert_eq!(history.len(), 2);
    assert_eq!(key.open(&history[0].0)?, normal);
    assert_eq!(key.open(&history[1].0)?, ahead);
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_reserve_frees_quota() -> Result<()> {
    let guards = Guards {
        reserve_ttl: Duration::from_secs(1),
        ..Guards::default()
    };
    let (server, relay) =
        start_server_guarded(|c| c.blob_quota = sealed_size(1000), guards).await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;
    let reserve = |blob| BlobRequest::Reserve { blob, size: 1000 };
    let first = BlobId::random()?;
    let mut r = BlobStream::open(&a.conn, reserve(first)).await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);

    // Квота занята резервом без единой части.
    let second = BlobId::random()?;
    let mut r = BlobStream::open(&a.conn, reserve(second)).await?;
    assert_eq!(expect_fail(&mut r).await?, BlobFail::QuotaExceeded);

    // Через срок резерва чистка его убирает, и место освобождается.
    let started = std::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut r = BlobStream::open(&a.conn, reserve(second)).await?;
        match r.reply().await? {
            BlobReply::Reserved => break,
            BlobReply::Error(BlobFail::QuotaExceeded) if started.elapsed() < T => {}
            other => anyhow::bail!("ждали Reserved, пришло {other:?}"),
        }
    }
    let mut g = BlobStream::open(
        &a.conn,
        BlobRequest::Get {
            blob: first,
            from: 0,
        },
    )
    .await?;
    assert_eq!(expect_fail(&mut g).await?, BlobFail::NotFound);
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn reserves_per_device_are_limited() -> Result<()> {
    let guards = Guards {
        max_reserves: 2,
        ..Guards::default()
    };
    let (server, relay) = start_server_guarded(|_| {}, guards).await?;
    let key = GroupKey::generate()?;
    let a = joined(&server.info, &relay, &key).await?;
    let reserve = |blob| BlobRequest::Reserve { blob, size: 10 };
    let mut first = None;
    for _ in 0..2 {
        let blob = BlobId::random()?;
        first.get_or_insert(blob);
        let mut r = BlobStream::open(&a.conn, reserve(blob)).await?;
        assert_eq!(r.reply().await?, BlobReply::Reserved);
    }
    // Сверх предела — временная ошибка: агент повторит, а не снимет файл.
    let blob = BlobId::random()?;
    let mut r = BlobStream::open(&a.conn, reserve(blob)).await?;
    assert_eq!(expect_fail(&mut r).await?, BlobFail::Stalled);
    // Повторный Reserve уже заведённого файла в предел не упирается.
    let mut r = BlobStream::open(&a.conn, reserve(first.unwrap())).await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);
    // У другого устройства группы свой счёт.
    let b = joined(&server.info, &relay, &key).await?;
    let mut r = BlobStream::open(&b.conn, reserve(blob)).await?;
    assert_eq!(r.reply().await?, BlobReply::Reserved);
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_groups_free_their_slots() -> Result<()> {
    let guards = Guards {
        max_groups: 1,
        group_idle: Duration::from_secs(1),
        ..Guards::default()
    };
    let (server, relay) = start_server_guarded(|_| {}, guards).await?;
    let (old, new) = (GroupKey::generate()?, GroupKey::generate()?);
    // Пока устройство группы на связи, группу не трогают.
    let a = joined(&server.info, &relay, &old).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let mut c = Client::connect(&server.info, &relay, "test-token").await?;
    let e = join_error(&mut c, &join_as_admin(&new)).await?;
    assert!(e.contains("предельное число групп"), "{e}");
    // Отключилось — после срока группа без элементов и файлов удаляется.
    // Эндпоинт закрываем явно: так закрытие соединения точно уходит серверу.
    a.conn.close(0u32.into(), b"bye");
    a._ep.close().await;
    let started = std::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut c = Client::connect(&server.info, &relay, "test-token").await?;
        match c.join(&new).await {
            Ok(_) => break,
            Err(_) if started.elapsed() < T => {}
            Err(e) => return Err(e),
        }
    }
    server.shutdown().await
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_per_device_are_limited() -> Result<()> {
    let guards = Guards {
        max_device_conns: 2,
        ..Guards::default()
    };
    let (server, relay) = start_server_guarded(|_| {}, guards).await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;
    let ep = endpoint(&relay, "test-token").await?;
    let mut c1 = Client::connect_on(ep.clone(), &info, &relay).await?;
    c1.join(&key).await?;
    let mut c2 = Client::connect_on(ep.clone(), &info, &relay).await?;
    c2.join(&key).await?;

    let mut c3 = Client::connect_on(ep.clone(), &info, &relay).await?;
    let e = join_error(&mut c3, &join_with_token(&key, "test-token")).await?;
    assert!(e.contains("слишком много соединений"), "{e}");

    // Другого устройства это не касается.
    joined(&info, &relay, &key).await?;

    // Закрыли одно соединение — место вернулось.
    c1.conn.close(0u32.into(), b"bye");
    drop(c1);
    let started = std::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut c = Client::connect_on(ep.clone(), &info, &relay).await?;
        match c.join(&key).await {
            Ok(_) => break,
            Err(_) if started.elapsed() < T => {}
            Err(e) => return Err(e),
        }
    }
    drop(c2);
    server.shutdown().await
}

/// Клиент, предлагающий оба ALPN, получает `clipwire/4`; на `GetStats` сервер
/// считает элементы и целиком загруженные файлы группы.
#[tokio::test]
async fn new_alpn_and_group_stats() -> Result<()> {
    use clipwire_core::proto::{ALPN_4, GroupStats};
    let (server, relay) = start_server().await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;

    // Выбор ALPN: оба предложены — новейший; только старый — старый.
    let url: RelayUrl = relay.parse()?;
    let addr = EndpointAddr::new(PublicKey::from_bytes(&info.server_id)?).with_relay_url(url);
    let ep = endpoint(&relay, "test-token").await?;
    let opts = iroh::endpoint::ConnectOptions::new().with_additional_alpns(vec![ALPN.to_vec()]);
    let conn = tokio::time::timeout(T, async {
        anyhow::Ok(
            ep.connect_with_opts(addr.clone(), ALPN_4, opts)
                .await?
                .await?,
        )
    })
    .await??;
    assert_eq!(conn.alpn(), ALPN_4);
    let old = tokio::time::timeout(T, ep.connect(addr, ALPN)).await??;
    assert_eq!(old.alpn(), ALPN);

    let mut a = Client::connect(&info, &relay, "test-token").await?;
    a.join(&key).await?;
    write_msg(&mut a.send, &ClientMsg::GetStats).await?;
    match a.next().await? {
        ServerMsg::Stats(s) => assert_eq!(
            s,
            GroupStats {
                quota: 64 * 1024 * 1024,
                ..GroupStats::default()
            }
        ),
        other => anyhow::bail!("ждали Stats, пришло {other:?}"),
    }
    a.push_text(&key, "раз").await?;
    a.push_text(&key, "два").await?;
    let data = sample(clipwire_core::blob::CHUNK + 10);
    upload(&a.conn, &key, BlobId([7; 16]), &data).await?;
    write_msg(&mut a.send, &ClientMsg::GetStats).await?;
    match a.next().await? {
        ServerMsg::Stats(s) => {
            assert_eq!(s.items, 2);
            assert!(s.item_bytes > 0);
            assert_eq!(s.files, 1);
            assert_eq!(s.file_bytes, data.len() as u64);
            assert_eq!(s.quota_used, sealed_size(data.len() as u64));
        }
        other => anyhow::bail!("ждали Stats, пришло {other:?}"),
    }
    Ok(())
}

impl Client {
    /// Подключиться по выбранному ALPN (`clipwire/5` и т. п.).
    async fn connect_alpn(info: &ServerInfo, relay_url: &str, alpn: &[u8]) -> Result<Self> {
        let ep = endpoint(relay_url, "test-token").await?;
        let url: RelayUrl = relay_url.parse()?;
        let addr = EndpointAddr::new(PublicKey::from_bytes(&info.server_id)?).with_relay_url(url);
        let conn = tokio::time::timeout(T, ep.connect(addr, alpn))
            .await
            .context("таймаут подключения")??;
        let (send, recv) = conn.open_bi().await?;
        let device = DeviceId(*ep.id().as_bytes());
        Ok(Self {
            _ep: ep,
            conn,
            device,
            send,
            recv,
        })
    }
}

/// Записка об удалении: сразу всем по `clipwire/5`, кроме отправителя, и
/// при входе после истории; соединениям по старым ALPN — никогда.
#[tokio::test]
async fn deletes_reach_v5_only() -> Result<()> {
    use clipwire_core::proto::{ALPN_4, ALPN_5};
    let (server, relay) = start_server().await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;

    let mut a = Client::connect_alpn(&info, &relay, ALPN_5).await?;
    a.join(&key).await?;
    let mut b = Client::connect_alpn(&info, &relay, ALPN_5).await?;
    b.join(&key).await?;
    let mut old = Client::connect_alpn(&info, &relay, ALPN_4).await?;
    old.join(&key).await?;

    write_msg(&mut a.send, &ClientMsg::Delete(b"note-1".to_vec())).await?;
    match b.next().await? {
        ServerMsg::Deleted(n) => assert_eq!(n, b"note-1"),
        other => anyhow::bail!("ждали Deleted, пришло {other:?}"),
    }
    // Ни отправителю, ни старому клиенту ничего: проверяем по следующему
    // элементу, который приходит всем.
    let mut c = Client::connect_alpn(&info, &relay, ALPN_5).await?;
    c.join(&key).await?;
    match c.next().await? {
        ServerMsg::Deleted(n) => assert_eq!(n, b"note-1", "записка при входе"),
        other => anyhow::bail!("ждали Deleted при входе, пришло {other:?}"),
    }
    b.push_text(&key, "после удаления").await?;
    for (name, cl) in [("отправитель", &mut a), ("старый клиент", &mut old)]
    {
        match cl.next().await? {
            ServerMsg::Deliver(_) => {}
            other => anyhow::bail!("{name}: ждали Deliver, пришло {other:?}"),
        }
    }
    // Слишком большая записка — отказ и разрыв.
    let big = vec![0u8; clipwire_core::delete::MAX_DELETE_BYTES + 1];
    write_msg(&mut a.send, &ClientMsg::Delete(big)).await?;
    loop {
        match a.next().await {
            Ok(ServerMsg::Error(_)) | Err(_) => break,
            Ok(_) => {}
        }
    }
    Ok(())
}

/// `DevicesChanged`: соединения по `clipwire/6` узнают о входе, новой
/// карточке и уходе других устройств; по `clipwire/5` и ниже — никогда, и
/// `Deleted` по `clipwire/6` по-прежнему приходит.
#[tokio::test]
async fn devices_changed_reaches_v6_only() -> Result<()> {
    use clipwire_core::proto::{ALPN_5, ALPN_6};
    let (server, relay) = start_server().await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;

    let mut a = Client::connect_alpn(&info, &relay, ALPN_6).await?;
    a.join(&key).await?;
    let mut old = Client::connect_alpn(&info, &relay, ALPN_5).await?;
    old.join(&key).await?;
    match a.next().await.context("шаг 1")? {
        ServerMsg::DevicesChanged => {}
        other => anyhow::bail!("вход старого клиента: ждали DevicesChanged, пришло {other:?}"),
    }

    let mut b = Client::connect_alpn(&info, &relay, ALPN_6).await?;
    b.join(&key).await?;
    match a.next().await.context("шаг 2")? {
        ServerMsg::DevicesChanged => {}
        other => anyhow::bail!("вход b: ждали DevicesChanged, пришло {other:?}"),
    }
    write_msg(&mut b.send, &ClientMsg::PublishCard(b"card".to_vec())).await?;
    match a.next().await.context("шаг 3")? {
        ServerMsg::DevicesChanged => {}
        other => anyhow::bail!("карточка b: ждали DevicesChanged, пришло {other:?}"),
    }
    // Удаление по v6 работает, как по v5.
    write_msg(&mut b.send, &ClientMsg::Delete(b"note".to_vec())).await?;
    match a.next().await.context("шаг 4")? {
        ServerMsg::Deleted(n) => assert_eq!(n, b"note"),
        other => anyhow::bail!("ждали Deleted, пришло {other:?}"),
    }
    // Закрыть явно: простой drop сервер заметит только по таймауту.
    b.conn.close(0u32.into(), b"bye");
    b._ep.close().await;
    match a.next().await.context("шаг 5")? {
        ServerMsg::DevicesChanged => {}
        other => anyhow::bail!("уход b: ждали DevicesChanged, пришло {other:?}"),
    }
    // Старый клиент ничего этого не получал: первым к нему приходит элемент.
    a.push_text(&key, "проверка").await?;
    loop {
        match old.next().await? {
            ServerMsg::Deliver(_) => break,
            ServerMsg::Deleted(_) => {}
            other => anyhow::bail!("старый клиент: пришло {other:?}"),
        }
    }
    Ok(())
}

/// `ServerInfo`: по `clipwire/7` сервер после входа сообщает свою версию,
/// по `clipwire/6` и ниже — нет (старый клиент оборвал бы соединение).
#[tokio::test]
async fn server_info_reaches_v7_only() -> Result<()> {
    use clipwire_core::proto::{ALPN_6, ALPN_7};
    let (server, relay) = start_server().await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;

    let mut new = Client::connect_alpn(&info, &relay, ALPN_7).await?;
    new.join(&key).await?;
    match new.next().await.context("версия")? {
        ServerMsg::ServerInfo { version } => assert_eq!(version, env!("CARGO_PKG_VERSION")),
        other => anyhow::bail!("ждали ServerInfo, пришло {other:?}"),
    }

    let mut old = Client::connect_alpn(&info, &relay, ALPN_6).await?;
    old.join(&key).await?;
    new.push_text(&key, "проверка").await?;
    loop {
        match old.next().await? {
            ServerMsg::Deliver(_) => break,
            ServerMsg::DevicesChanged | ServerMsg::Deleted(_) => {}
            other => anyhow::bail!("клиент /6: пришло {other:?}"),
        }
    }
    Ok(())
}

// --- Закрепы группы (`clipwire/8`) ---

/// Закреп с текстом `text` и подписью `note`: запечатанные состояние и
/// содержимое.
fn sealed_pin(
    key: &GroupKey,
    pin: &clipwire_core::PinId,
    device: DeviceId,
    text: &str,
    note: &str,
    pinned: bool,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let item = Item::new(device, Content::Text(text.into()));
    let state = clipwire_core::PinState {
        hash: item.content.hash(),
        pinned,
        note: note.into(),
        at_ms: 1,
        seq: 1,
        device,
    };
    Ok((
        key.seal_pin_state(pin, &state)?,
        key.seal_pin_content(pin, &item)?,
    ))
}

impl Client {
    /// Следующее сообщение о закрепах: прочие (`ServerInfo`,
    /// `DevicesChanged`) пропускаются.
    async fn next_pin(&mut self) -> Result<ServerMsg> {
        loop {
            match self.next().await? {
                ServerMsg::ServerInfo { .. } | ServerMsg::DevicesChanged => {}
                other => return Ok(other),
            }
        }
    }

    async fn pin_set(
        &mut self,
        pin_id: clipwire_core::PinId,
        base_rev: u64,
        pinned: bool,
        state: Vec<u8>,
        content: Option<Vec<u8>>,
        blobs: Vec<BlobId>,
    ) -> Result<ServerMsg> {
        let msg = ClientMsg::PinSet {
            pin_id,
            base_rev,
            pinned,
            state,
            content,
            blobs,
        };
        write_msg(&mut self.send, &msg).await?;
        self.next_pin().await
    }

    async fn pins_since(
        &mut self,
        rev: u64,
    ) -> Result<(Vec<clipwire_core::proto::PinRecord>, bool)> {
        write_msg(&mut self.send, &ClientMsg::PinsSince { rev }).await?;
        match self.next_pin().await? {
            ServerMsg::Pins { records, more, .. } => Ok((records, more)),
            other => anyhow::bail!("ждали Pins, пришло {other:?}"),
        }
    }
}

/// Закреп: создание, рассылка `Pinned` только по `clipwire/8`, отказ на
/// устаревший `base_rev`, правка подписи без содержимого, снятие, выдача
/// при входе через `PinsSince`.
#[tokio::test]
async fn pins_cas_and_broadcast_reach_v8_only() -> Result<()> {
    use clipwire_core::PinId;
    use clipwire_core::proto::{ALPN_7, ALPN_8};
    let (server, relay) = start_server().await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;

    let mut a = Client::connect_alpn(&info, &relay, ALPN_8).await?;
    a.join(&key).await?;
    let mut b = Client::connect_alpn(&info, &relay, ALPN_8).await?;
    b.join(&key).await?;
    let mut old = Client::connect_alpn(&info, &relay, ALPN_7).await?;
    old.join(&key).await?;

    let pin = PinId::random()?;
    let (state, content) = sealed_pin(&key, &pin, a.device, "ssh-ключ", "сервер", true)?;
    match a
        .pin_set(pin, 0, true, state.clone(), Some(content.clone()), vec![])
        .await?
    {
        ServerMsg::PinAccepted { pin_id, rev } => assert_eq!((pin_id, rev), (pin, 1)),
        other => anyhow::bail!("ждали PinAccepted, пришло {other:?}"),
    }
    match b.next_pin().await? {
        ServerMsg::Pinned(rec) => {
            assert_eq!((rec.pin_id, rec.rev, rec.pinned), (pin, 1, true));
            let st = key.open_pin_state(&pin, &rec.state)?;
            assert_eq!(st.note, "сервер");
            let item = key.open_pin_content(&pin, rec.content.as_ref().context("содержимое")?)?;
            assert!(st.matches(&item));
            assert_eq!(rec.content_len, content.len() as u64);
        }
        other => anyhow::bail!("ждали Pinned, пришло {other:?}"),
    }

    // b не видел правки 1: отказ с текущей записью.
    let (s2, _) = sealed_pin(&key, &pin, b.device, "ssh-ключ", "старый", true)?;
    match b.pin_set(pin, 0, true, s2, None, vec![]).await? {
        ServerMsg::PinRejected { pin_id, current } => {
            assert_eq!(pin_id, pin);
            let cur = current.context("текущая запись")?;
            assert_eq!((cur.rev, cur.state), (1, state.clone()));
        }
        other => anyhow::bail!("ждали PinRejected, пришло {other:?}"),
    }
    // С верным base_rev — только подпись, содержимое прежнее.
    let (s3, _) = sealed_pin(&key, &pin, b.device, "ssh-ключ", "прод", true)?;
    match b.pin_set(pin, 1, true, s3, None, vec![]).await? {
        ServerMsg::PinAccepted { rev, .. } => assert_eq!(rev, 2),
        other => anyhow::bail!("ждали PinAccepted, пришло {other:?}"),
    }
    match a.next_pin().await? {
        ServerMsg::Pinned(rec) => {
            assert_eq!(rec.rev, 2);
            assert_eq!(key.open_pin_state(&pin, &rec.state)?.note, "прод");
            assert_eq!(rec.content.as_deref(), Some(&content[..]));
        }
        other => anyhow::bail!("ждали Pinned, пришло {other:?}"),
    }
    // Закреп, о котором сервер не знает, с base_rev не 0.
    let ghost = PinId::random()?;
    let (s4, c4) = sealed_pin(&key, &ghost, a.device, "x", "", true)?;
    match a.pin_set(ghost, 7, true, s4, Some(c4), vec![]).await? {
        ServerMsg::PinRejected { current: None, .. } => {}
        other => anyhow::bail!("ждали PinRejected без записи, пришло {other:?}"),
    }
    // Снятие: запись остаётся без содержимого.
    let (s5, _) = sealed_pin(&key, &pin, a.device, "ssh-ключ", "", false)?;
    match a.pin_set(pin, 2, false, s5, None, vec![]).await? {
        ServerMsg::PinAccepted { rev, .. } => assert_eq!(rev, 3),
        other => anyhow::bail!("ждали PinAccepted, пришло {other:?}"),
    }
    match b.next_pin().await? {
        ServerMsg::Pinned(rec) => assert_eq!(
            (rec.rev, rec.pinned, rec.content_len, rec.content),
            (3, false, 0, None)
        ),
        other => anyhow::bail!("ждали Pinned, пришло {other:?}"),
    }

    // Новое устройство забирает закрепы само; с курсора — только новее.
    let mut c = Client::connect_alpn(&info, &relay, ALPN_8).await?;
    c.join(&key).await?;
    let (records, more) = c.pins_since(0).await?;
    assert!(!more);
    assert_eq!(records.len(), 1);
    assert_eq!(
        (records[0].pin_id, records[0].rev, records[0].pinned),
        (pin, 3, false)
    );
    assert_eq!(c.pins_since(3).await?, (vec![], false));
    write_msg(&mut c.send, &ClientMsg::PinContent { pin_id: pin }).await?;
    match c.next_pin().await? {
        ServerMsg::PinContentIs { content: None, .. } => {}
        other => anyhow::bail!("ждали PinContentIs без содержимого, пришло {other:?}"),
    }

    // Клиент /7 ничего из этого не получал: первым к нему приходит элемент.
    a.push_text(&key, "проверка").await?;
    loop {
        match old.next().await? {
            ServerMsg::Deliver(_) => break,
            ServerMsg::DevicesChanged | ServerMsg::ServerInfo { .. } => {}
            other => anyhow::bail!("клиент /7: пришло {other:?}"),
        }
    }
    Ok(())
}

/// Страницы `PinsSince`: по числу записей, а большое содержимое не кладётся
/// ни в страницу, ни в рассылку и отдаётся по `PinContent`.
#[tokio::test]
async fn pins_come_in_pages_and_large_content_on_request() -> Result<()> {
    use clipwire_core::PinId;
    use clipwire_core::proto::ALPN_8;
    let (server, relay) = start_server_with(|c| c.max_item_bytes = 1024 * 1024).await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;
    let mut a = Client::connect_alpn(&info, &relay, ALPN_8).await?;
    a.join(&key).await?;

    let total = 260;
    for i in 0..total {
        let pin = PinId::random()?;
        let (s, c) = sealed_pin(&key, &pin, a.device, &format!("запись {i}"), "", true)?;
        match a.pin_set(pin, 0, true, s, Some(c), vec![]).await? {
            ServerMsg::PinAccepted { .. } => {}
            other => anyhow::bail!("ждали PinAccepted, пришло {other:?}"),
        }
    }
    let (first, more) = a.pins_since(0).await?;
    assert!(more);
    assert!(first.len() < total);
    let (rest, more) = a.pins_since(first.last().unwrap().rev).await?;
    assert!(!more);
    assert_eq!(first.len() + rest.len(), total);
    assert!(first.iter().chain(&rest).all(|r| r.content.is_some()));

    // 300 КиБ — больше, чем кладётся в рассылку.
    let mut b = Client::connect_alpn(&info, &relay, ALPN_8).await?;
    b.join(&key).await?;
    let big = PinId::random()?;
    let (s, c) = sealed_pin(&key, &big, a.device, &"я".repeat(150 * 1024), "", true)?;
    match a.pin_set(big, 0, true, s, Some(c.clone()), vec![]).await? {
        ServerMsg::PinAccepted { .. } => {}
        other => anyhow::bail!("ждали PinAccepted, пришло {other:?}"),
    }
    match b.next_pin().await? {
        ServerMsg::Pinned(rec) => {
            assert_eq!((rec.pin_id, rec.content.as_ref()), (big, None));
            assert_eq!(rec.content_len, c.len() as u64);
        }
        other => anyhow::bail!("ждали Pinned, пришло {other:?}"),
    }
    write_msg(&mut b.send, &ClientMsg::PinContent { pin_id: big }).await?;
    match b.next_pin().await? {
        ServerMsg::PinContentIs { pin_id, content } => {
            assert_eq!(pin_id, big);
            let item = key.open_pin_content(&big, &content.context("содержимое")?)?;
            assert!(matches!(item.content, Content::Text(t) if t.chars().count() == 150 * 1024));
        }
        other => anyhow::bail!("ждали PinContentIs, пришло {other:?}"),
    }
    Ok(())
}

/// Квоты на число и объём закрепов и предел размера: отказ `PinFailed`,
/// соединение остаётся; `GetPinStats` показывает занятое.
#[tokio::test]
async fn pin_quotas_refuse_without_disconnect() -> Result<()> {
    use clipwire_core::PinId;
    use clipwire_core::proto::{ALPN_8, PinFail, PinStats};
    let guards = Guards {
        pin_max: 2,
        pin_bytes: 2000,
        ..Guards::default()
    };
    let (server, relay) = start_server_guarded(|_| {}, guards).await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;
    let mut a = Client::connect_alpn(&info, &relay, ALPN_8).await?;
    a.join(&key).await?;

    let mut used = 0u64;
    let mut pins = Vec::new();
    for i in 0..2 {
        let pin = PinId::random()?;
        let (s, c) = sealed_pin(&key, &pin, a.device, &format!("{i}"), "", true)?;
        used += (s.len() + c.len()) as u64 + clipwire_server::PIN_RECORD_OVERHEAD;
        match a.pin_set(pin, 0, true, s, Some(c), vec![]).await? {
            ServerMsg::PinAccepted { .. } => pins.push(pin),
            other => anyhow::bail!("ждали PinAccepted, пришло {other:?}"),
        }
    }
    let third = PinId::random()?;
    let (s, c) = sealed_pin(&key, &third, a.device, "3", "", true)?;
    match a
        .pin_set(third, 0, true, s.clone(), Some(c.clone()), vec![])
        .await?
    {
        ServerMsg::PinFailed { pin_id, reason } => {
            assert_eq!(pin_id, third);
            assert_eq!(reason, PinFail::TooMany { max: 2 });
        }
        other => anyhow::bail!("ждали PinFailed, пришло {other:?}"),
    }
    // Содержимое больше предела сервера (CLIPWIRE_MAX_ITEM_BYTES в тесте 4096).
    let (s2, c2) = sealed_pin(&key, &pins[0], a.device, &"x".repeat(8000), "", true)?;
    match a.pin_set(pins[0], 1, true, s2, Some(c2), vec![]).await? {
        ServerMsg::PinFailed {
            reason: PinFail::TooLarge { .. },
            ..
        } => {}
        other => anyhow::bail!("ждали TooLarge, пришло {other:?}"),
    }
    // Объём: 2000 байт на группу, а такое содержимое их перерастёт.
    let (s3, c3) = sealed_pin(&key, &pins[0], a.device, &"x".repeat(2500), "", true)?;
    match a.pin_set(pins[0], 1, true, s3, Some(c3), vec![]).await? {
        ServerMsg::PinFailed { reason, .. } => assert_eq!(reason, PinFail::NoSpace { max: 2000 }),
        other => anyhow::bail!("ждали NoSpace, пришло {other:?}"),
    }
    // Нарушение формы: файлы у снятого закрепа.
    let (s4, _) = sealed_pin(&key, &pins[0], a.device, "0", "", false)?;
    match a
        .pin_set(pins[0], 1, false, s4.clone(), None, vec![BlobId([1; 16])])
        .await?
    {
        ServerMsg::PinFailed {
            reason: PinFail::Invalid(_),
            ..
        } => {}
        other => anyhow::bail!("ждали Invalid, пришло {other:?}"),
    }
    write_msg(&mut a.send, &ClientMsg::GetPinStats).await?;
    match a.next_pin().await? {
        ServerMsg::PinStats(st) => assert_eq!(
            st,
            PinStats {
                pins: 2,
                bytes: used,
                max_pins: 2,
                max_bytes: 2000
            }
        ),
        other => anyhow::bail!("ждали PinStats, пришло {other:?}"),
    }
    // После снятия место под новый закреп есть; соединение всё это время живо.
    match a.pin_set(pins[0], 1, false, s4, None, vec![]).await? {
        ServerMsg::PinAccepted { .. } => {}
        other => anyhow::bail!("ждали PinAccepted, пришло {other:?}"),
    }
    match a.pin_set(third, 0, true, s, Some(c), vec![]).await? {
        ServerMsg::PinAccepted { .. } => {}
        other => anyhow::bail!("ждали PinAccepted, пришло {other:?}"),
    }
    Ok(())
}

/// Файл закреплённой записи скачивается и после срока хранения, обычный —
/// нет.
#[tokio::test(flavor = "multi_thread")]
async fn pinned_file_outlives_ttl() -> Result<()> {
    use clipwire_core::PinId;
    use clipwire_core::proto::ALPN_8;
    let (server, relay) = start_server_with(|c| c.ttl = Duration::from_secs(1)).await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;
    let mut a = Client::connect_alpn(&info, &relay, ALPN_8).await?;
    a.join(&key).await?;

    let data = sample(1000);
    let (kept, gone) = (BlobId::random()?, BlobId::random()?);
    upload(&a.conn, &key, kept, &data).await?;
    upload(&a.conn, &key, gone, &data).await?;
    let pin = PinId::random()?;
    let (s, c) = sealed_pin(&key, &pin, a.device, "файл", "", true)?;
    match a.pin_set(pin, 0, true, s, Some(c), vec![kept]).await? {
        ServerMsg::PinAccepted { .. } => {}
        other => anyhow::bail!("ждали PinAccepted, пришло {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(download(&a.conn, &key, kept).await?, data);
    let mut s = BlobStream::open(
        &a.conn,
        BlobRequest::Get {
            blob: gone,
            from: 0,
        },
    )
    .await?;
    assert_eq!(expect_fail(&mut s).await?, BlobFail::NotFound);
    Ok(())
}

/// Заметка: правка доходит до `clipwire/14` и не доходит до `clipwire/13`,
/// устаревший `base_rev` получает текущую запись, слияние проходит со второго
/// раза, а позднее устройство забирает итог через `NotesSince`.
#[tokio::test]
async fn notes_merge_between_devices() -> Result<()> {
    use clipwire_core::note::{Line, kind, merge};
    use clipwire_core::proto::{ALPN_13, ALPN_14, NoteFail};
    use clipwire_core::{Note, NoteId};
    let (server, relay) = start_server().await?;
    let info = server.info.clone();
    let key = GroupKey::generate()?;
    let mut a = Client::connect_alpn(&info, &relay, ALPN_14).await?;
    a.join(&key).await?;
    let mut b = Client::connect_alpn(&info, &relay, ALPN_14).await?;
    b.join(&key).await?;
    let mut old = Client::connect_alpn(&info, &relay, ALPN_13).await?;
    old.join(&key).await?;

    let id = NoteId::random()?;
    let set = |note: &Note, base_rev| -> Result<ClientMsg> {
        Ok(ClientMsg::NoteSet {
            note_id: id,
            base_rev,
            live: !note.deleted,
            body: key.seal_note(&id, note)?,
        })
    };
    let base = Note {
        lines: vec![Line::new(kind::TASK, "плед")?],
        deleted: false,
        at_ms: 1,
        seq: 1,
        device: a.device,
        ext: vec![],
    };
    write_msg(&mut a.send, &set(&base, 0)?).await?;
    assert_eq!(
        a.next_pin().await?,
        ServerMsg::NoteAccepted {
            note_id: id,
            rev: 1
        }
    );
    let ServerMsg::NoteChanged(rec) = b.next_pin().await? else {
        panic!("ждали NoteChanged");
    };
    assert_eq!(key.open_note(&id, &rec.body)?, base);

    // Оба правят первую версию: A ставит галку, B дописывает пункт.
    let mut mine = base.clone();
    (mine.seq, mine.lines[0].done) = (2, true);
    write_msg(&mut a.send, &set(&mine, 1)?).await?;
    assert!(matches!(
        a.next_pin().await?,
        ServerMsg::NoteAccepted { rev: 2, .. }
    ));
    assert!(matches!(b.next_pin().await?, ServerMsg::NoteChanged(_)));
    let mut other = base.clone();
    (other.seq, other.device) = (2, b.device);
    other.lines.push(Line::new(kind::TASK, "настолка")?);
    write_msg(&mut b.send, &set(&other, 1)?).await?;
    let ServerMsg::NoteRejected {
        current: Some(cur), ..
    } = b.next_pin().await?
    else {
        panic!("ждали NoteRejected");
    };
    let merged = merge(Some(&base), &other, &key.open_note(&id, &cur.body)?)?;
    write_msg(&mut b.send, &set(&merged, cur.rev)?).await?;
    assert!(matches!(
        b.next_pin().await?,
        ServerMsg::NoteAccepted { rev: 3, .. }
    ));

    let mut late = Client::connect_alpn(&info, &relay, ALPN_14).await?;
    late.join(&key).await?;
    write_msg(&mut late.send, &ClientMsg::NotesSince { rev: 0 }).await?;
    let ServerMsg::Notes { records, more, .. } = late.next_pin().await? else {
        panic!("ждали Notes");
    };
    assert_eq!((records.len(), more), (1, false));
    let got = key.open_note(&id, &records[0].body)?;
    assert!(got.lines[0].done);
    assert_eq!(got.lines[1].text, "настолка");

    // Слишком большая заметка: отказ, соединение живо.
    let big = ClientMsg::NoteSet {
        note_id: id,
        base_rev: 3,
        live: true,
        body: vec![0; clipwire_core::note::MAX_NOTE_BYTES + 1],
    };
    write_msg(&mut b.send, &big).await?;
    assert!(matches!(
        b.next_pin().await?,
        ServerMsg::NoteFailed {
            reason: NoteFail::TooLarge { .. },
            ..
        }
    ));
    write_msg(&mut b.send, &ClientMsg::GetNoteStats).await?;
    assert!(matches!(b.next_pin().await?, ServerMsg::NoteStats(s) if s.notes == 1));

    // Старое соединение про заметки не слышало: первым приходит ответ на его
    // запрос. А само прислать `clipwire/14` не может.
    write_msg(&mut old.send, &ClientMsg::GetPinStats).await?;
    assert!(matches!(old.next_pin().await?, ServerMsg::PinStats(_)));
    write_msg(&mut old.send, &ClientMsg::NotesSince { rev: 0 }).await?;
    assert!(!matches!(old.next_pin().await, Ok(ServerMsg::Notes { .. })));
    Ok(())
}

/// Файл заметки: список принимается только к текущей правке, правка из
/// `clipwire/14` его не снимает, залитый файл отмена не удаляет, а прислать
/// список по старому протоколу нельзя.
#[tokio::test]
async fn note_files_are_held_by_server() -> Result<()> {
    use clipwire_core::proto::{ALPN_14, ALPN_15, NoteFilesStatus};
    use clipwire_core::{BlobId, NoteId};
    let (server, relay) = start_server().await?;
    let key = GroupKey::generate()?;
    let mut a = Client::connect_alpn(&server.info, &relay, ALPN_15).await?;
    a.join(&key).await?;
    let mut old = Client::connect_alpn(&server.info, &relay, ALPN_14).await?;
    old.join(&key).await?;
    let (note_id, blob) = (NoteId::random()?, BlobId::random()?);
    let set = |base_rev| ClientMsg::NoteSet {
        note_id,
        base_rev,
        live: true,
        body: vec![1; 50],
    };
    let files = |rev| ClientMsg::NoteFiles {
        note_id,
        rev,
        blobs: vec![blob],
    };
    let done = |rev, status| ServerMsg::NoteFilesDone {
        note_id,
        rev,
        status,
    };
    write_msg(&mut a.send, &set(0)).await?;
    assert!(matches!(
        a.next_pin().await?,
        ServerMsg::NoteAccepted { .. }
    ));
    write_msg(&mut a.send, &files(5)).await?;
    assert_eq!(a.next_pin().await?, done(5, NoteFilesStatus::Stale));
    write_msg(&mut a.send, &files(1)).await?;
    assert_eq!(
        a.next_pin().await?,
        done(
            1,
            NoteFilesStatus::Saved {
                missing: vec![blob]
            }
        )
    );

    assert!(matches!(old.next_pin().await?, ServerMsg::NoteChanged(_)));
    write_msg(&mut old.send, &set(1)).await?;
    assert!(matches!(
        old.next_pin().await?,
        ServerMsg::NoteAccepted { rev: 2, .. }
    ));
    write_msg(&mut a.send, &ClientMsg::GetPinStats).await?;
    let stats = loop {
        if let ServerMsg::PinStats(s) = a.next_pin().await? {
            break s;
        }
    };
    assert_eq!((stats.pins, stats.bytes), (0, 224));

    write_msg(&mut old.send, &files(2)).await?;
    assert!(!matches!(
        old.next_pin().await,
        Ok(ServerMsg::NoteFilesDone { .. })
    ));
    Ok(())
}
