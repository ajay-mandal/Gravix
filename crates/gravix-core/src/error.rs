use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Stable, machine-readable error category. The frontend switches on this;
/// `CoreError::message` is for humans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ErrorCode {
    /// Not a valid http(s) URL.
    InvalidUrl,
    /// yt-dlp has no extractor for this link (e.g. a plain file link; handled by a later phase).
    UnsupportedUrl,
    /// Private, removed, region-blocked or otherwise unavailable media.
    Unavailable,
    /// The site wants a login, age confirmation or bot check (try cookies from a browser).
    LoginRequired,
    /// Live streams are not supported yet.
    LiveStream,
    /// The link is a playlist; fetch metadata and start each entry instead.
    PlaylistNotSupported,
    /// DNS, connection, timeout or server errors.
    Network,
    /// HTTP 403 from the media host.
    Forbidden,
    /// The requested format does not exist for this media.
    FormatUnavailable,
    /// No space left on the destination disk.
    DiskFull,
    /// yt-dlp (or ffmpeg when needed) could not be found.
    ToolMissing,
    /// No download with that id.
    NotFound,
    /// The action is not allowed in the download's current state.
    InvalidState,
    /// Invalid settings value.
    InvalidSettings,
    /// The operation took too long.
    Timeout,
    /// Local database error.
    Storage,
    /// Local file-system error.
    Io,
    /// Anything else; see the message.
    Unknown,
}

/// The single error type returned by every core operation and Tauri command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, thiserror::Error)]
#[error("{message}")]
#[ts(export)]
pub struct CoreError {
    pub code: ErrorCode,
    pub message: String,
}

impl CoreError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    pub fn not_found(id: &str) -> Self {
        Self::new(ErrorCode::NotFound, format!("no download with id {id}"))
    }

    pub fn invalid_state(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidState, msg)
    }
}

impl From<rusqlite::Error> for CoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::new(ErrorCode::Storage, e.to_string())
    }
}

impl From<serde_json::Error> for CoreError {
    fn from(e: serde_json::Error) -> Self {
        Self::new(ErrorCode::Storage, format!("serialization error: {e}"))
    }
}

impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        let code = if e.raw_os_error() == Some(libc::ENOSPC) {
            ErrorCode::DiskFull
        } else {
            ErrorCode::Io
        };
        Self::new(code, e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, CoreError>;
