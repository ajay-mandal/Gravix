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
    /// The site's TLS certificate was refused (self-signed, expired, another
    /// site's). Starting the download again with `ignoreCertificateErrors`
    /// gets past it; never retried on its own.
    Certificate,
    /// The site asked for a user name and password (HTTP Basic auth) and
    /// none is saved for it, or it refused the saved one. `CoreError::origin`
    /// names the site: save a login for it, then retry.
    CredentialsRequired,
    /// The manual proxy wants a user name and password and none is saved for
    /// it, or it refused the saved one: save a proxy login, then retry.
    ProxyLoginRequired,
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
    /// Another Gravix process is using this data folder.
    Busy,
    /// Anything else; see the message.
    Unknown,
}

/// The single error type returned by every core operation and Tauri command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, thiserror::Error)]
#[error("{message}")]
#[ts(export)]
pub struct CoreError {
    /// What went wrong, for code.
    pub code: ErrorCode,
    /// What went wrong, for people.
    pub message: String,
    /// The site (`https://host[:port]`) a `credentials_required` error is
    /// about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub origin: Option<String>,
}

impl CoreError {
    /// Builds an error from a code and a human-readable message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            origin: None,
        }
    }

    /// `CredentialsRequired` for a site.
    pub(crate) fn credentials_required(origin: String, message: impl Into<String>) -> Self {
        Self {
            origin: Some(origin),
            ..Self::new(ErrorCode::CredentialsRequired, message)
        }
    }

    /// `NotFound` for a download id.
    pub fn not_found(id: &str) -> Self {
        Self::new(ErrorCode::NotFound, format!("no download with id {id}"))
    }

    /// `InvalidState` with an explanation.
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

/// Result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, CoreError>;

#[cfg(test)]
mod tests {
    use super::*;

    mod from_io_error {
        use super::*;

        #[test]
        fn maps_no_space_left_to_disk_full() {
            let err = CoreError::from(std::io::Error::from_raw_os_error(libc::ENOSPC));

            assert_eq!(err.code, ErrorCode::DiskFull);
        }

        #[test]
        fn maps_other_errors_to_io() {
            let err = CoreError::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied));

            assert_eq!(err.code, ErrorCode::Io);
        }
    }

    #[test]
    fn serializes_as_code_and_message_object() {
        let err = CoreError::new(ErrorCode::NotFound, "gone");

        let json = serde_json::to_string(&err).unwrap();

        assert_eq!(json, r#"{"code":"not_found","message":"gone"}"#);
    }
}
