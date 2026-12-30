//! Последний выпуск, в котором менялся сервер.
//!
//! Подсказка в «О программе»: сервер работает и протокол у него тот же, но
//! образ старый. Плашка по протоколу (`proto::server_outdated`) такие выпуски
//! не замечает. Записано в самой программе, а не в `latest.json`: клиент
//! последней версии этот файл уже не получает, а подсказка нужна как раз ему.
//!
//! Менять вместе с тегом, у которого есть метка `recommended`, если в выпуске
//! менялся сервер. Забытую правку не пропустит `.github/scripts/server_release.py`.

use crate::i18n::tr;
use clipwire_core::proto::version_older;

pub const VERSION: &str = "0.13.0";

/// Зачем обновлять. Перевод — в `i18n_en.rs`.
pub fn reason() -> &'static str {
    tr("заметки, общие для всех устройств группы")
}

/// Стоит ли обновить сервер версии `server`. Сервер без версии (старше 0.4.0)
/// ловит проверка протокола.
pub fn advised(server: Option<&str>) -> bool {
    server.is_some_and(|v| version_older(v, VERSION))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advises_only_older_servers() {
        assert!(advised(Some("0.12.0")));
        assert!(!advised(Some(VERSION)));
        // Сервер новее: выпуск без изменений сервера или клиент отстал.
        assert!(!advised(Some("99.0.0")));
        assert!(!advised(None));
    }

    /// Выпуск из будущего просил бы обновить сервер до образа, которого нет.
    #[test]
    fn release_exists() {
        assert!(!version_older(crate::sync::CLIENT_VERSION, VERSION));
    }
}
