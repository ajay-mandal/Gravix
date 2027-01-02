//! Gravix core: download media pages with yt-dlp and plain files with its
//! own segmented HTTP engine, track progress, persist state in SQLite. No Tauri dependency; the desktop app and the `gravix` CLI
//! are thin layers over [`Manager`].
//!
//! ```no_run
//! # async fn demo() -> gravix_core::Result<()> {
//! use gravix_core::{DownloadOptions, Manager};
//!
//! let manager = Manager::open(std::path::Path::new("/tmp/gravix-data")).await?;
//! let mut events = manager.subscribe();
//! let download = manager.start_download("https://www.youtube.com/watch?v=jNQXAC9IVRw", DownloadOptions::default()).await?;
//! while let Ok(event) = events.recv().await {
//!     println!("{event:?}");
//! }
//! # let _ = download;
//! # Ok(())
//! # }
//! ```

#![warn(missing_docs)]

mod categories;
mod credentials;
mod error;
mod http;
mod launch;
mod lifecycle;
mod manager;
mod model;
mod process;
mod progress;
mod store;
mod tools;
mod url;
mod ytdlp;

/// The fault-injecting HTTP server, shared with the integration tests.
#[cfg(test)]
#[path = "../tests/support/server.rs"]
mod test_server;
#[cfg(test)]
#[path = "../tests/support/tls.rs"]
mod test_tls;

pub use error::{CoreError, ErrorCode, Result};
pub use launch::LaunchRequest;
pub use manager::{Manager, read_downloads};
pub use model::{
    AudioFormat, Category, CategoryFolders, CoreEvent, DEFAULT_QUEUE, Download, DownloadKind,
    DownloadOptions, DownloadState, FileInfo, FormatChoice, MediaFormat, MediaInfo, MediaKind, PlaylistEntry,
    ProgressUpdate, ProxySetting, SegmentProgress, Settings, ToolInfo, ToolsStatus, YtDlpUpdate,
};

/// Event names the desktop app emits to the frontend, one per [`CoreEvent`] variant.
pub mod events {
    /// Payload: [`crate::Download`]. Added, changed state, metadata resolved, finished.
    pub const DOWNLOAD_UPDATED: &str = "gravix://download-updated";
    /// Payload: `{ id }`. Removed from the list.
    pub const DOWNLOAD_REMOVED: &str = "gravix://download-removed";
    /// Payload: [`crate::ProgressUpdate`]`[]`, at most every 250 ms.
    pub const PROGRESS: &str = "gravix://progress";
    /// Payload: `{ running }`. The download queue was started or stopped.
    pub const QUEUE_CHANGED: &str = "gravix://queue-changed";
}
