//! Сервер Clipwire: встроенный iroh-relay и почтовый ящик для зашифрованных
//! элементов буфера. Содержимое сервер не видит, ключ группы есть только на
//! устройствах.

mod admin;
mod blobs;
pub mod config;
mod devices;
mod hub;
mod notes;
mod pins;
mod relay;
mod session;
mod store;
mod transfer;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clipwire_core::proto::ALPNS;
use clipwire_core::{AdminKey, AdminServerInfo, ServerInfo};
use data_encoding::BASE32_NOPAD;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl, SecretKey};

use blobs::Blobs;
pub use config::{Config, Guards};
use session::{ClipwireProtocol, DeviceSlots, Limits, Shared};
use store::Store;
/// Сколько места в счёте закрепов стоит строка записи и ссылка на файл.
pub use store::{PIN_BLOB_REF_OVERHEAD, PIN_RECORD_OVERHEAD};

/// Как часто чистить просроченные элементы и файлы. Если срок резерва
/// короче, чистка идёт чаще, чтобы брошенный резерв не жил вдвое дольше.
const PURGE_EVERY: Duration = Duration::from_secs(600);

/// Запущенный сервер. Работает, пока жив объект или до `shutdown`.
pub struct Running {
    /// Код сервера на момент запуска. После смены токена relay из клиента
    /// устаревает: текущий — [`Running::server_code`].
    pub info: ServerInfo,
    /// Ключ администратора создан этим запуском (`admin.key` не было).
    pub admin_key_created: bool,
    shared: Arc<Shared>,
    router: Router,
    relay: iroh_relay::server::Server,
    purge: tokio::task::JoinHandle<()>,
}

impl Running {
    /// Текущий код сервера `cwserver2-…` (с ключом администратора).
    pub fn server_code(&self) -> String {
        self.shared.admin.server_code()
    }

    /// Текущий ключ администратора сервера.
    pub fn admin_key(&self) -> AdminKey {
        self.shared.admin.admin_key()
    }

    pub fn endpoint(&self) -> &Endpoint {
        self.router.endpoint()
    }

    /// Адрес, на котором фактически слушает relay (полезно, если порт был 0).
    pub fn relay_addr(&self) -> Option<std::net::SocketAddr> {
        self.relay.http_addr()
    }

    pub async fn shutdown(self) -> Result<()> {
        self.purge.abort();
        self.router
            .shutdown()
            .await
            .context("router не остановился")?;
        self.relay
            .shutdown()
            .await
            .context("relay не остановился")?;
        Ok(())
    }
}

/// Файл токена relay в каталоге данных.
pub const RELAY_TOKEN_FILE: &str = "relay.token";
/// Файл ключа администратора в каталоге данных: 32 байта.
pub const ADMIN_KEY_FILE: &str = "admin.key";

/// Ключ сервера, токен relay и ключ администратора. Создаются при первом
/// запуске. Ключ сервера не меняется никогда (по нему устройства узнают свой
/// сервер), токен relay и ключ администратора администратор может сменить из
/// клиента (`clipwire/9`).
pub struct Identity {
    pub secret_key: SecretKey,
    pub relay_token: String,
    pub admin_key: AdminKey,
    /// `admin.key` не было, ключ создан сейчас.
    pub admin_key_created: bool,
}

/// Новый случайный токен relay.
pub(crate) fn new_relay_token() -> Result<String> {
    let mut raw = [0u8; 20];
    getrandom::fill(&mut raw).context("нет случайных байтов")?;
    Ok(BASE32_NOPAD.encode(&raw).to_lowercase())
}

/// Новый случайный ключ администратора.
pub(crate) fn new_admin_key() -> Result<AdminKey> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).context("нет случайных байтов")?;
    Ok(AdminKey(raw))
}

impl Identity {
    pub fn load_or_create(data_dir: &Path, token_override: Option<&str>) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("не создался каталог {}", data_dir.display()))?;

        let key_path = data_dir.join("server.key");
        let secret_key = match std::fs::read(&key_path) {
            Ok(bytes) => {
                let arr: [u8; 32] = bytes
                    .try_into()
                    .ok()
                    .with_context(|| format!("{} повреждён", key_path.display()))?;
                SecretKey::from_bytes(&arr)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let key = SecretKey::generate();
                write_private(&key_path, &key.to_bytes())?;
                key
            }
            Err(e) => return Err(e).context("не читается ключ сервера"),
        };

        let relay_token = match token_override {
            Some(t) => t.trim().to_string(),
            None => {
                let token_path = data_dir.join(RELAY_TOKEN_FILE);
                match std::fs::read_to_string(&token_path) {
                    Ok(t) => t.trim().to_string(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let t = new_relay_token()?;
                        write_private(&token_path, t.as_bytes())?;
                        t
                    }
                    Err(e) => return Err(e).context("не читается токен relay"),
                }
            }
        };

        config::check_relay_token(&relay_token)?;

        // Ключ администратора появился в 0.5.0: у сервера, обновлённого со
        // старой версии, файла ещё нет, и он создаётся при первом запуске.
        let admin_path = data_dir.join(ADMIN_KEY_FILE);
        let (admin_key, admin_key_created) = match std::fs::read(&admin_path) {
            Ok(bytes) => (
                AdminKey(
                    bytes
                        .try_into()
                        .ok()
                        .with_context(|| format!("{} повреждён", admin_path.display()))?,
                ),
                false,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let key = new_admin_key()?;
                write_private(&admin_path, &key.0)?;
                (key, true)
            }
            Err(e) => return Err(e).context("не читается ключ администратора"),
        };
        Ok(Self {
            secret_key,
            relay_token,
            admin_key,
            admin_key_created,
        })
    }

    /// Код сервера администратора `cwserver2-…`: его печатают
    /// `clipwire-server info` и лог первого запуска (`main.rs`).
    pub fn admin_info(&self, public_url: &str) -> AdminServerInfo {
        AdminServerInfo {
            server: self.server_info(public_url),
            admin_key: self.admin_key.clone(),
        }
    }

    pub fn server_info(&self, public_url: &str) -> ServerInfo {
        ServerInfo {
            server_id: *self.secret_key.public().as_bytes(),
            relay_url: public_url.to_string(),
            relay_token: self.relay_token.clone(),
        }
    }
}

/// Записать секрет с правами 0600. Через временный файл и переименование:
/// при смене токена или ключа из клиента обрыв посередине не оставит
/// полузаписанный файл, с которым сервер не запустится. Временный файл
/// создаётся сразу с 0600 (а не меняет права после записи): иначе между
/// записью и chmod секрет лежал бы с правами по umask. Остаток прошлой
/// попытки удаляется: права при открытии ставятся только новому файлу.
pub(crate) fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("не удалился {}", tmp.display())),
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&tmp)
        .with_context(|| format!("не создался {}", tmp.display()))?;
    f.write_all(data)
        .and_then(|()| f.sync_all())
        .with_context(|| format!("не записался {}", tmp.display()))?;
    drop(f);
    std::fs::rename(&tmp, path).with_context(|| format!("не записался {}", path.display()))?;
    Ok(())
}

/// Запустить сервер с пределами по умолчанию ([`Guards::default`]).
pub async fn start(config: &Config) -> Result<Running> {
    start_with(config, &Guards::default()).await
}

/// Запустить сервер со своими пределами против злоупотреблений.
pub async fn start_with(config: &Config, guards: &Guards) -> Result<Running> {
    let identity = Identity::load_or_create(&config.data_dir, config.relay_token.as_deref())?;
    let info = identity.server_info(&config.public_url);

    let admin = admin::AdminState::new(&identity, config);
    let members = relay::Members::default();
    let relay = relay::spawn(
        config.relay_bind,
        admin.relay_token.clone(),
        identity.secret_key.public(),
        guards,
        members.clone(),
    )
    .await?;
    let relay_port = relay
        .http_addr()
        .map(|a| a.port())
        .unwrap_or(config.relay_bind.port());

    // Если relay слушал на порту 0 (тесты), подставляем реальный порт.
    let self_relay = config
        .self_relay_url
        .replace(":0", &format!(":{relay_port}"));
    let self_relay: RelayUrl = self_relay
        .parse()
        .with_context(|| format!("кривой адрес relay {self_relay}"))?;

    let relay_map = RelayMap::from_iter([self_relay]).with_auth_token(identity.relay_token.clone());
    let endpoint = Endpoint::builder(presets::Minimal)
        .secret_key(identity.secret_key.clone())
        .relay_mode(RelayMode::Custom(relay_map))
        .bind_addr(config.quic_bind)
        .context("кривой CLIPWIRE_QUIC_BIND")?
        .bind()
        .await
        .context("не поднялся iroh-эндпоинт")?;

    let store = Store::open(&config.data_dir.join("clipwire.db"))?;
    // Токен relay сменили мимо клиента: старые коды приглашения больше не
    // должны пускать обычным `Join`, как и после смены из клиента.
    if store.note_relay_token(&admin.token_fingerprint(), session::now_ms())? {
        tracing::info!(
            "токен relay сменён с прошлого запуска: старые коды приглашения не действуют"
        );
    }
    // Токен relay мог смениться мимо клиента (переменная окружения, правка
    // файла): коды создания группы со старым токеном отзываются. Входу они
    // и так не годятся (отпечаток токена не тот), отзыв — чтобы список не
    // показывал их действующими.
    let stale = store.revoke_stale_invites(&admin.token_fingerprint(), session::now_ms())?;
    if stale > 0 {
        tracing::info!(
            stale,
            "коды создания группы со старым токеном relay отозваны"
        );
    }
    let base_limits = Limits::new(config, guards);
    let shared = Arc::new(Shared {
        limits: std::sync::RwLock::new(Arc::new(base_limits.clone())),
        base_limits,
        store,
        hub: Default::default(),
        blobs: Blobs::new(config.data_dir.join("blobs")),
        streams: Default::default(),
        admin,
        devices: DeviceSlots::default(),
        pre_join: tokio::sync::Semaphore::new(session::MAX_PRE_JOIN),
    });
    // Настройки, заданные из клиента, поверх переменных окружения.
    shared.reload_limits()?;
    // Relay теперь отличает участников групп от гостей.
    let _ = members.set(Arc::downgrade(&shared));
    let purge_every = PURGE_EVERY
        .min(guards.reserve_ttl)
        .min(guards.group_idle)
        .min(guards.rotated_keep)
        .max(Duration::from_secs(1));

    let purge = {
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(purge_every);
            loop {
                tick.tick().await;
                if let Err(e) = shared.store.purge_expired_deletes(shared.not_before_ms()) {
                    tracing::warn!("очистка записок об удалении не удалась: {e:#}");
                }
                match shared.store.purge_expired(shared.not_before_ms()) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("удалено просроченных элементов: {n}"),
                    Err(e) => tracing::warn!("очистка истории не удалась: {e:#}"),
                }
                match transfer::purge_expired(&shared).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("удалено просроченных файлов: {n}"),
                    Err(e) => tracing::warn!("очистка файлов не удалась: {e:#}"),
                }
                match transfer::purge_stale_reserves(&shared).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("удалено брошенных резервов: {n}"),
                    Err(e) => tracing::warn!("очистка резервов не удалась: {e:#}"),
                }
                let pending_before = session::now_ms() - store::PENDING_KEEP.as_millis() as i64;
                match shared.store.purge_pending(pending_before) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("удалено брошенных групп смены ключа: {n}"),
                    Err(e) => tracing::warn!("очистка групп смены ключа не удалась: {e:#}"),
                }
                let unpinned_before =
                    session::now_ms() - store::PIN_UNPINNED_KEEP.as_millis() as i64;
                match shared.store.purge_unpinned_pins(unpinned_before) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("удалено давно снятых закрепов: {n}"),
                    Err(e) => tracing::warn!("очистка снятых закрепов не удалась: {e:#}"),
                }
                let deleted_before =
                    session::now_ms() - store::NOTE_DELETED_KEEP.as_millis() as i64;
                match shared.store.purge_deleted_notes(deleted_before) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("убрано записей о давно удалённых заметках: {n}"),
                    Err(e) => tracing::warn!("очистка удалённых заметок не удалась: {e:#}"),
                }
                let invites_before = session::now_ms() - store::INVITE_KEEP.as_millis() as i64;
                match shared.store.purge_invites(invites_before) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("удалено старых кодов создания группы: {n}"),
                    Err(e) => tracing::warn!("очистка кодов создания группы не удалась: {e:#}"),
                }
                match devices::purge_rotated(&shared) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("групп со сменённым ключом стало надгробиями: {n}"),
                    Err(e) => tracing::warn!("очистка групп со сменённым ключом не удалась: {e:#}"),
                }
                // После чистки истории и файлов: у заброшенной группы их уже нет.
                match transfer::purge_idle_groups(&shared) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("удалено заброшенных групп: {n}"),
                    Err(e) => tracing::warn!("очистка групп не удалась: {e:#}"),
                }
            }
        })
    };

    // Новейший ALPN первым: при выборе TLS берёт первый из списка сервера,
    // который предложил клиент.
    let router = ALPNS
        .iter()
        .fold(Router::builder(endpoint), |r, alpn| {
            r.accept(*alpn, ClipwireProtocol(shared.clone()))
        })
        .spawn();

    Ok(Running {
        info,
        admin_key_created: identity.admin_key_created,
        shared,
        router,
        relay,
        purge,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let mut raw = [0u8; 8];
        getrandom::fill(&mut raw).unwrap();
        std::env::temp_dir().join(format!(
            "clipwire-identity-{tag}-{}",
            BASE32_NOPAD.encode(&raw).to_lowercase()
        ))
    }

    #[test]
    fn long_relay_token_is_refused_on_start() {
        let dir = tmp("env");
        let max = "x".repeat(config::MAX_RELAY_TOKEN_BYTES);
        let id = Identity::load_or_create(&dir, Some(&max)).unwrap();
        assert_eq!(id.relay_token, max);

        let long = "x".repeat(config::MAX_RELAY_TOKEN_BYTES + 1);
        let e = Identity::load_or_create(&dir, Some(&long))
            .err()
            .expect("длинный токен должен отклоняться");
        assert!(format!("{e:#}").contains("не больше 256"), "{e:#}");

        // То же для токена из файла.
        let dir2 = tmp("file");
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(dir2.join("relay.token"), &long).unwrap();
        assert!(Identity::load_or_create(&dir2, None).is_err());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn admin_key_created_only_once() {
        let dir = tmp("admin");
        let first = Identity::load_or_create(&dir, None).unwrap();
        assert!(first.admin_key_created);
        let again = Identity::load_or_create(&dir, None).unwrap();
        assert!(!again.admin_key_created);
        assert_eq!(again.admin_key, first.admin_key);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn private_file_is_replaced_whole_and_owner_only() {
        let dir = tmp("private");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret.key");
        // Остаток прошлой оборванной записи не мешает.
        std::fs::write(path.with_extension("tmp"), b"old tmp").unwrap();
        write_private(&path, b"first").unwrap();
        write_private(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert!(!path.with_extension("tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
