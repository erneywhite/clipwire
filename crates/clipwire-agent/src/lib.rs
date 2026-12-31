//! Клиент Clipwire: движок синхронизации, работа с буфером ОС и состояние.
//! Используется приложением (Tauri) и консольным `clipwire-agent`.

pub mod activity;
pub mod admin;
pub mod ai_access;
pub mod blobs;
pub mod cache;
pub mod clipboard;
pub mod devices;
pub mod exclusions;
pub mod folder;
pub mod group_config;
pub mod history;
pub mod i18n;
pub mod i18n_en;
pub mod image;
pub mod image_file;
pub mod import_send;
pub mod loopguard;
pub mod note_files;
pub mod notes;
pub mod p2p;
#[cfg(target_os = "macos")]
pub mod paste_import;
pub mod pending_deletes;
pub mod pin_files;
pub mod pins;
pub mod push_mark;
pub mod read_budget;
pub mod reminders;
pub mod rich_text;
pub mod secret;
pub mod server_release;
pub mod service;
pub mod settings;
pub mod source_app;
pub mod state;
pub mod storage;
pub mod sync;
pub mod uploaded;
#[cfg(windows)]
pub mod virtual_files;
