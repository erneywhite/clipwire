//! Движок синхронизации: держит соединение с сервером, отправляет локальные
//! изменения буфера и отдаёт наружу чужие. С буфером ОС сам не работает —
//! это делает платформенный слой, поэтому движок тестируется без GUI.

use crate::i18n::{tr, trf};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clipwire_core::AdminKey;
use clipwire_core::delete::DeleteNote;
use clipwire_core::device::{DeviceCard, Rekey, open_rekey, rekey_public};
use clipwire_core::p2p::P2P_ALPN;
use clipwire_core::proto::io::{FrameReader, write_msg};
use clipwire_core::proto::{
    ALPNS, ClientMsg, DeviceEntry, GroupStats, PinStats, ServerMsg, alpn_version, knows_admin,
    knows_deletes, knows_note_files, knows_notes, knows_pins, knows_server_info, knows_stats,
    server_outdated,
};
use clipwire_core::{Content, DeviceId, Ext, ExtList, GroupId, GroupKey, Item, ItemId, SourceApp};
use iroh::endpoint::{Connection, presets};
use iroh::{Endpoint, EndpointAddr, PublicKey, RelayMap, RelayMode, RelayUrl, SecretKey, Watcher};
use tokio::sync::mpsc;

use crate::blobs::Blobs;
use crate::devices::{Control, RekeyNotice, Rekeyed};
use crate::notes::Notes;
use crate::pins::{PinApply, PinSource, Pins};
use crate::state::AgentState;

mod note_engine;
mod pin_engine;

/// Сколько элементов истории отправлять подряд без паузы: половина очереди
/// получателя на сервере (`hub::QUEUE` = 64).
const BACKFILL_BATCH: usize = 32;

/// Пауза после пачки истории: не меньше 0,4 с и не быстрее 1 МБ/с, чтобы
/// получатель успел расшифровать и записать (32 элемента за 0,4 с — ~80/с).
fn backfill_pause(batch_bytes: usize) -> Duration {
    Duration::from_millis(400).max(Duration::from_secs_f64(
        batch_bytes as f64 / (1 << 20) as f64,
    ))
}

/// После стольких элементов истории (или байт шифротекста, что раньше)
/// движок спрашивает сервер список устройств и ждёт ответа. Сервер
/// обрабатывает сообщения соединения по порядку, так что ответ значит: всё
/// отправленное до запроса принято. После обрыва повторяется только
/// неподтверждённое, а не вся история и не ничего.
const BACKFILL_CHECK_ITEMS: usize = 128;
const BACKFILL_CHECK_BYTES: usize = 4 << 20;
/// Сколько ждать ответа на контрольный запрос. Дольше [`CONNECT_TIMEOUT`]:
/// перед ответом сервер дочитывает всё, что ещё в пути, а на медленном канале
/// это несколько мегабайт картинок.
const BACKFILL_CHECK_TIMEOUT: Duration = Duration::from_secs(120);

/// Пора ли контрольный запрос после `items` элементов и `bytes` байт.
fn backfill_check_due(items: usize, bytes: usize) -> bool {
    items >= BACKFILL_CHECK_ITEMS || bytes >= BACKFILL_CHECK_BYTES
}

/// Больше этого не отправляем: сервер по умолчанию принимает до 8 МиБ
/// шифротекста, а postcard и AEAD добавляют немного сверху. Картинки в PNG
/// обычно сотни килобайт — пара мегабайт.
pub const MAX_ITEM_BYTES: usize = 7 * 1024 * 1024 + 512 * 1024;

/// История группы при входе применяется пачками по стольку элементов...
const HISTORY_BATCH_ITEMS: usize = 200;
/// ...или по стольку байт шифротекста, что наберётся раньше.
///
/// Общего предела на историю нет: администратор может поднять
/// `history_len` до 100 000 (`clipwire_core::admin::SETTINGS`, а через
/// переменную окружения и выше), и вход не должен из-за этого срываться.
/// Память держат пределы на пачку: в памяти одновременно не больше двух
/// пачек (одна копится, предыдущая ждёт записи в сервисе, см.
/// [`Event::Flush`]) и самого свежего элемента для буфера. Размер одного
/// элемента ограничивает кадр протокола (`proto::MAX_FRAME`, 16 МиБ), так
/// что пачка перерастает предел не больше чем на один кадр. Бесконечный поток
/// от сломанного сервера память не съест: на диск попадают только настоящие
/// элементы группы (шифротекст под ключом группы сервер не подделает), а
/// повторы отсекает история по id.
const HISTORY_BATCH_BYTES: usize = 32 * 1024 * 1024;

/// Нарезка истории при входе на пачки по [`HISTORY_BATCH_ITEMS`] и
/// [`HISTORY_BATCH_BYTES`].
#[derive(Default)]
struct HistoryBatcher {
    part: Vec<(clipwire_core::SealedItem, bool)>,
    bytes: usize,
}

impl HistoryBatcher {
    /// Добавить элемент; готовая пачка, если она набралась.
    fn push(
        &mut self,
        item: clipwire_core::SealedItem,
        backfill: bool,
    ) -> Option<Vec<(clipwire_core::SealedItem, bool)>> {
        self.bytes = self.bytes.saturating_add(item.ciphertext.len());
        self.part.push((item, backfill));
        (self.part.len() >= HISTORY_BATCH_ITEMS || self.bytes >= HISTORY_BATCH_BYTES)
            .then(|| self.take())
    }

    /// Забрать то, что накопилось (остаток после `HistoryEnd`).
    fn take(&mut self) -> Vec<(clipwire_core::SealedItem, bool)> {
        self.bytes = 0;
        std::mem::take(&mut self.part)
    }
}

/// Поток сообщений сервера. Чтение стоит в `select!` рядом с правками,
/// таймерами и командами, поэтому недочитанный кадр должен пережить отмену.
type Frames = FrameReader<iroh::endpoint::RecvStream>;

/// Что переходит между пачками истории одного входа.
struct JoinHistory {
    /// Курсор на момент входа. Двигается только после `HistoryEnd`: обрыв
    /// посреди истории не должен оставить её хвост «уже виденным».
    cursor: Option<ItemId>,
    now: u64,
    /// Самый свежий новый id, по которому встанет курсор.
    newest: Option<ItemId>,
    /// Кандидат в буфер: последний обычный элемент, которого ещё не видели.
    /// В историю он уходит, только если за ним пришёл более свежий.
    held: Option<Item>,
}

impl JoinHistory {
    fn new(cursor: Option<ItemId>) -> Self {
        Self {
            cursor,
            now: now_ms(),
            newest: None,
            held: None,
        }
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Сколько попыток подряд отправить элемент с файлами, чей резерв не доходит
/// до сервера. На последней файлы, резерв которых снова не дошёл, уходят без
/// `blob` («есть только на устройстве»), чтобы один элемент не держал всю
/// синхронизацию в цикле переподключений.
pub const MAX_RESERVE_ATTEMPTS: u32 = 3;
/// Насколько id элемента может опережать часы этого устройства, чтобы по нему
/// двигался курсор. Курсор «из будущего» заставил бы пропускать все новые
/// элементы до той даты: их id меньше курсора.
pub const MAX_CURSOR_AHEAD: Duration = Duration::from_secs(5 * 60);
/// Id — это время по часам источника. Элемент устройства с отстающими часами
/// приходит с id меньше курсора, хотя его ещё не видели. Поэтому в истории
/// группы уже виденным по одному курсору считается только то, что старше его
/// на этот запас; более новое отдаётся истории, повторы она узнаёт по id и
/// содержимому. Не больше самого короткого срока хранения (день), иначе
/// возвращалось бы удалённое по сроку.
const CLOCK_LAG: Duration = Duration::from_secs(24 * 3600);
/// Сколько последних id помнить, чтобы не разбирать их заново при каждом
/// переподключении. Больше истории группы на сервере по умолчанию.
const SEEN_KEEP: usize = 512;
/// Элемент, который сервер разослал сейчас (`Deliver`), идёт в буфер ОС, если
/// скопирован не раньше этого. Окно широкое: время копирования берётся с
/// часов источника, и у источника с отстающими часами узкое окно не
/// пропускало бы в буфер ничего. Старше — только в историю.
pub const FRESH_LIVE: Duration = Duration::from_secs(6 * 3600);
/// Самый свежий элемент истории группы при входе идёт в буфер, только если
/// скопирован не раньше этого: копирование, пропущенное, пока устройство было
/// не на связи, не должно внезапно подменить то, что человек скопировал у себя.
pub const FRESH_FROM_HISTORY: Duration = Duration::from_secs(10 * 60);

/// Копирование на этом устройстве, которое уходит в группу: содержимое и
/// сведения для `Item.ext` (приложение-источник).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub content: Content,
    pub ext: Vec<Ext>,
    /// Файлы взяты у прежней записи с тем же содержимым: они уже на
    /// сервере (или заливаются), резерв и загрузка не нужны, а их архивы в
    /// outbox не трогать — их ждёт прежняя загрузка.
    pub reused: bool,
}

impl Outgoing {
    /// Содержимое и, если известно, приложение, из которого скопировано.
    pub fn new(content: Content, source: Option<&SourceApp>) -> Self {
        Self::with_ext(content, source, &[])
    }

    /// [`Outgoing::new`] и дополнительные метки (`extra`, например
    /// `ext::AI_ORIGIN`); метки с теми же номерами заменяются.
    pub fn with_ext(content: Content, source: Option<&SourceApp>, extra: &[Ext]) -> Self {
        let mut out = Self::from(content);
        if let Some(app) = source {
            out.ext_set(clipwire_core::item::ext::SOURCE_APP, app);
        }
        for x in extra {
            out.ext.retain(|e| e.tag != x.tag);
            out.ext.push(x.clone());
        }
        out
    }
}

impl ExtList for Outgoing {
    fn ext_list(&self) -> &[Ext] {
        &self.ext
    }
    fn ext_list_mut(&mut self) -> &mut Vec<Ext> {
        &mut self.ext
    }
}

impl From<Content> for Outgoing {
    fn from(content: Content) -> Self {
        Self {
            content,
            ext: Vec::new(),
            reused: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Online,
    Offline(String),
}

/// Когда показывать «Подключение…». Попытка к недоступному серверу длится
/// долго, и если объявлять каждую, статус почти всё время «Подключение…» с
/// пульсирующим значком. Поэтому подключение объявляется при первой попытке и
/// после обрыва рабочей связи, а после неудачи до следующего входа остаётся
/// «нет связи», хотя попытки идут.
#[derive(Debug, Default)]
struct ConnShown {
    failed: bool,
}

impl ConnShown {
    /// Перед попыткой: `true` — объявить «Подключение…».
    fn before_attempt(&self) -> bool {
        !self.failed
    }

    /// Сессия кончилась ошибкой. `was_online` — до ошибки связь была: это
    /// обрыв, и следующая попытка снова объявляется.
    fn after_error(&mut self, was_online: bool) {
        self.failed = !was_online;
    }
}

#[derive(Debug)]
pub enum Event {
    Status(Status),
    /// Элемент с другого устройства, его надо положить в буфер.
    Incoming(Item),
    /// Элементы только для истории, в буфер не класть: пропущенное, пока
    /// устройство было не на связи, и чужая локальная история.
    History(Vec<Item>),
    /// Агент увидел элемент с этим id; сохранить, чтобы после перезапуска не
    /// применять старое повторно.
    Cursor(ItemId),
    /// Ключ группы сменило это устройство (пакет подписан его ключом): ответ
    /// на свой `Rekey` потерялся, и пакет пришёл при повторном входе. Движок
    /// дальше не подключается: сохранить новое состояние и запустить новый
    /// движок (`devices::adopt_key`).
    Rekeyed(RekeyNotice),
    /// Ключ группы сменило другое устройство: пакет открылся, инициатор
    /// известен по карточке. Сам движок на такой ключ не переходит: пакет
    /// мог собрать исключённый участник в сговоре с сервером (старый ключ
    /// он знает), и тогда буфер ушёл бы в его группу. Движок дальше не
    /// подключается и ничего не отправляет; новый ключ ждёт решения
    /// человека (`devices::save_offer`, потом `accept_offer` или
    /// `decline_offer`).
    RekeyOffered(RekeyNotice),
    /// Сервер сообщил, что устройство исключено из группы `old` (или пакету
    /// нового ключа нельзя верить). Движок дальше не подключается
    /// (`devices::mark_excluded`).
    Excluded {
        old: GroupId,
    },
    /// Проверенные карточки устройств группы изменились: сохранить
    /// (`devices::save_known`), чтобы после перезапуска проверить инициатора
    /// смены ключа.
    KnownDevices(Vec<DeviceCard>),
    /// Ответ на `Rekey` потерялся, а при повторном входе оказалось, что сервер
    /// запрос не получил: ключ не сменился. Текст для человека.
    RekeyLost(String),
    /// Запись удалили на другом устройстве (или здесь, пока устройство было
    /// не в сети, — тогда повтор безвреден): удалить из своей истории.
    Deleted(DeleteNote),
    /// Устройство группы подключилось, отключилось или обновило карточку
    /// (сервер по `clipwire/6`): открытый список устройств стоит перечитать.
    DevicesChanged,
    /// Протокол сервера старше протокола клиента (`proto::server_outdated`):
    /// образ сервера пора обновить. `None` — сервер не сообщает версию (до
    /// `clipwire/7`, то есть старше 0.4.0).
    ServerOutdated(Option<String>),
    /// Закреп группы изменился (с другого устройства, при входе или после
    /// разбора дублей): поставить в истории закреп и подпись, добавить запись
    /// из содержимого, если её здесь нет (`History::apply_pin`).
    Pin(PinApply),
    /// Файлы закреплённой записи переехали: закреп залили или починили, у
    /// файлов новые `blob` и места. Поправить их у записи с этим хэшем, если
    /// она есть (`History::set_pin_files`); `item` — содержимое закрепа.
    /// `own` — правку отправило это устройство: номера файлов, которые оно
    /// само залило (или вернуло прежними). Только они берутся в свою запись,
    /// и только по своей правке скачанная копия переезжает в кэше. `None` —
    /// правка чужая, своя запись не меняется.
    PinFiles {
        hash: [u8; 32],
        item: Item,
        own: Option<Vec<usize>>,
    },
    /// Заметки изменились с другого устройства или дошли до сервера.
    NotesChanged,
    /// Правка заметки не ушла в группу (место, размер): текст для человека.
    NoteFailed(String),
    /// Сервер не принял закреп (квота, размер): текст для человека. Запись
    /// остаётся закреплённой только на этом устройстве.
    PinFailed(String),
    /// Сервер не принял ключ администратора (его сменили): движок забыл ключ
    /// и вошёл с токеном relay. Ключ на диске больше не нужен
    /// (`Paths::forget_admin_key`), интерфейс просит ввести новый код
    /// сервера администратора.
    AdminKeyStale,
    /// Группу `old` удалил администратор сервера (`GroupDeleted`). Движок
    /// дальше не подключается: устройство помечается исключённым с этой
    /// причиной (`devices::mark_group_deleted`), человек выходит из группы.
    GroupDeleted {
        old: GroupId,
    },
    /// Ответить, когда все события до этого обработаны. Так движок ждёт,
    /// пока сервис запишет пачку истории при входе, и не копит следующие в
    /// канале. Не ответить (просто выбросить) тоже можно: движок перестанет
    /// ждать.
    Flush(tokio::sync::oneshot::Sender<()>),
    /// Своё копирование ушло на сервер (или не уйдёт никогда: слишком
    /// большое): хэш содержимого (`Content::hash`). Сервис снимает пометку
    /// «не отправлено» (`push_mark`).
    Pushed([u8; 32]),
    /// Локальная история ([`Engine::with_backfill`],
    /// [`Engine::with_backfill_source`]) отправляется в группу: сколько
    /// элементов сервер уже обработал. `done` — отправлено всё.
    Backfill(BackfillProgress),
}

/// Как идёт отправка локальной истории в группу.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackfillProgress {
    /// Сколько элементов сервер точно обработал (ответил на контрольный
    /// запрос после них). Не уменьшается и после обрыва.
    pub confirmed: usize,
    /// Отправлено и подтверждено всё.
    pub done: bool,
}

/// Откуда движок берёт локальную историю для отправки порциями: большой
/// архив (импорт из Paste с картинками) целиком в память не помещается.
pub trait BackfillSource: Send {
    /// Следующие элементы, не больше `max`, от старых к новым: содержимое и
    /// когда скопировано (мс Unix). Пусто — источник кончился. Нечитаемое
    /// источник пропускает сам.
    fn next_batch(&mut self, max: usize) -> Vec<(Outgoing, u64)>;
}

/// Своя версия: сервер младше неё — подсказка обновить образ.
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// С сервером, чей протокол младше, клиент не синхронизируется: новые
/// возможности ему нужны обязательно. Поднимается вместе с ними.
pub const MIN_SERVER_PROTOCOL: u32 = 8;

/// Сервер с этим протоколом слишком стар для синхронизации.
pub fn server_too_old(protocol: u32) -> bool {
    protocol < MIN_SERVER_PROTOCOL
}

/// Кто ждёт ответа `Devices`, по порядку запросов: команда интерфейса или
/// проверка, что сервер знает карточки (`None`).
type DevicesWaiter = Option<tokio::sync::oneshot::Sender<Result<Vec<DeviceEntry>, String>>>;

/// Если соединение оборвалось так скоро после `PublishCard`, сервер,
/// скорее всего, старый и этого сообщения не знает.
const CARD_CHECK: Duration = Duration::from_secs(10);
/// Через сколько снова пробовать карточки после такого обрыва.
const CARD_RETRY: Duration = Duration::from_secs(10 * 60);
/// Как часто обновлять список устройств, пока есть связь: по нему
/// проверяется, кто сменил ключ, и устройство, вошедшее в группу позже,
/// должно успеть в нём оказаться.
const DEVICES_REFRESH: Duration = Duration::from_secs(5 * 60);
/// Не чаще этого запрашивать список, увидев элемент с незнакомого устройства.
const DEVICES_REFRESH_MIN: Duration = Duration::from_secs(30);

/// Смена ключа на этом устройстве, на которую сервер ещё не ответил.
struct PendingRekey {
    key: GroupKey,
    skipped: Vec<DeviceId>,
    /// Получатели нового ключа, кроме этого устройства.
    recipients: Vec<DeviceId>,
}

/// Как сообщить UI, что в канале событий что-то появилось (на Windows —
/// PostMessage в окно трея).
pub type Notify = Arc<dyn Fn() + Send + Sync>;

pub struct Engine {
    state: AgentState,
    device: DeviceId,
    device_name: String,
    /// Ключ администратора сервера (из кода `cwserver2-…`). С ним вход идёт
    /// `JoinAsAdmin`, и группа создаётся, если её нет. Без него сервер 0.5.0
    /// создаёт только новую группу при смене ключа.
    admin_key: Option<AdminKey>,
    cursor: Option<ItemId>,
    events: mpsc::UnboundedSender<Event>,
    notify: Notify,
    /// Сессия успела войти в группу. После такого обрыва переподключаемся
    /// быстро, а не с накопленной паузой.
    went_online: bool,
    /// Локальная история, которую надо отправить в группу (устройство только
    /// что подключилось): содержимое и когда скопировано, от старых к новым.
    backfill: std::collections::VecDeque<(Outgoing, u64)>,
    /// Остаток локальной истории, который ещё не взят в `backfill`.
    /// В `Mutex`, чтобы движок оставался `Sync` (история на SQLite — нет).
    backfill_source: Option<std::sync::Mutex<Box<dyn BackfillSource>>>,
    /// Отправлено, но сервер ещё не подтвердил ([`BACKFILL_CHECK_ITEMS`]).
    /// После обрыва уходит снова первым: повтор получатели отбрасывают по
    /// содержимому.
    backfill_unconfirmed: std::collections::VecDeque<(Outgoing, u64)>,
    /// Сколько элементов локальной истории сервер уже подтвердил.
    backfill_confirmed: usize,
    /// Передача файлов: загрузчик живёт здесь, соединение отдаётся ему на
    /// время сессии.
    blobs: Option<Arc<Blobs>>,
    /// Последнее копирование, которое ещё не ушло в группу: скопировано без
    /// связи или отправка оборвалась. Уходит первым после входа.
    pending: Option<Outgoing>,
    /// У `pending` могли остаться резервы на сервере (отправка уже
    /// начиналась): если его вытеснит новое копирование, резервы отменяются.
    pending_reserved: bool,
    /// Сколько раз подряд резерв файлов `pending` не дошёл до сервера.
    reserve_failures: u32,
    /// Команды интерфейса: список устройств и смена ключа.
    control: Option<mpsc::Receiver<Control>>,
    devices_waiters: VecDeque<DevicesWaiter>,
    /// Ждут ответа `Stats`, по порядку запросов.
    stats_waiters: VecDeque<tokio::sync::oneshot::Sender<Result<GroupStats, String>>>,
    /// Сервер выбрал [`ALPN_4`] или новее: знает `GetStats`.
    stats_supported: bool,
    /// Версия протокола сервера (`clipwire/N`) и версия самого сервера, если
    /// он её сообщил (`ServerInfo`). Для строки «Сервер» в «Состоянии».
    server_protocol: u32,
    server_version: Option<String>,
    /// Сервер выбрал [`ALPN_5`] или новее: знает `Delete`.
    deletes_supported: bool,
    /// Удаления, сделанные без связи: уйдут после входа.
    pending_deletes: Vec<DeleteNote>,
    /// Копия `pending_deletes` на диске: удаление без связи переживает
    /// перезапуск. `None` — только в памяти (тесты, консольный клиент).
    deletes_store: Option<crate::pending_deletes::PendingDeletes>,
    /// Когда последний раз элемент ушёл и пришёл (для «О программе»).
    times: Arc<crate::devices::SyncTimes>,
    /// Ключ группы сменён (здесь или на другом устройстве) или устройство
    /// исключено: больше не подключаться, ждать, пока движок снимут.
    terminal: bool,
    /// Когда отправлена карточка, если ответа на проверку ещё нет.
    card_check: Option<Instant>,
    /// Сервер, похоже, не знает карточек (старая версия): до этого момента
    /// их не отправлять. Признак временный: обрыв мог случиться и по другой
    /// причине (сервер обновляли, сеть моргнула), поэтому через
    /// [`CARD_RETRY`] карточка отправляется снова.
    cards_off_until: Option<Instant>,
    /// Проверенные карточки устройств группы: по ним проверяется инициатор
    /// смены ключа.
    known: HashMap<DeviceId, DeviceCard>,
    /// Когда последний раз запрашивали список устройств.
    listed_at: Option<Instant>,
    /// Увидели элемент с устройства без карточки: обновить список.
    want_list: bool,
    /// `Rekey` отправлен, ответа ещё нет (или он потерялся).
    pending_rekey: Option<PendingRekey>,
    /// Когда спрошены настройки группы, если ответа ещё нет: обрыв вскоре
    /// после `GetGroupConfig` значит, что сервер его не знает.
    config_check: Option<Instant>,
    /// Сервер, похоже, не знает настроек группы: до этого момента не спрашивать.
    config_off_until: Option<Instant>,
    /// Пора спросить настройки (сервер ответил на проверку карточек).
    want_config: bool,
    /// В этой сессии сервер ответил на `GetGroupConfig`: настройки он знает.
    config_supported: bool,
    /// Свои настройки новее серверных (сервер их потерял или ключ сменили):
    /// отправить серверу.
    config_push: Option<Vec<u8>>,
    /// Книга закрепов группы и откуда брать записи истории для них. Без
    /// них (проверки, отладочный режим) закрепы не синхронизируются.
    pins: Option<Arc<Pins>>,
    pin_source: Option<Arc<dyn PinSource>>,
    /// Закрепы в текущей сессии: страницы, ответы, отправленное.
    ps: pin_engine::PinSession,
    /// Заметки устройства; `None` — не синхронизируются.
    notes: Option<Arc<Notes>>,
    ns: note_engine::NoteSession,
    /// Файлы закрепов, которые ждут резерва, и починка закрепов: живёт
    /// дольше сессии (до перезапуска движка).
    fix: pin_engine::Repairs,
    /// Ждут ответа `PinStats`, по порядку запросов.
    pin_stats_waiters: VecDeque<tokio::sync::oneshot::Sender<Result<PinStats, String>>>,
    /// Ждут ответа на запросы администратора, по порядку запросов.
    admin_waiters: VecDeque<crate::admin::AdminWaiter>,
    /// Ключ администратора сменили в этой сессии: войти с новым.
    admin_reauth: bool,
    /// Что из ждущего связи отправлять уже нельзя.
    withdrawn: crate::service::Withdrawn,
    /// Последние id чужих элементов этого запуска ([`SEEN_KEEP`]).
    seen: VecDeque<ItemId>,
    /// Id элементов, недавно отданных в буфер ([`Event::Incoming`]): повтор
    /// того же элемента идёт только в историю. Нужен для id из будущего —
    /// по ним курсор не двигается и повтор им не отсекается.
    clipped: VecDeque<ItemId>,
}

/// Сколько id последних элементов для буфера помнит движок (`Engine::clipped`).
const CLIPPED_KEEP: usize = 256;

impl Engine {
    pub fn new(
        state: AgentState,
        device_name: String,
        cursor: Option<ItemId>,
        events: mpsc::UnboundedSender<Event>,
        notify: Notify,
    ) -> Self {
        let device = DeviceId(*SecretKey::from_bytes(&state.device_key).public().as_bytes());
        // Курсор с диска мог попасть «в будущее» (элемент с часами вперёд у
        // старой версии): с таким курсором ничего нового не принималось бы.
        let cursor = cursor.filter(|c| {
            let ok = !ahead_of_clock(*c, now_ms());
            if !ok {
                tracing::warn!("курсор из будущего, сбрасываю");
            }
            ok
        });
        Self {
            state,
            device,
            device_name,
            cursor,
            events,
            notify,
            went_online: false,
            backfill: std::collections::VecDeque::new(),
            backfill_source: None,
            backfill_unconfirmed: std::collections::VecDeque::new(),
            backfill_confirmed: 0,
            blobs: None,
            pending: None,
            pending_reserved: false,
            reserve_failures: 0,
            control: None,
            devices_waiters: VecDeque::new(),
            stats_waiters: VecDeque::new(),
            stats_supported: false,
            server_protocol: 0,
            server_version: None,
            deletes_supported: false,
            pending_deletes: Vec::new(),
            deletes_store: None,
            times: Arc::default(),
            terminal: false,
            card_check: None,
            cards_off_until: None,
            known: HashMap::new(),
            listed_at: None,
            want_list: false,
            pending_rekey: None,
            admin_key: None,
            config_check: None,
            config_off_until: None,
            want_config: false,
            config_supported: false,
            config_push: None,
            pins: None,
            pin_source: None,
            ps: Default::default(),
            notes: None,
            ns: Default::default(),
            fix: Default::default(),
            pin_stats_waiters: VecDeque::new(),
            seen: VecDeque::new(),
            withdrawn: Default::default(),
            clipped: VecDeque::new(),
            admin_waiters: VecDeque::new(),
            admin_reauth: false,
        }
    }

    /// Синхронизировать закрепы группы: книга `pins` и записи истории из
    /// `source`.
    pub fn with_pins(mut self, pins: Arc<Pins>, source: Arc<dyn PinSource>) -> Self {
        self.fix.checked = pins.checked();
        self.pins = Some(pins);
        self.pin_source = Some(source);
        self
    }

    /// Карточки устройств группы, проверенные раньше (`devices::load_known`).
    pub fn with_known_devices(mut self, cards: Vec<DeviceCard>) -> Self {
        self.known = cards.into_iter().map(|c| (c.device, c)).collect();
        self
    }

    /// Принимать команды интерфейса (`devices::Controller`).
    /// Хранить неотправленные удаления на диске и подхватить оставшиеся с
    /// прошлого запуска.
    pub fn with_pending_deletes(mut self, store: crate::pending_deletes::PendingDeletes) -> Self {
        self.pending_deletes = store.load();
        self.deletes_store = Some(store);
        self
    }

    fn save_deletes(&self) {
        if let Some(store) = &self.deletes_store {
            store.save(&self.pending_deletes);
        }
    }

    pub(crate) fn with_withdrawn(mut self, w: crate::service::Withdrawn) -> Self {
        self.withdrawn = w;
        self
    }

    pub fn with_control(mut self, control: mpsc::Receiver<Control>) -> Self {
        self.control = Some(control);
        self
    }

    /// Входить с ключом администратора сервера (`JoinAsAdmin`): так
    /// создаётся новая группа.
    pub fn with_admin_key(mut self, key: Option<AdminKey>) -> Self {
        self.admin_key = key;
        self
    }

    /// Пауза перед починкой чужого закрепа (по умолчанию
    /// [`crate::pin_files::REPAIR_DELAY`]): от и до. Для проверок.
    pub fn with_repair_delay(mut self, min: Duration, max: Duration) -> Self {
        self.fix.delay = Some((min, max));
        self
    }

    /// Загружать файлы из очереди и давать соединение для скачивания.
    pub fn with_blobs(mut self, blobs: Arc<Blobs>) -> Self {
        self.blobs = Some(blobs);
        self
    }

    /// Отправить в группу эту локальную историю после входа.
    pub fn with_backfill(mut self, items: Vec<(Outgoing, u64)>) -> Self {
        self.backfill = items.into();
        self
    }

    /// Отправить в группу локальную историю из `source` после входа, беря её
    /// порциями ([`BackfillSource`]). Ход отправки — [`Event::Backfill`].
    pub fn with_backfill_source(mut self, source: Box<dyn BackfillSource>) -> Self {
        self.backfill_source = Some(std::sync::Mutex::new(source));
        self
    }

    pub fn device(&self) -> DeviceId {
        self.device
    }

    /// Времена отправки и получения, для `Controller::with_times`.
    pub fn times(&self) -> Arc<crate::devices::SyncTimes> {
        self.times.clone()
    }

    /// Отправлять ли карточки сейчас.
    fn cards_on(&self) -> bool {
        self.cards_off_until.is_none_or(|t| Instant::now() >= t)
    }

    /// Спрашивать ли настройки группы сейчас.
    fn config_on(&self) -> bool {
        self.blobs.is_some() && self.config_off_until.is_none_or(|t| Instant::now() >= t)
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
        (self.notify)();
    }

    /// Работает, пока не закроется `local`. Переподключается сама.
    ///
    /// Загрузчик файлов работает внутри этой же задачи: если задачу движка
    /// снять (`abort`), загрузчик снимается вместе с ней, и следующий движок
    /// не столкнётся со старым на одной очереди загрузок.
    pub async fn run(self, local: mpsc::Receiver<Outgoing>) -> Result<()> {
        let server = &self.state.invite.server;
        let url: RelayUrl = server
            .relay_url
            .parse()
            .with_context(|| trf("кривой адрес relay {url}", &[("url", &server.relay_url)]))?;
        // Один эндпоинт и для сервера, и для прямых соединений устройств
        // группы: входящие принимаются только с ALPN `clipwire-p2p/1`.
        let ep = Endpoint::builder(presets::Minimal)
            .secret_key(SecretKey::from_bytes(&self.state.device_key))
            .relay_mode(RelayMode::Custom(
                RelayMap::from_iter([url.clone()]).with_auth_token(server.relay_token.clone()),
            ))
            .alpns(vec![P2P_ALPN.to_vec()])
            .bind()
            .await
            .context(tr("не поднялся iroh-эндпоинт"))?;
        let uploads = self.blobs.clone();
        let uploader = async move {
            if let Some(b) = uploads {
                b.run_uploads().await;
            }
            // Загрузчик сам не заканчивается; если всё же закончился, движок
            // продолжает работать без него.
            std::future::pending::<()>().await
        };
        // Прямые соединения: отдача своих файлов и скачивание чужих.
        let _endpoint = self
            .blobs
            .as_ref()
            .map(|b| b.attach_endpoint(ep.clone(), url.clone()));
        let p2p = {
            let (ep, blobs) = (ep.clone(), self.blobs.clone());
            async move {
                if let Some(b) = blobs {
                    crate::p2p::serve(ep, b).await;
                }
                // Приём кончается вместе с эндпоинтом; закрывает его сессия.
                std::future::pending::<()>().await
            }
        };
        tokio::select! {
            r = self.run_sessions(ep, url, local) => r,
            () = uploader => Ok(()),
            () = p2p => Ok(()),
        }
    }

    async fn run_sessions(
        mut self,
        ep: Endpoint,
        url: RelayUrl,
        mut local: mpsc::Receiver<Outgoing>,
    ) -> Result<()> {
        let server = &self.state.invite.server;
        let addr = EndpointAddr::new(PublicKey::from_bytes(&server.server_id)?).with_relay_url(url);

        let mut control = self.control.take();
        let mut backoff = Duration::from_secs(1);
        let mut shown = ConnShown::default();
        loop {
            if shown.before_attempt() {
                self.emit(Event::Status(Status::Connecting));
            }
            let res = self
                .session(&ep, addr.clone(), &mut local, &mut control)
                .await;
            // Ответов на запросы списка из оборвавшейся сессии уже не будет.
            for w in self.devices_waiters.drain(..).flatten() {
                let _ = w.send(Err(tr("Связь с сервером оборвалась").into()));
            }
            for w in self.stats_waiters.drain(..) {
                let _ = w.send(Err(tr("Связь с сервером оборвалась").into()));
            }
            for w in self.pin_stats_waiters.drain(..) {
                let _ = w.send(Err(tr("Связь с сервером оборвалась").into()));
            }
            for w in self.admin_waiters.drain(..).filter_map(|w| w.reply) {
                let _ = w.send(Err(tr("Связь с сервером оборвалась").into()));
            }
            self.admin_reauth = false;
            match res {
                // Сессия кончается без ошибки, только когда закрыт канал локальных изменений.
                Ok(()) => {
                    ep.close().await;
                    return Ok(());
                }
                Err(_) if self.terminal => {
                    self.idle(&mut local, &mut control).await;
                    ep.close().await;
                    return Ok(());
                }
                Err(e) => {
                    // shortcut: старый сервер узнаётся по обрыву вскоре после
                    // карточки; обрыв сети в эти секунды тоже выключит карточки
                    // до перезапуска движка. Переделать, если в `Joined`
                    // появится версия протокола.
                    if self
                        .card_check
                        .take()
                        .is_some_and(|t| t.elapsed() < CARD_CHECK)
                    {
                        tracing::info!("сервер, похоже, не знает карточек устройств");
                        self.cards_off_until = Some(Instant::now() + CARD_RETRY);
                    }
                    // shortcut: то же для настроек группы — старый сервер
                    // узнаётся по обрыву вскоре после `GetGroupConfig`.
                    if self
                        .config_check
                        .take()
                        .is_some_and(|t| t.elapsed() < CARD_CHECK)
                    {
                        tracing::info!("сервер, похоже, не знает настроек группы");
                        self.config_off_until = Some(Instant::now() + CARD_RETRY);
                    }
                    tracing::warn!("нет связи с сервером: {e:#}");
                    self.emit(Event::Status(Status::Offline(format!("{e:#}"))));
                    shown.after_error(self.went_online);
                }
            }
            if std::mem::take(&mut self.went_online) {
                backoff = Duration::from_secs(1);
            }
            // Ждём перед переподключением, но копирования за это время не теряем:
            // последнее отправится сразу после входа.
            let sleep = tokio::time::sleep(backoff);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    _ = &mut sleep => break,
                    c = local.recv() => match c {
                        Some(c) => self.replace_pending(c),
                        None => { ep.close().await; return Ok(()); }
                    },
                    ctl = next_control(&mut control) => match ctl {
                        Control::Delete(note) => self.queue_delete(note),
                        ctl => refuse_control(ctl, crate::devices::offline()),
                    },
                }
            }
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }

    /// Ключ группы сменён: ждать, пока движок снимут (закроют `local`).
    /// Копирования за это время в группу не уходят: старой группы больше
    /// нет, а на новый ключ от другого устройства человек ещё не согласился.
    async fn idle(
        &mut self,
        local: &mut mpsc::Receiver<Outgoing>,
        control: &mut Option<mpsc::Receiver<Control>>,
    ) {
        loop {
            tokio::select! {
                c = local.recv() => if c.is_none() { return },
                ctl = next_control(control) => refuse_control(
                    ctl,
                    tr("Ключ группы сменён, устройство переподключается"),
                ),
            }
        }
    }

    /// Сервер сообщил, что ключ группы сменён (`Rekeyed` с пакетом или
    /// `Excluded`). Возвращает ошибку, которой заканчивается сессия.
    ///
    /// Пакет, который не открылся, и пакет от устройства, которого этот
    /// клиент не видел с проверенной карточкой, равны исключению: нового
    /// ключа нет или ему нельзя верить. Так сервер может остановить
    /// синхронизацию устройства, но это не больше, чем отказ в обслуживании,
    /// и ключ с историей при этом не стираются (`devices::mark_excluded`).
    ///
    /// Сам движок переходит только на ключ, который выпустило это же
    /// устройство. Пакет от другого устройства — вопрос человеку
    /// ([`Event::RekeyOffered`]), придёт ли он при входе или посреди живого
    /// соединения: и то и другое присылает сервер, и момент выбирает он.
    fn rotated(&mut self, envelope: Option<Vec<u8>>) -> anyhow::Error {
        let old = self.state.invite.group_key.group_id();
        self.terminal = true;
        let old_key = self.state.invite.group_key.clone();
        let pending = self.pending_rekey.take();
        let notice = envelope
            .and_then(|e| match open_rekey(&self.state.device_key, &old_key, &e) {
                Ok(k) => Some(k),
                Err(err) => {
                    tracing::warn!("пакет нового ключа не открылся: {err}");
                    None
                }
            })
            .and_then(|k| self.check_initiator(old, k, pending));
        match notice {
            Some(n) if n.by_me => {
                tracing::info!("ключ группы сменён этим устройством, перехожу на новый");
                self.emit(Event::Rekeyed(n));
                anyhow!(tr("ключ группы сменён"))
            }
            Some(n) => {
                tracing::info!(
                    initiator = %crate::devices::fingerprint(n.initiator),
                    "ключ группы сменило другое устройство, жду подтверждения"
                );
                self.emit(Event::RekeyOffered(n));
                anyhow!(tr("ключ группы сменён, нужно подтверждение"))
            }
            None => {
                tracing::info!("устройство исключили из группы");
                self.emit(Event::Excluded { old });
                anyhow!(tr("устройство исключили из группы"))
            }
        }
    }

    /// Группу удалил администратор сервера: дальше не подключаться. Ошибка —
    /// та, которой заканчивается сессия. Как и с `Excluded`, ключ и история
    /// не стираются: решение за человеком (`devices::mark_group_deleted`).
    fn group_deleted(&mut self) -> anyhow::Error {
        let old = self.state.invite.group_key.group_id();
        self.terminal = true;
        tracing::info!("группу удалил администратор сервера");
        self.emit(Event::GroupDeleted { old });
        anyhow!(tr("группу удалил администратор сервера"))
    }

    /// Кто выпустил пакет: это устройство (ответ на свой `Rekey` потерялся,
    /// `by_me`) или устройство группы, карточку которого этот клиент
    /// проверял. `None` — инициатор неизвестен. Известная карточка ещё не
    /// повод перейти на ключ: она есть и у исключённого устройства
    /// ([`Engine::rotated`]).
    fn check_initiator(
        &self,
        old: GroupId,
        k: Rekey,
        pending: Option<PendingRekey>,
    ) -> Option<RekeyNotice> {
        if k.initiator == self.device {
            let (skipped, recipients) = pending
                .filter(|p| p.key == k.key)
                .map(|p| (p.skipped, p.recipients))
                .unwrap_or_default();
            return Some(RekeyNotice {
                old,
                key: k.key,
                initiator: self.device,
                initiator_name: self.device_name.clone(),
                initiator_os: crate::devices::os_name().to_string(),
                by_me: true,
                skipped,
                recipients,
            });
        }
        // shortcut: устройство, вошедшее в группу позже последнего списка
        // (он обновляется при входе, раз в DEVICES_REFRESH и при элементе с
        // незнакомого устройства) и сразу сменившее ключ, здесь неизвестно:
        // такая смена считается исключением. Переделать, если сервер начнёт
        // сам рассылать карточки новых устройств.
        let Some(card) = self.known.get(&k.initiator) else {
            tracing::warn!(
                initiator = %crate::devices::fingerprint(k.initiator),
                "ключ сменило устройство без проверенной карточки, считаю исключением"
            );
            return None;
        };
        Some(RekeyNotice {
            old,
            key: k.key,
            initiator: k.initiator,
            initiator_name: card.name.clone(),
            initiator_os: card.os.clone(),
            by_me: false,
            skipped: Vec::new(),
            recipients: Vec::new(),
        })
    }

    /// Запомнить проверенные карточки из ответа `Devices`.
    fn learn(&mut self, list: &[DeviceEntry]) {
        let key = self.state.invite.group_key.clone();
        let mut changed = false;
        for v in crate::devices::open_entries(&key, list.to_vec()) {
            if let Some(card) = v.card
                && self.known.get(&card.device) != Some(&card)
            {
                self.known.insert(card.device, card);
                changed = true;
            }
        }
        if changed {
            self.emit(Event::KnownDevices(self.known.values().cloned().collect()));
        }
    }

    /// Запросить список устройств (ответ уйдёт в [`Engine::learn`]).
    async fn request_list(&mut self, send: &mut iroh::endpoint::SendStream) -> Result<()> {
        write_msg(send, &ClientMsg::ListDevices).await?;
        self.devices_waiters.push_back(None);
        self.listed_at = Some(Instant::now());
        Ok(())
    }

    async fn session(
        &mut self,
        ep: &Endpoint,
        addr: EndpointAddr,
        local: &mut mpsc::Receiver<Outgoing>,
        control: &mut Option<mpsc::Receiver<Control>>,
    ) -> Result<()> {
        let server_addr = addr.clone();
        let conn = connect(ep, addr.clone()).await?;
        let key = self.state.invite.group_key.clone();
        let admin = self.admin_key.clone();
        let first = join(&conn, &key, Some(&self.token()), admin.as_ref()).await;
        // Ключ администратора сменили (на другом устройстве или в разделе
        // «Сервер»): с ним вход не пройдёт никогда. Забыть ключ и войти с
        // токеном relay, как устройство без ключа. Падать на голый `Join`
        // нельзя: после смены токена relay сервер его не принимает.
        let (conn, first) = match first {
            Err(JoinFail::BadAdminKey) => {
                tracing::warn!("сервер не принял ключ администратора, вхожу без него");
                self.forget_admin_key();
                let conn = connect(ep, addr.clone()).await?;
                let again = join(&conn, &key, Some(&self.token()), None).await;
                (conn, again)
            }
            other => (conn, other),
        };
        let (conn, mut send, mut recv) = match first {
            Ok((send, recv)) => (conn, send, recv),
            Err(JoinFail::Other(e)) => return Err(e),
            Err(JoinFail::Rotated(env)) => return Err(self.rotated(env)),
            Err(JoinFail::Deleted) => return Err(self.group_deleted()),
            Err(JoinFail::BadAdminKey) => bail!(tr("сервер не принял ключ администратора")),
            Err(first) => {
                // Старый сервер не знает `JoinWithToken`: кадр не разбирается,
                // и сервер просто рвёт соединение. Повторяем один раз обычным
                // `Join` по новому соединению.
                tracing::info!("вход с токеном не прошёл ({first}), пробую обычный вход");
                let conn = connect(ep, addr).await?;
                match join(&conn, &key, None, None).await {
                    Ok((send, recv)) => (conn, send, recv),
                    Err(JoinFail::Rotated(env)) => return Err(self.rotated(env)),
                    Err(JoinFail::Deleted) => return Err(self.group_deleted()),
                    // Если на первый вход сервер отказал внятно, его причина
                    // понятнее второй.
                    Err(second) => match first {
                        JoinFail::Refused(e) => bail!(trf("сервер отказал: {e}", &[("e", &e)])),
                        _ => bail!("{second}"),
                    },
                }
            }
        };
        let alpn = conn.alpn();
        self.stats_supported = knows_stats(alpn);
        self.deletes_supported = knows_deletes(alpn);
        self.server_protocol = alpn_version(alpn);
        self.server_version = None;
        if server_too_old(self.server_protocol) {
            self.emit(Event::ServerOutdated(None));
            bail!(tr(
                "Сервер Clipwire устарел и не поддерживает эту версию: обновите образ сервера"
            ));
        }
        // Версию сообщает только сервер по `clipwire/7`; старее — сразу ясно,
        // что он отстал. Новее — сообщим вместе с версией (`ServerInfo`).
        if !knows_server_info(alpn) && server_outdated(self.server_protocol) {
            self.emit(Event::ServerOutdated(None));
        }
        // Вошли в старую группу как обычно: `Rekey`, на который не пришёл
        // ответ, до сервера не дошёл, ключ не сменился.
        if self.pending_rekey.take().is_some() {
            tracing::warn!("смена ключа не дошла до сервера");
            self.emit(Event::RekeyLost(
                tr("Ключ не сменился: сервер не получил запрос. Попробуйте ещё раз").into(),
            ));
        }
        // История идёт по элементу; таймаут на каждый, а не на всю: с
        // картинками она может качаться дольше CONNECT_TIMEOUT. Применяется
        // пачками по мере прихода ([`HISTORY_BATCH_BYTES`]).
        let mut batcher = HistoryBatcher::default();
        let mut join_history = JoinHistory::new(self.cursor);
        let mut flushed = None;
        loop {
            match tokio::time::timeout(CONNECT_TIMEOUT, recv.next())
                .await
                .context(tr("сервер не дослал историю"))??
            {
                Some(ServerMsg::History { item, backfill }) => {
                    if let Some(part) = batcher.push(item, backfill) {
                        self.history_part_paced(&mut join_history, part, &mut flushed)
                            .await;
                    }
                }
                Some(ServerMsg::HistoryEnd) => break,
                Some(ServerMsg::Error(e)) => bail!(trf("сервер: {e}", &[("e", &e)])),
                Some(other) => bail!("неожиданное сообщение в истории: {other:?}"),
                None => bail!(tr("сервер закрыл соединение")),
            }
        }
        // Остаток без `Flush`: дальше история не идёт, ждать нечего.
        if let Some(rx) = flushed.take() {
            let _ = rx.await;
        }
        self.history_part(&mut join_history, batcher.take());
        self.history_done(join_history);
        self.config_supported = false;
        self.want_config = false;
        self.config_push = None;
        // Карточка устройства для списка устройств и смены ключа. Следом
        // запрос списка: ответ на него значит, что сервер карточки знает.
        if self.cards_on() {
            let card = crate::devices::sealed_card(
                &key,
                &self.state.device_key,
                &self.device_name,
                now_ms(),
            )?;
            write_msg(&mut send, &ClientMsg::PublishCard(card)).await?;
            self.request_list(&mut send).await?;
            self.card_check = Some(Instant::now());
        }
        let mut refresh = tokio::time::interval_at(
            tokio::time::Instant::now() + DEVICES_REFRESH,
            DEVICES_REFRESH,
        );
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Файлы ходят по своим потокам этого же соединения, пока сессия жива.
        let _files = self.blobs.as_ref().map(|b| b.attach(conn.clone()));
        self.went_online = true;
        self.emit(Event::Status(Status::Online));
        tracing::info!("на связи с сервером");

        self.drop_withdrawn();
        if let Some(c) = self.pending.take() {
            self.push(&conn, &mut send, c).await?;
        }
        self.send_backfill(&key, &mut send, &mut recv).await?;
        self.send_deletes(&key, &mut send).await?;
        // Закрепы: страницы с курсора, потом свои правки из очереди.
        self.pins_start(knows_pins(alpn));
        self.pin_send(&conn, &key, &mut send).await?;
        let storage = self.blobs.as_ref().map(|b| b.storage().clone());
        let pins = self.pins.clone();
        self.notes_start(knows_notes(alpn), knows_note_files(alpn));
        self.note_send(&key, &mut send, false).await?;
        let notes = self.notes.clone();
        // Файлы заметок возит своя задача, она живёт не дольше сессии.
        let mut carrier = tokio::task::JoinSet::new();
        if knows_note_files(alpn)
            && let (Some(n), Some(b)) = (&notes, &self.blobs)
        {
            let (events, notify) = (self.events.clone(), self.notify.clone());
            let changed = move || {
                let _ = events.send(Event::NotesChanged);
                notify();
            };
            carrier.spawn(crate::note_files::run(
                n.clone(),
                b.clone(),
                Arc::new(changed),
            ));
        }

        loop {
            let repair_at = self.ps.next_repair();
            let notes_at = self.ns.due;
            tokio::select! {
                // Прошла пауза после правки заметки.
                _ = async {
                    match notes_at {
                        Some(t) => tokio::time::sleep_until(t.into()).await,
                        None => std::future::pending().await,
                    }
                }, if self.ns.ready && notes_at.is_some() => {
                    self.note_send(&key, &mut send, false).await?;
                }
                _ = async {
                    match &notes {
                        Some(n) => n.wake.notified().await,
                        None => std::future::pending().await,
                    }
                }, if self.ns.ready => self.note_edited(),
                // Подошёл срок починки закрепа (`pin_engine::pin_repairs`).
                _ = async {
                    match repair_at {
                        Some(t) => tokio::time::sleep_until(t.into()).await,
                        None => std::future::pending().await,
                    }
                }, if self.ps.ready && repair_at.is_some() => {
                    self.pin_send(&conn, &key, &mut send).await?;
                }
                // В очереди закрепов новая правка (здесь или из импорта).
                _ = async {
                    match &pins {
                        Some(p) => p.wake.notified().await,
                        None => std::future::pending().await,
                    }
                }, if self.ps.ready => {
                    self.ps.dirty = true;
                    self.pin_send(&conn, &key, &mut send).await?;
                }
                // В элементе соседа настройки хранилища новее своих:
                // спросить их у сервера заново.
                _ = async {
                    match &storage {
                        Some(s) => s.refresh_wanted().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if self.config_supported && self.config_on() {
                        write_msg(&mut send, &ClientMsg::GetGroupConfig).await?;
                    }
                }
                c = local.recv() => match c {
                    Some(c) => self.push(&conn, &mut send, c).await?,
                    None => {
                        // Правки заметок, которые ждали паузы.
                        self.note_send(&key, &mut send, true).await?;
                        // Закрываем поток и ждём, пока сервер его дочитает: при
                        // немедленном close QUIC выбросит ещё не доставленное.
                        // Подтверждения QUIC мало: сервер мог получить данные, но
                        // ещё не обработать (перед `Push` стоят карточка и запрос
                        // списка), а закрытие соединения выбросит непрочитанное.
                        // Сервер закрывает свой поток, только дочитав наш до конца.
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), async {
                            while let Ok(Some(_)) = recv.next::<ServerMsg>().await {}
                        })
                        .await;
                        conn.close(0u32.into(), b"bye");
                        return Ok(());
                    }
                },
                msg = recv.next::<ServerMsg>() => match msg? {
                    Some(m) => {
                        self.handle_msg(&key, m)?;
                        self.pin_send(&conn, &key, &mut send).await?;
                        self.note_send(&key, &mut send, false).await?;
                        // Настройки группы спрашиваем, когда сервер ответил
                        // на проверку карточек: сервер без карточек их тем
                        // более не знает, а обрыв от незнакомого сообщения
                        // не спутается с проверкой карточек.
                        if std::mem::take(&mut self.want_config) && self.config_on() {
                            write_msg(&mut send, &ClientMsg::GetGroupConfig).await?;
                            self.config_check = Some(Instant::now());
                        }
                        if std::mem::take(&mut self.admin_reauth)
                            && let Some(k) = self.admin_key.clone()
                        {
                            write_msg(&mut send, &ClientMsg::AdminAuth { key: k.clone() }).await?;
                            self.admin_waiters.push_back(crate::admin::AdminWaiter {
                                reply: None,
                                auth: Some(k),
                            });
                        }
                        if let Some(sealed) = self.config_push.take() {
                            tracing::info!("свои настройки группы новее серверных, отправляю");
                            write_msg(&mut send, &ClientMsg::SetGroupConfig(sealed)).await?;
                        }
                        let due = self
                            .listed_at
                            .is_none_or(|t| t.elapsed() >= DEVICES_REFRESH_MIN);
                        if std::mem::take(&mut self.want_list) && due && self.cards_on() {
                            self.request_list(&mut send).await?;
                        }
                    }
                    None => bail!(tr("сервер закрыл соединение")),
                },
                _ = refresh.tick(), if self.cards_on() => {
                    self.request_list(&mut send).await?;
                }
                ctl = next_control(control) => match ctl {
                    Control::ListDevices(reply) => {
                        write_msg(&mut send, &ClientMsg::ListDevices).await?;
                        self.devices_waiters.push_back(Some(reply));
                    }
                    Control::Link(reply) => {
                        let mut info = link_info(&conn);
                        info.server_protocol = self.server_protocol;
                        info.server_version = self.server_version.clone();
                        let _ = reply.send(Ok(info));
                    }
                    Control::Delete(note) => {
                        self.queue_delete(note);
                        self.send_deletes(&key, &mut send).await?;
                    }
                    Control::Stats(reply) => {
                        if self.stats_supported {
                            write_msg(&mut send, &ClientMsg::GetStats).await?;
                            self.stats_waiters.push_back(reply);
                        } else {
                            let _ = reply.send(Err(crate::devices::old_server_stats().into()));
                        }
                    }
                    Control::PinStats(reply) => {
                        if knows_pins(conn.alpn()) {
                            write_msg(&mut send, &ClientMsg::GetPinStats).await?;
                            self.pin_stats_waiters.push_back(reply);
                        } else {
                            let _ = reply.send(Err(crate::devices::old_server_stats().into()));
                        }
                    }
                    Control::Admin { req, reply } => {
                        if alpn_version(conn.alpn()) >= req.min_protocol() {
                            write_msg(&mut send, &req.msg()).await?;
                            self.admin_waiters.push_back(crate::admin::AdminWaiter {
                                reply: Some(reply),
                                auth: req.auth_key(),
                            });
                        } else {
                            crate::admin::refuse_old(reply, &req);
                        }
                    }
                    Control::SetGroupConfig { sealed, config, reply } => {
                        if !self.config_supported {
                            let _ = reply.send(Err(
                                tr("Сервер не поддерживает настройки группы: обновите сервер Clipwire").into(),
                            ));
                        } else if let Err(e) =
                            write_msg(&mut send, &ClientMsg::SetGroupConfig(sealed)).await
                        {
                            let _ = reply.send(Err(trf("Настройки не сохранились: {e}", &[("e", &e)])));
                            return Err(e.into());
                        } else {
                            if let Some(b) = &self.blobs {
                                b.storage().apply(config);
                            }
                            let _ = reply.send(Ok(()));
                        }
                    }
                    Control::Rekey { remove, confirmed, reply } => {
                        match self
                            .rekey(ep, server_addr.clone(), &mut send, &mut recv, &remove, &confirmed)
                            .await
                        {
                            Ok(Ok(done)) => {
                                let _ = reply.send(Ok(done));
                                self.terminal = true;
                                // Старая группа уже закрыла поток. Новый движок
                                // запустит тот, кто сохранит новый ключ.
                                conn.close(0u32.into(), b"rekeyed");
                                bail!(tr("ключ группы сменён на этом устройстве"));
                            }
                            Ok(Err(refused)) => {
                                let _ = reply.send(Err(refused));
                            }
                            Err(e) => {
                                // `Rekey` ушёл, а ответа нет: чем кончилось,
                                // станет ясно при повторном входе в старую
                                // группу (свой `Rekeyed` или обычный вход).
                                let msg = if self.pending_rekey.is_some() {
                                    tr("Ответ сервера не пришёл, проверяю…").to_string()
                                } else {
                                    trf("Ключ не сменился: {e}", &[("e", &format!("{e:#}"))])
                                };
                                let _ = reply.send(Err(msg));
                                return Err(e);
                            }
                        }
                    }
                },
            }
        }
    }

    /// Сообщение сервера посреди сессии. Ошибка заканчивает сессию.
    fn handle_msg(&mut self, key: &GroupKey, msg: ServerMsg) -> Result<()> {
        // Закрепы разбираются асинхронно, в `pin_send` (там же, где их
        // ответы уходят серверу).
        if pin_engine::is_pin_msg(&msg) {
            self.ps.inbox.push_back(msg);
            return Ok(());
        }
        if note_engine::is_note_msg(&msg) {
            self.note_inbox(msg);
            return Ok(());
        }
        if crate::admin::is_admin_reply(&msg) {
            self.answer_admin(msg);
            return Ok(());
        }
        match msg {
            ServerMsg::Deliver(sealed) => {
                if sealed.origin != self.device && !self.known.contains_key(&sealed.origin) {
                    self.want_list = true;
                }
                self.deliver(&sealed)
            }
            ServerMsg::Backfill(sealed) => {
                if sealed.origin != self.device {
                    match key.open(&sealed) {
                        Ok(item) => self.emit(Event::History(vec![item])),
                        Err(e) => tracing::warn!("элемент не расшифровался, пропускаю: {e}"),
                    }
                }
            }
            ServerMsg::Devices(list) => self.answer_devices(list),
            ServerMsg::Rekeyed { envelope } => return Err(self.rotated(Some(envelope))),
            ServerMsg::Excluded => return Err(self.rotated(None)),
            ServerMsg::GroupDeleted => return Err(self.group_deleted()),
            ServerMsg::Error(e) => bail!(trf("сервер: {e}", &[("e", &e)])),
            ServerMsg::GroupConfig(sealed) => self.group_config(key, sealed),
            ServerMsg::Deleted(sealed) => match key.open_delete(&sealed) {
                // До первых страниц закрепов записки ждут: удаление
                // закреплённого везде приходит снятием закрепа и запиской,
                // и снятие должно успеть раньше (закреплённое записка не
                // удаляет). Так же ждут, пока в очереди лежат неразобранные
                // закрепы: снятие могло прийти раньше записки.
                Ok(note) if self.pins_on() && (!self.ps.ready || !self.ps.inbox.is_empty()) => {
                    self.ps.deferred.push(note)
                }
                Ok(note) => self.emit(Event::Deleted(note)),
                Err(e) => tracing::warn!("записка об удалении не открылась: {e}"),
            },
            ServerMsg::Pins { .. }
            | ServerMsg::Pinned(_)
            | ServerMsg::PinAccepted { .. }
            | ServerMsg::PinRejected { .. }
            | ServerMsg::PinContentIs { .. }
            // Ушли в очередь выше (`is_pin_msg`).
            | ServerMsg::PinFailed { .. } => {}
            ServerMsg::PinStats(stats) => match self.pin_stats_waiters.pop_front() {
                Some(reply) => {
                    let _ = reply.send(Ok(stats));
                }
                None => tracing::debug!("лишний ответ PinStats"),
            },
            ServerMsg::DevicesChanged => self.emit(Event::DevicesChanged),
            ServerMsg::ServerInfo { version } => {
                if server_outdated(self.server_protocol) {
                    self.emit(Event::ServerOutdated(Some(version.clone())));
                }
                self.server_version = Some(version);
            }
            ServerMsg::Stats(stats) => match self.stats_waiters.pop_front() {
                Some(reply) => {
                    let _ = reply.send(Ok(stats));
                }
                None => tracing::debug!("лишний ответ Stats"),
            },
            other => tracing::debug!("пропускаю {other:?}"),
        }
        Ok(())
    }

    /// Настройки группы с сервера: ответ на `GetGroupConfig` или изменение с
    /// другого устройства. Применяются, если новее своих.
    fn group_config(&mut self, key: &GroupKey, sealed: Option<Vec<u8>>) {
        let Some(b) = &self.blobs else { return };
        let storage = b.storage().clone();
        let first = !std::mem::replace(&mut self.config_supported, true);
        self.config_check = None;
        let server_version = sealed
            .as_ref()
            .and_then(|s| key.open_config(s).ok())
            .map_or(0, |c| c.version);
        if let Some(s) = &sealed {
            storage.apply_sealed(s);
        }
        // Первый ответ сессии: если у сервера настройки старее своих, вернуть
        // ему свои (например, база сервера пропала).
        if first && storage.version() > server_version {
            self.config_push = storage.seal_current(key);
        }
    }

    /// Ответ на запрос администратора — первому, кто его ждёт. Вход с ключом
    /// (`AdminOk`) и смена ключа (`AdminKeyRotated`) меняют ключ, с которым
    /// движок входит дальше.
    fn answer_admin(&mut self, msg: ServerMsg) {
        let Some(w) = self.admin_waiters.pop_front() else {
            tracing::debug!("лишний ответ администратору: {msg:?}");
            return;
        };
        match &msg {
            ServerMsg::AdminOk => {
                if let Some(k) = w.auth {
                    self.admin_key = Some(k);
                }
            }
            ServerMsg::AdminKeyRotated { server_code } => {
                match clipwire_core::AdminServerInfo::decode(server_code.as_str()) {
                    Ok(info) => {
                        // Права этого соединения пропали вместе со старым
                        // ключом: войти с новым.
                        self.admin_key = Some(info.admin_key);
                        self.admin_reauth = true;
                    }
                    Err(e) => tracing::warn!("сервер прислал неразборчивый код: {e}"),
                }
            }
            ServerMsg::AdminFailed(f) if w.reply.is_none() => {
                tracing::warn!("повторный вход администратора не прошёл: {f}");
                if *f == clipwire_core::admin::AdminFail::BadKey {
                    self.forget_admin_key();
                }
            }
            // Вошли с ключом, а прав уже нет: ключ, скорее всего, сменили с
            // другого устройства. Проверить своим `AdminAuth`: не подойдёт —
            // ключ забывается (ветка выше).
            ServerMsg::AdminFailed(clipwire_core::admin::AdminFail::NotAuthorized)
                if w.auth.is_none() && self.admin_key.is_some() =>
            {
                self.admin_reauth = true;
            }
            _ => {}
        }
        if let Some(reply) = w.reply {
            let _ = reply.send(Ok(msg));
        }
    }

    /// Ключ администратора устарел: забыть его в движке и сообщить
    /// (`Event::AdminKeyStale`), чтобы его забыли и на диске.
    fn forget_admin_key(&mut self) {
        if self.admin_key.take().is_some() {
            self.emit(Event::AdminKeyStale);
        }
    }

    /// Ответ `Devices` — первому, кто его ждёт.
    fn answer_devices(&mut self, list: Vec<DeviceEntry>) {
        self.learn(&list);
        match self.devices_waiters.pop_front() {
            Some(Some(reply)) => {
                let _ = reply.send(Ok(list));
            }
            Some(None) => {
                self.card_check = None;
                self.want_config = true;
            }
            None => tracing::debug!("лишний ответ со списком устройств"),
        }
    }

    /// Читать поток до своего ответа `Devices`, обрабатывая остальное как
    /// обычно. Ответы на более ранние запросы уходят их владельцам.
    async fn await_devices(
        &mut self,
        key: &GroupKey,
        recv: &mut Frames,
        wait: Duration,
    ) -> Result<Vec<DeviceEntry>> {
        loop {
            let msg = tokio::time::timeout(wait, recv.next::<ServerMsg>())
                .await
                .context(tr("сервер не прислал список устройств"))??;
            match msg {
                Some(ServerMsg::Devices(list)) if self.devices_waiters.is_empty() => {
                    self.learn(&list);
                    return Ok(list);
                }
                Some(m) => self.handle_msg(key, m)?,
                None => bail!(tr("сервер закрыл соединение")),
            }
        }
    }

    /// Сменить ключ группы по алгоритму `docs/devices.md`. Внешняя ошибка —
    /// сессия сломана; внутренняя — отказ до того, как что-то изменилось
    /// (текст для человека).
    ///
    /// Свой пакет тоже кладётся: если ответ сервера потеряется, при
    /// следующем входе в старую группу устройство получит свой `Rekeyed`.
    ///
    /// `confirmed` — получатели, которых человек подтвердил. Список
    /// устройств запрашивается заново, но только чтобы взять свежие
    /// карточки и заметить чужих: устройство с карточкой вне `confirmed`
    /// отменяет смену до того, как собран хоть один пакет
    /// (`devices::plan_rekey`).
    async fn rekey(
        &mut self,
        ep: &Endpoint,
        addr: EndpointAddr,
        send: &mut iroh::endpoint::SendStream,
        recv: &mut Frames,
        remove: &[DeviceId],
        confirmed: &[DeviceId],
    ) -> Result<Result<Rekeyed, String>> {
        let old_key = self.state.invite.group_key.clone();
        let old = old_key.group_id();
        write_msg(send, &ClientMsg::ListDevices).await?;
        let entries = self.await_devices(&old_key, recv, CONNECT_TIMEOUT).await?;
        let views = crate::devices::open_entries(&old_key, entries);
        let plan = match crate::devices::plan_rekey(
            &views,
            self.device,
            rekey_public(&self.state.device_key),
            remove,
            confirmed,
        ) {
            Ok(p) => p,
            Err(e) => return Ok(Err(e.to_string())),
        };
        let new_key = GroupKey::generate()?;

        // Новая группа: вход отдельным соединением и своя карточка в ней.
        // Всегда с токеном relay, без ключа администратора, даже если он
        // есть: так сервер создаёт незавершённую группу смены ключа
        // (`Create::ForRekey`), и только такую он принимает новой группой в
        // `Rekey`. Устаревший ключ администратора здесь поэтому не мешает.
        let conn2 = connect(ep, addr).await?;
        let (mut send2, mut recv2) = join(&conn2, &new_key, Some(&self.token()), None)
            .await
            .map_err(|e| anyhow!(trf("не удалось создать новую группу: {e}", &[("e", &e)])))?;
        let card = crate::devices::sealed_card(
            &new_key,
            &self.state.device_key,
            &self.device_name,
            now_ms(),
        )?;
        write_msg(&mut send2, &ClientMsg::PublishCard(card)).await?;
        // Настройки группы — в новую группу заново зашифрованными, до рассылки
        // пакетов. Только если сервер их знает (иначе он оборвёт соединение).
        // Доступы к внешнему хранилищу остаются у всех, кто окажется вне
        // группы (исключаемое и устройства без карточки): настройки уходят с
        // пометкой, интерфейс попросит их сменить.
        let storage = self.blobs.as_ref().map(|b| b.storage().clone());
        if self.config_supported
            && let Some(sealed) = storage
                .as_ref()
                .and_then(|s| s.seal_for_rekey(&new_key, plan.leaves_out_any(remove)))
        {
            write_msg(&mut send2, &ClientMsg::SetGroupConfig(sealed)).await?;
        }
        // Закрепы — тоже до рассылки пакетов: сервер чистит закрепы старой
        // группы при смене ключа, и устройства с новым ключом подтянут их
        // уже из новой группы. Заметки каждое устройство зальёт туда само
        // (`crate::notes`).
        self.reseal_pins(&new_key, &mut send2).await?;
        // Ответ на список значит, что карточка (и настройки, и закрепы) уже
        // записаны.
        write_msg(&mut send2, &ClientMsg::ListDevices).await?;
        // Закрепы, которые новая группа не приняла (квота сервера).
        let mut pin_fails: Vec<clipwire_core::proto::PinFail> = Vec::new();
        loop {
            match tokio::time::timeout(CONNECT_TIMEOUT, recv2.next::<ServerMsg>())
                .await
                .context(tr("новая группа не ответила"))??
            {
                Some(ServerMsg::Devices(_)) => break,
                Some(ServerMsg::Error(e)) => bail!(trf("новая группа: {e}", &[("e", &e)])),
                Some(ServerMsg::PinFailed { reason, .. }) => pin_fails.push(reason),
                // Новые id в новой группе: отказ по rev значит, что запись
                // там уже есть (повтор), — не ошибка.
                Some(ServerMsg::PinRejected { .. }) => {}
                Some(_) => {}
                None => bail!(tr("сервер закрыл соединение с новой группой")),
            }
        }
        if let Some(first) = pin_fails.first() {
            tracing::warn!(
                n = pin_fails.len(),
                "новая группа не приняла закрепы: {first}"
            );
            self.emit(Event::PinFailed(trf(
                "После смены ключа сервер не принял закрепов: {n}. {why}",
                &[
                    ("n", &pin_fails.len()),
                    ("why", &pin_engine::fail_text(first)),
                ],
            )));
        }

        let envelopes =
            crate::devices::seal_envelopes(&new_key, &old_key, &self.state.device_key, &plan)?;
        // С этого момента сервер мог сменить ключ, даже если ответ потеряется.
        let others: Vec<DeviceId> = plan
            .recipients
            .iter()
            .map(|(d, _)| *d)
            .filter(|d| *d != self.device)
            .collect();
        self.pending_rekey = Some(PendingRekey {
            key: new_key.clone(),
            skipped: plan.skipped.clone(),
            recipients: others.clone(),
        });
        write_msg(
            send,
            &ClientMsg::Rekey {
                new_group: new_key.group_id(),
                envelopes,
            },
        )
        .await?;
        // Успех — сервер закрывает поток без сообщений.
        let res = loop {
            let msg = tokio::time::timeout(CONNECT_TIMEOUT, recv.next::<ServerMsg>())
                .await
                .context(tr("сервер не ответил на смену ключа"))??;
            match msg {
                None => break Ok(()),
                Some(ServerMsg::Error(e)) => {
                    // Отказ: ничего не изменилось.
                    self.pending_rekey = None;
                    break Err(anyhow!(trf("сервер отказал: {e}", &[("e", &e)])));
                }
                Some(m) => {
                    if let Err(e) = self.handle_msg(&old_key, m) {
                        break Err(e);
                    }
                }
            }
        };
        let _ = send2.finish();
        conn2.close(0u32.into(), b"bye");
        res?;
        self.pending_rekey = None;
        // Объекты старой группы во внешнем хранилище — в фоне и без гарантии:
        // что останется, дочистит срок хранения.
        if let Some((_, store)) = storage.as_ref().and_then(|s| s.external()) {
            tokio::spawn(async move {
                let dir = clipwire_core::storage::group_dir(&old);
                let run = async {
                    store.delete_dir(&dir).await?;
                    store.delete_dir(&crate::storage::notes_name(&dir)).await
                };
                match tokio::time::timeout(crate::group_config::CLEANUP_TIMEOUT, run).await {
                    Ok(Ok(())) => {
                        tracing::info!("файлы старой группы удалены из внешнего хранилища")
                    }
                    Ok(Err(e)) => tracing::info!("файлы старой группы не удалились: {e}"),
                    Err(_) => tracing::info!("удаление файлов старой группы не уложилось в срок"),
                }
            });
        }
        tracing::info!(
            recipients = plan.recipients.len(),
            skipped = plan.skipped.len(),
            "ключ группы сменён"
        );
        Ok(Ok(Rekeyed {
            old,
            key: new_key,
            skipped: plan.skipped,
            recipients: others,
        }))
    }

    /// Вся история входа одной пачкой (для тестов): как `session`, только
    /// без ожидания сервиса.
    #[cfg(test)]
    fn apply_history(&mut self, history: Vec<(clipwire_core::SealedItem, bool)>) {
        let mut j = JoinHistory::new(self.cursor);
        self.history_part(&mut j, history);
        self.history_done(j);
    }

    /// Пачка истории при входе, когда за ней придут ещё: сначала дождаться,
    /// пока сервис запишет предыдущую, потом отдать эту и попросить
    /// [`Event::Flush`]. Так в памяти не больше двух пачек, даже если сервис
    /// пишет медленнее, чем приходит история.
    async fn history_part_paced(
        &mut self,
        j: &mut JoinHistory,
        part: Vec<(clipwire_core::SealedItem, bool)>,
        flushed: &mut Option<tokio::sync::oneshot::Receiver<()>>,
    ) {
        if let Some(rx) = flushed.take() {
            // Ошибка — получатель выбросил `Flush`, не ответив: ждать нечего.
            let _ = rx.await;
        }
        self.history_part(j, part);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.emit(Event::Flush(tx));
        *flushed = Some(rx);
    }

    /// Пачка истории группы при входе. Новое чужое — в историю, кроме
    /// кандидата в буфер ([`JoinHistory::held`]): самого свежего обычного
    /// элемента, которого ещё не видели, и только если курсор уже есть (при
    /// первом входе буфер не перезатираем). Сравнение идёт с курсором на
    /// момент входа, а не с текущим.
    fn history_part(&mut self, j: &mut JoinHistory, part: Vec<(clipwire_core::SealedItem, bool)>) {
        let key = self.state.invite.group_key.clone();
        let mut out: Vec<Item> = Vec::new();
        for (sealed, backfill) in &part {
            let unseen = j.cursor.is_none_or(|c| sealed.id > c);
            let wanted = wanted_from_history(sealed, *backfill, j.cursor, self.device);
            if !wanted && !unseen {
                continue;
            }
            // Не новее курсора, но в пределах запаса на часы: разбирается,
            // только если в этом запуске ещё не приходил.
            if !unseen && !*backfill && self.seen.contains(&sealed.id) {
                continue;
            }
            match key.open(sealed) {
                Ok(item) => {
                    self.note_places(&item);
                    // Id из будущего не в счёт: иначе он перекрыл бы
                    // настоящий самый свежий, а курсор по нему не встанет.
                    if unseen && !ahead_of_clock(item.id, j.now) {
                        j.newest = j.newest.max(Some(item.id));
                    }
                    if !wanted {
                        continue;
                    }
                    // История идёт от старых к новым: обычный элемент
                    // вытесняет прежнего кандидата в историю.
                    self.remember(sealed.id);
                    if !*backfill && unseen && j.cursor.is_some() {
                        out.extend(j.held.replace(item));
                    } else {
                        out.push(item);
                    }
                }
                Err(e) => tracing::warn!("элемент из истории не расшифровался: {e}"),
            }
        }
        if !out.is_empty() {
            self.emit(Event::History(out));
        }
    }

    /// История дошла до `HistoryEnd`: кандидат — в буфер (или в историю, если
    /// скопирован давно), курсор — на самый свежий новый id.
    /// Курсор двигается только по элементам, которые расшифровались: мусор с
    /// чужим id не должен его сдвинуть.
    fn history_done(&mut self, j: JoinHistory) {
        if let Some(item) = j.held {
            self.accept(item, FRESH_FROM_HISTORY);
        }
        if let Some(max) = j.newest {
            self.set_cursor(max);
        }
    }

    /// Элемент, который сервер разослал сейчас. С курсором не сравнивается:
    /// у источника с отстающими часами id меньше, а большой элемент приходит
    /// позже соседних, хотя скопирован раньше. Повторы ловят `clipped` и
    /// история (по id и отметкам об удалении).
    fn deliver(&mut self, sealed: &clipwire_core::SealedItem) {
        if sealed.origin == self.device {
            return;
        }
        match self.state.invite.group_key.open(sealed) {
            Ok(item) => {
                // Пришёл, пока шла история входа, и уже был в ней: буфер мог
                // получить элемент свежее.
                if self.seen.contains(&item.id) {
                    self.emit(Event::History(vec![item]));
                    return;
                }
                self.remember(item.id);
                self.times.mark_received();
                self.accept(item, FRESH_LIVE)
            }
            Err(e) => tracing::warn!("элемент не расшифровался, пропускаю: {e}"),
        }
    }

    /// Токен сервера для входа (тот же, что у relay).
    fn token(&self) -> String {
        self.state.invite.server.relay_token.clone()
    }

    /// Есть ли ещё локальная история для отправки (в очереди, в источнике
    /// или без подтверждения сервера).
    fn backfill_pending(&self) -> bool {
        !self.backfill.is_empty()
            || self.backfill_source.is_some()
            || !self.backfill_unconfirmed.is_empty()
    }

    /// Следующий элемент локальной истории: из очереди, а когда она пуста —
    /// следующая порция из источника.
    fn next_backfill(&mut self) -> Option<(Outgoing, u64)> {
        if self.backfill.is_empty()
            && let Some(src) = self.backfill_source.as_mut()
        {
            let part = src
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .next_batch(BACKFILL_BATCH);
            if part.is_empty() {
                self.backfill_source = None;
            }
            self.backfill.extend(part);
        }
        self.backfill.pop_front()
    }

    /// Отправить локальную историю в группу. Через каждые
    /// [`BACKFILL_CHECK_ITEMS`] элементов движок ждёт подтверждения сервера
    /// ([`Engine::backfill_check`]); после обрыва неподтверждённое уходит
    /// снова, подтверждённое — нет.
    async fn send_backfill(
        &mut self,
        key: &GroupKey,
        send: &mut iroh::endpoint::SendStream,
        recv: &mut Frames,
    ) -> Result<()> {
        if !self.backfill_pending() {
            return Ok(());
        }
        // Прошлая сессия оборвалась до подтверждения: это — в начало очереди.
        let mut again = std::mem::take(&mut self.backfill_unconfirmed);
        if !again.is_empty() {
            tracing::info!(n = again.len(), "повторяю неподтверждённую историю");
        }
        again.append(&mut self.backfill);
        self.backfill = again;
        tracing::info!(
            confirmed = self.backfill_confirmed,
            "отправляю локальную историю в группу"
        );
        // Сервер пересылает элементы устройствам на связи через короткую
        // очередь (64) и при переполнении теряет: большую историю (импорт)
        // отправляем пачками с паузой, чтобы получатели успевали.
        let (mut in_batch, mut batch_bytes) = (0usize, 0usize);
        let (mut check_items, mut check_bytes) = (0usize, 0usize);
        while let Some((out, ms)) = self.next_backfill() {
            if in_batch == BACKFILL_BATCH {
                tokio::time::sleep(backfill_pause(batch_bytes)).await;
                (in_batch, batch_bytes) = (0, 0);
            }
            let content = out.content.clone().fit(MAX_ITEM_BYTES);
            if content.len() <= MAX_ITEM_BYTES {
                let mut item = Item::backdated(self.device, content, ms)
                    .with_device_name(self.device_name.clone());
                item.ext = out.ext.clone();
                let sealed = self.state.invite.group_key.seal(&item)?;
                let len = sealed.ciphertext.len();
                // Элемент — в неподтверждённые до записи: если запись
                // оборвётся, он уйдёт снова в следующей сессии.
                self.backfill_unconfirmed.push_back((out, ms));
                write_msg(send, &ClientMsg::Backfill(sealed)).await?;
                (batch_bytes, check_bytes) = (batch_bytes + len, check_bytes + len);
            } else {
                // Не влезает и после урезания: не отправляется никогда, но в
                // счёт идёт, чтобы ход отправки сошёлся с числом записей.
                self.backfill_unconfirmed.push_back((out, ms));
            }
            (in_batch, check_items) = (in_batch + 1, check_items + 1);
            if backfill_check_due(check_items, check_bytes) {
                self.backfill_check(key, send, recv).await?;
                (check_items, check_bytes) = (0, 0);
            }
        }
        self.backfill_check(key, send, recv).await?;
        tracing::info!(n = self.backfill_confirmed, "локальная история отправлена");
        self.emit(Event::Backfill(BackfillProgress {
            confirmed: self.backfill_confirmed,
            done: true,
        }));
        Ok(())
    }

    /// Контрольный запрос: `ListDevices` и ожидание ответа. Сервер
    /// обрабатывает сообщения соединения по порядку, поэтому ответ значит,
    /// что отправленные до него элементы приняты. Заодно читается всё, что
    /// сервер прислал за время отправки.
    async fn backfill_check(
        &mut self,
        key: &GroupKey,
        send: &mut iroh::endpoint::SendStream,
        recv: &mut Frames,
    ) -> Result<()> {
        if self.backfill_unconfirmed.is_empty() {
            return Ok(());
        }
        write_msg(send, &ClientMsg::ListDevices).await?;
        self.await_devices(key, recv, BACKFILL_CHECK_TIMEOUT)
            .await?;
        self.backfill_confirmed += self.backfill_unconfirmed.len();
        self.backfill_unconfirmed.clear();
        tracing::debug!(confirmed = self.backfill_confirmed, "история подтверждена");
        self.emit(Event::Backfill(BackfillProgress {
            confirmed: self.backfill_confirmed,
            done: false,
        }));
        Ok(())
    }

    /// Версии настроек хранилища, по которым соседи положили файлы элемента:
    /// новее своих — свои устарели ([`GroupStorage::note_version`]).
    ///
    /// [`GroupStorage::note_version`]: crate::group_config::GroupStorage::note_version
    fn note_places(&self, item: &Item) {
        let Some(b) = &self.blobs else { return };
        if item.origin == self.device {
            return;
        }
        for (_, p) in crate::storage::external::places(&item.ext) {
            if let clipwire_core::storage::BlobPlace::External { config_version } = p {
                b.storage().note_version(config_version);
            }
        }
    }

    /// Чужой элемент для буфера. Скопированный раньше, чем `window` назад
    /// (запоздалая доставка или старый элемент, выданный за новый), идёт
    /// только в историю: время копирования лежит под шифрованием, сервер его
    /// не подделает. Элемент «только для истории» (`ext::HISTORY_ONLY`:
    /// сохранение ИИ-инструмента через MCP) в буфер не идёт никогда.
    fn accept(&mut self, item: Item, window: Duration) {
        self.note_places(&item);
        let id = item.id;
        if item.history_only() {
            tracing::info!("элемент сохранён без записи в буфер, кладу только в историю");
            self.emit(Event::History(vec![item]));
        } else if self.clipped.contains(&id) {
            tracing::info!("элемент уже был в буфере, повтор кладу только в историю");
            self.emit(Event::History(vec![item]));
        } else if is_fresh(&item, now_ms(), window) {
            if self.clipped.len() >= CLIPPED_KEEP {
                self.clipped.pop_front();
            }
            self.clipped.push_back(id);
            self.emit(Event::Incoming(item));
        } else {
            tracing::info!("элемент скопирован давно, кладу только в историю");
            self.emit(Event::History(vec![item]));
        }
        self.set_cursor(id);
    }

    fn remember(&mut self, id: ItemId) {
        if self.seen.contains(&id) {
            return;
        }
        if self.seen.len() >= SEEN_KEEP {
            self.seen.pop_front();
        }
        self.seen.push_back(id);
    }

    /// Сдвинуть курсор вперёд. Id «из будущего» (часы источника спешат или
    /// id подделан) курсор не двигает: иначе все новые элементы до той даты
    /// считались бы уже виденными.
    fn set_cursor(&mut self, id: ItemId) {
        if ahead_of_clock(id, now_ms()) {
            tracing::warn!("id элемента из будущего, курсор не двигаю");
            return;
        }
        if self.cursor.is_none_or(|c| id > c) {
            self.cursor = Some(id);
            self.emit(Event::Cursor(id));
        }
    }

    /// Запомнить удаление до отправки. Предел — чтобы долгий офлайн не копил
    /// записки бесконечно; старые теряются первыми.
    fn queue_delete(&mut self, note: DeleteNote) {
        if self.pending_deletes.len() >= crate::pending_deletes::MAX_PENDING {
            self.pending_deletes.remove(0);
        }
        self.pending_deletes.push(note);
        self.save_deletes();
    }

    /// Отправить накопленные удаления. Старый сервер их не знает: тогда они
    /// остаются только на этом устройстве.
    async fn send_deletes(
        &mut self,
        key: &GroupKey,
        send: &mut iroh::endpoint::SendStream,
    ) -> Result<()> {
        if self.pending_deletes.is_empty() {
            return Ok(());
        }
        if !self.deletes_supported {
            tracing::info!(
                n = self.pending_deletes.len(),
                "сервер не знает удаления на всех устройствах, удалено только здесь"
            );
            self.pending_deletes.clear();
            self.save_deletes();
            return Ok(());
        }
        // С диска записка снимается, только когда ушла в поток: оборвётся
        // связь посередине — неотправленные останутся до следующего входа.
        while let Some(note) = self.pending_deletes.first().cloned() {
            match key.seal_delete(&note) {
                Ok(sealed) => write_msg(send, &ClientMsg::Delete(sealed)).await?,
                Err(e) => tracing::warn!("записка об удалении не зашифровалась: {e}"),
            }
            self.pending_deletes.remove(0);
            self.save_deletes();
        }
        Ok(())
    }

    /// Новое копирование, пока нет связи, вытесняет неотправленное. Если
    /// отправка вытесненного уже начиналась, его резервы на сервере
    /// отменяются при следующем соединении. Архивы его папок из outbox
    /// удаляются: загружать их некому.
    fn replace_pending(&mut self, c: Outgoing) {
        self.discard_pending();
        self.pending = Some(c);
    }

    fn discard_pending(&mut self) {
        let reserved = std::mem::take(&mut self.pending_reserved);
        if let Some(old) = self.pending.take()
            && !old.reused
            && let (Some(b), Content::Files(files)) = (&self.blobs, &old.content)
        {
            if reserved {
                b.abort_later(files.iter().filter_map(|f| f.blob));
            }
            b.discard_outbox(files);
        }
        self.reserve_failures = 0;
    }

    /// Забыть ждущее копирование, если его отозвали ([`Withdrawn`]).
    ///
    /// [`Withdrawn`]: crate::service::Withdrawn
    fn drop_withdrawn(&mut self) {
        if self.pending.as_ref().is_some_and(|c| self.is_withdrawn(c)) {
            self.discard_pending();
        }
    }

    /// Хэш остаётся в списке: то же содержимое может ждать и в `pending`, и в
    /// канале. Убирает его новое обычное копирование (`Copier::send`).
    fn is_withdrawn(&self, c: &Outgoing) -> bool {
        let gone = self
            .withdrawn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&c.content.hash());
        if gone {
            tracing::info!("ждавшее связи скопировали снова без отправки, не отправляю");
        }
        gone
    }

    /// Вернуть неотправленный элемент в очередь движка: он уйдёт первым
    /// после переподключения (если его не вытеснит новое копирование).
    fn restore_pending(&mut self, c: Outgoing) {
        if self.pending.is_none() {
            self.pending = Some(c);
            self.pending_reserved = true;
        }
    }

    /// Отправить элемент. Если отправка сорвалась (резерв файлов не дошёл до
    /// сервера, запись в поток упала), элемент возвращается в `pending` вместе
    /// с уже назначенными `blob` и уходит после переподключения.
    async fn push(
        &mut self,
        conn: &Connection,
        send: &mut iroh::endpoint::SendStream,
        out: Outgoing,
    ) -> Result<()> {
        // Пока движок подключался, элемент ждал в канале, а не в `pending`.
        if self.is_withdrawn(&out) {
            if let (Some(b), Content::Files(files), false) = (&self.blobs, &out.content, out.reused)
            {
                b.discard_outbox(files);
            }
            return Ok(());
        }
        let Outgoing {
            content: c,
            ext,
            reused,
        } = out;
        let hash = c.hash();
        // Огромный HTML из Word не повод не отправить сам текст.
        let c = c.fit(MAX_ITEM_BYTES);
        if c.len() > MAX_ITEM_BYTES {
            tracing::info!(len = c.len(), "слишком большой элемент, не отправляю");
            if let (Some(b), Content::Files(files), false) = (&self.blobs, &c, reused) {
                b.discard_outbox(files);
            }
            // Не уйдёт никогда: пометку «не отправлено» снять, иначе
            // досылка повторялась бы при каждом запуске.
            self.emit(Event::Pushed(hash));
            return Ok(());
        }
        // Файлы сначала резервируются на сервере: получатель, вставивший
        // элемент сразу, будет ждать частей, а не получит «файла нет».
        // Отказанным файлам blob снимается, загрузок по ним не будет.
        let (c, jobs, places) = match (&self.blobs, c) {
            // Места файлов получатели уже знают по прежней записи.
            (Some(_), c @ Content::Files(_)) if reused => (c, Vec::new(), Vec::new()),
            (Some(b), c @ Content::Files(_)) => {
                let give_up = self.reserve_failures + 1 >= MAX_RESERVE_ATTEMPTS;
                match b.reserve_files(conn, c, give_up).await {
                    Ok(r) => r,
                    Err(f) => {
                        self.reserve_failures += 1;
                        let f = *f;
                        self.restore_pending(Outgoing {
                            content: f.content,
                            ext,
                            reused,
                        });
                        bail!(trf(
                            "файлы не зарезервировались: {error}",
                            &[("error", &f.error)]
                        ));
                    }
                }
            }
            (_, c) => (c, Vec::new(), Vec::new()),
        };
        let mut item = Item::new(self.device, c).with_device_name(self.device_name.clone());
        item.ext = ext;
        // Где лежат файлы: метка только если хоть один во внешнем хранилище.
        item.ext
            .retain(|e| e.tag != clipwire_core::item::ext::BLOB_PLACES);
        if !places.is_empty() {
            item.ext_set(clipwire_core::item::ext::BLOB_PLACES, &places);
        }
        let sealed = self.state.invite.group_key.seal(&item)?;
        if let Err(e) = write_msg(send, &ClientMsg::Push(sealed)).await {
            self.restore_pending(Outgoing {
                content: item.content,
                ext: item.ext,
                reused,
            });
            return Err(e.into());
        }
        self.reserve_failures = 0;
        self.pending_reserved = false;
        self.times.mark_sent();
        // Загрузки — только для элемента, который действительно ушёл.
        if let Some(b) = &self.blobs {
            b.enqueue(jobs);
        }
        // Свой элемент тоже двигает курсор: он новее всего, что было в истории.
        self.set_cursor(item.id);
        self.emit(Event::Pushed(hash));
        Ok(())
    }
}

/// Брать ли элемент истории группы при входе: чужой и ещё не виденный.
/// Обычные элементы старше курсора с запасом [`CLOCK_LAG`] уже были у нас. Чужую локальную историю
/// берём всегда: её id старые, курсор про неё ничего не говорит, а повтор
/// отсеет история по содержимому. Флаг `backfill` лежит вне шифрования, и
/// сервер может выдать за локальную историю любой старый элемент: то, что
/// здесь удалили, история не вернёт по отметкам об удалении
/// (`History::buried`), так же и для `ServerMsg::Backfill` посреди сессии.
fn wanted_from_history(
    s: &clipwire_core::SealedItem,
    backfill: bool,
    cursor: Option<ItemId>,
    me: DeviceId,
) -> bool {
    let lag = CLOCK_LAG.as_millis() as u64;
    let seen = !backfill
        && cursor.is_some_and(|c| {
            s.id == c
                || match (s.id.ms(), c.ms()) {
                    (Some(id), Some(c)) => id < c.saturating_sub(lag),
                    _ => s.id <= c,
                }
        });
    s.origin != me && !seen
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Id опережает часы больше чем на [`MAX_CURSOR_AHEAD`] (или времени в нём
/// нет вовсе).
fn ahead_of_clock(id: ItemId, now_ms: u64) -> bool {
    id.ms()
        .is_none_or(|ms| ms > now_ms.saturating_add(MAX_CURSOR_AHEAD.as_millis() as u64))
}

/// Скопирован не раньше `window` назад ([`FRESH_LIVE`] или
/// [`FRESH_FROM_HISTORY`]). Время из будущего свежим считается, только пока
/// опережает часы не больше чем на [`MAX_CURSOR_AHEAD`] (часы источника
/// спешат). Дальше — нет: такой элемент не двигает курсор, и сервер мог бы
/// присылать его снова и снова, каждый раз переписывая буфер.
fn is_fresh(item: &Item, now_ms: u64, window: Duration) -> bool {
    let ahead = now_ms.saturating_add(MAX_CURSOR_AHEAD.as_millis() as u64);
    item.created_at_ms <= ahead
        && item.created_at_ms.saturating_add(window.as_millis() as u64) >= now_ms
}

/// Подключиться к серверу. Пока идёт подключение, следим за relay: если он
/// отказал по токену, ждать таймаута бессмысленно, iroh будет повторять с тем
/// же токеном вечно.
pub(crate) async fn connect(ep: &Endpoint, addr: EndpointAddr) -> Result<Connection> {
    // Предлагаем все ALPN: сервер выберет новейший из известных ему
    // (0.1.1 — `clipwire/3`, 0.1.2 — `/4`, 0.1.3 — `/5`, 0.1.4 — `/6`,
    // 0.4.0 — `/7` и `/8`).
    let opts = iroh::endpoint::ConnectOptions::new()
        .with_additional_alpns(ALPNS[1..].iter().map(|a| a.to_vec()).collect());
    let attempt = async { anyhow::Ok(ep.connect_with_opts(addr, ALPNS[0], opts).await?.await?) };
    tokio::select! {
        r = tokio::time::timeout(CONNECT_TIMEOUT, attempt) => {
            match r {
                Ok(c) => c,
                Err(_) => bail!(trf(
                    "таймаут подключения{hint}",
                    &[("hint", &relay_hint(ep))]
                )),
            }
        }
        reason = relay_denied(ep) => bail!(trf(
            "relay отказал в доступе: {reason}",
            &[("reason", &reason)]
        )),
    }
}

/// Почему не удался вход в группу.
#[derive(Debug)]
enum JoinFail {
    /// Сервер ответил ошибкой.
    Refused(String),
    /// Сервер закрыл соединение, не ответив: так старый сервер встречает
    /// сообщение, которого не знает.
    Closed(String),
    /// Всё остальное: таймаут, неожиданный ответ. Повторять другим входом
    /// смысла нет.
    Other(anyhow::Error),
    /// Ключ группы сменён: пакет нового ключа для этого устройства
    /// (`Rekeyed`) или `None` (`Excluded`).
    Rotated(Option<Vec<u8>>),
    /// `JoinAsAdmin` с ключом, которого сервер не знает (его сменили):
    /// повторить вход с токеном relay.
    BadAdminKey,
    /// Группу удалил администратор сервера (`GroupDeleted`).
    Deleted,
}

impl std::fmt::Display for JoinFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JoinFail::Refused(e) => f.write_str(&trf("сервер отказал: {e}", &[("e", e)])),
            JoinFail::Closed(e) => f.write_str(&trf("сервер закрыл соединение: {e}", &[("e", e)])),
            JoinFail::Other(e) => write!(f, "{e:#}"),
            JoinFail::Rotated(_) => f.write_str(tr("ключ группы сменён")),
            JoinFail::BadAdminKey => f.write_str(tr("сервер не принял ключ администратора")),
            JoinFail::Deleted => f.write_str(tr("группу удалил администратор сервера")),
        }
    }
}

/// Открыть основной поток и войти в группу: с ключом администратора
/// (`JoinAsAdmin`, только серверу `clipwire/9`), с токеном (`JoinWithToken`)
/// или без (`Join`, для старого сервера). Возвращает поток после `Joined`.
async fn join(
    conn: &Connection,
    key: &clipwire_core::GroupKey,
    token: Option<&str>,
    admin: Option<&AdminKey>,
) -> Result<(iroh::endpoint::SendStream, Frames), JoinFail> {
    let (mut send, recv) = conn
        .open_bi()
        .await
        .map_err(|e| JoinFail::Closed(e.to_string()))?;
    let mut recv = FrameReader::new(recv);
    let admin = admin.filter(|_| knows_admin(conn.alpn()));
    let msg = match (admin, token) {
        (Some(a), _) => ClientMsg::JoinAsAdmin {
            group_id: key.group_id(),
            join_secret: key.join_secret(),
            admin_key: a.clone(),
        },
        (None, Some(t)) => ClientMsg::JoinWithToken {
            group_id: key.group_id(),
            join_secret: key.join_secret(),
            token: t.to_string(),
        },
        (None, None) => ClientMsg::Join {
            group_id: key.group_id(),
            join_secret: key.join_secret(),
        },
    };
    write_msg(&mut send, &msg)
        .await
        .map_err(|e| JoinFail::Closed(e.to_string()))?;
    let reply = tokio::time::timeout(CONNECT_TIMEOUT, recv.next())
        .await
        .map_err(|_| JoinFail::Other(anyhow::anyhow!(tr("сервер не ответил на вход"))))?;
    match reply {
        Ok(Some(ServerMsg::Joined)) => Ok((send, recv)),
        Ok(Some(ServerMsg::Error(e))) => Err(JoinFail::Refused(e)),
        Ok(Some(ServerMsg::Rekeyed { envelope })) => Err(JoinFail::Rotated(Some(envelope))),
        Ok(Some(ServerMsg::Excluded)) => Err(JoinFail::Rotated(None)),
        Ok(Some(ServerMsg::GroupDeleted)) => Err(JoinFail::Deleted),
        Ok(Some(ServerMsg::AdminFailed(clipwire_core::admin::AdminFail::BadKey))) => {
            Err(JoinFail::BadAdminKey)
        }
        Ok(Some(other)) => Err(JoinFail::Other(anyhow::anyhow!(
            "неожиданный ответ сервера: {other:?}"
        ))),
        Ok(None) => Err(JoinFail::Closed(tr("без ответа").into())),
        Err(e) => Err(JoinFail::Closed(e.to_string())),
    }
}

/// Следующая команда интерфейса. Без канала команд (или когда его закрыли)
/// не заканчивается никогда.
async fn next_control(c: &mut Option<mpsc::Receiver<Control>>) -> Control {
    if let Some(rx) = c {
        if let Some(ctl) = rx.recv().await {
            return ctl;
        }
        *c = None;
    }
    std::future::pending().await
}

/// Выбранный путь соединения: напрямую или через relay, и его задержка.
fn link_info(conn: &Connection) -> crate::devices::LinkInfo {
    let paths = conn.paths();
    let selected = paths.iter().find(|p| p.is_selected());
    crate::devices::LinkInfo {
        direct: selected.as_ref().is_some_and(|p| p.is_ip()),
        rtt_ms: selected.map_or(0, |p| p.rtt().as_millis() as u64),
        server_protocol: 0,
        server_version: None,
    }
}

/// Ответить на команду отказом с этим текстом.
fn refuse_control(ctl: Control, why: &str) {
    match ctl {
        Control::ListDevices(reply) => {
            let _ = reply.send(Err(why.to_string()));
        }
        Control::Rekey { reply, .. } => {
            let _ = reply.send(Err(why.to_string()));
        }
        Control::SetGroupConfig { reply, .. } => {
            let _ = reply.send(Err(why.to_string()));
        }
        Control::Stats(reply) => {
            let _ = reply.send(Err(why.to_string()));
        }
        Control::Link(reply) => {
            let _ = reply.send(Err(why.to_string()));
        }
        Control::PinStats(reply) => {
            let _ = reply.send(Err(why.to_string()));
        }
        // Удаление на этом устройстве уже сделано, в группу оно не уйдёт.
        Control::Delete(_) => tracing::info!("удаление не ушло в группу: {why}"),
        Control::Admin { reply, .. } => {
            let _ = reply.send(Err(why.to_string()));
        }
    }
}

/// Ждёт, пока relay откажет в доступе, и возвращает причину.
async fn relay_denied(ep: &Endpoint) -> String {
    let mut w = ep.home_relay_status();
    loop {
        if let Some(r) = w
            .get()
            .iter()
            .find_map(|s| s.auth_denied_reason().map(String::from))
        {
            return r;
        }
        if w.updated().await.is_err() {
            // Наблюдатель закрыт вместе с эндпоинтом — отказа уже не будет.
            std::future::pending::<()>().await;
        }
    }
}

/// Последняя ошибка подключения к relay, для понятного текста таймаута.
fn relay_hint(ep: &Endpoint) -> String {
    ep.home_relay_status()
        .get()
        .iter()
        .find_map(|s| s.last_error().map(|e| trf(" (relay: {e})", &[("e", &e)])))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[test]
    fn connecting_is_announced_once_until_back_online() {
        let mut s = ConnShown::default();
        assert!(s.before_attempt(), "первая попытка — «Подключение…»");
        s.after_error(false);
        assert!(!s.before_attempt(), "после неудачи остаётся «нет связи»");
        s.after_error(false);
        assert!(!s.before_attempt(), "и при следующих неудачах");
        s.after_error(true);
        assert!(
            s.before_attempt(),
            "обрыв рабочей связи — снова «Подключение…»"
        );
    }

    #[test]
    fn backfill_pause_by_size() {
        use std::time::Duration;
        // Мелкие элементы — минимальная пауза, крупные — по 1 МБ/с.
        assert_eq!(super::backfill_pause(1000), Duration::from_millis(400));
        assert_eq!(super::backfill_pause(3 << 20), Duration::from_secs(3));
    }

    #[test]
    fn backfill_check_by_count_or_bytes() {
        // Текст — по числу элементов, картинки — раньше, по объёму.
        assert!(!super::backfill_check_due(127, 1000));
        assert!(super::backfill_check_due(128, 1000));
        assert!(super::backfill_check_due(3, 4 << 20));
        assert!(!super::backfill_check_due(3, (4 << 20) - 1));
    }

    /// Элемент с шифротекстом заданного размера (для нарезки содержимое не
    /// важно).
    fn sized(len: usize) -> SealedItem {
        let mut s = sealed(2, 1);
        s.ciphertext = vec![0; len];
        s
    }

    #[test]
    fn join_history_is_cut_into_bounded_batches() {
        // По числу: 450 элементов — две полные пачки и остаток.
        let mut b = HistoryBatcher::default();
        let mut parts: Vec<usize> = (0..450)
            .filter_map(|_| b.push(sized(10), false))
            .map(|p| p.len())
            .collect();
        parts.push(b.take().len());
        assert_eq!(parts, vec![HISTORY_BATCH_ITEMS, HISTORY_BATCH_ITEMS, 50]);
        assert!(b.take().is_empty(), "после остатка пусто");

        // По размеру: пачка закрывается на элементе, который довёл её до
        // предела, и счёт байт начинается заново.
        let mut b = HistoryBatcher::default();
        let mib = 1 << 20;
        let mut parts = Vec::new();
        for _ in 0..40 {
            if let Some(p) = b.push(sized(7 * mib), true) {
                assert!(p.iter().all(|(_, backfill)| *backfill), "флаг сохраняется");
                parts.push(p.len());
            }
        }
        // 5 × 7 МиБ = 35 МиБ ≥ 32 МиБ: по пять элементов, восемь пачек.
        assert_eq!(parts, vec![5; 8]);
        assert!(b.take().is_empty());

        // Сумма размеров не переполняется даже на мусорных длинах.
        let mut b = HistoryBatcher {
            bytes: usize::MAX,
            ..Default::default()
        };
        assert!(b.push(sized(1), false).is_some());
    }

    #[test]
    fn rejoin_history_in_batches_matches_single_batch() {
        // Кандидат в буфер переходит через границу пачки, курсор встаёт
        // только в конце, и итог тот же, что одной пачкой.
        let now = now_ms();
        let seen = sealed(2, now - 10_000);
        let all = [
            (seen.clone(), false),
            (sealed(3, now - 50_000), true),
            (sealed(2, now - 3000), false),
            (sealed(2, now - 2000), false),
            (sealed(3, now - 1000), true),
        ];
        let (mut e, mut rx) = engine(Some(seen.id));
        let mut j = JoinHistory::new(e.cursor);
        for part in all.chunks(2) {
            e.history_part(&mut j, part.to_vec());
            assert_eq!(e.cursor, Some(seen.id), "курсор до HistoryEnd не двигается");
        }
        e.history_done(j);
        let (clip, hist) = drain(&mut rx);
        assert_eq!(clip, texts(&[now - 2000]));
        assert_eq!(hist, texts(&[now - 50_000, now - 3000, now - 1000]));
        assert_eq!(e.cursor, Some(all[4].0.id));
    }

    use super::*;
    use clipwire_core::{GroupKey, Invite, SealedItem, ServerInfo};

    /// 1 января 2099 года.
    const Y2099: u64 = 4_070_908_800_000;

    fn key() -> GroupKey {
        GroupKey([1; 32])
    }

    /// Элемент с устройства `origin`, скопированный в `ms`; текст — это `ms`.
    fn sealed(origin: u8, ms: u64) -> SealedItem {
        key()
            .seal(&Item::backdated(
                DeviceId([origin; 32]),
                Content::Text(ms.to_string()),
                ms,
            ))
            .unwrap()
    }

    fn engine(cursor: Option<ItemId>) -> (Engine, mpsc::UnboundedReceiver<Event>) {
        let state = AgentState {
            invite: Invite {
                server: ServerInfo {
                    server_id: [0; 32],
                    relay_url: "http://unused".into(),
                    relay_token: "tok".into(),
                },
                group_key: key(),
            },
            device_key: [9; 32],
        };
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Engine::new(state, "тест".into(), cursor, tx, Arc::new(|| {})),
            rx,
        )
    }

    /// Тексты из событий: что ушло в буфер и что — только в историю.
    fn drain(rx: &mut mpsc::UnboundedReceiver<Event>) -> (Vec<String>, Vec<String>) {
        let text = |i: &Item| match &i.content {
            Content::Text(t) => t.clone(),
            _ => String::new(),
        };
        let (mut clip, mut hist) = (Vec::new(), Vec::new());
        while let Ok(e) = rx.try_recv() {
            match e {
                Event::Incoming(i) => clip.push(text(&i)),
                Event::History(items) => hist.extend(items.iter().map(text)),
                _ => {}
            }
        }
        (clip, hist)
    }

    fn texts(ms: &[u64]) -> Vec<String> {
        ms.iter().map(u64::to_string).collect()
    }

    #[test]
    fn first_join_takes_everything_into_history_but_not_clipboard() {
        let now = now_ms();
        let (mut e, mut rx) = engine(None);
        let own = key()
            .seal(&Item::backdated(
                e.device(),
                Content::Text("своё".into()),
                now - 1000,
            ))
            .unwrap();
        e.apply_history(vec![
            (sealed(2, now - 3000), false),
            (sealed(2, now - 2000), true),
            (own.clone(), false),
        ]);
        let (clip, hist) = drain(&mut rx);
        assert!(clip.is_empty());
        assert_eq!(hist, texts(&[now - 3000, now - 2000]));
        assert_eq!(e.cursor, Some(own.id));
    }

    #[test]
    fn history_only_item_skips_clipboard() {
        let now = now_ms();
        let (mut e, mut rx) = engine(None);
        // Свежий элемент с меткой «только история» (сохранение через MCP).
        let mut item = Item::backdated(DeviceId([2; 32]), Content::Text(now.to_string()), now);
        item.set_history_only();
        e.deliver(&key().seal(&item).unwrap());
        // Такой же без метки — в буфер.
        e.deliver(&sealed(2, now + 1));
        let (clip, hist) = drain(&mut rx);
        assert_eq!(clip, texts(&[now + 1]));
        assert_eq!(hist, texts(&[now]));
    }

    #[test]
    fn rejoin_applies_newest_unseen_and_keeps_backfill() {
        let now = now_ms();
        let seen = sealed(2, now - 10_000);
        let (mut e, mut rx) = engine(Some(seen.id));
        e.apply_history(vec![
            (seen, false),                   // уже видели
            (sealed(3, now - 50_000), true), // чужая локальная история — старая, но берём
            (sealed(2, now - 3000), false),  // пропущено
            (sealed(2, now - 2000), false),  // самое свежее — в буфер
            (sealed(3, now - 1000), true),   // локальная история в буфер не идёт
        ]);
        let (clip, hist) = drain(&mut rx);
        assert_eq!(clip, texts(&[now - 2000]));
        assert_eq!(hist, texts(&[now - 50_000, now - 3000, now - 1000]));
    }

    #[test]
    fn item_from_2099_does_not_block_next_items() {
        let now = now_ms();
        let before = sealed(2, now - 60_000);
        let (mut e, mut rx) = engine(Some(before.id));
        let future = sealed(2, Y2099);
        // Мусор с id ещё дальше в будущем: не расшифровывается.
        let mut junk = sealed(2, Y2099 + 1000);
        junk.ciphertext[0] ^= 1;
        let normal = sealed(2, now - 1000);
        e.apply_history(vec![
            (normal.clone(), false),
            (future, false),
            (junk, false),
        ]);
        // Сам элемент из будущего принят только в историю (буфер он не
        // трогает), курсор остался на настоящем.
        let (clip, hist) = drain(&mut rx);
        assert!(clip.is_empty(), "{clip:?}");
        assert_eq!(hist, texts(&[now - 1000, Y2099]));
        assert_eq!(e.cursor, Some(normal.id));

        // Следующий элемент приходит как обычно.
        let next = sealed(2, now_ms());
        e.deliver(&next);
        let (clip, _) = drain(&mut rx);
        assert_eq!(clip.len(), 1);
        assert_eq!(e.cursor, Some(next.id));

        // Сразу разосланный элемент из будущего курсор тоже не двигает.
        e.deliver(&sealed(2, Y2099 + 5000));
        assert_eq!(e.cursor, Some(next.id));
    }

    /// Элемент с id из будущего курсор не двигает, и сервер может
    /// присылать его снова. В буфер он идёт один раз, повторы — только в
    /// историю (там их отсеет id). Время копирования в нём настоящее:
    /// иначе он и в первый раз в буфер бы не попал.
    #[test]
    fn repeated_deliver_of_same_id_reaches_clipboard_once() {
        let now = now_ms();
        let (mut e, mut rx) = engine(None);
        let mut item = Item::backdated(DeviceId([2; 32]), Content::Text("повтор".into()), now);
        item.id = ItemId::at_ms(now + 3_600_000);
        let sealed = key().seal(&item).unwrap();
        for _ in 0..3 {
            e.deliver(&sealed);
        }
        let (clip, hist) = drain(&mut rx);
        assert_eq!(clip, vec!["повтор".to_string()]);
        assert_eq!(hist.len(), 2);
        assert_eq!(e.cursor, None);
    }

    /// Время копирования из будущего (часы источника спешат больше чем на
    /// пять минут или время подделано) буфер не трогает: только история.
    #[test]
    fn future_dated_item_skips_clipboard() {
        let now = now_ms();
        let (mut e, mut rx) = engine(None);
        e.deliver(&sealed(2, now + 3_600_000));
        let (clip, hist) = drain(&mut rx);
        assert!(clip.is_empty(), "{clip:?}");
        assert_eq!(hist, texts(&[now + 3_600_000]));
    }

    #[test]
    fn cursor_from_future_is_reset_on_start() {
        let (e, _rx) = engine(Some(ItemId::at_ms(Y2099)));
        assert_eq!(e.cursor, None);
        // Небольшая разница часов допустима.
        let soon = ItemId::at_ms(now_ms() + 60_000);
        let (e, _rx) = engine(Some(soon));
        assert_eq!(e.cursor, Some(soon));
    }

    #[test]
    fn stale_item_goes_only_to_history() {
        let now = now_ms();
        let (mut e, mut rx) = engine(None);
        let old = now - FRESH_LIVE.as_millis() as u64 - 60_000;
        e.deliver(&sealed(2, old));
        // У источника отстают часы на час: живая доставка всё равно в буфер.
        let lagging = now - 3_600_000;
        e.deliver(&sealed(2, lagging));
        let fresh = now - 60_000;
        e.deliver(&sealed(2, fresh));
        let (clip, hist) = drain(&mut rx);
        assert_eq!(clip, texts(&[lagging, fresh]));
        assert_eq!(hist, texts(&[old]));
    }

    #[test]
    fn withdrawn_copy_is_dropped_before_sending() {
        let (e, _rx) = engine(None);
        let w = crate::service::Withdrawn::default();
        let mut e = e.with_withdrawn(w.clone());
        let c = Content::Text("пароль".into());
        w.lock().unwrap().insert(c.hash());
        e.replace_pending(Outgoing::from(Content::Text("другое".into())));
        e.drop_withdrawn();
        assert!(e.pending.is_some());
        e.replace_pending(Outgoing::from(c));
        e.drop_withdrawn();
        assert!(e.pending.is_none());
    }

    /// Часы источника отстают: id меньше курсора, который двинуло своё или
    /// чужое копирование.
    #[test]
    fn lagging_source_is_not_lost() {
        let now = now_ms();
        let cursor = sealed(3, now);
        let lagging = sealed(2, now - 60_000);
        let (mut e, mut rx) = engine(Some(cursor.id));
        e.deliver(&lagging);
        let (clip, _) = drain(&mut rx);
        assert_eq!(clip, texts(&[now - 60_000]));
        // Отдан в истории входа и пришёл ещё раз рассылкой: свежее его в
        // буфере остаётся.
        let (mut j, mut jx) = engine(Some(sealed(2, now - 60_000).id));
        let (x, y) = (sealed(2, now - 2_000), sealed(2, now - 1_000));
        j.apply_history(vec![(x.clone(), false), (y.clone(), false)]);
        assert_eq!(drain(&mut jx).0, texts(&[now - 1_000]));
        j.deliver(&x);
        assert!(drain(&mut jx).0.is_empty());
        // Повтор того же — не в буфер, курсор назад не идёт.
        e.deliver(&lagging);
        assert!(drain(&mut rx).0.is_empty());
        assert_eq!(e.cursor, Some(cursor.id));

        // Пропущенное без связи — в историю, буфер не трогает.
        let (mut e, mut rx) = engine(Some(cursor.id));
        let old = sealed(2, now - CLOCK_LAG.as_millis() as u64 - 60_000);
        let all = vec![
            (old, false),
            (lagging.clone(), false),
            (cursor.clone(), false),
        ];
        e.apply_history(all.clone());
        let (clip, hist) = drain(&mut rx);
        assert!(clip.is_empty());
        assert_eq!(hist, texts(&[now - 60_000]));
        // Переподключение не разбирает то же самое заново.
        e.apply_history(all);
        assert!(drain(&mut rx).1.is_empty());
    }

    #[test]
    fn history_on_join_uses_short_window() {
        let now = now_ms();
        let seen = sealed(2, now - 7_200_000);
        // Пропущенное час назад — только в историю, хотя для живой
        // доставки это окно ещё открыто.
        let (mut e, mut rx) = engine(Some(seen.id));
        e.apply_history(vec![(sealed(2, now - 3_600_000), false)]);
        let (clip, hist) = drain(&mut rx);
        assert!(clip.is_empty());
        assert_eq!(hist, texts(&[now - 3_600_000]));
        // Свежее пяти минут — в буфер.
        let (mut e, mut rx) = engine(Some(seen.id));
        e.apply_history(vec![(sealed(2, now - 300_000), false)]);
        let (clip, _) = drain(&mut rx);
        assert_eq!(clip, texts(&[now - 300_000]));
    }

    /// Что движок сделал с пакетом: новый ключ (с инициатором; `true` — ждёт
    /// подтверждения человека) или исключение.
    fn rotation(rx: &mut mpsc::UnboundedReceiver<Event>) -> Option<(RekeyNotice, bool)> {
        while let Ok(e) = rx.try_recv() {
            match e {
                Event::Rekeyed(n) => return Some((n, false)),
                Event::RekeyOffered(n) => return Some((n, true)),
                Event::Excluded { .. } => return None,
                _ => {}
            }
        }
        panic!("движок ничего не сообщил о смене ключа");
    }

    /// Сам движок переходит только на ключ, выпущенный этим же устройством.
    /// Пакет от известного устройства ждёт подтверждения, от неизвестного —
    /// исключение.
    #[test]
    fn rekey_is_adopted_only_from_self_and_offered_from_known_device() {
        use clipwire_core::device::{device_id, seal_rekey};
        let (mut e, mut rx) = engine(None);
        let (me, me_key, other) = (e.device(), [9u8; 32], [5u8; 32]);
        let new = GroupKey([2; 32]);
        let env = |by: &[u8; 32]| seal_rekey(&new, &key(), by, me, &rekey_public(&me_key)).unwrap();

        // Инициатора нет среди проверенных карточек — исключение.
        e.rotated(Some(env(&other)));
        assert!(rotation(&mut rx).is_none());

        let card = DeviceCard {
            device: device_id(&other),
            name: "Рабочий".into(),
            os: "Windows".into(),
            rekey_pub: rekey_public(&other),
            issued_ms: 1,
        };
        e.known.insert(card.device, card);
        e.rotated(Some(env(&other)));
        let (n, offered) = rotation(&mut rx).expect("известное устройство");
        assert!(offered, "чужой ключ сам не принимается");
        assert_eq!(n.key, new);
        assert_eq!(n.initiator, device_id(&other));
        assert_eq!(
            (n.initiator_name.as_str(), n.initiator_os.as_str()),
            ("Рабочий", "Windows")
        );
        assert!(!n.by_me);
        assert!(e.terminal, "до ответа человека движок не подключается");

        // Свой пакет после потерянного ответа: успех этого устройства с теми
        // же пропущенными устройствами, что были в плане.
        e.pending_rekey = Some(PendingRekey {
            key: new.clone(),
            skipped: vec![DeviceId([7; 32])],
            recipients: vec![DeviceId([8; 32])],
        });
        e.rotated(Some(env(&me_key)));
        let (n, offered) = rotation(&mut rx).expect("свой пакет");
        assert!(n.by_me && !offered, "своя смена подтверждения не требует");
        assert_eq!(n.skipped, vec![DeviceId([7; 32])]);
        assert_eq!(n.recipients, vec![DeviceId([8; 32])]);
        assert!(e.pending_rekey.is_none());
        // Свой пакет без плана в памяти (приложение перезапускалось) — тоже свой.
        e.rotated(Some(env(&me_key)));
        let (n, offered) = rotation(&mut rx).expect("свой пакет");
        assert!(n.by_me && !offered && n.skipped.is_empty());

        // Испорченный пакет и Excluded — исключение.
        let mut bad = env(&other);
        bad[200] ^= 1;
        e.rotated(Some(bad));
        assert!(rotation(&mut rx).is_none());
        e.rotated(None);
        assert!(rotation(&mut rx).is_none());
        assert!(e.terminal);
    }

    #[test]
    fn learned_cards_are_kept_and_reported_once() {
        let (mut e, mut rx) = engine(None);
        let dk = [5u8; 32];
        let entry = DeviceEntry {
            device: clipwire_core::device::device_id(&dk),
            card: crate::devices::sealed_card(&key(), &dk, "Ноутбук", 1).unwrap(),
            last_seen_ms: 1,
            online: true,
        };
        let junk = DeviceEntry {
            device: DeviceId([3; 32]),
            card: vec![1, 2, 3],
            last_seen_ms: 1,
            online: false,
        };
        e.learn(&[entry.clone(), junk]);
        let saved: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|ev| match ev {
                Event::KnownDevices(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].len(), 1, "битая карточка не запоминается");
        assert_eq!(saved[0][0].name, "Ноутбук");
        // Тот же список ещё раз — сохранять нечего.
        e.learn(&[entry]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn outgoing_carries_source_app() {
        let app = SourceApp {
            name: "Telegram".into(),
            exe: "Telegram.exe".into(),
            icon_png: vec![1],
        };
        let o = Outgoing::new(Content::Text("x".into()), Some(&app));
        let mut item = Item::new(DeviceId([1; 32]), o.content.clone());
        item.ext = o.ext;
        assert_eq!(item.source_app(), Some(app));
        assert!(Outgoing::from(Content::Text("x".into())).ext.is_empty());
    }

    #[test]
    fn freshness_and_clock_checks() {
        let now = 1_000_000_000_000;
        let i = |ms| Item::backdated(DeviceId([2; 32]), Content::Text(String::new()), ms);
        let (live, hist) = (FRESH_LIVE, FRESH_FROM_HISTORY);
        assert!(is_fresh(&i(now), now, hist));
        // Часы источника немного спешат — свежий; на час вперёд — нет.
        assert!(is_fresh(&i(now + 4 * 60_000), now, hist));
        assert!(!is_fresh(&i(now + 3_600_000), now, hist));
        assert!(!is_fresh(&i(now + 3_600_000), now, live));
        assert!(is_fresh(&i(now - 9 * 60_000), now, hist));
        assert!(!is_fresh(&i(now - 11 * 60_000), now, hist));
        assert!(is_fresh(&i(now - 11 * 60_000), now, live));
        assert!(is_fresh(&i(now - 5 * 3_600_000), now, live));
        assert!(!is_fresh(&i(now - 7 * 3_600_000), now, live));
        assert!(!ahead_of_clock(ItemId::at_ms(now + 4 * 60_000), now));
        assert!(ahead_of_clock(ItemId::at_ms(now + 6 * 60_000), now));
        // UUID без времени — не v7, курсор по нему не двигаем.
        assert!(ahead_of_clock(ItemId(uuid::Uuid::nil()), now));
    }
}
