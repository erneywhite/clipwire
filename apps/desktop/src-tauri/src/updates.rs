//! Обновления клиента.
//!
//! Проверка — через 20 секунд после запуска и дальше раз в час. Выпуск,
//! помеченный рекомендуемым (поле `recommended` в `latest.json`, см.
//! [`recommendation`]), один раз показывает системное уведомление. Что
//! происходит с найденной версией, решает настройка «Обновляться
//! автоматически»:
//!
//! - включена (по умолчанию): установщик скачивается в фоне, плагин сразу
//!   проверяет подпись. Ставится он, когда все окна Clipwire закрыты, файлы не
//!   передаются (ни через хранилище, ни напрямую), виртуальные файлы не
//!   читаются, синхронизация не на паузе, а программой и буфером не
//!   пользовались две минуты. Не успели — поставится при следующем запуске:
//!   скачанное лежит в `update/` рядом с настройками;
//! - выключена: в трее и в «О программе» появляется кнопка, ставится по клику.
//!
//! Неудачная установка запоминается в `update/failed.json`: эту версию
//! программа больше сама не ставит, только по кнопке (см. [`may_auto_install`]).
//!
//! Как плагин ставит обновление на Windows (tauri-plugin-updater 2.14,
//! `Update::install`): распаковывает установщик NSIS, запускает его через
//! `ShellExecuteW` с ключами `/S /UPDATE /R /ARGS <аргументы программы>` (режим
//! `quiet` из `tauri.conf.json`) и сразу завершает процесс `std::process::exit(0)`.
//! Событие `RunEvent::Exit` при этом не приходит, поэтому движок останавливаем
//! сами до вызова. Перезапуск делает установщик: шаблон Tauri в `.onInstSuccess`
//! при `/S` или `/P` вместе с `/R` запускает программу от имени пользователя
//! (`nsis_tauri_utils::RunAsUser`). На macOS и Linux `install` возвращает
//! управление, перезапускаемся через `app.restart()`. На Linux AppImage
//! заменяется файлом целиком, а `.deb` плагин ставит через `pkexec dpkg -i` —
//! это только по кнопке ([`silent_install_possible`]).

use clipwire_agent::i18n::{tr, trf};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use clipwire_agent::history::now_ms;
use clipwire_agent::service::UiEvent;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::AppState;

const FIRST_CHECK: Duration = Duration::from_secs(20);
const EVERY: Duration = Duration::from_secs(3600);
/// Сколько программой не должны пользоваться, чтобы поставить обновление.
pub const IDLE: Duration = Duration::from_secs(120);
/// Как часто смотреть, не пора ли ставить.
const TICK: Duration = Duration::from_secs(30);
/// Окна, при открытом любом из которых обновление не ставится. Откреплённых
/// заметок здесь нет: они могут висеть неделями, а после перезапуска
/// открываются снова (`notes::restore_windows`).
const WINDOWS: [&str; 4] = ["settings", "popup", "preview", "editor"];

/// Что известно о программе в момент, когда можно было бы поставить обновление.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    /// Открыто окно вставки, предпросмотр, редактор или настройки.
    pub window_open: bool,
    /// Идёт работа, которую перезапуск оборвёт: передача файла в любую
    /// сторону, прямая отдача файла, чтение виртуальных файлов
    /// (`Service::busy`).
    pub busy: bool,
    /// Синхронизация на паузе. Пауза живёт только в памяти, и перезапуск её
    /// снял бы без ведома человека.
    pub paused: bool,
    /// Сколько прошло с последнего действия в программе или с буфером.
    pub idle: Duration,
}

/// Можно ли ставить скачанное обновление прямо сейчас.
pub fn can_install(m: Moment) -> bool {
    !m.window_open && !m.busy && !m.paused && m.idle >= IDLE
}

/// Считается ли событие движка действием человека для отсчёта простоя:
/// своё копирование (в том числе вставка из истории). Пришедшее с других
/// устройств не считается: оно дождётся на сервере.
pub fn is_activity(e: &UiEvent) -> bool {
    matches!(e, UiEvent::Copied(_))
}

fn norm(v: &str) -> String {
    v.trim().trim_start_matches('v').to_string()
}

/// Запущенная версия `current` не старше поставленной `installed` (semver).
/// Версии, которые не разбираются, сравниваются как строки на равенство.
fn not_older(current: &str, installed: &str) -> bool {
    match (
        semver::Version::parse(&norm(current)),
        semver::Version::parse(&norm(installed)),
    ) {
        (Ok(c), Ok(i)) => c >= i,
        _ => norm(current) == norm(installed),
    }
}

/// Версия, установка которой не удалась.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    pub version: String,
    /// Сколько раз пробовали (автоматически и по кнопке).
    pub attempts: u32,
}

/// Сколько неудачных попыток версии допускается, прежде чем программа
/// перестаёт ставить её сама. Одна: неудача тихой установки на Windows
/// выглядит как пропавшая из трея программа, повторять это незачем.
const AUTO_ATTEMPTS: u32 = 1;

/// Можно ли ставить версию `candidate` автоматически, если `failed` —
/// прошлая неудача. Другую (новую) версию — можно, ту же — только по кнопке.
pub fn may_auto_install(candidate: &str, failed: Option<&Failed>) -> bool {
    failed.is_none_or(|f| norm(&f.version) != norm(candidate) || f.attempts < AUTO_ATTEMPTS)
}

/// Что делать на запуске с пометкой «ставили версию `installed`».
#[derive(Debug, PartialEq, Eq)]
pub struct Verdict {
    /// Показать «Clipwire обновлён до X».
    pub announce: bool,
    /// Что записать в `failed.json`: `None` — удалить.
    pub failed: Option<Failed>,
}

/// Разобрать пометку: запустилась поставленная версия или новее — установка
/// прошла (или человек сам поставил версию поновее) и прошлые неудачи
/// забываются, иначе — ещё одна неудача этой версии. Сообщение «обновлён до
/// X» — только о той версии, что ставили.
pub fn judge(
    current: &str,
    installed: &str,
    announced: Option<&str>,
    failed: Option<Failed>,
) -> Verdict {
    if not_older(current, installed) {
        return Verdict {
            announce: should_announce(current, Some(installed), announced),
            failed: None,
        };
    }
    let attempts = failed
        .filter(|f| norm(&f.version) == norm(installed))
        .map_or(0, |f| f.attempts);
    Verdict {
        announce: false,
        failed: Some(Failed {
            version: installed.to_string(),
            attempts: attempts + 1,
        }),
    }
}

/// Показывать ли «Clipwire обновлён до X» на этом запуске.
///
/// `installed` — версия из пометки, которую программа оставила перед
/// установкой, `announced` — последняя версия, о которой уже сообщали.
/// Сообщаем, только если запустилась именно та версия, что ставили, и о ней
/// ещё не говорили: установка могла не пройти или программа запустилась
/// второй раз до того, как пометка удалилась.
pub fn should_announce(current: &str, installed: Option<&str>, announced: Option<&str>) -> bool {
    let current = norm(current);
    installed.is_some_and(|v| norm(v) == current) && announced.is_none_or(|v| norm(v) != current)
}

/// Состояние обновлений приложения.
#[derive(Default)]
pub struct Updates {
    /// Время последнего действия в программе, мс с начала эпохи.
    last_activity: AtomicI64,
    /// Скачанное и проверенное обновление ждёт удобного момента.
    ready: Mutex<Option<Ready>>,
    /// Последняя версия, которую нашла фоновая проверка (и при выключенном
    /// автообновлении, когда ничего не скачивается). Окно настроек создаётся
    /// при открытии и событие `update-available` могло пропустить: на старте
    /// оно спрашивает эту версию.
    found: Mutex<Option<String>>,
    /// Идёт скачивание или установка: второй раз не начинать.
    busy: AtomicBool,
}

struct Ready {
    update: Update,
    bytes: Payload,
}

/// Где лежит скачанный установщик, пока ждёт удобного момента.
enum Payload {
    /// В `update/pending.bin`: читается в момент установки, а не держится
    /// в памяти часами (установщик — десятки мегабайт). Подпись проверяет
    /// `Update::install` над прочитанными байтами, как и при установке на
    /// запуске, так что подмена файла на диске не пройдёт.
    Disk(PathBuf),
    /// На диск не записалось или скачано по кнопке и ставится сразу.
    Memory(Vec<u8>),
}

impl Payload {
    /// Байты установщика. Файл с диска читается заново при каждом вызове.
    fn load(&self) -> Result<std::borrow::Cow<'_, [u8]>, String> {
        match self {
            Payload::Memory(b) => Ok(std::borrow::Cow::Borrowed(b)),
            Payload::Disk(p) => std::fs::read(p).map(std::borrow::Cow::Owned).map_err(|e| {
                // Путь — в журнал: человеку в «О программе» он ничего не скажет.
                tracing::warn!("скачанное обновление не прочиталось ({}): {e}", p.display());
                trf("Скачанное обновление не прочиталось: {e}", &[("e", &e)])
            }),
        }
    }
}

/// Пометка перед установкой: какую версию ставили и сами ли.
#[derive(Debug, Serialize, Deserialize)]
struct Installing {
    version: String,
    /// Поставлено автоматически: после перезапуска не открывать окно настроек.
    auto: bool,
    /// Синхронизация была на паузе: после перезапуска вернуть паузу.
    #[serde(default)]
    paused: bool,
}

/// Что запуск узнал о прошлой установке.
#[derive(Debug, Default, Clone, Copy)]
pub struct Startup {
    /// Программу перезапустил автоматический установщик: окно настроек не
    /// открывать.
    pub after_auto: bool,
    /// Перед установкой синхронизация стояла на паузе: вернуть её сразу
    /// после запуска движка ([`restore_pause`]).
    pub paused: bool,
}

/// Скачанное обновление на диске: ответ сервера обновлений для
/// `restore_update`, сам установщик лежит рядом в `pending.bin`.
#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    version: String,
    raw: serde_json::Value,
}

fn dir(app: &AppHandle) -> PathBuf {
    app.state::<AppState>().paths.dir.join("update")
}

fn read_failed(dir: &Path) -> Option<Failed> {
    read_json(&dir.join("failed.json"))
}

/// Пауза синхронизации сейчас (без движка — нет паузы).
fn service_paused(app: &AppHandle) -> bool {
    app.state::<AppState>()
        .service
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|s| s.paused())
}

/// Вернуть паузу синхронизации после перезапуска движка.
pub fn restore_pause(app: &AppHandle) {
    if let Some(s) = app
        .state::<AppState>()
        .service
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        s.set_paused(true);
    }
    crate::publish_status(app);
}

fn auto_enabled(app: &AppHandle) -> bool {
    app.state::<AppState>()
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .auto_update
}

/// Отметить, что человек что-то делал в программе.
pub fn touch(app: &AppHandle) {
    if let Some(u) = app.try_state::<Updates>() {
        u.last_activity.store(now_ms(), Ordering::Relaxed);
    }
}

/// Версия, которую нашла последняя фоновая проверка, или скачанная.
pub fn found_version(app: &AppHandle) -> Option<String> {
    let found = app
        .state::<Updates>()
        .found
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    found.or_else(|| ready_version(app))
}

/// Версия, которая скачана и ждёт установки.
pub fn ready_version(app: &AppHandle) -> Option<String> {
    app.state::<Updates>()
        .ready
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|r| r.update.version.clone())
}

/// Запуск программы: поставить обновление, скачанное в прошлый раз, и
/// сообщить об уже поставленном (или о неудаче).
///
/// Вызывается в `setup` до запуска движка: если установщик стартует, на
/// Windows процесс тут же завершится, и останавливать нечего.
pub fn on_startup(app: &AppHandle) -> Startup {
    app.manage(Updates::default());
    touch(app);
    let dir = dir(app);
    let startup = announce(app, &dir);
    if auto_enabled(app)
        && let Err(e) = install_pending(app, &dir, startup.paused)
    {
        tracing::warn!("скачанное обновление не установилось: {e}");
    }
    startup
}

fn read_json<T: for<'de> Deserialize<'de>>(p: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

fn write_json(p: &Path, v: &impl Serialize) -> std::io::Result<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(p, serde_json::to_vec(v).map_err(std::io::Error::other)?)
}

/// Разобрать пометку об установке: показать уведомление об обновлении или
/// запомнить неудачу.
fn announce(app: &AppHandle, dir: &Path) -> Startup {
    let marker = dir.join("installing.json");
    let Some(inst) = read_json::<Installing>(&marker) else {
        return Startup::default();
    };
    let _ = std::fs::remove_file(&marker);
    let current = app.package_info().version.to_string();
    let announced_file = dir.join("announced");
    let announced = std::fs::read_to_string(&announced_file).ok();
    let failed_file = dir.join("failed.json");
    let verdict = judge(
        &current,
        &inst.version,
        announced.as_deref(),
        read_failed(dir),
    );
    let startup = Startup {
        after_auto: false,
        paused: inst.paused,
    };
    match &verdict.failed {
        None => {
            let _ = std::fs::remove_file(&failed_file);
        }
        Some(f) => {
            if let Err(e) = write_json(&failed_file, f) {
                tracing::warn!("не записалась пометка о неудачном обновлении: {e}");
            }
            tracing::warn!(
                "обновление {} не установилось (попыток: {}), запущена {current}",
                f.version,
                f.attempts
            );
            notify(
                app,
                &trf(
                    "Обновление до {version} не установилось. Поставить его можно из меню в трее.",
                    &[("version", &f.version)],
                ),
            );
            return startup;
        }
    }
    if !verdict.announce {
        return startup;
    }
    let _ = std::fs::write(&announced_file, &current);
    tracing::info!("Clipwire обновлён до {current}");
    notify(
        app,
        &trf("Clipwire обновлён до {current}", &[("current", &current)]),
    );
    Startup {
        after_auto: inst.auto,
        ..startup
    }
}

/// Сервер старше клиента: одно уведомление на пару «версия сервера — версия
/// клиента», а не на каждое подключение. Что уже показано, помнит файл
/// `server_notice` в папке данных.
pub fn server_outdated(app: &AppHandle, server: Option<&str>) {
    let dir = app.state::<crate::AppState>().paths.dir.clone();
    let key = server_notice_key(server, clipwire_agent::sync::CLIENT_VERSION);
    let path = dir.join("server_notice");
    if std::fs::read_to_string(&path).is_ok_and(|k| k.trim() == key) {
        return;
    }
    let text = match server {
        Some(v) => trf(
            "Сервер Clipwire {server} старше приложения {client}: обновите образ сервера",
            &[
                ("server", &v),
                ("client", &clipwire_agent::sync::CLIENT_VERSION),
            ],
        ),
        None => trf(
            "Сервер Clipwire старше приложения {client}: обновите образ сервера",
            &[("client", &clipwire_agent::sync::CLIENT_VERSION)],
        ),
    };
    notify(app, &text);
    let _ = std::fs::write(&path, key);
}

/// Помечен ли выпуск рекомендуемым. Метку ставит `release.yml` по сообщению
/// тега: в `latest.json` появляется `"recommended": true` или строка с
/// причиной. `Some("")` — рекомендуемый без причины, `None` — обычный.
///
/// `latest.json` не подписан, так что метка ничего не доказывает: подменив
/// файл, можно лишь показать лишнее уведомление. Сам установщик по-прежнему
/// проверяется подписью.
pub fn recommendation(raw: &serde_json::Value) -> Option<String> {
    match raw.get("recommended")? {
        serde_json::Value::Bool(true) => Some(String::new()),
        serde_json::Value::String(s) => {
            // Причина идёт в заголовок уведомления: одна строка, коротко.
            let s: String = s
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .chars()
                .take(200)
                .collect();
            Some(s)
        }
        _ => None,
    }
}

/// Текст уведомления о рекомендуемом обновлении. `itself` — поставится само
/// (автообновление включено и эта версия не падала).
fn recommended_text(version: &str, itself: bool) -> String {
    if itself {
        trf(
            "Рекомендуется обновить Clipwire до {version}. Обновление поставится само, когда программа не нужна.",
            &[("version", &version)],
        )
    } else {
        trf(
            "Рекомендуется обновить Clipwire до {version}. Поставить его можно из меню в трее.",
            &[("version", &version)],
        )
    }
}

/// Показать уведомление о рекомендуемом обновлении, один раз на версию
/// (что показано, помнит `update/recommended`).
fn notify_recommended(app: &AppHandle, version: &str, reason: &str, itself: bool) {
    let path = dir(app).join("recommended");
    if std::fs::read_to_string(&path).is_ok_and(|v| norm(&v) == norm(version)) {
        return;
    }
    use tauri_plugin_notification::NotificationExt;
    let mut b = app
        .notification()
        .builder()
        .title(recommended_text(version, itself));
    // Причина — телом уведомления: заголовок система обрезает.
    if !reason.is_empty() {
        b = b.body(reason);
    }
    if let Err(e) = b.show() {
        tracing::warn!("уведомление не показалось: {e}");
    }
    let _ = std::fs::create_dir_all(dir(app));
    let _ = std::fs::write(&path, version);
}

/// Ключ показанного уведомления: «сервер|клиент», «?|клиент» без версии.
fn server_notice_key(server: Option<&str>, client: &str) -> String {
    format!("{}|{client}", server.unwrap_or("?"))
}

pub(crate) fn notify(app: &AppHandle, text: &str) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(e) = app.notification().builder().title(text).show() {
        tracing::warn!("уведомление не показалось: {e}");
    }
}

/// Удалить скачанное обновление с диска. Вызывается до каждой установки:
/// если установщик не справится, программа не будет пытаться снова на каждом
/// запуске.
fn forget_pending(dir: &Path) {
    let _ = std::fs::remove_file(dir.join("pending.json"));
    let _ = std::fs::remove_file(dir.join("pending.bin"));
}

/// Можно ли ставить обновление без человека. Пакет `.deb` ставится через
/// `pkexec dpkg -i` — с вопросом пароля; вопрос, появившийся сам по себе,
/// пугает и приучает вводить пароль не глядя. Такое обновление — только по
/// кнопке. AppImage и остальные системы ставятся тихо.
fn silent_install_possible() -> bool {
    #[cfg(target_os = "linux")]
    {
        tauri::utils::platform::bundle_type() != Some(tauri::utils::config::BundleType::Deb)
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// `paused` — пауза, которую надо сохранить через перезапуск.
fn install_pending(app: &AppHandle, dir: &Path, paused: bool) -> Result<(), String> {
    if !silent_install_possible() {
        return Ok(());
    }
    let Some(pending) = read_json::<Pending>(&dir.join("pending.json")) else {
        return Ok(());
    };
    let bytes = std::fs::read(dir.join("pending.bin")).map_err(|e| e.to_string());
    if !may_auto_install(&pending.version, read_failed(dir).as_ref()) {
        forget_pending(dir);
        return Ok(());
    }
    let bytes = match bytes {
        Ok(b) => b,
        Err(e) => {
            forget_pending(dir);
            return Err(e);
        }
    };
    let updater = app.updater().map_err(|e| e.to_string())?;
    // `None` — скачанная версия не новее текущей (её уже поставили иначе).
    let restored = updater.restore_update(pending.raw);
    let Some(update) = (match restored {
        Ok(u) => u,
        Err(e) => {
            forget_pending(dir);
            return Err(e.to_string());
        }
    }) else {
        forget_pending(dir);
        return Ok(());
    };
    tracing::info!(
        "ставлю скачанное в прошлый раз обновление {}",
        update.version
    );
    // Человек сам запустил программу (без `--background`) — после
    // перезапуска установщиком окно настроек должно открыться как обычно.
    let auto = std::env::args().any(|a| a == "--background");
    run_installer(app, &update, &bytes, auto, paused)
}

/// Подготовка к любой установке (автоматической, отложенной, по кнопке).
/// На Windows плагин завершит процесс до того, как станет известно,
/// справился ли установщик. Поэтому скачанное удаляется сейчас, чтобы
/// упавший установщик не запускался снова при каждом старте, а неудачу
/// запомнит следующий запуск по пометке (`announce`). Возвращает путь
/// пометки и записалась ли она.
fn prepare_install(dir: &Path, inst: &Installing) -> (PathBuf, std::io::Result<()>) {
    forget_pending(dir);
    let marker = dir.join("installing.json");
    let written = std::fs::create_dir_all(dir).and_then(|_| write_json(&marker, inst));
    if let Err(e) = &written {
        tracing::warn!("не записалась пометка об установке: {e}");
    }
    (marker, written)
}

/// Можно ли запускать установщик после [`prepare_install`]. Без пометки
/// следующий запуск не узнает о неудаче, и автоматическая установка пошла бы
/// по кругу «поставил — пропал из трея» (а нехватка места — как раз частая
/// причина и неудачи установщика, и незаписанной пометки). Поэтому сама
/// программа без пометки не ставит; по кнопке человек видит, что происходит.
fn may_run_installer(auto: bool, marker: &std::io::Result<()>) -> Result<(), String> {
    match marker {
        Err(e) if auto => Err(format!(
            "не записалась пометка об установке ({e}), автоматическая установка отложена"
        )),
        _ => Ok(()),
    }
}

/// Пометка, проверка подписи и запуск установщика. На Windows при успехе не
/// возвращается: плагин завершает процесс.
fn run_installer(
    app: &AppHandle,
    update: &Update,
    bytes: &[u8],
    auto: bool,
    paused: bool,
) -> Result<(), String> {
    let inst = Installing {
        version: update.version.clone(),
        auto,
        paused,
    };
    let (marker, written) = prepare_install(&dir(app), &inst);
    may_run_installer(auto, &written)?;
    // `install` ещё раз проверяет подпись.
    if let Err(e) = update.install(bytes) {
        let _ = std::fs::remove_file(&marker);
        return Err(e.to_string());
    }
    // Сюда доходим только на macOS и Linux.
    app.restart();
}

pub fn spawn(app: AppHandle) {
    let a = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            check_once(&a).await;
            tokio::time::sleep(EVERY).await;
        }
    });
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(TICK).await;
            tick(&app).await;
        }
    });
}

async fn check_once(app: &AppHandle) {
    let update = match check(app).await {
        Ok(Some(u)) => u,
        Ok(None) => return,
        // Нет сети или GitHub недоступен — тихо, попробуем позже.
        Err(e) => {
            tracing::debug!("проверка обновлений не удалась: {e}");
            return;
        }
    };
    let v = update.version.clone();
    tracing::info!("доступно обновление {v}");
    crate::tray::show_update(app, &v);
    *app.state::<Updates>()
        .found
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(v.clone());
    let _ = app.emit("clipwire://update-available", &v);
    let auto_ok = may_auto_install(&v, read_failed(&dir(app)).as_ref());
    if let Some(reason) = recommendation(&update.raw_json) {
        let itself = auto_enabled(app) && auto_ok && silent_install_possible();
        notify_recommended(app, &v, &reason, itself);
    }
    if !auto_enabled(app) || ready_version(app).as_deref() == Some(v.as_str()) {
        return;
    }
    if !auto_ok {
        tracing::info!("обновление {v} в прошлый раз не установилось, ставится только по кнопке");
        return;
    }
    let state = app.state::<Updates>();
    if state.busy.swap(true, Ordering::AcqRel) {
        return;
    }
    let res = download(app, update).await;
    state.busy.store(false, Ordering::Release);
    match res {
        Ok(()) => {
            tracing::info!("обновление {v} скачано, поставлю, когда программа не нужна");
            let _ = app.emit("clipwire://update-ready", &v);
        }
        Err(e) => {
            tracing::warn!("обновление {v} не скачалось, попробую при следующей проверке: {e}")
        }
    }
}

async fn check(app: &AppHandle) -> Result<Option<Update>, String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    updater.check().await.map_err(|e| e.to_string())
}

/// Скачать (плагин проверит подпись) и сохранить на диск: оттуда обновление
/// поставится в удобный момент или при следующем запуске. В памяти байты
/// остаются, только если записать на диск не вышло.
async fn download(app: &AppHandle, update: Update) -> Result<(), String> {
    let bytes = update
        .download(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    let dir = dir(app);
    let pending = Pending {
        version: update.version.clone(),
        raw: update.raw_json.clone(),
    };
    // Не записалось на диск — не страшно: поставим из памяти, а при выходе
    // раньше времени скачаем снова.
    let bin = dir.join("pending.bin");
    let saved = std::fs::create_dir_all(&dir)
        .and_then(|_| std::fs::write(&bin, &bytes))
        .and_then(|_| write_json(&dir.join("pending.json"), &pending));
    let bytes = match saved {
        Ok(()) => Payload::Disk(bin),
        Err(e) => {
            tracing::warn!("скачанное обновление не сохранилось на диск: {e}");
            Payload::Memory(bytes)
        }
    };
    *app.state::<Updates>()
        .ready
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Ready { update, bytes });
    Ok(())
}

/// Занят ли движок работой, которую перезапуск оборвёт. Без движка
/// смотрим только общие признаки: отдача, начатая остановленным движком,
/// может ещё идти.
fn engine_busy(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let svc = state.service.lock().unwrap_or_else(|e| e.into_inner());
    match svc.as_ref() {
        Some(s) => s.busy(),
        None => clipwire_agent::activity::busy(),
    }
}

async fn tick(app: &AppHandle) {
    let window_open = WINDOWS.iter().any(|l| {
        app.get_webview_window(l)
            .is_some_and(|w| w.is_visible().unwrap_or(false))
    });
    if window_open {
        touch(app);
    }
    if !auto_enabled(app) {
        return;
    }
    let state = app.state::<Updates>();
    let has_ready = state
        .ready
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    if !has_ready || state.busy.load(Ordering::Acquire) {
        return;
    }
    let idle_ms = (now_ms() - state.last_activity.load(Ordering::Relaxed)).max(0) as u64;
    let moment = Moment {
        window_open,
        busy: engine_busy(app),
        paused: service_paused(app),
        idle: Duration::from_millis(idle_ms),
    };
    if !can_install(moment) || !silent_install_possible() {
        return;
    }
    let Some(ready) = state.ready.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    tracing::info!(
        "программа не используется, ставлю обновление {}",
        ready.update.version
    );
    if let Err(e) = install_now(app, ready, true).await {
        tracing::warn!("обновление не установилось, попробую при следующей проверке: {e}");
    }
}

/// Остановить движок тем же путём, что и при выходе, и запустить установщик.
/// Если установщик не запустился, движок поднимается снова.
async fn install_now(app: &AppHandle, ready: Ready, auto: bool) -> Result<(), String> {
    let state = app.state::<Updates>();
    if state.busy.swap(true, Ordering::AcqRel) {
        return Err(tr("Обновление уже устанавливается").into());
    }
    // Пауза живёт только в движке: запоминаем до остановки, чтобы вернуть
    // её и после перезапуска установщиком, и здесь, если он не запустился.
    // Установщик читается до остановки движка: `run_installer` удаляет
    // `pending.bin` ещё до запуска, а без файла ставить нечего.
    let bytes = match ready.bytes.load() {
        Ok(b) => b,
        Err(e) => {
            state.busy.store(false, Ordering::Release);
            return Err(e);
        }
    };
    let paused = service_paused(app);
    crate::stop_service(app).await;
    let res = run_installer(app, &ready.update, &bytes, auto, paused);
    drop(bytes);
    // Сюда попадаем только при ошибке.
    state.busy.store(false, Ordering::Release);
    match crate::start_service(app) {
        Ok(_) if paused => restore_pause(app),
        Ok(_) => {}
        Err(e) => {
            tracing::error!("синхронизация не запустилась после неудачного обновления: {e:#}")
        }
    }
    crate::publish_status(app);
    res
}

/// Поставить обновление по клику: скачанное, если оно уже есть, иначе скачать.
pub async fn install(app: AppHandle) -> Result<(), String> {
    let cached = app
        .state::<Updates>()
        .ready
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let ready = match cached {
        Some(r) => r,
        None => {
            let Some(update) = check(&app).await? else {
                return Err(tr("Обновлений нет").into());
            };
            let bytes = update
                .download(|_, _| {}, || {})
                .await
                .map_err(|e| e.to_string())?;
            Ready {
                update,
                bytes: Payload::Memory(bytes),
            }
        }
    };
    install_now(&app, ready, false).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn server_notice_once_per_pair() {
        use super::server_notice_key;
        assert_eq!(server_notice_key(Some("0.3.0"), "0.3.1"), "0.3.0|0.3.1");
        assert_eq!(server_notice_key(None, "0.3.1"), "?|0.3.1");
        // Новое приложение — новое уведомление.
        assert_ne!(
            server_notice_key(None, "0.3.1"),
            server_notice_key(None, "0.3.2")
        );
    }

    use super::*;

    #[test]
    fn recommendation_from_latest_json() {
        use serde_json::json;
        assert_eq!(recommendation(&json!({"version": "0.7.0"})), None);
        assert_eq!(recommendation(&json!({"recommended": false})), None);
        assert_eq!(recommendation(&json!({"recommended": 1})), None);
        assert_eq!(
            recommendation(&json!({"recommended": true})),
            Some(String::new())
        );
        assert_eq!(
            recommendation(&json!({"recommended": "  чинит синхронизацию \nвторая строка"})),
            Some("чинит синхронизацию".into())
        );
        let long = "я".repeat(500);
        assert_eq!(
            recommendation(&json!({ "recommended": long })).map(|s| s.chars().count()),
            Some(200)
        );
    }

    fn m(window_open: bool, busy: bool, idle_secs: u64) -> Moment {
        Moment {
            window_open,
            busy,
            paused: false,
            idle: Duration::from_secs(idle_secs),
        }
    }

    /// Установщик с диска читается в момент установки: что лежит в файле
    /// тогда, то и уйдёт на проверку подписи. Пропавший файл — ошибка, а не
    /// пустая установка.
    #[test]
    fn payload_on_disk_is_read_at_install_time() {
        let dir = std::env::temp_dir().join(format!("clipwire-upd-payload-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("pending.bin");
        std::fs::write(&bin, b"first").unwrap();
        let p = Payload::Disk(bin.clone());
        std::fs::write(&bin, b"second").unwrap();
        assert_eq!(&*p.load().unwrap(), b"second");
        std::fs::remove_file(&bin).unwrap();
        assert!(p.load().is_err());
        assert_eq!(&*Payload::Memory(b"mem".to_vec()).load().unwrap(), b"mem");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installs_only_when_idle_and_quiet() {
        assert!(can_install(m(false, false, 120)));
        assert!(can_install(m(false, false, 3600)));
        // Простоя мало.
        assert!(!can_install(m(false, false, 119)));
        assert!(!can_install(m(false, false, 0)));
        // Открыто окно.
        assert!(!can_install(m(true, false, 3600)));
        // Идёт передача файла, отдача или чтение виртуальных файлов.
        assert!(!can_install(m(false, true, 3600)));
        assert!(!can_install(m(true, true, 3600)));
    }

    #[test]
    fn pause_blocks_auto_install() {
        let paused = Moment {
            paused: true,
            ..m(false, false, 3600)
        };
        assert!(!can_install(paused));
    }

    #[test]
    fn own_copy_counts_as_activity() {
        assert!(is_activity(&UiEvent::Copied(clipwire_core::Content::Text(
            "x".into()
        ))));
        assert!(!is_activity(&UiEvent::NewEntry));
    }

    #[test]
    fn failed_version_is_not_installed_automatically() {
        let f = Failed {
            version: "0.1.1".into(),
            attempts: 1,
        };
        assert!(may_auto_install("0.1.1", None));
        assert!(!may_auto_install("0.1.1", Some(&f)));
        assert!(!may_auto_install("v0.1.1", Some(&f)));
        // Вышла новая версия — её ставим.
        assert!(may_auto_install("0.1.2", Some(&f)));
    }

    /// Перед любой установкой скачанное удаляется, а пометка хранит паузу:
    /// упавший установщик не запустится снова на следующем старте.
    #[test]
    fn prepare_install_forgets_pending_and_marks() {
        let dir = std::env::temp_dir().join(format!("clipwire-upd-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pending.bin"), b"exe").unwrap();
        std::fs::write(dir.join("pending.json"), b"{}").unwrap();
        let (marker, written) = prepare_install(
            &dir,
            &Installing {
                version: "0.1.1".into(),
                auto: true,
                paused: true,
            },
        );
        assert!(written.is_ok() && may_run_installer(true, &written).is_ok());
        assert!(!dir.join("pending.bin").exists());
        assert!(!dir.join("pending.json").exists());
        let inst: Installing = read_json(&marker).unwrap();
        assert_eq!(inst.version, "0.1.1");
        assert!(inst.auto && inst.paused);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Пометка не записалась (на месте папки файл — как и при нехватке
    /// места, запись падает): сама программа не ставит, по кнопке — можно.
    #[test]
    fn no_marker_no_auto_install() {
        let base = std::env::temp_dir().join(format!("clipwire-upd-nomark-{}", now_ms()));
        std::fs::create_dir_all(&base).unwrap();
        let blocked = base.join("update");
        std::fs::write(&blocked, b"not a dir").unwrap();
        let (_, written) = prepare_install(
            &blocked,
            &Installing {
                version: "0.1.1".into(),
                auto: true,
                paused: false,
            },
        );
        assert!(written.is_err());
        assert!(may_run_installer(true, &written).is_err());
        assert!(may_run_installer(false, &written).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Неудача, замеченная на запуске, обрывает цикл «скачал — поставил —
    /// пропал из трея»: ту же версию программа сама больше не ставит.
    #[test]
    fn failed_install_stops_auto_retry() {
        let v = judge("0.1.0", "0.1.1", None, None);
        assert!(!may_auto_install("0.1.1", v.failed.as_ref()));
        assert!(may_auto_install("0.1.2", v.failed.as_ref()));
    }

    #[test]
    fn judge_records_failures_and_clears_on_success() {
        // Запустилась старая версия: неудача, попытки копятся.
        let v = judge("0.1.0", "0.1.1", None, None);
        assert!(!v.announce);
        assert_eq!(
            v.failed,
            Some(Failed {
                version: "0.1.1".into(),
                attempts: 1
            })
        );
        let v = judge("0.1.0", "0.1.1", None, v.failed);
        assert_eq!(v.failed.as_ref().map(|f| f.attempts), Some(2));
        // Неудача другой версии начинает счёт заново.
        let v = judge("0.1.0", "0.1.2", None, v.failed);
        assert_eq!(v.failed.as_ref().map(|f| f.attempts), Some(1));
        // Тихая установка 0.1.1 упала, человек сам поставил 0.1.2: не
        // неудача и не «обновлён до 0.1.1», прошлые неудачи забываются.
        let newer = judge("0.1.2", "0.1.1", None, v.failed.clone());
        assert_eq!(
            newer,
            Verdict {
                announce: false,
                failed: None
            }
        );
        assert!(
            judge("v0.1.10", "0.1.9", None, None).failed.is_none(),
            "semver, не строки"
        );
        assert!(judge("0.1.1", "0.1.1-beta.1", None, None).failed.is_none());
        assert!(judge("0.1.1-beta.1", "0.1.1", None, None).failed.is_some());
        // Поставилась (например, по кнопке) — сообщаем, неудачи забываем.
        let v = judge("0.1.2", "0.1.2", Some("0.1.0"), v.failed);
        assert_eq!(
            v,
            Verdict {
                announce: true,
                failed: None
            }
        );
    }

    #[test]
    fn announces_once_and_only_installed_version() {
        // Поставили 0.1.1 и запустилась 0.1.1 — сообщаем.
        assert!(should_announce("0.1.1", Some("0.1.1"), None));
        assert!(should_announce("0.1.1", Some("v0.1.1"), Some("0.1.0")));
        // Уже сообщали.
        assert!(!should_announce("0.1.1", Some("0.1.1"), Some("0.1.1")));
        assert!(!should_announce("0.1.1", Some("0.1.1"), Some("0.1.1\n")));
        // Установка не прошла: запустилась старая версия.
        assert!(!should_announce("0.1.0", Some("0.1.1"), None));
        // Обычный запуск без пометки.
        assert!(!should_announce("0.1.1", None, None));
    }
}
