//! Typed error boundaries for OpenTunes Desktop.

use thiserror::Error;

/// Unified application error enum across audio, download, library, and provider layers.
#[derive(Debug, Error)]
pub enum AppError {
    #[error("network error: {0}")]
    Network(String),

    #[error("remote returned HTTP {status}: {message}")]
    HttpStatus { status: u16, message: String },

    #[error("stream unavailable: {0}")]
    StreamUnavailable(String),

    #[error("audio decode error: {0}")]
    AudioDecode(String),

    #[error("audio device error: {0}")]
    AudioDevice(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("tagging error: {0}")]
    Tagging(String),

    #[error("validation error: {0}")]
    Validation(String),

    #[error("operation cancelled")]
    Cancelled,

    #[error("not found: {0}")]
    NotFound(String),

    #[error("provider error: {0}")]
    ExternalProvider(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type AppResult<T> = Result<T, AppError>;
