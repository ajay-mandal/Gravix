//! [`Manager`]: the public API. Owns the queue, runs yt-dlp jobs, batches
//! progress, and persists every state change.
//!
//! Each running download has one job task, and that task is the only writer
//! of the download's final state. `pause`, `cancel` and `remove` signal the job
//! and wait for it to finish, so a command and a dying process never race.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::BufReader;
use tokio::process::Child;
use tokio::sync::{Mutex, MutexGuard, Notify, RwLock, broadcast, oneshot, watch};

use crate::error::{CoreError, ErrorCode, Result};
use crate::lifecycle::{Action, transition_allowed};
use crate::model::{
    CoreEvent, Download, DownloadOptions, DownloadState, FormatChoice, MediaInfo, ProgressUpdate, Settings,
    ToolsStatus,
};
use crate::process;
use crate::progress::ProgressTracker;
use crate::store::Store;
use crate::tools::ToolPaths;
use crate::url::normalize_url;
use crate::ytdlp::args::{DownloadSpec, FINAL_SUBDIR, download_args, needs_ffmpeg};
use crate::ytdlp::parse::{Line, classify_error, parse_line};
use crate::ytdlp::{self, require_yt_dlp, spawn_error};

const DB_FILE: &str = "gravix.db";
const LOCK_FILE: &str = "gravix.lock";
/// App-managed tools folder, searched before PATH (empty in phase 1).
const BIN_DIR: &str = "bin";
/// Per-download work folders.
const TMP_DIR: &str = "tmp";
const EVENT_CAPACITY: usize = 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// Progress is written to the database at most this often (and on every state change).
const PROGRESS_SAVE_INTERVAL: Duration = Duration::from_secs(2);
const MAX_CONCURRENT_RANGE: std::ops::RangeInclusive<u32> = 1..=10;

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
    registry: Mutex<Registry>,
    events: broadcast::Sender<CoreEvent>,
    /// Latest progress per download since the last batch.
    pending: StdMutex<BTreeMap<String, ProgressUpdate>>,
    kick: Arc<Notify>,
    closed: AtomicBool,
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
    Completed(PathBuf),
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
        let settings = store.load_settings()?.unwrap_or_default();
        let tools = ToolPaths::resolve(&settings, &data_dir.join(BIN_DIR));
        recover(&store).await?;

        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let kick = Arc::new(Notify::new());
        let inner = Arc::new(Inner {
            data_dir: data_dir.to_path_buf(),
            store,
            settings: RwLock::new(settings),
            tools: RwLock::new(tools),
            registry: Mutex::new(Registry::default()),
            events,
            pending: StdMutex::new(BTreeMap::new()),
            kick: Arc::clone(&kick),
            closed: AtomicBool::new(false),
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

    /// Title, formats and (for playlists) entries of a page.
    ///
    /// # Errors
    /// `InvalidUrl`, `ToolMissing`, `Timeout`, `UnsupportedUrl`, or the error
    /// yt-dlp reported (`Unavailable`, `LoginRequired`, `Network`, …).
    pub async fn fetch_metadata(&self, url: &str) -> Result<MediaInfo> {
        self.inner.ensure_open()?;
        let url = normalize_url(url)?;
        let tools = self.inner.tools.read().await.clone();
        let cookies = self.inner.settings.read().await.cookies_from_browser.clone();
        ytdlp::fetch_metadata(&url, &tools, cookies.as_deref()).await
    }

    /// Queue a download of a page. It starts as soon as a slot is free.
    ///
    /// # Errors
    /// `InvalidUrl`; `ToolMissing` when yt-dlp (or ffmpeg, if the format needs
    /// it) isn't installed; `InvalidSettings` for a relative output folder.
    pub async fn start_download(&self, url: &str, options: DownloadOptions) -> Result<Download> {
        let inner = &self.inner;
        inner.ensure_open()?;
        let url = normalize_url(url)?;
        let settings = inner.settings.read().await.clone();
        let format = options.format.unwrap_or(settings.default_format);
        check_tools(&*inner.tools.read().await, &format)?;
        let output_dir = non_blank(options.output_dir).unwrap_or(settings.download_dir);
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
            title: None,
            thumbnail: None,
            extractor: None,
            media_id: None,
            duration: None,
            format,
            resolved_format: None,
            output_dir,
            filename: non_blank(options.filename),
            file_path: None,
            state: DownloadState::Queued,
            error: None,
            downloaded_bytes: 0,
            total_bytes: None,
            created_at: now,
            updated_at: now,
            completed_at: None,
        };
        let mut reg = inner.registry.lock().await;
        inner.ensure_open()?;
        inner.store.save(&download)?;
        inner.emit_updated(&download);
        reg.queue.push_back(download.id.clone());
        drop(reg);
        inner.kick.notify_one();
        Ok(download)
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
        Ok(d)
    }

    /// Start a failed or canceled download from scratch, choosing the format again.
    ///
    /// # Errors
    /// `NotFound`; `InvalidState` unless it is failed or canceled.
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
        inner.remove_work_dir(id).await;
        let _ = inner
            .events
            .send(CoreEvent::DownloadRemoved { id: id.to_string() });
        if delete_file && let Some(file) = d.file_path.filter(|_| d.state == DownloadState::Completed) {
            match tokio::fs::remove_file(&file).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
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

    /// Current settings.
    pub async fn settings(&self) -> Settings {
        self.inner.settings.read().await.clone()
    }

    /// Validate, save and apply settings. Tool paths are searched again, and a
    /// larger `max_concurrent` starts queued downloads at once.
    ///
    /// # Errors
    /// `InvalidSettings` for `max_concurrent` outside 1–10 or a relative
    /// download folder; `Storage`.
    pub async fn update_settings(&self, settings: Settings) -> Result<Settings> {
        let inner = &self.inner;
        if !MAX_CONCURRENT_RANGE.contains(&settings.max_concurrent) {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                "maxConcurrent must be between 1 and 10",
            ));
        }
        if !Path::new(&settings.download_dir).is_absolute() {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                "downloadDir must be an absolute path",
            ));
        }
        inner.store.save_settings(&settings)?;
        *inner.tools.write().await = ToolPaths::resolve(&settings, &inner.data_dir.join(BIN_DIR));
        *inner.settings.write().await = settings.clone();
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
            d.resolved_format = None;
            d.downloaded_bytes = 0;
            d.total_bytes = None;
            d.file_path = None;
            d.completed_at = None;
        }
        d.error = None;
        inner.set_state(&mut d, DownloadState::Queued);
        reg.queue.push_back(d.id.clone());
        drop(reg);
        inner.kick.notify_one();
        Ok(d)
    }
}

impl Inner {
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

    fn work_dir(&self, id: &str) -> PathBuf {
        self.data_dir.join(TMP_DIR).join(id)
    }

    async fn remove_work_dir(&self, id: &str) {
        match tokio::fs::remove_dir_all(self.work_dir(id)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(id, error = %e, "could not delete work folder");
            }
            _ => {}
        }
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
        if let Err(e) = self.store.save(d) {
            tracing::error!(id = %d.id, error = %e, "could not save download");
        }
        self.emit_updated(d);
    }

    fn save_progress(&self, d: &Download) {
        if let Err(e) = self.store.save(d) {
            tracing::warn!(id = %d.id, error = %e, "could not save progress");
        }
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
        let max = self.settings.read().await.max_concurrent.clamp(1, 10) as usize;
        let mut reg = self.registry.lock().await;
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
    }

    async fn run_job(
        self: Arc<Self>,
        id: String,
        mut stop: oneshot::Receiver<Stop>,
        done: watch::Sender<bool>,
    ) {
        let finished = match self.get(&id) {
            Ok(mut d) => {
                let outcome = self.execute(&mut d, &mut stop).await;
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
        reg.jobs.remove(&id);
        drop(reg);
        let _ = done.send(true);
        self.kick.notify_one();
    }

    /// Run yt-dlp for one download until it finishes, fails or is stopped.
    async fn execute(&self, d: &mut Download, stop: &mut oneshot::Receiver<Stop>) -> Outcome {
        self.set_state(d, DownloadState::Starting);
        let tools = self.tools.read().await.clone();
        let cookies = self.settings.read().await.cookies_from_browser.clone();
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
        let argv = download_args(
            &DownloadSpec {
                url: &d.url,
                format: &d.format,
                resolved_format: d.resolved_format.as_deref(),
                work_dir: &work,
                filename: d.filename.as_deref(),
                cookies_from_browser: cookies.as_deref(),
            },
            &tools,
        );
        let mut child = match process::command(program, &argv, &tools.child_path()).spawn() {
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
                Some(file) => Outcome::Completed(file),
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
            Outcome::Completed(file) => match move_to_destination(file, PathBuf::from(&d.output_dir)).await {
                Ok((path, size)) => {
                    self.remove_work_dir(&d.id).await;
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
            },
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
/// Returns the final path and the file size.
async fn move_to_destination(src: PathBuf, dest_dir: PathBuf) -> Result<(PathBuf, u64)> {
    tokio::task::spawn_blocking(move || move_blocking(&src, &dest_dir))
        .await
        .map_err(|e| CoreError::new(ErrorCode::Io, format!("moving the file failed: {e}")))?
}

fn move_blocking(src: &Path, dest_dir: &Path) -> Result<(PathBuf, u64)> {
    std::fs::create_dir_all(dest_dir)?;
    let size = std::fs::metadata(src)?.len();
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".into());
    let ext = src.extension().map(|e| e.to_string_lossy().into_owned());
    for n in 0..10_000u32 {
        let name = match (n, &ext) {
            (0, Some(ext)) => format!("{stem}.{ext}"),
            (0, None) => stem.clone(),
            (n, Some(ext)) => format!("{stem} ({n}).{ext}"),
            (n, None) => format!("{stem} ({n})"),
        };
        let target = dest_dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&target) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
        return match std::fs::rename(src, &target) {
            Ok(()) => Ok((target, size)),
            Err(e) if is_cross_device(&e) => match std::fs::copy(src, &target) {
                Ok(_) => {
                    let _ = std::fs::remove_file(src);
                    Ok((target, size))
                }
                Err(e) => {
                    // Don't leave a truncated file in the user's folder.
                    let _ = std::fs::remove_file(&target);
                    Err(e.into())
                }
            },
            Err(e) => {
                let _ = std::fs::remove_file(&target);
                Err(e.into())
            }
        };
    }
    Err(CoreError::new(
        ErrorCode::Io,
        format!("no free file name for {stem} in {}", dest_dir.display()),
    ))
}

fn is_cross_device(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::CrossesDevices
}

#[cfg(test)]
mod tests {
    use super::*;

    mod move_to_destination {
        use super::*;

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

            let (path, _) = move_to_destination(src, dest.clone()).await.unwrap();

            assert_eq!(path, dest.join("Video [id].mp4"));
        }

        #[tokio::test]
        async fn adds_a_number_when_the_name_is_taken() {
            let (_dir, src, dest) = setup();
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::write(dest.join("Video [id].mp4"), b"old").unwrap();

            let (path, _) = move_to_destination(src, dest.clone()).await.unwrap();

            assert_eq!(path, dest.join("Video [id] (1).mp4"));
        }

        #[tokio::test]
        async fn leaves_the_existing_file_untouched() {
            let (_dir, src, dest) = setup();
            std::fs::create_dir_all(&dest).unwrap();
            std::fs::write(dest.join("Video [id].mp4"), b"old").unwrap();

            move_to_destination(src, dest.clone()).await.unwrap();

            assert_eq!(std::fs::read(dest.join("Video [id].mp4")).unwrap(), b"old");
        }

        #[tokio::test]
        async fn reports_the_file_size() {
            let (_dir, src, dest) = setup();

            let (_, size) = move_to_destination(src, dest).await.unwrap();

            assert_eq!(size, 3);
        }

        #[tokio::test]
        async fn removes_the_source() {
            let (_dir, src, dest) = setup();

            move_to_destination(src.clone(), dest).await.unwrap();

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
            let argv = [
                "-P".to_string(),
                format!("temp:{}", work.display()),
                "--".into(),
                "https://fake.test/hang".into(),
            ];
            let child = process::command(Path::new(FAKE), &argv, "/usr/bin:/bin")
                .spawn()
                .unwrap();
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
