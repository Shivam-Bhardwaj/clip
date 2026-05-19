//! Centralised error type. Modules return `Result<T, Error>` at their
//! library boundaries; the binary collapses everything into `anyhow::Error`
//! at the top level.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("portal: {0}")]
    Portal(String),

    #[error("pipewire: {0}")]
    PipeWire(String),

    #[error("ffmpeg: {0}")]
    Ffmpeg(String),

    #[error("evdev: {0}")]
    Evdev(String),

    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),

    #[error("config: {0}")]
    Config(String),

    #[error("invariant: {0}")]
    Invariant(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<pipewire::Error> for Error {
    fn from(e: pipewire::Error) -> Self {
        Error::PipeWire(e.to_string())
    }
}

impl From<ffmpeg_next::Error> for Error {
    fn from(e: ffmpeg_next::Error) -> Self {
        Error::Ffmpeg(e.to_string())
    }
}

impl From<ashpd::Error> for Error {
    fn from(e: ashpd::Error) -> Self {
        Error::Portal(e.to_string())
    }
}
