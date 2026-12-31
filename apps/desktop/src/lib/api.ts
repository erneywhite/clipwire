// Типизированные обёртки над командами Rust.
import { invoke } from '@tauri-apps/api/core'
import type { Due } from '../notes/due'
import type { AttachAsk, FileSource, FilesMode, FileState } from '../notes/files'
import type { Line } from '../notes/lines'
import type { Note } from '../notes/sync'

export type Theme = 'graphite' | 'paper' | 'signal'
export type Mode = 'system' | 'light' | 'dark'
/** Фильтр окна вставки по типу записи. */
export type KindFilter = 'all' | 'text' | 'link' | 'image' | 'files'

export type Retention = 'day' | 'week' | 'month' | 'year' | 'forever'

export interface Settings {
  device_name: string
  theme: Theme
  mode: Mode
  retention: Retention
  paste_into_active: boolean
  always_plain_text: boolean
  popup_width: number
  popup_height: number
  popup_hotkey: string
  /** Общесистемное сочетание «Новая заметка»; пусто — не назначено. */
  note_hotkey: string
  sound_on_receive: boolean
  /** Звук при вставке из окна Clipwire. */
  sound_on_paste: boolean
  link_previews: boolean
  hide_from_capture: boolean
  ignored_apps: string[]
  /** Файлы до этого размера уходят на сервер; 0 — не загружать. */
  file_upload_limit_mb: number
  /** Скачивать обновления в фоне и ставить, когда программа не нужна. */
  auto_update: boolean
  /** Удаление записи уходит на остальные устройства группы. */
  delete_everywhere: boolean
  /** Язык интерфейса: как в системе, русский или английский. */
  language: 'system' | 'ru' | 'en'
  /** Wayland: вставлять через портал удалённого управления. */
  portal_paste: boolean
  /** Windows: картинка из буфера вставляется в Проводник PNG-файлом. */
  image_as_file: boolean
  /** Что скопированное здесь уходит на другие устройства группы. */
  send_kinds: { text: boolean; images: boolean; files: boolean; folders: boolean }
  /** Правила исключений (вкладка «Исключения»). */
  exclusion_rules: ExclusionRule[]
  /** Учитывать .gitignore внутри скопированных папок. */
  use_gitignore: boolean
  /** Доступ ИИ-инструментов к истории через MCP. */
  ai: AiSettings
  /** Напоминать о пунктах заметок на этом устройстве. */
  remind_here: boolean
  /** Напоминания системными уведомлениями; null — человек не выбирал. */
  remind_system: boolean | null
  /** Во сколько напоминать о пункте без времени: `09:00`. */
  remind_time: string
  sound_on_remind: boolean
}

/** Сработавшее напоминание. */
export interface Reminder extends Due {
  /** Вместе с note и line — ключ напоминания. */
  key: number
  note: string
  line: string
  text: string
  /** Первая строка заметки; пусто, если это сам пункт. */
  title: string
  /** Следующий раз, если срок повторяется. */
  next: string | null
  /** Сработало, пока программа не работала. */
  missed: boolean
}

export type ReminderAnswer = 'done' | 'ten_minutes' | 'hour' | 'tomorrow' | 'hide'

/** Доступ ИИ-клиента: отказано, только чтение, чтение и запись. */
export type AiAccess = 'denied' | 'read' | 'read_write'

/** ИИ-клиент, о котором человек уже ответил. */
export interface AiClient {
  /** Имя, которым клиент назвался в MCP. */
  name: string
  access: AiAccess
  /** Когда разрешён или запрещён, мс Unix. */
  added_ms: number
  /** Когда последний раз обращался, мс Unix. */
  last_ms: number
  /** Программа, которая запустила мост (путь); null — ответ дан до 0.10.2 или программа не определилась. */
  program: string | null
}

/** Какие виды записей видны ИИ. */
export interface AiKinds {
  text: boolean
  rich: boolean
  links: boolean
  images: boolean
  files: boolean
  folders: boolean
}

/** Настройки вкладки «ИИ-инструменты». */
export interface AiSettings {
  enabled: boolean
  /** За сколько последних дней ИИ видит историю; 0 — всю. */
  history_days: number
  kinds: AiKinds
  /** Скрывать записи, похожие на пароли и ключи. */
  hide_secrets: boolean
  /** ИИ может добавлять записи. */
  allow_write: boolean
  /** Спрашивать, прежде чем ИИ положит текст в буфер. */
  confirm_clipboard: boolean
  clients: AiClient[]
}

export interface DeviceInfo {
  version: string
  relay_url: string | null
  device_id: string | null
  /** Отпечаток id группы, как в списке групп сервера; null — устройство без группы. */
  group_fingerprint: string | null
  /** Программа-источник копирования известна (на Wayland — нет). */
  knows_source_app: boolean
  /** Окно вставки само вставляет в прежнее окно (на Wayland — только в буфер). */
  can_paste_into_active: boolean
  /** Сочетание окна вставки прописывается в системные (GNOME на Wayland). */
  system_shortcut: boolean
}

/** Устройство группы (`devices_list`). */
export interface GroupDevice {
  /** Полный id, 64 hex. */
  id: string
  /** Короткий отпечаток. */
  fingerprint: string
  /** Имя и ОС из карточки; null — неизвестное устройство. */
  name: string | null
  os: string | null
  /** Карточка открылась: при смене ключа устройство получит новый. */
  known: boolean
  me: boolean
  online: boolean
  /** Последний вход в группу, мс; 0 — неизвестно. */
  last_seen_ms: number
  /** Когда это устройство впервые увидело карточку (по своим записям), мс; 0 — давно. */
  first_seen_ms: number
}

/** Получатель нового ключа после смены, сделанной здесь (`rekey_sent`). */
export interface RekeyRecipient {
  /** Полный id, 64 hex: по нему ищется в списке устройств новой группы. */
  id: string
  fingerprint: string
  /** Имя и ОС из карточки, проверенной ещё в старой группе; null — нет. */
  name: string | null
  os: string | null
}

/** Последняя смена ключа, сделанная здесь, если она привела к нынешней группе. */
export interface RekeySent {
  /** Когда сервер принял смену, мс. */
  at_ms: number
  recipients: RekeyRecipient[]
}

/** Смена ключа другим устройством, которая ждёт ответа (`group_rekey_offer`). */
export interface RekeyOffer {
  /** Имя, ОС и отпечаток устройства, сменившего ключ. */
  name: string
  os: string
  fingerprint: string
  /** Когда новый ключ пришёл на это устройство, мс. */
  received_ms: number
}

/** Что лежит у группы на сервере. */
export interface GroupStats {
  items: number
  item_bytes: number
  /** Файлы, загруженные целиком. */
  files: number
  file_bytes: number
  /** Занято в счёт квоты группы (зашифрованный размер всех файлов). */
  quota_used: number
  quota: number
}

/** Закрепы группы на сервере (`stats_overview`). */
export interface PinStats {
  /** Закреплённых записей (снятые не считаются). */
  pins: number
  /** Место закрепов, байт: все записи закрепов (и снятые) вместе с файлами живых закрепов. */
  bytes: number
  /** Пределы сервера: CLIPWIRE_PIN_MAX и CLIPWIRE_PIN_BYTES. */
  max_pins: number
  max_bytes: number
}

/** Как убрать закреплённую запись (`history_delete_pinned`). */
export type PinnedDelete =
  /** Снять закреп только здесь: на других устройствах он остаётся. */
  | 'here'
  /** Снять закреп везде: запись остаётся в истории как обычная. */
  | 'everywhere'
  /** Снять закреп везде и удалить запись на всех устройствах. */
  | 'delete'

/** Связь с сервером и его версия (`stats_overview`). */
export interface Link {
  direct: boolean
  rtt_ms: number
  /** null — сервер не сообщает версию (старше 0.4.0). */
  server_version: string | null
  /** Сервер старше приложения: образ пора обновить. */
  server_outdated: boolean
  /** До какого выпуска стоит обновить образ и зачем; null — сервер не старше. */
  server_advice: { version: string; reason: string } | null
  client_version: string
}

/** Счётчики раздела «О программе» (`stats_overview`). */
export interface StatsOverview {
  history_total: number
  history_pinned: number
  /** null — устройство не в группе или сервер не ответил (см. server_error). */
  server: GroupStats | null
  server_error: string | null
  /** Закрепы группы на сервере; null — не в группе или нет ответа (см. pins_error). */
  pins: PinStats | null
  pins_error: string | null
  /** Путь до сервера, null — нет связи. */
  link: Link | null
  /** Мс Unix, 0 — с запуска не было. */
  last_sent_ms: number
  last_received_ms: number
}

/** Итог смены ключа группы. */
export interface RekeyResult {
  /** Новый код приглашения. */
  invite: string
  /** Отпечатки устройств, которым новый ключ не достался. */
  skipped: string[]
}

export interface Entry {
  id: string
  kind: 'text' | 'image' | 'files' | 'other'
  text: string
  chars: number
  lines: number
  device_name: string
  local: boolean
  pinned: boolean
  /** Подпись закреплённой записи (до 80 символов); null — без подписи. */
  note: string | null
  seen_ms: number
  /** Картинка: размеры и вес PNG. */
  width: number
  height: number
  bytes: number
  /** Миниатюра картинки (data URL) — в списке. */
  thumb: string | null
  /** Полная картинка (data URL) — только из history_get. */
  image: string | null
  /** Текст с форматированием: «HTML» или «RTF». */
  rich: 'HTML' | 'RTF' | null
  /** HTML-фрагмент — только из history_get. */
  html: string | null
  /** Скопированные файлы и папки. */
  files: FileInfo[]
  /** Приложение, из которого скопировано; null — неизвестно. */
  source_app: SourceApp | null
  /** Имя ИИ-инструмента, если запись добавил он; null — добавил человек. */
  by_ai: string | null
}

export interface SourceApp {
  name: string
  /** Иконка 32×32 — data URL PNG. */
  icon: string | null
}

export interface FileInfo {
  name: string
  path: string
  size: number
  is_dir: boolean
  /** Файл по local_path есть на диске. */
  exists: boolean
  /**
   * Id переданного файла (32 hex); null — не передавался, есть только на
   * источнике. Есть и у папок (архив), и у файлов больше порога (p2p).
   */
  blob: string | null
  /** Передаётся напрямую с устройства-источника, а не через сервер. */
  p2p: boolean
  /** Сколько байт передаётся: у файла — его размер, у папки — размер архива. */
  blob_size: number
  /** Путь на этом компьютере: исходный у локальной записи, путь в кэше у скачанной. */
  local_path: string | null
  /** Запись пришла с другого устройства. */
  remote: boolean
  /** Файл этого устройства уже на сервере (загружен за последние сутки, в том числе до перезапуска). */
  uploaded: boolean
}

export interface CacheCleared {
  removed: number
  /** Не удалились: файл открыт в другой программе. */
  failed: number
  /** Сколько кэш занимает после чистки, байт. */
  size: number
}

/** Передача одного файла: событие clipwire://transfer и ответ transfers(). */
export interface Transfer {
  blob: string
  direction: 'up' | 'down'
  done: number
  total: number
  state: 'active' | 'done' | 'failed'
  error: string | null
}

export interface FilePreview {
  kind: 'text' | 'pdf' | 'video' | 'audio' | 'none'
  text: string | null
  truncated: boolean
  /** Адрес файла в протоколе `cwfile` для PDF, видео и аудио. */
  token: string | null
  /** Полный адрес видео или аудио не через `cwfile` (на Linux — loopback). */
  media_url: string | null
}

export interface LinkCard {
  status: 'ok' | 'off' | 'one_time' | 'failed'
  url: string
  /** Домен ссылки из записи, не og:site_name. */
  site: string
  /** Конечный домен после редиректов, если он другой. */
  final_site: string | null
  title: string | null
  description: string | null
  /** data URL — окно само в сеть не ходит. */
  image: string | null
  error: string | null
}

export type Status =
  | { kind: 'unconfigured' }
  | { kind: 'local' }
  | { kind: 'connecting' }
  | { kind: 'online' }
  | { kind: 'offline'; detail: string }
  | { kind: 'paused' }
  /**
   * Сервер сообщил, что устройство исключено: синхронизация остановлена, ключ на месте.
   * `deleted` — группу удалил администратор сервера.
   */
  | { kind: 'excluded'; detail: { deleted: boolean } }
  /** Ключ группы сменило другое устройство: синхронизация стоит, пока человек не ответит. */
  | { kind: 'awaiting' }

/** События группы, которые окно настроек забирает у Rust (`group_notices_take`). */
export interface GroupNotices {
  rekeyed: GroupRekeyed | null
  /** Новый ключ не дошёл: текст ошибки. */
  rekey_failed: string | null
  /** Сервер исключил устройство. */
  excluded: boolean
  /** Другое устройство сменило ключ, нужен ответ (`group_rekey_offer`). */
  offered: boolean
}

/** Для списка устройств: итог смены ключа, пришедший событием. */
export interface DevicesIncoming {
  result: RekeyResult | null
  error: string | null
}

/** Событие `clipwire://group-rekeyed`. */
export interface GroupRekeyed {
  /** Ключ сменили на этом устройстве. */
  by_me: boolean
  /** Имя устройства, которое сменило ключ (если не это). */
  by: string
  /** Новый код и кому ключ не достался — если сменили здесь. */
  result: RekeyResult | null
}

/** Вид хранилища файлов группы. */
export type StorageKind = 'server' | 's3' | 'sftp'

export interface S3Form {
  endpoint: string
  region: string
  bucket: string
  prefix: string
  access_key: string
  /** Пусто — оставить сохранённый. */
  secret_key: string
  path_style: boolean
}

export interface SftpForm {
  host: string
  port: number
  user: string
  auth: 'password' | 'key'
  /** Секреты: пусто — оставить сохранённые. */
  password: string
  private_key: string
  passphrase: string
  path: string
  /** Подтверждённый отпечаток ключа хоста, пусто — не подтверждён. */
  host_key_sha256: string
}

/** Форма «Хранилище файлов». Обе вложенные формы есть всегда. */
export interface StorageForm {
  kind: StorageKind
  /** Сколько хранить файлы во внешнем хранилище, часов; 0 — без чистки. */
  file_ttl_hours: number
  s3: S3Form
  sftp: SftpForm
}

/** Какие секреты сохранены (сами значения в окно не приходят). */
export interface SavedSecrets {
  s3_secret: boolean
  sftp_password: boolean
  sftp_key: boolean
  sftp_passphrase: boolean
}

/** Предупреждение «внешнее хранилище недоступно, файл ушёл через сервер». */
export interface StorageWarning {
  text: string
  at_ms: number
}

export interface StorageState {
  form: StorageForm
  saved: SavedSecrets
  /** 0 — настройки ещё никто не сохранял. */
  version: number
  /** Хранилище по сохранённым настройкам не открылось. */
  error: string | null
  insecure_http: boolean
  warning: StorageWarning | null
  /** Доступы к хранилищу остались у устройства вне группы (исключённого или без карточки): их надо сменить и сохранить заново. */
  access_exposed: boolean
}

/** Итог «Проверить подключение». */
export type ProbeResult =
  | { status: 'ok'; host_key: string | null; insecure_http: boolean }
  | { status: 'confirm_host_key'; host_key: string }
  | { status: 'host_key_mismatch'; expected: string; got: string }
  | { status: 'error'; message: string }

/** Настройка сервера для раздела «Сервер» (`server_settings_get`). */
export interface ServerSetting {
  key: string
  unit: 'count' | 'bytes' | 'hours'
  min: number
  max: number
  /** Действующее значение. */
  value: number
  /** Значение по умолчанию: из переменной окружения или встроенное. */
  default: number
  /** Задано из приложения (лежит в базе сервера): можно сбросить. */
  stored: boolean
  /** Переменная окружения со значением по умолчанию. */
  env: string
}

/** Изменение настройки сервера: `value: null` — сбросить к значению по умолчанию. */
export interface SettingChange {
  key: string
  value: number | null
}

/** Сводка сервера (`server_summary`). */
export interface ServerSummary {
  groups: number
  devices: number
  bytes_items: number
  bytes_files: number
  bytes_pins: number
  version: string
}

/** Итог смены токена relay. */
export interface RelayRotated {
  /** Новый код сервера администратора. */
  server_code: string
  /** Новый код приглашения в эту группу. */
  invite: string
}

/** Группа сервера (`server_groups`, `clipwire/10`). Имя — с `clipwire/12`. */
export interface ServerGroup {
  /** Id группы, 64 hex. */
  id: string
  /** Короткий отпечаток id (10 hex). */
  fingerprint: string
  /** Имя — заметка администратора сервера; пусто — имени нет. */
  name: string
  /** Группа этого устройства: её удалить нельзя. */
  mine: boolean
  created_ms: number
  /** Последний вход любого устройства; 0 — устройств нет. */
  last_seen_ms: number
  devices: number
  online: number
  items: number
  item_bytes: number
  files: number
  file_bytes: number
  pins: number
  pin_bytes: number
  has_admin: boolean
  state: 'live' | 'pending' | 'rotated' | 'idle'
  /** У `rotated`: сколько дней ещё ждут пакеты нового ключа. */
  days_left: number | null
}

/** Ответ `server_groups`. */
export interface ServerGroups {
  /** Сервер знает группы сервера; нет — список пустой, нужно обновить сервер. */
  supported: boolean
  /** Сервер хранит имена групп (clipwire/12): их можно задавать. */
  names: boolean
  groups: ServerGroup[]
}

/** Код создания группы (`server_invites`, `clipwire/11`). Секрета нет: код показывается один раз при выпуске. */
export interface GroupInvite {
  id: number
  /** Для кого выпущен; может быть пустой. */
  label: string
  created_ms: number
  expires_ms: number
  /** Когда по коду создали группу; null — не использован. */
  used_ms: number | null
  /** Отпечаток созданной группы (10 hex). */
  used_group: string | null
  revoked_ms: number | null
}

/** Ответ `server_invites`. */
export interface GroupInvites {
  /** Сервер знает коды создания группы; нет — список пустой, нужно обновить сервер. */
  supported: boolean
  invites: GroupInvite[]
}

/** Ответ `server_invite_create`: весь код cwgroup1-… (больше его не узнать) и список. */
export interface InviteCreated {
  code: string
  id: number
  invites: GroupInvite[]
}

/** Админы группы (`group_admin`). */
export interface GroupAdmin {
  /** Сервер знает админов групп (0.5.0 и новее). */
  supported: boolean
  /** Сервер знает нескольких админов: их назначают и снимают. Нет — админ
   *  один, роль только передаётся (`deviceMakeAdmin`). */
  multi: boolean
  /** Id админов (64 hex), самый ранний первым; пусто — у группы админа нет. */
  admins: string[]
}

/** Что проверяет правило исключения. */
export type RuleWhat = 'ext' | 'name_starts' | 'name_contains' | 'name_glob' | 'size_over' | 'size_under'

/** Правило исключения: условие, значение (или размер в байтах) и действие. */
export interface ExclusionRule {
  enabled: boolean
  what: RuleWhat
  value: string
  size: number
  action: 'no_send' | 'no_upload'
}

/** Как запустить мост MCP: исполняемый файл и аргументы для конфигов ИИ-клиентов. */
export interface AiBridgeCommand {
  exe: string
  args: string[]
}

/**
 * Вопрос в окне согласия. `client` — ИИ-клиент впервые просит доступ;
 * `clipboard` — клиент хочет положить текст в буфер обмена.
 */
export interface ConsentDto {
  id: string
  kind: 'client' | 'clipboard'
  client: string
  client_version: string
  /**
   * Текст для буфера: весь или первые 3000 символов; невидимые символы
   * заменены метками вида ⟨U+202E⟩. null у вопроса о доступе.
   */
  text: string | null
  /** Последние 1000 символов длинного текста (тоже с метками) или null. */
  tail: string | null
  /** Сколько символов между text и tail не показано. */
  skipped: number
  /** В тексте есть перевод строки: в терминале он может сразу выполниться. */
  multiline: boolean
  /** Сколько символов во всём тексте. */
  chars: number
  /** Запись для ИИ разрешена в настройках: можно предложить «Чтение и запись». */
  allow_write: boolean
  /** Программа клиента (путь, невидимые символы — метками); null — не определилась. */
  program: string | null
  /** Под этим именем уже отвечали про другую программу, previous — какую (null — не определилась). */
  program_changed: boolean
  previous: string | null
}

/** Ответ на вопрос: read/read_write/deny — о доступе, accept/decline — о буфере. */
/** dismiss — Esc или закрытие окна: ответа нет, ничего не запоминается. */
export type ConsentChoice = 'read' | 'read_write' | 'deny' | 'accept' | 'decline' | 'dismiss'

/** Строка журнала обращений ИИ. */
export interface AiLogEntry {
  at_ms: number
  client: string
  /** Имя инструмента MCP: search_clipboard, get_clipboard_item… */
  tool: string
  query: string | null
  ids: string[]
  /** Короткий итог: сколько найдено, «скрыто», «отклонено»… */
  result: string
  /** Программа клиента (путь) или null. */
  program: string | null
  /** Сколько одинаковых обращений подряд собрано в строку; at_ms — время последнего. */
  count: number
}

/** Что показать в открытом окне вставки (`popup://opened`). */
export interface Opened {
  /** Вкладка «Заметки»; иначе история. */
  note: boolean
  /** Какая заметка; null — новая. */
  id: string | null
}

/** Папка заметок. Пустое имя — заметки без папки. */
export interface Folder {
  name: string
  count: number
}

/** Заметка в списке (`notes_list`). */
export interface NoteRow {
  id: string
  title: string
  excerpt: string
  /** Сделано пунктов и всего. */
  done: number
  total: number
  /** Кто правил последним; пусто — это устройство. */
  device: string
  at_ms: number
  /** Ближайший срок несделанного пункта. */
  due: Due | null
  /** Пусто — без папки. */
  folder: string
  /** Сколько файлов и картинок. */
  files: number
}

export const api = {  settings: () => invoke<Settings>('get_settings'),
  exclusionDefaults: () => invoke<ExclusionRule[]>('exclusion_defaults'),
  saveSettings: (settings: Settings) => invoke<void>('save_settings', { settings }),
  status: () => invoke<Status>('get_status'),
  setPaused: (paused: boolean) => invoke<void>('set_paused', { paused }),
  inviteCode: () => invoke<string>('invite_code'),
  createGroup: (serverCode: string) => invoke<string>('create_group', { serverCode }),
  joinGroup: (inviteCode: string) => invoke<void>('join_group', { inviteCode }),
  list: (query: string, pinnedOnly: boolean, kind: KindFilter = 'all', limit = 200, offset = 0) =>
    invoke<Entry[]>('history_list', { query, pinnedOnly, kind, limit, offset }),
  get: (id: string) => invoke<Entry>('history_get', { id }),
  /** В группе закреп уходит на все устройства; открепление стирает подпись. */
  pin: (id: string, pinned: boolean) => invoke<void>('history_pin', { id, pinned }),
  /** Сколько байт файлов закреп зальёт в хранилище группы, если это больше порога «сразу заливать»; 0 — спрашивать не нужно. */
  pinSize: (id: string) => invoke<number>('history_pin_size', { id }),
  /** Подпись закреплённой записи (пустая — убрать). Возвращает сохранённую: до 80 символов, без переводов строк. */
  note: (id: string, note: string) => invoke<string>('history_note', { id, note }),
  /** Del на закрепе. Отказ сервера по квоте приходит событием clipwire://pin-failed (строка). */
  deletePinned: (id: string, mode: PinnedDelete) => invoke<void>('history_delete_pinned', { id, mode }),
  remove: (id: string) => invoke<void>('history_delete', { id }),
  /** Сколько записей удалится с таким сроком хранения. */
  historyExpired: (retention: Retention) => invoke<number>('history_expired', { retention }),
  clear: (keepPinned: boolean) => invoke<void>('history_clear', { keepPinned }),
  /** `files` — номера файлов записи, если вставить нужно только часть. */
  paste: (id: string, intoActive?: boolean, plain?: boolean, files?: number[]) =>
    invoke<void>('popup_paste', { id, intoActive, plain, files }),
  pasteText: (text: string, intoActive?: boolean) => invoke<void>('popup_paste_text', { text, intoActive }),
  /** macOS: раздел «Универсальный доступ» в Системных настройках. */
  openAccessibilitySettings: () => invoke<void>('open_accessibility_settings'),
  /** macOS: разрешение «Универсальный доступ» выдано; на других ОС всегда true. */
  pasteAllowed: () => invoke<boolean>('paste_allowed'),
  update: (id: string, text: string) => invoke<void>('history_update', { id, text }),
  preview: (open: boolean) => invoke<'left' | 'right'>('popup_preview', { open }),
  /** `folder`: null — все заметки, '' — без папки. */
  notesList: (query: string, folder: string | null = null) =>
    invoke<{ rows: NoteRow[]; folders: Folder[]; more: boolean }>('notes_list', { query, folder }),
  noteSetFolder: (id: string, folder: string) => invoke<void>('note_set_folder', { id, folder }),
  noteFolderCreate: (name: string) => invoke<string>('note_folder_create', { name }),
  /** `to: null` — убрать папку, заметки останутся. */
  noteFolderRename: (from: string, to: string | null) => invoke<void>('note_folder_rename', { from, to }),
  noteGet: (id: string) => invoke<Note | null>('note_get', { id }),
  /** `seen` — строки, с которых начата правка; null в ответе — заметку удалили. */
  /** `folder` — куда положить новую (`id: null`). */
  noteSave: (id: string | null, seen: Line[], lines: Line[], folder = '') =>
    invoke<Note | null>('note_save', { id, seen, lines, folder }),
  reminders: () => invoke<Reminder[]>('reminders_list'),
  /** Высота содержимого окна напоминания: Rust ставит окно в угол и показывает. */
  remindersFit: (height: number) => invoke<void>('reminders_fit', { height }),
  remindersAnswer: (keys: Pick<Reminder, 'key' | 'note' | 'line'>[], answer: ReminderAnswer) =>
    invoke<void>('reminders_answer', { keys, answer }),
  /** Напоминания по умолчанию системные (Wayland, где место окна не выбрать). */
  remindersSystemDefault: () => invoke<boolean>('reminders_system_default'),
  noteDelete: (id: string) => invoke<void>('note_delete', { id }),
  /** Запись истории в заметку (null — в новую); в ответе — вопрос, без ответа на который не добавить. */
  noteAddEntry: (note: string | null, entryId: string, confirmed: boolean) =>
    invoke<AttachAsk | null>('note_add_entry', { note, entryId, confirmed }),
  /** Последнее скопированное: текст — строкой заметки, файл или картинку — id записи для `noteAttach`. */
  /** `have` — программы, значок которых в заметке уже есть. */
  noteClip: (have: string[]) => invoke<{ line: Line | null; entry: string; local_only: boolean }>('note_clip', { have }),
  noteCopy: (text: string) => invoke<void>('note_copy', { text }),
  /** Дописать строки в конец заметки. Её нет — завести новую в папке `create`, null — не заводить. */
  noteAddLines: (id: string | null, lines: Line[], create: string | null) =>
    invoke<string | null>('note_add_lines', { id, lines, create }),
  noteAttach: (source: FileSource, confirmed: boolean) =>
    invoke<{ lines: Line[]; ask: AttachAsk | null }>('note_attach', { source, confirmed }),
  /** Системное окно выбора; пусто — передумали. */
  notePickFiles: () => invoke<string[]>('note_pick_files'),
  noteFilesState: (blobs: string[]) =>
    invoke<{ mode: FilesMode; files: (FileState & { blob: string })[] }>('note_files_state', { blobs }),
  /** Скачать все файлы заметок перед сменой ключа группы; в ответе — имена того, что не скачалось. */
  noteFilesFetch: () => invoke<string[]>('note_files_fetch'),
  noteFileGet: (blob: string) => invoke<void>('note_file_get', { blob }),
  noteFileRetry: (blob: string) => invoke<void>('note_file_retry', { blob }),
  /** Миниатюра (data URL); null — картинки здесь ещё нет. */
  noteFileThumb: (blob: string) => invoke<string | null>('note_file_thumb', { blob }),
  noteFileImage: (blob: string) => invoke<string>('note_file_image', { blob }),
  noteFileOpen: (blob: string) => invoke<void>('note_file_open', { blob }),
  noteFileReveal: (blob: string) => invoke<void>('note_file_reveal', { blob }),
  noteFileCopy: (blob: string) => invoke<void>('note_file_copy', { blob }),
  /** «Сохранить как…»; false — передумали. */
  noteFileSave: (blob: string) => invoke<boolean>('note_file_save', { blob }),
  noteDetach: (id: string) => invoke<void>('note_detach', { id }),
  noteOpen: (id: string) => invoke<void>('note_open', { id }),
  /** Окно подписалось на `popup://opened`; в ответе — показ, который оно пропустило. */
  popupReady: () => invoke<Opened | null>('popup_ready'),
  hidePopup: () => invoke<void>('popup_hide'),
  sizePreview: (width: number, height: number) => invoke<void>('size_preview', { width, height }),
  sizePreviewHide: () => invoke<void>('size_preview_hide'),
  /** Раздел настроек, открытый в прошлый раз: окно закрывается насовсем. */
  settingsSectionGet: () => invoke<string | null>('settings_section_get'),
  settingsSectionSet: (section: string) => invoke<void>('settings_section_set', { section }),
  /** Спрашивать ли перед закрытием окна настроек (несохранённая форма хранилища). */
  settingsCloseGuard: (on: boolean) => invoke<void>('settings_close_guard', { on }),
  leaveGroup: () => invoke<void>('leave_group'),
  deviceInfo: () => invoke<DeviceInfo>('device_info'),
  /** Открыть папку журналов в файловом менеджере. */
  logsOpen: () => invoke<void>('logs_open'),
  /** Поставить обновление сейчас; на Windows программа закроется и запустится заново. */
  updateInstall: () => invoke<void>('update_install'),
  /** Версия, которая уже скачана и поставится сама, или null. */
  updateReady: () => invoke<string | null>('update_ready'),
  /** Версия, которую нашла фоновая проверка (или скачанная), или null. */
  updateFound: () => invoke<string | null>('update_found'),
  /** Забрать события группы, пришедшие с прошлого раза (в том числе пока настроек не было). */
  groupNoticesTake: () => invoke<GroupNotices>('group_notices_take'),
  devicesList: () => invoke<GroupDevice[]>('devices_list'),
  /** Кому ушёл новый ключ при последней смене здесь; null — не было. */
  rekeySent: () => invoke<RekeySent | null>('rekey_sent'),
  statsOverview: () => invoke<StatsOverview>('stats_overview'),
  /** `confirmed` — получатели нового ключа, которых человек видел в диалоге;
   *  `alsoRemove` — те, с кого он снял галочку. */
  deviceRemove: (deviceId: string, confirmed: string[], alsoRemove: string[]) =>
    invoke<RekeyResult>('device_remove', { deviceId, confirmed, alsoRemove }),
  groupRekey: (confirmed: string[], remove: string[]) => invoke<RekeyResult>('group_rekey', { confirmed, remove }),
  /** Смена ключа другим устройством, которая ждёт ответа; null — такой нет. */
  groupRekeyOffer: () => invoke<RekeyOffer | null>('group_rekey_offer'),
  /** «Перейти»: принять новый ключ. */
  groupRekeyAccept: () => invoke<void>('group_rekey_accept'),
  /** «Это не я»: не переходить, устройство помечается исключённым. */
  groupRekeyDecline: () => invoke<void>('group_rekey_decline'),
  /** После исключения: снять отметку и снова запустить синхронизацию. */
  groupRetry: () => invoke<void>('group_retry'),
  copyQuietly: (text: string) => invoke<void>('copy_quietly', { text }),
  /** Сколько места занимает кэш скачанных файлов, байт. */
  cacheSize: () => invoke<number>('cache_size'),
  /** Удалить скачанные копии, кроме тех, что качаются сейчас. */
  cacheClear: () => invoke<CacheCleared>('cache_clear'),
  editImage: (id: string) => invoke<void>('editor_open', { id }),
  /** Какую картинку показывать редактору: последний запрошенный id. */
  editorPending: () => invoke<string | null>('editor_pending'),
  linkPreview: (url: string) => invoke<LinkCard>('link_preview', { url }),
  filePreview: (path: string) => invoke<FilePreview>('file_preview', { path }),
  /** Предпросмотр закрыт: файл больше не отдаётся протоколу. */
  filePreviewClose: (token: string) => invoke<void>('file_preview_close', { token }),
  /** Скачать файлы записи с другого устройства без вставки. Прогресс идёт событиями. */
  filesDownload: (id: string) => invoke<void>('files_download', { id }),
  /** Открыть папку из истории (свою или скачанную) в файловом менеджере. */
  folderOpen: (path: string) => invoke<void>('folder_open', { path }),
  transfers: () => invoke<Transfer[]>('transfers'),
  /** Хранилище файлов группы: настройки без секретов. */
  storageGet: () => invoke<StorageState>('storage_get'),
  /** Сохранить настройки хранилища: уйдут всем устройствам группы. */
  storageSave: (form: StorageForm) => invoke<StorageState>('storage_save', { form }),
  storageProbe: (form: StorageForm) => invoke<ProbeResult>('storage_probe', { form }),
  /** Есть ли у устройства ключ администратора сервера; `stale` — ключ был, но сервер его не принял (сменили). */
  adminState: () => invoke<{ has_key: boolean; stale: boolean }>('admin_state'),
  /** Новый код приглашения в ту же группу (после смены токена relay): группа и ключи остаются. */
  syncUpdateInvite: (code: string) => invoke<void>('sync_update_invite', { code }),
  /** Стать админом группы самому (нужен ключ администратора сервера). */
  groupAdminClaim: () => invoke<void>('group_admin_claim'),
  /** «Я администратор сервера»: проверить код cwserver2 на сервере и сохранить ключ. */
  adminClaim: (code: string) => invoke<void>('admin_claim', { code }),
  /** Забыть ключ администратора на этом устройстве. */
  adminForget: () => invoke<void>('admin_forget'),
  serverSettings: () => invoke<ServerSetting[]>('server_settings_get'),
  serverSettingsSet: (changes: SettingChange[]) => invoke<ServerSetting[]>('server_settings_set', { changes }),
  serverSummary: () => invoke<ServerSummary>('server_summary'),
  serverGroups: () => invoke<ServerGroups>('server_groups'),
  /** Удалить группу сервера целиком: возвращает список после удаления. */
  serverGroupDelete: (groupId: string) => invoke<ServerGroup[]>('server_group_delete', { groupId }),
  /** Задать имя группы сервера (пустое — снять): возвращает список после правки. */
  setServerGroupName: (groupId: string, name: string) => invoke<ServerGroup[]>('set_server_group_name', { groupId, name }),
  /** Коды создания группы (clipwire/11). */
  serverInvites: () => invoke<GroupInvites>('server_invites'),
  /** Выпустить код создания группы: код возвращается один раз. */
  serverInviteCreate: (label: string, ttlHours: number) => invoke<InviteCreated>('server_invite_create', { label, ttlHours }),
  /** Отозвать неиспользованный код: возвращает список после отзыва. */
  serverInviteRevoke: (id: number) => invoke<GroupInvite[]>('server_invite_revoke', { id }),
  /** Сменить токен relay: все устройства отключатся и войдут по новому коду приглашения. */
  serverRotateRelayToken: () => invoke<RelayRotated>('server_rotate_relay_token'),
  /** Сменить ключ администратора: возвращает новый код сервера. */
  serverRotateAdminKey: () => invoke<string>('server_rotate_admin_key'),
  groupAdmin: () => invoke<GroupAdmin>('group_admin'),
  /** Передать роль админа группы другому устройству. */
  deviceMakeAdmin: (deviceId: string) => invoke<void>('device_make_admin', { deviceId }),
  deviceGrantAdmin: (deviceId: string) => invoke<GroupAdmin>('device_grant_admin', { deviceId }),
  deviceRevokeAdmin: (deviceId: string) => invoke<GroupAdmin>('device_revoke_admin', { deviceId }),
  /** Команда запуска моста MCP для конфигов ИИ-клиентов. */
  aiBridgeCommand: () => invoke<AiBridgeCommand>('ai_bridge_command'),
  /** Вопрос, который сейчас ждёт ответа в окне согласия; null — вопросов нет. */
  consentPending: () => invoke<ConsentDto | null>('consent_pending'),
  consentAnswer: (id: string, choice: ConsentChoice) => invoke<void>('consent_answer', { id, choice }),
  /** Последние `limit` обращений ИИ-инструментов (журнал). */
  aiLog: (limit: number) => invoke<AiLogEntry[]>('ai_log', { limit }),
  aiLogClear: () => invoke<void>('ai_log_clear'),
  /**
   * Доступ запомненного ИИ-клиента и «забыть клиента». Список клиентов
   * save_settings не меняет: новое состояние приходит событием settings-changed.
   */
  aiClientAccess: (name: string, program: string | null, access: AiAccess) =>
    invoke<void>('ai_client_access', { name, program, access }),
  aiClientRemove: (name: string, program: string | null) => invoke<void>('ai_client_remove', { name, program }),
}
