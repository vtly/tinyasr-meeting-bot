//! telemost-bot — портативный бот для Яндекс Телемоста, Microsoft Teams и Nextcloud Talk на Rust:
//! запись встречи, расшифровка по спикерам моделью TinyASR и сохранение результата в Markdown/JSON.

pub mod asr;
pub mod browser;
pub mod diarize;
pub mod pipeline;
pub mod recorder;
pub mod session;
pub mod telemost;
pub mod transcript;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
