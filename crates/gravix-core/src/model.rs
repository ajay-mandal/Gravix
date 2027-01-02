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
    /// Stopped by the user or by an app restart; partial data is kept.
    Paused,
    /// The file is in the destination folder.
    Completed,
    /// yt-dlp failed; see `Download::error`.
    Failed,
    /// Stopped by the user; partial data deleted.
    Canceled,
}

impl DownloadState {
    /// A yt-dlp process is (or is about to be) running for this download.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Downloading | Self::Processing)
    }

    /// No further work happens unless the user resumes or retries.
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

/// What a download is, from its file's extension (XDM's categories).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum Category {
    /// Text, office files, web pages, source code.
    Documents,
    /// Archives: zip, 7z, rar, tar, gz, …
    Compressed,
    /// Audio files.
    Music,
    /// Installers, disk images and programs: dmg, pkg, exe, …
    Programs,
    /// Video files.
    Videos,
    /// Anything else, or no extension.
    Other,
}

/// A folder per category, used when `Settings::sort_by_category` is on. An
/// unset (or blank) one is `<base>/<Category>`, and `other`'s is the base
/// itself; the base is the download's folder (`downloadDir` when it started).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct CategoryFolders {
    /// Default `<base>/Documents`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub documents: Option<String>,
    /// Default `<base>/Compressed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub compressed: Option<String>,
    /// Default `<base>/Music`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub music: Option<String>,
    /// Default `<base>/Programs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub programs: Option<String>,
    /// Default `<base>/Videos`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub videos: Option<String>,
    /// Default: the base itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub other: Option<String>,
}

/// How downloads reach the network: file downloads, probes and yt-dlp alike.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "mode", rename_all = "camelCase")]
#[ts(export)]
pub enum ProxySetting {
    /// The proxy set in the system's network settings, if any.
    #[default]
    System,
    /// Always connect directly.
    None,
    /// This proxy: `http://`, `https://`, `socks5://` or `socks5h://` (the proxy
    /// resolves host names) with a host and a port, e.g. `socks5h://127.0.0.1:1080`.
    /// A user name or password in the URL is refused: they are the proxy's
    /// login, saved apart (`Manager::save_proxy_credentials`).
    Manual {
        /// The proxy's URL.
        url: String,
    },
}

impl ProxySetting {
    /// yt-dlp's `--proxy` value: absent for the system's, empty for none.
    /// Trimmed, as the HTTP client reads it.
    pub(crate) fn yt_dlp_value(&self) -> Option<&str> {
        match self {
            Self::System => None,
            Self::None => Some(""),
            Self::Manual { url } => Some(url.trim()),
        }
    }
}

/// What to download. Resolved to a concrete yt-dlp format on first start, and
/// that resolution (`Download::resolved_format`) is reused on resume.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export)]
pub enum FormatChoice {
    /// Best H.264 + AAC MP4 that plays everywhere (QuickTime, Windows); up to 1080p on YouTube.
    #[default]
    Default,
    /// Highest quality available (may be VP9/AV1; MP4 when possible, else MKV).
    Best,
    /// Best quality not taller than `height` pixels, preferring MP4/H.264.
    MaxHeight {
        /// Maximum video height in pixels.
        height: u32,
    },
    /// Audio only.
    AudioOnly {
        /// Output audio format.
        format: AudioFormat,
    },
    /// An exact yt-dlp format id from `MediaInfo::formats`, e.g. `"137+140"` or `"22"`.
    /// A format without audio is merged with the best audio stream.
    FormatId {
        /// yt-dlp format id.
        id: String,
    },
}

/// Which downloader handles a download, decided by the first request to the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum DownloadKind {
    /// A page or stream, downloaded by yt-dlp.
    Media,
    /// A plain file, downloaded by Gravix's segmented engine.
    File,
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
    /// File name without extension. Defaults to `"<title> [<id>]"` for media,
    /// and to the server's name for files (whose extension is kept).
    #[ts(optional)]
    pub filename: Option<String>,
    /// This download's own speed limit in KiB/s (files only); 0 or absent = none.
    #[ts(optional)]
    pub speed_limit: Option<u64>,
    /// Accept any TLS certificate for this download (self-signed, expired,
    /// another site's), as after a `certificate` error. Kept with the download.
    #[ts(optional)]
    pub ignore_certificate_errors: Option<bool>,
    /// "Download later": add it to the download queue, paused, instead of
    /// starting it. It runs when the queue is started, or when resumed.
    #[ts(optional)]
    pub later: Option<bool>,
}

/// The one download queue ("Download later"), as `Download::queue` names it.
pub const DEFAULT_QUEUE: &str = "default";

/// One download, as stored and as shown in the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Download {
    /// Gravix's own id (UUID v4).
    pub id: String,
    /// The URL the user pasted (never an expiring media or redirect URL).
    pub url: String,
    /// `null` until the first start has probed the URL.
    pub kind: Option<DownloadKind>,
    /// Media title, known once metadata is resolved.
    pub title: Option<String>,
    /// Thumbnail image URL.
    pub thumbnail: Option<String>,
    /// yt-dlp extractor name, e.g. "Youtube", "Vimeo".
    pub extractor: Option<String>,
    /// The site's id for the media (e.g. YouTube video id).
    pub media_id: Option<String>,
    /// Seconds.
    pub duration: Option<f64>,
    /// What the user asked for.
    pub format: FormatChoice,
    /// Concrete yt-dlp format picked on first start, e.g. "137+140".
    pub resolved_format: Option<String>,
    /// Destination folder.
    pub output_dir: String,
    /// User-chosen file name without extension, if any.
    pub filename: Option<String>,
    /// This download's own speed limit in KiB/s, on top of the global one;
    /// 0 = none. Files only; yt-dlp downloads are not limited.
    #[serde(default)]
    pub speed_limit: u64,
    /// Accept any TLS certificate (`DownloadOptions::ignore_certificate_errors`).
    #[serde(default)]
    pub ignore_certificate_errors: bool,
    /// From the file's extension; `null` until the file name is known (a file
    /// once the server answers, media once yt-dlp finishes).
    #[serde(default)]
    pub category: Option<Category>,
    /// No `outputDir` was given and the folder isn't chosen yet: it is picked
    /// from the category once the file name is known (`outputDir` is the base
    /// until then), then this turns false.
    #[serde(default)]
    pub folder_pending: bool,
    /// The queue it was added to (`"default"`, the only one), or `null`. A
    /// started queue runs its paused and failed members one at a time.
    #[serde(default)]
    pub queue: Option<String>,
    /// Final file, set when completed.
    pub file_path: Option<String>,
    /// Lifecycle state.
    pub state: DownloadState,
    /// Why the download failed (only in `failed`).
    pub error: Option<CoreError>,
    /// Bytes downloaded across all streams.
    pub downloaded_bytes: u64,
    /// May be an estimate (HLS/DASH) or unknown.
    pub total_bytes: Option<u64>,
    /// Files only: `false` when the server can't resume, so pausing or an
    /// interruption starts the download over. `null` for media or before the first start.
    pub resumable: Option<bool>,
    /// Unix epoch milliseconds.
    pub created_at: i64,
    /// Unix epoch milliseconds of the last change.
    pub updated_at: i64,
    /// Unix epoch milliseconds when it completed.
    pub completed_at: Option<i64>,
}

#[cfg(test)]
impl Download {
    /// A minimal download for tests.
    pub(crate) fn sample(id: &str, created_at: i64, state: DownloadState) -> Self {
        Self {
            id: id.into(),
            url: "https://e.com/v".into(),
            kind: None,
            title: None,
            thumbnail: None,
            extractor: None,
            media_id: None,
            duration: None,
            format: FormatChoice::Default,
            resolved_format: None,
            output_dir: "/tmp".into(),
            filename: None,
            speed_limit: 0,
            ignore_certificate_errors: false,
            category: None,
            folder_pending: false,
            queue: None,
            file_path: None,
            state,
            error: None,
            downloaded_bytes: 0,
            total_bytes: None,
            resumable: None,
            created_at,
            updated_at: created_at,
            completed_at: None,
        }
    }
}

/// Live progress for one active download, delivered in batches (~4 per second).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ProgressUpdate {
    /// Download id.
    pub id: String,
    /// `downloading` or `processing`.
    pub state: DownloadState,
    /// Bytes downloaded across all streams.
    pub downloaded_bytes: u64,
    /// Expected total across all streams, when known.
    pub total_bytes: Option<u64>,
    /// 0–100 across all streams of the download.
    pub percent: Option<f64>,
    /// Bytes per second.
    pub speed: Option<f64>,
    /// Seconds remaining.
    pub eta: Option<u64>,
    /// 1-based index of the stream being downloaded (video and audio are separate streams).
    pub stream_index: u32,
    /// Number of streams (1 for a single file, 2 for video + audio).
    pub stream_count: u32,
    /// Files only: open connections. `null` for media.
    pub connections: Option<u32>,
    /// Files only: the segments in file order, for the segment map. `null` for media.
    pub segments: Option<Vec<SegmentProgress>>,
}

/// One segment of a file download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SegmentProgress {
    /// First byte.
    pub start: u64,
    /// One past the last byte; `null` while the file's length is unknown.
    pub end: Option<u64>,
    /// Bytes on disk from `start`.
    pub written: u64,
    /// A connection is downloading it now.
    pub active: bool,
}

/// Events pushed by the core. The Tauri layer re-emits each variant under its
/// own event name (see `gravix_core::events`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(export)]
pub enum CoreEvent {
    /// A download was added or changed state / metadata.
    DownloadUpdated {
        /// The download's new state.
        download: Box<Download>,
    },
    /// A download was removed from the list.
    DownloadRemoved {
        /// Id of the removed download.
        id: String,
    },
    /// Batched progress for active downloads.
    Progress {
        /// One entry per download that changed since the last batch.
        updates: Vec<ProgressUpdate>,
    },
    /// The download queue was started or stopped.
    QueueChanged {
        /// Whether it now runs its members.
        running: bool,
    },
}

/// User settings, persisted in the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct Settings {
    /// Where finished files go unless a download says otherwise.
    pub download_dir: String,
    /// Downloads running at once, 1–10.
    pub max_concurrent: u32,
    /// Connections per file download, 1–32.
    pub max_segments: u32,
    /// Seconds a file download's connection may stay silent before it is
    /// dropped and retried (XDM's "timeout"), 0–3600; 0 = never. A change
    /// applies from each download's next start. yt-dlp gets it as
    /// `--socket-timeout`; it has no "never", so 0 gives it a day.
    pub network_timeout: u32,
    /// Total download speed limit in KiB/s across all file downloads; 0 = no limit.
    /// Applies at once to running downloads. yt-dlp downloads are not limited.
    pub speed_limit: u64,
    /// A finished download replaces a file of the same name instead of taking
    /// a numbered name (XDM's "overwrite existing file").
    pub overwrite_existing: bool,
    /// Keep the Mac from idle sleep while any download runs (XDM's "keep the
    /// system awake"). The display may still sleep.
    pub prevent_sleep: bool,
    /// The proxy for every download. A change applies from each download's next start.
    pub proxy: ProxySetting,
    /// Put each download without an `outputDir` of its own in its category's
    /// folder ([`CategoryFolders`]), chosen once its file name is known. Off:
    /// everything goes to `downloadDir` (XDM's "force single folder").
    pub sort_by_category: bool,
    /// The folders `sort_by_category` uses; each set one must be absolute.
    pub category_folders: CategoryFolders,
    /// Used when `start_download` gets no format.
    pub default_format: FormatChoice,
    /// Pass the browser's cookies to yt-dlp ("chrome", "firefox", "safari", "brave", "edge"),
    /// for sites that need a login or a bot check. `null` = off.
    pub cookies_from_browser: Option<String>,
    /// yt-dlp location override (otherwise found automatically).
    pub yt_dlp_path: Option<String>,
    /// ffmpeg location override.
    pub ffmpeg_path: Option<String>,
    /// Deno location override.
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
            max_segments: 8,
            network_timeout: 60,
            speed_limit: 0,
            overwrite_existing: false,
            prevent_sleep: true,
            proxy: ProxySetting::System,
            sort_by_category: false,
            category_folders: CategoryFolders::default(),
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
    /// Absolute path of the executable.
    pub path: String,
    /// Reported version, if it answered `--version` in time.
    pub version: Option<String>,
}

/// Which external tools were found. yt-dlp is required; ffmpeg is needed to
/// merge video+audio and for MP3; deno is needed for full YouTube support.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ToolsStatus {
    /// yt-dlp, required.
    pub yt_dlp: Option<ToolInfo>,
    /// ffmpeg, for merging and audio conversion.
    pub ffmpeg: Option<ToolInfo>,
    /// Deno, for YouTube's JavaScript challenges.
    pub deno: Option<ToolInfo>,
    /// True when downloads can run (yt-dlp found).
    pub ready: bool,
}

/// Whether a newer yt-dlp is out (`check_yt_dlp_update`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct YtDlpUpdate {
    /// The latest release's version, e.g. "2026.12.12".
    pub latest: String,
    /// The version of the yt-dlp in use, if one was found and answered.
    pub installed: Option<String>,
    /// True when the yt-dlp in use is the one Gravix installed.
    pub managed: bool,
    /// True when `latest` is newer than `installed`, or none was found:
    /// `install_yt_dlp` would change something.
    pub update_available: bool,
}

/// What a URL points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum MediaKind {
    /// A single video or audio item.
    Video,
    /// Several items; start each entry's URL separately.
    Playlist,
    /// A plain file (see `MediaInfo::file`); no formats.
    File,
}

/// What the server says about a plain file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct FileInfo {
    /// The name it will be saved under (before numbering if taken).
    pub name: String,
    /// Bytes, when the server says.
    pub size: Option<u64>,
    /// The server's Content-Type.
    pub mime_type: Option<String>,
    /// Several connections and resume work.
    pub resumable: bool,
}

/// One downloadable format reported by yt-dlp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct MediaFormat {
    /// Pass to `FormatChoice::FormatId`.
    pub format_id: String,
    /// File extension, e.g. "mp4", "webm", "m4a".
    pub ext: String,
    /// Pixels.
    pub width: Option<u32>,
    /// Pixels.
    pub height: Option<u32>,
    /// Frames per second.
    pub fps: Option<f64>,
    /// Video codec, absent for audio-only formats.
    pub vcodec: Option<String>,
    /// Audio codec, absent for video-only formats.
    pub acodec: Option<String>,
    /// Contains a video stream.
    pub has_video: bool,
    /// Contains an audio stream.
    pub has_audio: bool,
    /// Exact size when known, otherwise yt-dlp's estimate.
    pub filesize: Option<u64>,
    /// Total bitrate, kbit/s.
    pub tbr: Option<f64>,
    /// Transfer protocol, e.g. "https", "m3u8_native".
    pub protocol: Option<String>,
    /// yt-dlp's label, e.g. "1080p", "medium".
    pub note: Option<String>,
}

/// An entry of a playlist (flat: no per-entry formats).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlaylistEntry {
    /// The site's id for the entry.
    pub id: Option<String>,
    /// Entry title, if the flat listing has it.
    pub title: Option<String>,
    /// Page URL to pass to `start_download`.
    pub url: String,
    /// Seconds.
    pub duration: Option<f64>,
}

/// Result of `fetch_metadata`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct MediaInfo {
    /// Single item or playlist.
    pub kind: MediaKind,
    /// The site's id.
    pub id: Option<String>,
    /// Title.
    pub title: Option<String>,
    /// Uploader or channel name.
    pub uploader: Option<String>,
    /// Seconds.
    pub duration: Option<f64>,
    /// Thumbnail image URL.
    pub thumbnail: Option<String>,
    /// Canonical page URL.
    pub webpage_url: String,
    /// yt-dlp extractor name.
    pub extractor: Option<String>,
    /// A live stream (not downloadable in phase 1).
    pub is_live: bool,
    /// Empty for playlists.
    pub formats: Vec<MediaFormat>,
    /// Distinct video heights, highest first (for "max height" choices).
    pub heights: Vec<u32>,
    /// Empty for single videos.
    pub entries: Vec<PlaylistEntry>,
    /// Set when `kind` is `file`.
    pub file: Option<FileInfo>,
}
