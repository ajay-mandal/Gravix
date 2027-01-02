//! [`Manager`]: the public API. Owns the queue, runs jobs (yt-dlp for pages,
//! the segmented engine for plain files), batches progress, and persists
//! every state change.
//!
//! Each running download has one job task, and that task is the only writer
//! of the download's final state. `pause`, `cancel` and `remove` signal the job
//! and wait for it to finish, so a command and a dying process never race.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::Url;
use tokio::io::BufReader;
use tokio::process::Child;
use tokio::sync::{Mutex, MutexGuard, Notify, RwLock, broadcast, oneshot, watch};

use crate::categories;
use crate::credentials::{Credentials, Logins, parse_origin, proxy_key};
use crate::error::{CoreError, ErrorCode, Result};
use crate::http::engine::{self, FileJob};
use crate::http::{self, Limiter, Probe, Target};
use crate::launch::LaunchRequest;
use crate::lifecycle::{Action, transition_allowed};
use crate::model::{
    Category, CategoryFolders, CoreEvent, DEFAULT_QUEUE, Download, DownloadKind, DownloadOptions,
    DownloadState, FileInfo, FormatChoice, MediaInfo, MediaKind, ProgressUpdate, ProxySetting,
    SegmentProgress, Settings, ToolsStatus, YtDlpUpdate,
};
use crate::process;
use crate::progress::ProgressTracker;
use crate::store::Store;
use crate::tools::ToolPaths;
use crate::url::normalize_link;
use crate::ytdlp::args::{DownloadSpec, FINAL_SUBDIR, download_args, final_name, needs_ffmpeg, stdin_config};
use crate::ytdlp::parse::{Line, classify_error, parse_line};
use crate::ytdlp::{self, install, require_yt_dlp, spawn_error};

const DB_FILE: &str = "gravix.db";
const LOCK_FILE: &str = "gravix.lock";
/// App-managed tools folder, searched before PATH: the yt-dlp Gravix installs.
const BIN_DIR: &str = "bin";
/// Per-download work folders.
const TMP_DIR: &str = "tmp";
const EVENT_CAPACITY: usize = 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// Progress is written to the database at most this often (and on every state change).
const PROGRESS_SAVE_INTERVAL: Duration = Duration::from_secs(2);
const MAX_CONCURRENT_RANGE: std::ops::RangeInclusive<u32> = 1..=10;
const MAX_SEGMENTS_RANGE: std::ops::RangeInclusive<u32> = 1..=32;
/// An hour, in seconds.
const MAX_NETWORK_TIMEOUT: u32 = 3600;

/// Read the download list without opening a [`Manager`]: no lock, no crash
/// recovery, never touches running jobs. For `gravix list` while the owner runs.
///
/// # Errors
/// `Storage` when the database exists but can't be read.
pub fn read_downloads(data_dir: &Path) -> Result<Vec<Download>> {
    let path = data_dir.join(DB_FILE);
    if !path.exists() {
        return Ok(Vec::new());
    }
    Store::open_read_only(&path)?.list()
}

/// The download manager. Cheap to clone; all clones share one state.
#[derive(Clone)]
pub struct Manager {
    inner: Arc<Inner>,
}

struct Inner {
    data_dir: PathBuf,
    store: Store,
    settings: RwLock<Settings>,
    tools: RwLock<ToolPaths>,
    /// HTTP/1.1 client for probes and the file engine, through the proxy
    /// setting; replaced when it changes.
    client: std::sync::RwLock<reqwest::Client>,
    /// Site logins: the Keychain's and this session's.
    logins: Arc<Logins>,
    /// Manual proxies' logins, by address.
    proxy_logins: Logins,
    /// Pages' accounts for yt-dlp, by origin.
    page_logins: Logins,
    /// The manual proxy's login, if one is saved: in `client`, and given to
    /// yt-dlp. Changed with `client`.
    proxy_login: std::sync::RwLock<Option<Credentials>>,
    /// Global speed limit for file downloads.
    limiter: Arc<Limiter>,
    /// `maxSegments`, read live by running file downloads.
    max_segments: AtomicUsize,
    /// Each running download's own speed limit. Its lock is held while a
    /// download is written, so a job never saves a stale limit.
    limits: StdMutex<HashMap<String, Arc<Limiter>>>,
    registry: Mutex<Registry>,
    /// Held while a download runs and `preventSleep` is on.
    awake: StdMutex<Option<keepawake::KeepAwake>>,
    /// The download queue's run; not saved, so it is stopped at each launch (as XDM's).
    queue_run: StdMutex<QueueRun>,
    events: broadcast::Sender<CoreEvent>,
    /// Latest progress per download since the last batch.
    pending: StdMutex<BTreeMap<String, ProgressUpdate>>,
    kick: Arc<Notify>,
    closed: AtomicBool,
    /// Where a tool's releases are fetched from, by its link name, when not
    /// from its [`install::Tool::releases`].
    releases: StdMutex<HashMap<&'static str, String>>,
    /// Held while yt-dlp and Deno are installed, one install at a time.
    installing: Mutex<()>,
    /// Held for the manager's lifetime: one owner per data folder.
    _lock: File,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Wake the scheduler so it sees the manager is gone and exits.
        self.kick.notify_one();
    }
}

#[derive(Default)]
struct Registry {
    queue: VecDeque<String>,
    jobs: HashMap<String, Job>,
}

/// A started download queue starts its paused and failed members, oldest
/// first, one at a time. Each member is started once per run, by the queue or
/// by hand, so one that fails or that the user pauses is not started again
/// until the queue is.
#[derive(Default)]
struct QueueRun {
    running: bool,
    /// Members started in this run, by the queue or by hand.
    started: HashSet<String>,
}

struct Job {
    stop: Option<oneshot::Sender<Stop>>,
    done: watch::Receiver<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Pause,
    Cancel,
}

enum Outcome {
    /// The finished file and the name it should get in the output folder.
    Completed(PathBuf, String),
    Stopped(Stop),
    Failed(CoreError),
}

/// State of one yt-dlp run while its output is read.
struct Run {
    tracker: Option<ProgressTracker>,
    file: Option<PathBuf>,
    last_saved: Instant,
}

impl Manager {
    /// Open the data folder: take its lock, open the database, find the tools,
    /// and recover downloads a crash left running (they become `paused`).
    /// Must be called inside a tokio runtime.
    ///
    /// # Errors
    /// `Busy` when another Gravix process holds the folder; `Storage` or `Io`
    /// when the folder or database can't be opened.
    pub async fn open(data_dir: &Path) -> Result<Self> {
        Self::open_with(data_dir, keychain()).await
    }

    /// [`Manager::open`] with another store for remembered logins (`None`:
    /// this session only). For tests, which must never touch the Keychain.
    ///
    /// # Errors
    /// As [`Manager::open`].
    #[doc(hidden)]
    pub async fn open_with(
        data_dir: &Path,
        logins: Option<Arc<keyring_core::CredentialStore>>,
    ) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(data_dir.join(LOCK_FILE))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(CoreError::new(
                    ErrorCode::Busy,
                    format!("another Gravix process is using {}", data_dir.display()),
                ));
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        let store = Store::open(&data_dir.join(DB_FILE))?;
        let mut settings = store.load_settings()?.unwrap_or_default();
        let tools = ToolPaths::resolve(&settings, &data_dir.join(BIN_DIR));
        // Read only for a manual proxy: other users' Keychains are never touched.
        let proxy_logins = Logins::for_proxies(logins.clone());
        let mut proxy_login = match manual_proxy_key(&settings.proxy) {
            Some(key) => proxy_logins.get(&key).await,
            None => None,
        };
        // A stored proxy was checked when saved; should it fail anyway, the
        // system's keeps the app usable, for yt-dlp too, until it is fixed.
        let client = match http::client(&settings, proxy_login.as_ref(), false) {
            Ok(client) => client,
            Err(e) => {
                tracing::warn!(error = %e.message, "the proxy setting is unusable; using the system's");
                settings.proxy = ProxySetting::System;
                proxy_login = None;
                http::client(&settings, None, false)?
            }
        };
        let limiter = Arc::new(Limiter::new(settings.speed_limit.saturating_mul(1024)));
        let max_segments = AtomicUsize::new(segments_setting(&settings));
        recover(&store).await?;

        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let kick = Arc::new(Notify::new());
        let inner = Arc::new(Inner {
            data_dir: data_dir.to_path_buf(),
            store,
            settings: RwLock::new(settings),
            tools: RwLock::new(tools),
            client: std::sync::RwLock::new(client),
            page_logins: Logins::for_pages(logins.clone()),
            logins: Arc::new(Logins::new(logins)),
            proxy_logins,
            proxy_login: std::sync::RwLock::new(proxy_login),
            limiter,
            max_segments,
            limits: StdMutex::new(HashMap::new()),
            registry: Mutex::new(Registry::default()),
            awake: StdMutex::new(None),
            queue_run: StdMutex::new(QueueRun::default()),
            events,
            pending: StdMutex::new(BTreeMap::new()),
            kick: Arc::clone(&kick),
            closed: AtomicBool::new(false),
            releases: StdMutex::new(HashMap::new()),
            installing: Mutex::new(()),
            _lock: lock,
        });
        tokio::spawn(scheduler(Arc::downgrade(&inner), kick));
        tokio::spawn(ticker(Arc::downgrade(&inner)));
        Ok(Self { inner })
    }

    /// Receive every [`CoreEvent`]. A receiver that falls more than 1024 events
    /// behind gets `Lagged` and should re-read [`Manager::list`].
    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.inner.events.subscribe()
    }

    /// Tool locations and versions (runs each tool's `--version`).
    pub async fn tools_status(&self) -> ToolsStatus {
        let tools = self.inner.tools.read().await.clone();
        tools.status().await
    }

    /// Search for the tools again (after installing one or changing a path
    /// override), then report them.
    pub async fn refresh_tools(&self) -> ToolsStatus {
        let resolved = {
            let settings = self.inner.settings.read().await;
            ToolPaths::resolve(&settings, &self.inner.data_dir.join(BIN_DIR))
        };
        *self.inner.tools.write().await = resolved.clone();
        resolved.status().await
    }

    /// Install the latest yt-dlp in the data folder, checked against the
    /// release's SHA-256 sums, and use it from now on: it is searched before
    /// PATH. Nothing changes when it is the latest already, or on a failure.
    /// The latest Deno, yt-dlp's JavaScript runtime for YouTube, is installed
    /// the same way at the same time, unless settings name a Deno path; a
    /// failed Deno install is logged, and the Deno in use stays. The new
    /// yt-dlp is used as soon as it is in; the call returns when both are.
    ///
    /// # Errors
    /// `InvalidState` after shutdown; `InvalidSettings` while settings name a
    /// yt-dlp path, which would still win; `Network`, `Timeout` and the
    /// other download errors from GitHub; `Unavailable` when the release
    /// lacks the macOS build or its checksum; `Network` when the download
    /// doesn't match it; `Io`.
    pub async fn install_yt_dlp(&self) -> Result<ToolsStatus> {
        let inner = &self.inner;
        inner.ensure_open()?;
        let overridden = inner
            .settings
            .read()
            .await
            .yt_dlp_path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty());
        if overridden {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                "a yt-dlp path is set in settings; clear it to use the yt-dlp Gravix installs",
            ));
        }
        let own_deno = inner
            .settings
            .read()
            .await
            .deno_path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty());
        let _installing = inner.installing.lock().await;
        let client = inner.client(false).await?;
        let (yt_dlp, deno) = tokio::join!(
            async {
                inner.install_latest(&client, &install::YT_DLP).await?;
                // In use at once, not after Deno's download.
                self.refresh_tools().await;
                Ok::<(), CoreError>(())
            },
            async {
                if own_deno {
                    Ok(())
                } else {
                    inner.install_latest(&client, &install::DENO).await
                }
            }
        );
        if let Err(e) = deno {
            tracing::warn!(code = ?e.code, "could not install Deno: {}", e.message);
        }
        let status = self.refresh_tools().await;
        yt_dlp.map(|()| status)
    }

    /// The latest yt-dlp release, and whether it is newer than the yt-dlp in use.
    ///
    /// # Errors
    /// `InvalidState` after shutdown; `Network`, `Timeout` and the other
    /// download errors from GitHub.
    pub async fn check_yt_dlp_update(&self) -> Result<YtDlpUpdate> {
        let inner = &self.inner;
        inner.ensure_open()?;
        let client = inner.client(false).await?;
        let latest =
            install::latest_version(&client, &install::YT_DLP, &inner.releases(&install::YT_DLP)).await?;
        let tools = inner.tools.read().await.clone();
        let bin = inner.data_dir.join(BIN_DIR);
        let managed = tools.yt_dlp.as_deref() == Some(bin.join(install::YT_DLP.link).as_path())
            && install::is_installed(&install::YT_DLP, &bin);
        let installed = tools.status().await.yt_dlp.and_then(|t| t.version);
        Ok(YtDlpUpdate {
            update_available: installed.as_deref().is_none_or(|v| install::is_newer(&latest, v)),
            latest,
            installed,
            managed,
        })
    }

    /// Fetch yt-dlp's releases from `url` instead of GitHub. For tests, which
    /// must never reach a real host.
    #[doc(hidden)]
    pub fn use_yt_dlp_releases(&self, url: &str) {
        self.inner.use_releases(&install::YT_DLP, url);
    }

    /// Fetch Deno's releases from `url` instead of GitHub. For tests, which
    /// must never reach a real host.
    #[doc(hidden)]
    pub fn use_deno_releases(&self, url: &str) {
        self.inner.use_releases(&install::DENO, url);
    }

    /// Title, formats and (for playlists) entries of a page; name, size and
    /// resume support of a plain file (`kind: file`). Audio and video files
    /// are described by yt-dlp, so audio-only choices stay available; without
    /// yt-dlp they are described as plain files. `ignore_certificate_errors`
    /// accepts any TLS certificate, as the download option does.
    ///
    /// # Errors
    /// `InvalidUrl`, `ToolMissing`, `Timeout`, `UnsupportedUrl` (also for a
    /// page behind a site's login), `CredentialsRequired`, or the error
    /// yt-dlp reported (`Unavailable`, `LoginRequired`, `Network`,
    /// `Certificate`, …).
    pub async fn fetch_metadata(&self, url: &str, ignore_certificate_errors: bool) -> Result<MediaInfo> {
        self.inner.ensure_open()?;
        let url = self.inner.take_link(url).await?;
        let tools = self.inner.tools.read().await.clone();
        let client = self.inner.client(ignore_certificate_errors).await?;
        let probe = self.inner.probe(&client, &url).await;
        if let Ok(probe) = &probe
            && probe.target(false) == Some(Target::File)
            && (!probe.is_media() || tools.yt_dlp.is_none() || probe.logged_in)
        {
            return Ok(file_info(&url, probe));
        }
        if let Some(e) = login_error(&probe, probe.as_ref().ok().and_then(|p| p.target(false))) {
            return Err(e);
        }
        let (cookies, proxy, network_timeout) = self.inner.yt_dlp_options().await;
        ytdlp::fetch_metadata(
            &url,
            &tools,
            cookies.as_deref(),
            proxy.as_deref(),
            &self.inner.page_logins,
            ignore_certificate_errors,
            network_timeout,
        )
        .await
    }

    /// Queue a download of a page or a plain file. It starts as soon as a slot is free.
    ///
    /// # Errors
    /// `InvalidUrl`; `ToolMissing` when yt-dlp (or ffmpeg, if the format needs
    /// it) isn't installed and the link isn't a plain file (or
    /// `CredentialsRequired`, when it is one behind a login); `InvalidSettings`
    /// for a relative output folder. A user name and password in the link
    /// become the site's login for this session and are kept out of the
    /// download.
    pub async fn start_download(&self, url: &str, options: DownloadOptions) -> Result<Download> {
        let inner = &self.inner;
        inner.ensure_open()?;
        let url = inner.take_link(url).await?;
        let settings = inner.settings.read().await.clone();
        let format = options.format.unwrap_or(settings.default_format);
        let ignore_certificate_errors = options.ignore_certificate_errors.unwrap_or(false);
        let later = options.later.unwrap_or(false);
        let tools = check_tools(&*inner.tools.read().await, &format);
        if let Err(e) = tools {
            // A plain file goes to the engine, which needs neither tool.
            let probe = inner
                .probe(&inner.client(ignore_certificate_errors).await?, &url)
                .await;
            let target = route(&probe, &format);
            if target != Some(Target::File) {
                return Err(login_error(&probe, target).unwrap_or(e));
            }
        }
        let chosen_dir = non_blank(options.output_dir);
        let folder_pending = chosen_dir.is_none();
        let output_dir = chosen_dir.unwrap_or(settings.download_dir);
        if !Path::new(&output_dir).is_absolute() {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                format!("the output folder must be an absolute path: {output_dir}"),
            ));
        }
        let now = now_ms();
        let download = Download {
            id: uuid::Uuid::new_v4().to_string(),
            url,
            kind: None,
            title: None,
            thumbnail: None,
            extractor: None,
            media_id: None,
            duration: None,
            format,
            resolved_format: None,
            output_dir,
            filename: non_blank(options.filename),
            speed_limit: options.speed_limit.unwrap_or(0),
            ignore_certificate_errors,
            category: None,
            folder_pending,
            queue: later.then(|| DEFAULT_QUEUE.to_owned()),
            file_path: None,
            state: if later {
                DownloadState::Paused
            } else {
                DownloadState::Queued
            },
            error: None,
            downloaded_bytes: 0,
            total_bytes: None,
            resumable: None,
            created_at: now,
            updated_at: now,
            completed_at: None,
        };
        let mut reg = inner.registry.lock().await;
        inner.ensure_open()?;
        inner.store.save(&download)?;
        inner.emit_updated(&download);
        if !later {
            reg.queue.push_back(download.id.clone());
        }
        drop(reg);
        inner.kick.notify_one();
        Ok(download)
    }

    /// Start the download a launch asks for (`-u`, named by `-o`), if any.
    /// There is no new-download window yet, so it starts with or without
    /// `-q`.
    ///
    /// # Errors
    /// As [`Manager::start_download`].
    pub async fn start_launch(&self, request: &LaunchRequest) -> Result<Option<Download>> {
        let Some(url) = request.url.as_deref() else {
            return Ok(None);
        };
        let download_dir = self.inner.settings.read().await.download_dir.clone();
        self.start_download(url, request.download_options(&download_dir))
            .await
            .map(Some)
    }

    /// Stop a queued or running download, keeping partial data.
    ///
    /// # Errors
    /// `NotFound`; `InvalidState` when it isn't queued or running.
    pub async fn pause(&self, id: &str) -> Result<Download> {
        let inner = &self.inner;
        let (mut reg, stopped) = inner.lock_idle(id, Stop::Pause).await;
        let mut d = inner.get(id)?;
        if stopped && !transition_allowed(d.state, Action::Pause) {
            return Ok(d);
        }
        ensure(d.state, Action::Pause)?;
        reg.queue.retain(|q| q != id);
        inner.set_state(&mut d, DownloadState::Paused);
        drop(reg);
        // A queued member of the download queue ends no job: let it move on.
        inner.kick.notify_one();
        Ok(d)
    }

    /// Queue a paused or failed download again; it continues from its partial data.
    ///
    /// # Errors
    /// `NotFound`; `InvalidState` unless it is paused or failed.
    pub async fn resume(&self, id: &str) -> Result<Download> {
        self.requeue(id, Action::Resume).await
    }

    /// Stop a download and delete its partial data.
    ///
    /// # Errors
    /// `NotFound`; `InvalidState` when it is completed or already canceled.
    pub async fn cancel(&self, id: &str) -> Result<Download> {
        let inner = &self.inner;
        let (mut reg, stopped) = inner.lock_idle(id, Stop::Cancel).await;
        let mut d = inner.get(id)?;
        if stopped && !transition_allowed(d.state, Action::Cancel) {
            return Ok(d);
        }
        ensure(d.state, Action::Cancel)?;
        reg.queue.retain(|q| q != id);
        inner.remove_work_dir(id).await;
        d.downloaded_bytes = 0;
        d.error = None;
        inner.set_state(&mut d, DownloadState::Canceled);
        drop(reg);
        inner.kick.notify_one();
        Ok(d)
    }

    /// Start a download again from scratch, choosing the format again: a
    /// failed or canceled one, or (XDM's restart) a paused or completed one.
    /// Partial data is deleted; a completed download's file stays, and the new
    /// one is named as any other.
    ///
    /// # Errors
    /// `NotFound`; `InvalidState` when it is queued or running.
    pub async fn retry(&self, id: &str) -> Result<Download> {
        self.requeue(id, Action::Retry).await
    }

    /// Remove a download from the list, stopping it first. With `delete_file`,
    /// a completed download's file is deleted too.
    ///
    /// # Errors
    /// `NotFound`; `Io` when the file can't be deleted.
    pub async fn remove(&self, id: &str, delete_file: bool) -> Result<()> {
        let inner = &self.inner;
        let (mut reg, _) = inner.lock_idle(id, Stop::Cancel).await;
        let d = inner.get(id)?;
        reg.queue.retain(|q| q != id);
        inner.store.delete(id)?;
        drop(reg);
        inner.kick.notify_one();
        inner.remove_work_dir(id).await;
        inner.emit_removed(id);
        if delete_file && let Some(file) = d.file_path.filter(|_| d.state == DownloadState::Completed) {
            match tokio::fs::remove_file(&file).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }

    /// Change where a download that isn't completed will be saved (XDM's
    /// "save as"): `output_dir` (absolute) and `filename` (without extension;
    /// the file keeps its own), each kept when `None` or blank. A running
    /// download is paused, changed and started again; a file's part file
    /// moves with it, so no progress is lost.
    ///
    /// # Errors
    /// `NotFound`; `InvalidState` when it is completed; `InvalidSettings` for
    /// a relative folder; `Io` when the part file can't be moved (nothing
    /// changes).
    pub async fn set_output(
        &self,
        id: &str,
        output_dir: Option<String>,
        filename: Option<String>,
    ) -> Result<Download> {
        let inner = &self.inner;
        inner.ensure_open()?;
        let chosen_dir = non_blank(output_dir);
        if let Some(dir) = chosen_dir.as_deref().filter(|d| !Path::new(d).is_absolute()) {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                format!("the output folder must be an absolute path: {dir}"),
            ));
        }
        let (mut reg, stopped) = inner.lock_idle(id, Stop::Pause).await;
        let mut d = inner.get(id)?;
        if d.state == DownloadState::Completed {
            return Err(CoreError::invalid_state(
                "a completed download can't be saved elsewhere",
            ));
        }
        // It was running: it carries on, from where it was.
        let carry_on = stopped && d.state == DownloadState::Paused;
        let dir = chosen_dir.clone().unwrap_or_else(|| d.output_dir.clone());
        let stem = non_blank(filename).or_else(|| d.filename.clone());
        let overwrite = inner.settings.read().await.overwrite_existing;
        match engine::relocate(&inner.store, id, PathBuf::from(&dir), stem.as_deref(), overwrite).await {
            // A file's title is its name.
            Ok(name) => d.title = name.or(d.title),
            Err(e) => {
                if carry_on {
                    inner.enqueue(&mut reg, &mut d);
                    drop(reg);
                    inner.kick.notify_one();
                }
                return Err(e);
            }
        }
        d.output_dir = dir;
        d.filename = stem;
        if chosen_dir.is_some() {
            d.folder_pending = false;
        }
        if carry_on {
            inner.enqueue(&mut reg, &mut d);
        } else {
            d.updated_at = now_ms();
            inner.write(&mut d)?;
            inner.emit_updated(&d);
        }
        drop(reg);
        inner.kick.notify_one();
        Ok(d)
    }

    /// Remove every completed download from the list; their files stay
    /// (XDM's "delete completed").
    ///
    /// # Errors
    /// `Storage`.
    pub async fn remove_completed(&self) -> Result<()> {
        let inner = &self.inner;
        // Held throughout, so none leaves `completed` (by a retry) meanwhile.
        let reg = inner.registry.lock().await;
        for d in inner.store.list()? {
            if d.state == DownloadState::Completed {
                inner.store.delete(&d.id)?;
                inner.emit_removed(&d.id);
            }
        }
        drop(reg);
        Ok(())
    }

    /// Every download, newest first.
    ///
    /// # Errors
    /// `Storage`.
    pub async fn list(&self) -> Result<Vec<Download>> {
        self.inner.store.list()
    }

    /// One download.
    ///
    /// # Errors
    /// `NotFound`; `Storage`.
    pub async fn get(&self, id: &str) -> Result<Download> {
        self.inner.get(id)
    }

    /// Set a download's own speed limit in KiB/s (0 = none), on top of the
    /// global one. A running file download follows at once; otherwise it
    /// applies from the next start. yt-dlp downloads are not limited.
    ///
    /// # Errors
    /// `NotFound`; `Storage`.
    pub async fn set_speed_limit(&self, id: &str, kib: u64) -> Result<Download> {
        let inner = &self.inner;
        // The registry first, as every other change of an idle download does
        // (pause, resume, remove): none can interleave with this one.
        let reg = inner.registry.lock().await;
        let d = {
            let limits = inner.limits();
            if let Some(limiter) = limits.get(id) {
                limiter.set_rate(kib.saturating_mul(1024));
            }
            let mut d = inner.get(id)?;
            d.speed_limit = kib;
            d.updated_at = now_ms();
            inner.store.save(&d)?;
            d
        };
        inner.emit_updated(&d);
        drop(reg);
        Ok(d)
    }

    /// Save a user name and password for the manual proxy: with `remember`,
    /// in the Keychain; otherwise for this session. Sent only to that proxy
    /// (its scheme, host and port), by file downloads and yt-dlp alike.
    ///
    /// # Errors
    /// `InvalidSettings` when no manual proxy is set, for a user name with a
    /// colon, or `remember` where no Keychain is available; `Storage` when
    /// the Keychain refuses.
    pub async fn save_proxy_credentials(&self, username: &str, password: &str, remember: bool) -> Result<()> {
        self.inner.ensure_open()?;
        // Held like `update_settings`, so the proxy can't change meanwhile.
        let current = self.inner.settings.write().await;
        let key = manual_proxy_key(&current.proxy).ok_or_else(no_manual_proxy)?;
        let login = Credentials {
            username: username.to_owned(),
            password: password.to_owned(),
        };
        self.inner
            .proxy_logins
            .save(&key, login.clone(), remember)
            .await?;
        let client = http::client(&current, Some(&login), false)?;
        self.inner.use_client(client, Some(login));
        Ok(())
    }

    /// Forget the manual proxy's login, in memory and in the Keychain.
    ///
    /// # Errors
    /// `InvalidSettings` when no manual proxy is set; `Storage` when the
    /// Keychain refuses.
    pub async fn remove_proxy_credentials(&self) -> Result<()> {
        self.inner.ensure_open()?;
        let current = self.inner.settings.write().await;
        let key = manual_proxy_key(&current.proxy).ok_or_else(no_manual_proxy)?;
        self.inner.proxy_logins.remove(&key).await?;
        let client = http::client(&current, None, false)?;
        self.inner.use_client(client, None);
        Ok(())
    }

    /// Save a user name and password for a site (`origin`: any link to it):
    /// with `remember`, in the Keychain; otherwise for this session. Sent
    /// only to that site, and only when it asks for a Basic login.
    ///
    /// # Errors
    /// `InvalidUrl` for an `origin` that isn't an http(s) link;
    /// `InvalidSettings` for a user name with a colon, or `remember` where no
    /// Keychain is available; `Storage` when the Keychain refuses.
    pub async fn save_credentials(
        &self,
        origin: &str,
        username: &str,
        password: &str,
        remember: bool,
    ) -> Result<()> {
        self.inner.ensure_open()?;
        let origin = parse_origin(origin)?;
        let login = Credentials {
            username: username.to_owned(),
            password: password.to_owned(),
        };
        self.inner.logins.save(&origin, login, remember).await
    }

    /// Save an account for a page's site (`origin`: any link to it), which
    /// yt-dlp logs in with on that site's pages (its `--username` and
    /// `--password`, given on stdin): with `remember`, in the Keychain;
    /// otherwise for this session. Kept apart from [`Manager::save_credentials`]'s
    /// Basic logins. yt-dlp may also give it to another site's extractor
    /// that the page hands over to.
    ///
    /// # Errors
    /// As [`Manager::save_credentials`].
    pub async fn save_page_credentials(
        &self,
        origin: &str,
        username: &str,
        password: &str,
        remember: bool,
    ) -> Result<()> {
        self.inner.ensure_open()?;
        let origin = parse_origin(origin)?;
        let login = Credentials {
            username: username.to_owned(),
            password: password.to_owned(),
        };
        self.inner.page_logins.save(&origin, login, remember).await
    }

    /// Forget a page's account, in this session and in the Keychain.
    ///
    /// # Errors
    /// As [`Manager::remove_credentials`].
    pub async fn remove_page_credentials(&self, origin: &str) -> Result<()> {
        self.inner.ensure_open()?;
        self.inner.page_logins.remove(&parse_origin(origin)?).await
    }

    /// Forget a site's user name and password, in this session and in the
    /// Keychain. Forgetting one never saved is not an error.
    ///
    /// # Errors
    /// `InvalidUrl` for an `origin` that isn't an http(s) link; `Storage`
    /// when the Keychain refuses.
    pub async fn remove_credentials(&self, origin: &str) -> Result<()> {
        self.inner.ensure_open()?;
        self.inner.logins.remove(&parse_origin(origin)?).await
    }

    /// Current settings.
    pub async fn settings(&self) -> Settings {
        self.inner.settings.read().await.clone()
    }

    /// Validate, save and apply settings. Tool paths are searched again, and a
    /// larger `max_concurrent` starts queued downloads at once.
    ///
    /// # Errors
    /// `InvalidSettings` for `max_concurrent` outside 1–10, `max_segments`
    /// outside 1–32, a relative download folder, or a proxy
    /// [`http::check_proxy`] refuses; `Storage`.
    pub async fn update_settings(&self, settings: Settings) -> Result<Settings> {
        let inner = &self.inner;
        if !MAX_CONCURRENT_RANGE.contains(&settings.max_concurrent) {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                "maxConcurrent must be between 1 and 10",
            ));
        }
        if !MAX_SEGMENTS_RANGE.contains(&settings.max_segments) {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                "maxSegments must be between 1 and 32",
            ));
        }
        if settings.network_timeout > MAX_NETWORK_TIMEOUT {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                format!("networkTimeout must be between 0 and {MAX_NETWORK_TIMEOUT} seconds"),
            ));
        }
        if !Path::new(&settings.download_dir).is_absolute() {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                "downloadDir must be an absolute path",
            ));
        }
        if let Some(dir) = settings
            .category_folders
            .set()
            .find(|d| !Path::new(d).is_absolute())
        {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                format!("category folders must be absolute paths: {dir}"),
            ));
        }
        // Held to the end, so racing saves leave the client on the saved proxy.
        let mut current = inner.settings.write().await;
        // Built before anything is saved: it also checks the proxy.
        let client = if settings.proxy == current.proxy && settings.network_timeout == current.network_timeout
        {
            None
        } else {
            let login = match manual_proxy_key(&settings.proxy) {
                Some(key) => inner.proxy_logins.get(&key).await,
                None => None,
            };
            Some((http::client(&settings, login.as_ref(), false)?, login))
        };
        inner.store.save_settings(&settings)?;
        *inner.tools.write().await = ToolPaths::resolve(&settings, &inner.data_dir.join(BIN_DIR));
        inner.limiter.set_rate(settings.speed_limit.saturating_mul(1024));
        inner
            .max_segments
            .store(segments_setting(&settings), Ordering::Relaxed);
        if let Some((client, login)) = client {
            inner.use_client(client, login);
        }
        *current = settings.clone();
        drop(current);
        inner.kick.notify_one();
        Ok(settings)
    }

    /// Pause every download and wait for their processes to exit. Queued
    /// downloads become paused. Afterwards, new work is refused.
    pub async fn shutdown(&self) {
        let inner = &self.inner;
        inner.closed.store(true, Ordering::SeqCst);
        let dones: Vec<watch::Receiver<bool>> = {
            let mut reg = inner.registry.lock().await;
            for id in std::mem::take(&mut reg.queue) {
                if let Ok(mut d) = inner.get(&id) {
                    inner.set_state(&mut d, DownloadState::Paused);
                }
            }
            reg.jobs
                .values_mut()
                .map(|job| {
                    if let Some(stop) = job.stop.take() {
                        let _ = stop.send(Stop::Pause);
                    }
                    job.done.clone()
                })
                .collect()
        };
        for done in dones {
            wait_done(done).await;
        }
        // The scheduler stops with the manager and won't release it.
        inner.stay_awake(false);
        inner.flush_progress();
    }

    async fn requeue(&self, id: &str, action: Action) -> Result<Download> {
        let inner = &self.inner;
        inner.ensure_open()?;
        let mut reg = inner.registry.lock().await;
        inner.ensure_open()?;
        if reg.jobs.contains_key(id) {
            return Err(CoreError::invalid_state("the download is running"));
        }
        let mut d = inner.get(id)?;
        ensure(d.state, action)?;
        if action == Action::Retry {
            inner.remove_work_dir(id).await;
            // Probe again: a failed first start may have been a file link.
            d.kind = None;
            d.resumable = None;
            d.resolved_format = None;
            d.downloaded_bytes = 0;
            d.total_bytes = None;
            d.file_path = None;
            d.completed_at = None;
        }
        // Started by hand: the queue's run doesn't start it again.
        inner.queue_run().started.insert(d.id.clone());
        inner.enqueue(&mut reg, &mut d);
        drop(reg);
        inner.kick.notify_one();
        Ok(d)
    }

    /// Start the download queue: its paused and failed members run one at a
    /// time, oldest first, each once per start; members added while it runs
    /// join. Starting a running queue changes nothing.
    ///
    /// # Errors
    /// `InvalidState` after shutdown.
    pub async fn start_queue(&self) -> Result<()> {
        let inner = &self.inner;
        inner.ensure_open()?;
        {
            let mut run = inner.queue_run();
            if run.running {
                return Ok(());
            }
            *run = QueueRun {
                running: true,
                started: HashSet::new(),
            };
        }
        inner.emit_queue(true);
        inner.kick.notify_one();
        Ok(())
    }

    /// Stop the download queue and pause its queued and running members.
    ///
    /// # Errors
    /// `InvalidState` after shutdown; `Storage`.
    pub async fn stop_queue(&self) -> Result<()> {
        let inner = &self.inner;
        inner.ensure_open()?;
        let was_running = std::mem::take(&mut inner.queue_run().running);
        for d in inner.store.list()? {
            let busy = d.state == DownloadState::Queued || d.state.is_active();
            if busy && d.queue.as_deref() == Some(DEFAULT_QUEUE) {
                // It may have finished or gone since the list was read.
                if let Err(e) = self.pause(&d.id).await
                    && !matches!(e.code, ErrorCode::InvalidState | ErrorCode::NotFound)
                {
                    return Err(e);
                }
            }
        }
        if was_running {
            inner.emit_queue(false);
        }
        Ok(())
    }

    /// Whether the download queue is started.
    pub fn queue_running(&self) -> bool {
        self.inner.queue_run().running
    }

    /// Whether Gravix is keeping the Mac from idle sleep (`preventSleep`, while
    /// a download runs).
    pub fn keeps_awake(&self) -> bool {
        self.inner
            .awake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }
}

impl Inner {
    /// Switch to `client`, built with `proxy_login`.
    fn use_client(&self, client: reqwest::Client, proxy_login: Option<Credentials>) {
        *self
            .client
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = client;
        *self
            .proxy_login
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = proxy_login;
    }

    fn proxy_login(&self) -> Option<Credentials> {
        self.proxy_login
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// yt-dlp's `--cookies-from-browser`, proxy (with the proxy's login) and
    /// the `networkTimeout` setting.
    async fn yt_dlp_options(&self) -> (Option<String>, Option<String>, u32) {
        let s = self.settings.read().await;
        let proxy = http::yt_dlp_proxy(&s.proxy, self.proxy_login().as_ref());
        (s.cookies_from_browser.clone(), proxy, s.network_timeout)
    }

    fn releases(&self, tool: &install::Tool) -> String {
        self.releases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(tool.link)
            .map_or_else(|| tool.releases.to_owned(), String::clone)
    }

    fn use_releases(&self, tool: &install::Tool, url: &str) {
        self.releases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(tool.link, url.to_owned());
    }

    /// Install `tool`'s latest release in the data folder's `bin`.
    async fn install_latest(&self, client: &reqwest::Client, tool: &install::Tool) -> Result<()> {
        let releases = self.releases(tool);
        let version = install::latest_version(client, tool, &releases).await?;
        install::install(client, tool, &releases, &self.data_dir.join(BIN_DIR), &version).await
    }

    fn ensure_open(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            Err(CoreError::invalid_state("Gravix is shutting down"))
        } else {
            Ok(())
        }
    }

    fn get(&self, id: &str) -> Result<Download> {
        self.store.get(id)?.ok_or_else(|| CoreError::not_found(id))
    }

    /// Mark a download queued, to start when a slot is free.
    fn enqueue(&self, reg: &mut Registry, d: &mut Download) {
        d.error = None;
        self.set_state(d, DownloadState::Queued);
        reg.queue.push_back(d.id.clone());
    }

    fn queue_run(&self) -> std::sync::MutexGuard<'_, QueueRun> {
        self.queue_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn emit_queue(&self, running: bool) {
        let _ = self.events.send(CoreEvent::QueueChanged { running });
    }

    /// When the download queue runs and none of its members is queued or
    /// running, queue its oldest paused or failed member not yet started in
    /// this run.
    fn advance_queue(&self, reg: &mut Registry) {
        let mut run = self.queue_run();
        if !run.running {
            return;
        }
        let all = match self.store.list() {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(error = %e, "could not read the download queue");
                return;
            }
        };
        let mut members: Vec<Download> = all
            .into_iter()
            .filter(|d| d.queue.as_deref() == Some(DEFAULT_QUEUE))
            .collect();
        if members
            .iter()
            .any(|d| d.state == DownloadState::Queued || d.state.is_active())
        {
            return;
        }
        // The list is newest first.
        let next = members.iter().rposition(|d| {
            matches!(d.state, DownloadState::Paused | DownloadState::Failed) && !run.started.contains(&d.id)
        });
        if let Some(i) = next {
            let mut d = members.swap_remove(i);
            run.started.insert(d.id.clone());
            self.enqueue(reg, &mut d);
        }
    }

    fn work_dir(&self, id: &str) -> PathBuf {
        self.data_dir.join(TMP_DIR).join(id)
    }

    /// Delete a download's partial data: yt-dlp's work folder, and the file
    /// engine's part file and journal.
    async fn remove_work_dir(&self, id: &str) {
        match tokio::fs::remove_dir_all(self.work_dir(id)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(id, error = %e, "could not delete work folder");
            }
            _ => {}
        }
        engine::discard(&self.store, id).await;
    }

    fn emit_removed(&self, id: &str) {
        let _ = self
            .events
            .send(CoreEvent::DownloadRemoved { id: id.to_string() });
    }

    fn emit_updated(&self, d: &Download) {
        let _ = self.events.send(CoreEvent::DownloadUpdated {
            download: Box::new(d.clone()),
        });
    }

    /// Change state, save, and tell subscribers.
    fn set_state(&self, d: &mut Download, state: DownloadState) {
        d.state = state;
        d.updated_at = now_ms();
        if let Err(e) = self.write(d) {
            tracing::error!(id = %d.id, error = %e, "could not save download");
        }
        self.emit_updated(d);
    }

    fn save_progress(&self, d: &mut Download) {
        if let Err(e) = self.write(d) {
            tracing::warn!(id = %d.id, error = %e, "could not save progress");
        }
    }

    /// The category folders for a download whose folder is still to be
    /// chosen, when `sortByCategory` is on; `None` keeps its folder.
    async fn placement(&self, d: &Download) -> Option<CategoryFolders> {
        let s = self.settings.read().await;
        (d.folder_pending && s.sort_by_category).then(|| s.category_folders.clone())
    }

    /// The HTTP client for a download: the shared one (a cheap handle to its
    /// pool), or, with `ignore_certificate_errors`, a new one through the same
    /// proxy, whose connections no verified download shares.
    async fn client(&self, ignore_certificate_errors: bool) -> Result<reqwest::Client> {
        if ignore_certificate_errors {
            // Under the guard, so a proxy change can't pair this proxy with another's login.
            let settings = self.settings.read().await;
            return http::client(&settings, self.proxy_login().as_ref(), true);
        }
        Ok(self
            .client
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }

    /// [`http::probe`] of a download's link, with the saved logins.
    async fn probe(&self, client: &reqwest::Client, url: &str) -> Result<Probe> {
        match Url::parse(url) {
            Ok(url) => http::probe(client, &url, &self.logins).await,
            Err(e) => Err(CoreError::new(ErrorCode::InvalidUrl, e.to_string())),
        }
    }

    /// A pasted link, checked, with a login in it kept for this session.
    async fn take_link(&self, input: &str) -> Result<String> {
        let (url, login) = normalize_link(input)?;
        if let Some((origin, login)) = login {
            self.logins.save(&origin, login, false).await?;
        }
        Ok(url)
    }

    fn limits(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Limiter>>> {
        self.limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Save a download, with the current limit when it is running (changed
    /// by [`Manager::set_speed_limit`] since the job read it).
    fn write(&self, d: &mut Download) -> Result<()> {
        let limits = self.limits();
        if let Some(limiter) = limits.get(&d.id) {
            d.speed_limit = limiter.rate() / 1024;
        }
        self.store.save(d)
    }

    fn push_progress(&self, update: ProgressUpdate) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(update.id.clone(), update);
        }
    }

    /// Send pending progress as one event. The lock is held while sending, so a
    /// job's final state (emitted after it clears its entry) always comes later.
    fn flush_progress(&self) {
        let Ok(mut pending) = self.pending.lock() else {
            return;
        };
        if pending.is_empty() {
            return;
        }
        let updates = std::mem::take(&mut *pending).into_values().collect();
        let _ = self.events.send(CoreEvent::Progress { updates });
    }

    /// Lock the registry with no job running for `id`, stopping the job first
    /// if there is one. Returns whether a job was stopped.
    async fn lock_idle(&self, id: &str, stop: Stop) -> (MutexGuard<'_, Registry>, bool) {
        let mut stopped = false;
        loop {
            let mut reg = self.registry.lock().await;
            let Some(job) = reg.jobs.get_mut(id) else {
                return (reg, stopped);
            };
            if let Some(tx) = job.stop.take() {
                let _ = tx.send(stop);
            }
            let mut done = job.done.clone();
            drop(reg);
            if done.wait_for(|d| *d).await.is_err() {
                // The job task ended without reporting (it can't, short of a
                // panic); forget it so this loop can't spin.
                self.registry.lock().await.jobs.remove(id);
            }
            stopped = true;
        }
    }

    /// Start queued downloads while slots are free.
    async fn schedule(self: &Arc<Self>) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let (max, prevent_sleep) = {
            let s = self.settings.read().await;
            (s.max_concurrent.clamp(1, 10) as usize, s.prevent_sleep)
        };
        let mut reg = self.registry.lock().await;
        self.advance_queue(&mut reg);
        while reg.jobs.len() < max && !self.closed.load(Ordering::SeqCst) {
            let Some(id) = reg.queue.pop_front() else { break };
            let (stop_tx, stop_rx) = oneshot::channel();
            let (done_tx, done_rx) = watch::channel(false);
            reg.jobs.insert(
                id.clone(),
                Job {
                    stop: Some(stop_tx),
                    done: done_rx,
                },
            );
            tokio::spawn(Arc::clone(self).run_job(id, stop_rx, done_tx));
        }
        // Every job's end kicks the scheduler, so this sees the last one go.
        self.stay_awake(prevent_sleep && !reg.jobs.is_empty());
    }

    /// Hold or release the Mac's idle-sleep assertion.
    fn stay_awake(&self, on: bool) {
        let mut awake = self
            .awake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !on {
            *awake = None;
        } else if awake.is_none() {
            match keepawake::Builder::default()
                .idle(true)
                .reason("Downloading")
                .app_name("Gravix")
                .create()
            {
                Ok(held) => *awake = Some(held),
                Err(e) => tracing::warn!(error = %e, "could not keep the Mac awake"),
            }
        }
    }

    async fn run_job(
        self: Arc<Self>,
        id: String,
        mut stop: oneshot::Receiver<Stop>,
        done: watch::Sender<bool>,
    ) {
        // Read the download and register its limit under one lock, so a
        // limit set in between isn't lost.
        let started = {
            let mut limits = self.limits();
            self.get(&id).map(|d| {
                let limit = Arc::new(Limiter::new(d.speed_limit.saturating_mul(1024)));
                limits.insert(id.clone(), Arc::clone(&limit));
                (d, limit)
            })
        };
        let finished = match started {
            Ok((mut d, limit)) => {
                let outcome = self.execute(&mut d, &limit, &mut stop).await;
                let state = self.settle(&mut d, outcome).await;
                Some((d, state))
            }
            Err(e) => {
                tracing::error!(id, error = %e, "queued download vanished");
                None
            }
        };
        // The final state becomes visible and the job leaves the registry under
        // one lock: whoever reacts to the final event can resume or retry at once.
        let mut reg = self.registry.lock().await;
        if let Some((mut d, state)) = finished {
            self.set_state(&mut d, state);
        }
        self.limits().remove(&id);
        reg.jobs.remove(&id);
        drop(reg);
        let _ = done.send(true);
        self.kick.notify_one();
    }

    /// Run one download until it finishes, fails or is stopped: probe the URL
    /// (unless an earlier run decided), then the file engine or yt-dlp.
    /// `limit` is the download's own speed limit.
    async fn execute(
        &self,
        d: &mut Download,
        limit: &Arc<Limiter>,
        stop: &mut oneshot::Receiver<Stop>,
    ) -> Outcome {
        self.set_state(d, DownloadState::Starting);
        let kind = match d.kind {
            Some(kind) => Some(kind),
            // Started by yt-dlp before files had their own engine.
            None if d.downloaded_bytes > 0 => Some(DownloadKind::Media),
            None => None,
        };
        if kind != Some(DownloadKind::Media) {
            let client = match self.client(d.ignore_certificate_errors).await {
                Ok(client) => client,
                Err(e) => return Outcome::Failed(e),
            };
            let probe = tokio::select! {
                s = &mut *stop => return Outcome::Stopped(s.unwrap_or(Stop::Pause)),
                p = self.probe(&client, &d.url) => p,
            };
            let target = route(&probe, &d.format);
            match (kind, target) {
                // Once a file, always the engine: a failed probe keeps the part file.
                (Some(DownloadKind::File), _) | (None, Some(Target::File)) => {
                    return self.execute_file(d, &client, probe, limit, stop).await;
                }
                _ => {}
            }
            if let Some(e) = login_error(&probe, target) {
                return Outcome::Failed(e);
            }
            if target == Some(Target::Page) {
                d.kind = Some(DownloadKind::Media);
                self.save_progress(d);
            }
            // Otherwise no conclusive answer: yt-dlp this time, probe again next time.
        }
        self.execute_media(d, stop).await
    }

    /// Download a plain file with the segmented engine, through `client`, which
    /// made `probe`.
    async fn execute_file(
        &self,
        d: &mut Download,
        client: &reqwest::Client,
        probe: Result<Probe>,
        limit: &Arc<Limiter>,
        stop: &mut oneshot::Receiver<Stop>,
    ) -> Outcome {
        let url = match Url::parse(&d.url) {
            Ok(url) => url,
            Err(e) => return Outcome::Failed(CoreError::new(ErrorCode::InvalidUrl, e.to_string())),
        };
        if d.kind != Some(DownloadKind::File) {
            d.kind = Some(DownloadKind::File);
            self.save_progress(d);
        }
        let output_dir = PathBuf::from(&d.output_dir);
        let stem = d.filename.clone();
        let overwrite = self.settings.read().await.overwrite_existing;
        let folders = self.placement(d).await;
        let job = FileJob {
            id: &d.id.clone(),
            url: &url,
            output_dir: &output_dir,
            category_folders: folders.as_ref(),
            stem: stem.as_deref(),
            overwrite,
            max_segments: &self.max_segments,
            client,
            logins: &self.logins,
            limiters: [&self.limiter, limit],
            store: &self.store,
        };
        let mut on_event = |event: engine::Event| match event {
            engine::Event::Confirmed {
                name,
                dir,
                total,
                resumable,
                downloaded,
            } => {
                // The part file's folder, on every run: the row follows it
                // even if a crash came between the journal and the row.
                d.output_dir = dir.to_string_lossy().into_owned();
                d.folder_pending = false;
                d.category = Some(categories::category_of(&name));
                d.title = Some(name);
                d.total_bytes = total;
                d.resumable = Some(resumable);
                d.downloaded_bytes = downloaded;
                self.set_state(d, DownloadState::Downloading);
            }
            engine::Event::Progress {
                downloaded,
                total,
                speed,
                connections,
                segments,
            } => {
                d.downloaded_bytes = downloaded;
                d.total_bytes = total;
                let update = file_progress(&d.id, downloaded, total, speed, connections, segments);
                self.push_progress(update);
            }
            engine::Event::Saved { downloaded } => {
                d.downloaded_bytes = downloaded;
                self.save_progress(d);
            }
        };
        match engine::run(&job, probe, stop, &mut on_event).await {
            engine::Outcome::Completed { part, name } => Outcome::Completed(part, name),
            engine::Outcome::Stopped(s) => Outcome::Stopped(s.unwrap_or(Stop::Pause)),
            engine::Outcome::Failed(e) => Outcome::Failed(e),
        }
    }

    /// Run yt-dlp for one download until it finishes, fails or is stopped.
    async fn execute_media(&self, d: &mut Download, stop: &mut oneshot::Receiver<Stop>) -> Outcome {
        let tools = self.tools.read().await.clone();
        let (cookies, proxy, network_timeout) = self.yt_dlp_options().await;
        if let Err(e) = check_tools(&tools, &d.format) {
            return Outcome::Failed(e);
        }
        let Ok(program) = require_yt_dlp(&tools) else {
            return Outcome::Failed(CoreError::new(ErrorCode::ToolMissing, "yt-dlp was not found"));
        };
        let work = self.work_dir(&d.id);
        if let Err(e) = tokio::fs::create_dir_all(work.join(FINAL_SUBDIR)).await {
            return Outcome::Failed(e.into());
        }
        let login = ytdlp::page_login(&self.page_logins, &d.url).await;
        let argv = download_args(
            &DownloadSpec {
                url: &d.url,
                format: &d.format,
                resolved_format: d.resolved_format.as_deref(),
                work_dir: &work,
                cookies_from_browser: cookies.as_deref(),
                proxy: proxy.as_deref(),
                login: login.as_ref(),
                ignore_certificate_errors: d.ignore_certificate_errors,
                network_timeout,
            },
            &tools,
        );
        let cmd = process::command(program, &argv, &tools.child_path());
        let mut child =
            match process::spawn_with_input(cmd, stdin_config(proxy.as_deref(), login.as_ref()).as_deref())
                .await
            {
                Ok(child) => child,
                Err(e) => return Outcome::Failed(spawn_error("yt-dlp", &e)),
            };
        let pgid = child.id().unwrap_or_default();
        if let Err(e) = self.store.set_pid(&d.id, Some(pgid)) {
            tracing::warn!(id = %d.id, error = %e, "could not record pid");
        }
        let stderr = tokio::spawn(process::tail_lines(child.stderr.take()));
        let Some(stdout) = child.stdout.take() else {
            process::terminate(&mut child, pgid).await;
            return Outcome::Failed(CoreError::new(ErrorCode::Unknown, "yt-dlp output unavailable"));
        };
        let mut lines = process::LossyLines::new(BufReader::new(stdout));
        let mut run = Run {
            tracker: None,
            file: None,
            last_saved: Instant::now(),
        };

        loop {
            tokio::select! {
                kind = &mut *stop => return stop_child(&mut child, pgid, kind.unwrap_or(Stop::Pause)).await,
                line = lines.next_line() => match line {
                    Some(line) => {
                        if let Err(e) = self.handle_line(d, &mut run, &line) {
                            process::terminate(&mut child, pgid).await;
                            return Outcome::Failed(e);
                        }
                    }
                    None => break,
                },
            }
        }
        let status = tokio::select! {
            kind = &mut *stop => return stop_child(&mut child, pgid, kind.unwrap_or(Stop::Pause)).await,
            status = child.wait() => status,
        };
        let stderr = stderr.await.unwrap_or_default();
        match status {
            Ok(s) if s.success() => match run.file.or_else(|| find_file(&work.join(FINAL_SUBDIR))) {
                Some(file) => {
                    let produced = file
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "download".into());
                    Outcome::Completed(file, final_name(d.filename.as_deref(), &produced))
                }
                None => Outcome::Failed(CoreError::new(
                    ErrorCode::Unknown,
                    "yt-dlp finished without producing a file",
                )),
            },
            Ok(s) => Outcome::Failed(classify_error(&stderr, s.code())),
            Err(e) => Outcome::Failed(e.into()),
        }
    }

    /// React to one stdout line of a running download.
    fn handle_line(&self, d: &mut Download, run: &mut Run, line: &str) -> Result<()> {
        match parse_line(line) {
            Line::Start(start) => {
                start.check()?;
                let start = *start;
                let tracker = ProgressTracker::new(start.streams());
                d.title = start.title.or(d.title.take());
                d.thumbnail = start.thumbnail.or(d.thumbnail.take());
                d.extractor = start.extractor.or(d.extractor.take());
                d.media_id = start.id.or(d.media_id.take());
                d.duration = start.duration.or(d.duration);
                if d.resolved_format.is_none() {
                    d.resolved_format = start.format_id;
                }
                d.total_bytes = tracker.total();
                run.tracker = Some(tracker);
                self.set_state(d, DownloadState::Downloading);
            }
            Line::Progress(p) => {
                let Some(tracker) = run.tracker.as_mut() else {
                    return Ok(());
                };
                tracker.update(&p);
                d.downloaded_bytes = tracker.downloaded();
                d.total_bytes = tracker.total();
                if tracker.all_finished() && d.state == DownloadState::Downloading {
                    self.set_state(d, DownloadState::Processing);
                    run.last_saved = Instant::now();
                } else if run.last_saved.elapsed() >= PROGRESS_SAVE_INTERVAL {
                    self.save_progress(d);
                    run.last_saved = Instant::now();
                }
                self.push_progress(tracker.snapshot(&d.id, d.state));
            }
            Line::File(path) => run.file = Some(PathBuf::from(path)),
            Line::Other => {}
        }
        Ok(())
    }

    /// Turn a job's outcome into its final state (moving the file, deleting
    /// partial data), without publishing it. Pending progress is dropped first,
    /// so no progress event can follow the final state.
    async fn settle(&self, d: &mut Download, outcome: Outcome) -> DownloadState {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&d.id);
        }
        if let Err(e) = self.store.set_pid(&d.id, None) {
            tracing::warn!(id = %d.id, error = %e, "could not clear pid");
        }
        match outcome {
            Outcome::Completed(file, name) => {
                let overwrite = self.settings.read().await.overwrite_existing;
                // A file's was set when the server answered; media's is known now.
                let category = d.category.unwrap_or_else(|| media_category(&d.format, &name));
                let base = PathBuf::from(&d.output_dir);
                let dest = match self.placement(d).await {
                    Some(folders) => folders.folder(category, &base),
                    None => base,
                };
                match move_to_destination(file, dest.clone(), name, overwrite).await {
                    Ok((path, size)) => {
                        self.remove_work_dir(&d.id).await;
                        d.output_dir = dest.to_string_lossy().into_owned();
                        d.folder_pending = false;
                        d.category = Some(category);
                        d.file_path = Some(path.to_string_lossy().into_owned());
                        d.downloaded_bytes = size;
                        d.total_bytes = Some(size);
                        d.completed_at = Some(now_ms());
                        d.error = None;
                        DownloadState::Completed
                    }
                    Err(e) => {
                        d.error = Some(e);
                        DownloadState::Failed
                    }
                }
            }
            Outcome::Stopped(Stop::Pause) => DownloadState::Paused,
            Outcome::Stopped(Stop::Cancel) => {
                self.remove_work_dir(&d.id).await;
                d.downloaded_bytes = 0;
                DownloadState::Canceled
            }
            Outcome::Failed(e) => {
                tracing::info!(id = %d.id, code = ?e.code, "download failed: {}", e.message);
                d.error = Some(e);
                DownloadState::Failed
            }
        }
    }
}

async fn stop_child(child: &mut Child, pgid: u32, kind: Stop) -> Outcome {
    process::terminate(child, pgid).await;
    Outcome::Stopped(kind)
}

/// Turn rows a crash left queued or running into `paused`, stopping any
/// yt-dlp process group they left behind.
async fn recover(store: &Store) -> Result<()> {
    for (mut d, pid) in store.interrupted()? {
        if let Some(pid) = pid {
            process::kill_orphan_group(pid).await;
        }
        d.state = DownloadState::Paused;
        d.updated_at = now_ms();
        store.save(&d)?;
        store.set_pid(&d.id, None)?;
    }
    Ok(())
}

async fn scheduler(weak: Weak<Inner>, kick: Arc<Notify>) {
    loop {
        kick.notified().await;
        let Some(inner) = weak.upgrade() else { break };
        inner.schedule().await;
    }
}

async fn ticker(weak: Weak<Inner>) {
    let mut interval = tokio::time::interval(PROGRESS_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let Some(inner) = weak.upgrade() else { break };
        inner.flush_progress();
    }
}

async fn wait_done(mut done: watch::Receiver<bool>) {
    let _ = done.wait_for(|d| *d).await;
}

/// Where a probed link goes: the engine (`File`) or yt-dlp (`Page`); `None`
/// when the probe says neither.
fn route(probe: &Result<Probe>, format: &FormatChoice) -> Option<Target> {
    let audio_only = matches!(format, FormatChoice::AudioOnly { .. });
    probe.as_ref().ok().and_then(|p| p.target(audio_only))
}

/// Why a link behind a site's login can't go to yt-dlp, which never gets
/// the login: none is saved (or it was refused), or the answer isn't the
/// plain file `target` says the engine would take. A proxy that wants a
/// login fails too: yt-dlp would meet the same proxy.
fn login_error(probe: &Result<Probe>, target: Option<Target>) -> Option<CoreError> {
    match probe {
        Err(e)
            if matches!(
                e.code,
                ErrorCode::CredentialsRequired | ErrorCode::ProxyLoginRequired
            ) =>
        {
            Some(e.clone())
        }
        Ok(p) if p.status == reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED => {
            Some(http::proxy_login_required())
        }
        Ok(p) if p.logged_in => Some(match target {
            None => http::status_error(p.status),
            Some(_) => CoreError::new(
                ErrorCode::UnsupportedUrl,
                "the link needs a login, which Gravix uses for plain files only, not pages or streams",
            ),
        }),
        _ => None,
    }
}

/// A manual proxy's [`proxy_key`]; `None` for the system's, none, or one the
/// check refuses (which is never used).
fn manual_proxy_key(proxy: &ProxySetting) -> Option<String> {
    match proxy {
        ProxySetting::Manual { url } => http::check_proxy(url).ok().map(|u| proxy_key(&u)),
        _ => None,
    }
}

fn no_manual_proxy() -> CoreError {
    CoreError::new(
        ErrorCode::InvalidSettings,
        "a proxy login needs a manual proxy in the settings",
    )
}

/// The macOS Keychain, for remembered logins; elsewhere, and should it fail
/// to open, logins last for the session.
fn keychain() -> Option<Arc<keyring_core::CredentialStore>> {
    #[cfg(target_os = "macos")]
    match apple_native_keyring_store::keychain::Store::new() {
        Ok(store) => return Some(store),
        Err(_) => tracing::warn!("the Keychain could not be opened; logins last for this session"),
    }
    None
}

/// A finished media file's category: music for an audio-only format, whose
/// best audio may be `.webm`; otherwise from the file's extension.
fn media_category(format: &FormatChoice, name: &str) -> Category {
    match format {
        FormatChoice::AudioOnly { .. } => Category::Music,
        _ => categories::category_of(name),
    }
}

/// `maxSegments` within its range (a stored value is not validated again).
fn segments_setting(settings: &Settings) -> usize {
    settings
        .max_segments
        .clamp(*MAX_SEGMENTS_RANGE.start(), *MAX_SEGMENTS_RANGE.end()) as usize
}

/// yt-dlp must exist, and ffmpeg too when the format merges or converts.
fn check_tools(tools: &ToolPaths, format: &FormatChoice) -> Result<()> {
    require_yt_dlp(tools)?;
    if needs_ffmpeg(format) && tools.ffmpeg.is_none() {
        return Err(CoreError::new(
            ErrorCode::ToolMissing,
            "ffmpeg is needed to merge video and audio for this format; install it (brew install ffmpeg) or set its path",
        ));
    }
    Ok(())
}

fn ensure(state: DownloadState, action: Action) -> Result<()> {
    if transition_allowed(state, action) {
        Ok(())
    } else {
        Err(CoreError::invalid_state(
            format!("can't {action:?} a download that is {state:?}").to_lowercase(),
        ))
    }
}

fn non_blank(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// The finished file in `dir`, when yt-dlp didn't print its path.
fn find_file(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .find(|p| p.is_file() && !p.extension().is_some_and(|e| e == "part" || e == "ytdl"))
}

/// Move the finished file into `dest_dir` under a name nobody has: `name.ext`,
/// else `name (1).ext`, `name (2).ext`, … The name is reserved with
/// `create_new` before the rename, so two downloads can't pick the same one.
/// With `overwrite`, that file then replaces any file at `name`; if it can't,
/// it keeps its numbered name, so a failure never costs the existing file.
/// Returns the final path and the file size.
async fn move_to_destination(
    src: PathBuf,
    dest_dir: PathBuf,
    name: String,
    overwrite: bool,
) -> Result<(PathBuf, u64)> {
    tokio::task::spawn_blocking(move || {
        let (moved, size) = move_blocking(&src, &dest_dir, &name)?;
        let wanted = dest_dir.join(&name);
        if !overwrite || moved == wanted {
            return Ok((moved, size));
        }
        match std::fs::rename(&moved, &wanted) {
            Ok(()) => Ok((wanted, size)),
            Err(e) => {
                tracing::warn!(error = %e, "could not replace {}; kept {}", wanted.display(), moved.display());
                Ok((moved, size))
            }
        }
    })
    .await
    .map_err(|e| CoreError::new(ErrorCode::Io, format!("moving the file failed: {e}")))?
}

fn move_blocking(src: &Path, dest_dir: &Path, name: &str) -> Result<(PathBuf, u64)> {
    std::fs::create_dir_all(dest_dir)?;
    let size = std::fs::metadata(src)?.len();
    for n in 0..10_000u32 {
        let target = dest_dir.join(http::naming::numbered(name, n));
        match OpenOptions::new().write(true).create_new(true).open(&target) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
        return engine::move_onto(src, &target).map(|()| (target, size));
    }
    Err(CoreError::new(
        ErrorCode::Io,
        format!("no free file name for {name} in {}", dest_dir.display()),
    ))
}

/// `fetch_metadata`'s answer for a plain file.
fn file_info(url: &str, probe: &Probe) -> MediaInfo {
    let name = probe.file_name(None);
    MediaInfo {
        kind: MediaKind::File,
        id: None,
        title: Some(name.clone()),
        uploader: None,
        duration: None,
        thumbnail: None,
        webpage_url: url.to_string(),
        extractor: None,
        is_live: false,
        formats: Vec::new(),
        heights: Vec::new(),
        entries: Vec::new(),
        file: Some(FileInfo {
            name,
            size: probe.total,
            mime_type: probe.content_type.clone(),
            resumable: probe.resumable,
        }),
    }
}

/// A file download's progress row.
fn file_progress(
    id: &str,
    downloaded: u64,
    total: Option<u64>,
    speed: Option<f64>,
    connections: u32,
    segments: Vec<SegmentProgress>,
) -> ProgressUpdate {
    let percent = total
        .filter(|t| *t > 0)
        .map(|t| (downloaded as f64 / t as f64 * 100.0).min(100.0));
    let eta = match (total, speed) {
        (Some(t), Some(s)) if s > 0.0 => Some((t.saturating_sub(downloaded) as f64 / s).round() as u64),
        _ => None,
    };
    ProgressUpdate {
        id: id.to_string(),
        state: DownloadState::Downloading,
        downloaded_bytes: downloaded,
        total_bytes: total,
        percent,
        speed,
        eta,
        stream_index: 1,
        stream_count: 1,
        connections: Some(connections),
        segments: Some(segments),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opening the store only builds a handle; no Keychain item is read or
    /// written.
    #[cfg(target_os = "macos")]
    #[test]
    fn logins_are_remembered_in_the_keychain_on_macos() {
        assert!(keychain().is_some());
    }

    /// Each tool's releases come from its GitHub page unless a test points
    /// that tool elsewhere.
    #[tokio::test]
    async fn releases_come_from_github_unless_pointed_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let logins: Arc<keyring_core::CredentialStore> = keyring_core::mock::Store::new().unwrap();
        let manager = Manager::open_with(dir.path(), Some(logins)).await.unwrap();
        manager.use_deno_releases("http://127.0.0.1:1/deno");

        assert_eq!(
            (
                manager.inner.releases(&install::YT_DLP),
                manager.inner.releases(&install::DENO)
            ),
            (
                "https://github.com/yt-dlp/yt-dlp/releases".to_owned(),
                "http://127.0.0.1:1/deno".to_owned()
            )
        );
    }

    #[rstest::rstest]
    #[case::half_done(500, Some(1000), Some(50.0))]
    #[case::total_zero(0, Some(0), None)]
    #[case::unknown_total(500, None, None)]
    #[case::more_than_the_total(1500, Some(1000), Some(100.0))]
    fn file_progress_percent(
        #[case] downloaded: u64,
        #[case] total: Option<u64>,
        #[case] percent: Option<f64>,
    ) {
        assert_eq!(
            file_progress("d", downloaded, total, None, 1, Vec::new()).percent,
            percent
        );
    }

    #[rstest::rstest]
    #[case::from_what_is_left(500, Some(1000), Some(100.0), Some(5))]
    #[case::stalled(500, Some(1000), Some(0.0), None)]
    #[case::no_speed_yet(500, Some(1000), None, None)]
    #[case::unknown_total(500, None, Some(100.0), None)]
    fn file_progress_eta(
        #[case] downloaded: u64,
        #[case] total: Option<u64>,
        #[case] speed: Option<f64>,
        #[case] eta: Option<u64>,
    ) {
        assert_eq!(
            file_progress("d", downloaded, total, speed, 1, Vec::new()).eta,
            eta
        );
    }

    mod move_to_destination {
        use super::*;

        const NAME: &str = "Video [id].mp4";

        fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("work/final/Video [id].mp4");
            std::fs::create_dir_all(src.parent().unwrap()).unwrap();
            std::fs::write(&src, b"new").unwrap();
            let dest = dir.path().join("dest");
            (dir, src, dest)
        }

        #[tokio::test]
        async fn keeps_the_name_when_free() {
            let (_dir, src, dest) = setup();

            let (path, _) = move_to_destination(src, dest.clone(), NAME.into(), false)
                .await
                .unwrap();

            assert_eq!(path, dest.join("Video [id].mp4"));
        }

        #[tokio::test]
        async fn adds_a_number_when_the_name_is_taken() {
            let (_dir, src, dest) = setup();
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::write(dest.join("Video [id].mp4"), b"old").unwrap();

            let (path, _) = move_to_destination(src, dest.clone(), NAME.into(), false)
                .await
                .unwrap();

            assert_eq!(path, dest.join("Video [id] (1).mp4"));
        }

        #[tokio::test]
        async fn leaves_the_existing_file_untouched() {
            let (_dir, src, dest) = setup();
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::write(dest.join("Video [id].mp4"), b"old").unwrap();

            move_to_destination(src, dest.clone(), NAME.into(), false)
                .await
                .unwrap();

            assert_eq!(std::fs::read(dest.join("Video [id].mp4")).unwrap(), b"old");
        }

        #[tokio::test]
        async fn reports_the_file_size() {
            let (_dir, src, dest) = setup();

            let (_, size) = move_to_destination(src, dest, NAME.into(), false).await.unwrap();

            assert_eq!(size, 3);
        }

        #[tokio::test]
        async fn uses_the_given_name_not_the_sources() {
            let (_dir, src, dest) = setup();

            let (path, _) = move_to_destination(src, dest.clone(), "a.zip".into(), false)
                .await
                .unwrap();

            assert_eq!(path, dest.join("a.zip"));
        }

        #[tokio::test]
        async fn overwrite_replaces_the_existing_file() {
            let (_dir, src, dest) = setup();
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::write(dest.join(NAME), b"old").unwrap();

            let (path, _) = move_to_destination(src, dest.clone(), NAME.into(), true)
                .await
                .unwrap();

            assert_eq!(path, dest.join(NAME));
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 1);
        }

        #[tokio::test]
        async fn overwrite_keeps_a_free_name() {
            let (_dir, src, dest) = setup();

            let (path, _) = move_to_destination(src, dest.clone(), NAME.into(), true)
                .await
                .unwrap();

            assert_eq!(path, dest.join(NAME));
        }

        /// A folder at the name can't be replaced by a file: the download keeps
        /// its numbered name and the folder stays.
        #[tokio::test]
        async fn overwrite_that_fails_keeps_the_numbered_file() {
            let (_dir, src, dest) = setup();
            std::fs::create_dir_all(dest.join(NAME).join("inside")).unwrap();

            let (path, _) = move_to_destination(src, dest.clone(), NAME.into(), true)
                .await
                .unwrap();

            assert_eq!(path, dest.join("Video [id] (1).mp4"));
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
            assert!(dest.join(NAME).join("inside").is_dir());
        }

        #[tokio::test]
        async fn removes_the_source() {
            let (_dir, src, dest) = setup();

            move_to_destination(src.clone(), dest, NAME.into(), false)
                .await
                .unwrap();

            assert!(!src.exists());
        }
    }

    #[cfg(unix)]
    mod recovery {
        use super::*;

        const FAKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-yt-dlp");

        struct Crashed {
            _dir: tempfile::TempDir,
            data: PathBuf,
            child: Child,
            pids: Vec<libc::pid_t>,
        }

        /// A data folder whose database says `downloading`, with a fake yt-dlp
        /// from the "previous run" still alive in its own process group.
        async fn crashed() -> Crashed {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("data");
            let work = dir.path().join("work");
            std::fs::create_dir_all(&work).unwrap();
            std::fs::create_dir_all(&data).unwrap();
            // A copy: the fake logs its runs beside itself.
            let fake = dir.path().join("yt-dlp");
            std::fs::copy(FAKE, &fake).unwrap();
            let argv = [
                "-P".to_string(),
                format!("temp:{}", work.display()),
                "--".into(),
                "https://fake.test/hang".into(),
            ];
            let child = process::command(&fake, &argv, "/usr/bin:/bin").spawn().unwrap();
            let pids_file = work.join("pids");
            let pids = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(text) = std::fs::read_to_string(&pids_file)
                        && text.ends_with('\n')
                    {
                        return text
                            .split_whitespace()
                            .map(|p| p.parse().unwrap())
                            .collect::<Vec<_>>();
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            let store = Store::open(&data.join(DB_FILE)).unwrap();
            store
                .save(&Download::sample("a", 1, DownloadState::Downloading))
                .unwrap();
            store.set_pid("a", child.id()).unwrap();
            Crashed {
                _dir: dir,
                data,
                child,
                pids,
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn open_turns_an_interrupted_download_into_paused() {
            let c = crashed().await;

            let manager = Manager::open(&c.data).await.unwrap();

            assert_eq!(manager.get("a").await.unwrap().state, DownloadState::Paused);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn open_stops_the_process_group_left_behind() {
            let mut c = crashed().await;

            let _manager = Manager::open(&c.data).await.unwrap();

            // Reap our own child so its zombie doesn't count as alive.
            let _ = tokio::time::timeout(Duration::from_secs(5), c.child.wait()).await;
            // SAFETY: signal 0 only checks that the process exists.
            assert!(c.pids.iter().all(|p| unsafe { libc::kill(*p, 0) } != 0));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn open_leaves_a_reused_pid_alone() {
            let dir = tempfile::tempdir().unwrap();
            let mut other = process::command(Path::new("/bin/sleep"), &["30".to_string()], "/usr/bin:/bin")
                .spawn()
                .unwrap();
            let store = Store::open(&dir.path().join(DB_FILE)).unwrap();
            store
                .save(&Download::sample("a", 1, DownloadState::Downloading))
                .unwrap();
            store.set_pid("a", other.id()).unwrap();
            drop(store);

            let _manager = Manager::open(dir.path()).await.unwrap();

            assert!(other.try_wait().unwrap().is_none());
            let pid = other.id().unwrap();
            process::terminate(&mut other, pid).await;
        }
    }

    mod find_file {
        use super::*;

        #[test]
        fn skips_partial_files() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.mp4.part"), b"").unwrap();

            assert_eq!(find_file(dir.path()), None);
        }

        #[test]
        fn finds_a_finished_file() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.mp4"), b"").unwrap();

            assert_eq!(find_file(dir.path()), Some(dir.path().join("a.mp4")));
        }
    }
}
