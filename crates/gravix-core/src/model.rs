//! Data types shared by the core, the CLI, the Tauri commands and (via ts-rs)
//! the TypeScript frontend. All JSON is camelCase.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::CoreError;

/// Lifecycle of a download.
///
/// `queued → starting → downloading → processing → completed`, with
/// `paused`, `failed` and `canceled` as exits. `paused` and `failed` can be
/// resumed (partial data kept); `failed` and `canceled` can be retried (fresh start).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum DownloadState {
    /// Waiting for a free slot (max concurrent downloads).
    Queued,
    /// yt-dlp launched, extracting the page before bytes flow.
    Starting,
    /// Media bytes are being downloaded.
    Downloading,
    /// All streams downloaded; merging / converting with ffmpeg.
    Processing,
    Paused,
    Completed,
    Failed,
    Canceled,
}

impl DownloadState {
    /// A yt-dlp process is (or is about to be) running for this download.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Downloading | Self::Processing)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }
}

/// Audio-only output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum AudioFormat {
    /// Best audio stream as-is (usually m4a or webm/opus), no re-encoding.
    Best,
    /// AAC in .m4a (re-encoded only if the source is not AAC).
    M4a,
    /// MP3 (always re-encoded with ffmpeg).
    Mp3,
}

/// What to download. Resolved to a concrete yt-dlp format on first start, and
/// that resolution (`Download::resolved_format`) is reused on resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export)]
pub enum FormatChoice {
    /// Best H.264 + AAC MP4 that plays everywhere (QuickTime, Windows); up to 1080p on YouTube.
    Default,
    /// Highest quality available (may be VP9/AV1; MP4 when possible, else MKV).
    Best,
    /// Best quality not taller than `height` pixels, preferring MP4/H.264.
    MaxHeight { height: u32 },
    /// Audio only.
    AudioOnly { format: AudioFormat },
    /// An exact yt-dlp format id from `MediaInfo::formats`, e.g. `"137+140"` or `"22"`.
    FormatId { id: String },
}

impl Default for FormatChoice {
    fn default() -> Self {
        Self::Default
    }
}

/// Optional parameters for `start_download`. Everything has a sensible default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct DownloadOptions {
    /// Defaults to `Settings::default_format`.
    #[ts(optional)]
    pub format: Option<FormatChoice>,
    /// Destination folder. Defaults to `Settings::download_dir`.
    #[ts(optional)]
    pub output_dir: Option<String>,
    /// File name without extension. Defaults to `"<title> [<id>]"`.
    #[ts(optional)]
    pub filename: Option<String>,
}

/// One download, as stored and as shown in the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Download {
    pub id: String,
    /// The page URL the user pasted (never the expiring media URL).
    pub url: String,
    pub title: Option<String>,
    pub thumbnail: Option<String>,
    /// yt-dlp extractor name, e.g. "Youtube", "Vimeo".
    pub extractor: Option<String>,
    /// The site's id for the media (e.g. YouTube video id).
    pub media_id: Option<String>,
    /// Seconds.
    pub duration: Option<f64>,
    pub format: FormatChoice,
    /// Concrete yt-dlp format picked on first start, e.g. "137+140".
    pub resolved_format: Option<String>,
    pub output_dir: String,
    pub filename: Option<String>,
    /// Final file, set when completed.
    pub file_path: Option<String>,
    pub state: DownloadState,
    pub error: Option<CoreError>,
    pub downloaded_bytes: u64,
    /// May be an estimate (HLS/DASH) or unknown.
    pub total_bytes: Option<u64>,
    /// Unix epoch milliseconds.
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
}

/// Live progress for one active download, delivered in batches (~4 per second).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProgressUpdate {
    pub id: String,
    pub state: DownloadState,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    /// 0–100 across all streams of the download.
    pub percent: Option<f64>,
    /// Bytes per second.
    pub speed: Option<f64>,
    /// Seconds remaining.
    pub eta: Option<u64>,
    /// 1-based index of the stream being downloaded (video and audio are separate streams).
    pub stream_index: u32,
    pub stream_count: u32,
}

/// Events pushed by the core. The Tauri layer re-emits each variant under its
/// own event name (see `gravix_core::events`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(export)]
pub enum CoreEvent {
    /// A download was added or changed state / metadata.
    DownloadUpdated { download: Download },
    /// A download was removed from the list.
    DownloadRemoved { id: String },
    /// Batched progress for active downloads.
    Progress { updates: Vec<ProgressUpdate> },
}

/// User settings, persisted in the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct Settings {
    pub download_dir: String,
    /// 1–10.
    pub max_concurrent: u32,
    pub default_format: FormatChoice,
    /// Pass the browser's cookies to yt-dlp ("chrome", "firefox", "safari", "brave", "edge"),
    /// for sites that need a login or a bot check. `null` = off.
    pub cookies_from_browser: Option<String>,
    /// Override tool locations (otherwise found automatically).
    pub yt_dlp_path: Option<String>,
    pub ffmpeg_path: Option<String>,
    pub deno_path: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        let download_dir = dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".into());
        Self {
            download_dir,
            max_concurrent: 3,
            default_format: FormatChoice::Default,
            cookies_from_browser: None,
            yt_dlp_path: None,
            ffmpeg_path: None,
            deno_path: None,
        }
    }
}

/// A located external tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ToolInfo {
    pub path: String,
    pub version: Option<String>,
}

/// Which external tools were found. yt-dlp is required; ffmpeg is needed to
/// merge video+audio and for MP3; deno is needed for full YouTube support.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ToolsStatus {
    pub yt_dlp: Option<ToolInfo>,
    pub ffmpeg: Option<ToolInfo>,
    pub deno: Option<ToolInfo>,
    /// True when downloads can run (yt-dlp found).
    pub ready: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum MediaKind {
    Video,
    Playlist,
}

/// One downloadable format reported by yt-dlp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct MediaFormat {
    pub format_id: String,
    pub ext: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub has_video: bool,
    pub has_audio: bool,
    /// Exact size when known, otherwise yt-dlp's estimate.
    pub filesize: Option<u64>,
    /// Total bitrate, kbit/s.
    pub tbr: Option<f64>,
    pub protocol: Option<String>,
    pub note: Option<String>,
}

/// An entry of a playlist (flat: no per-entry formats).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlaylistEntry {
    pub id: Option<String>,
    pub title: Option<String>,
    pub url: String,
    pub duration: Option<f64>,
}

/// Result of `fetch_metadata`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct MediaInfo {
    pub kind: MediaKind,
    pub id: Option<String>,
    pub title: Option<String>,
    pub uploader: Option<String>,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    pub webpage_url: String,
    pub extractor: Option<String>,
    pub is_live: bool,
    /// Empty for playlists.
    pub formats: Vec<MediaFormat>,
    /// Distinct video heights, highest first (for "max height" choices).
    pub heights: Vec<u32>,
    /// Empty for single videos.
    pub entries: Vec<PlaylistEntry>,
}
