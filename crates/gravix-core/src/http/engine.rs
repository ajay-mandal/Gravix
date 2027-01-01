// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from Xtreme Download Manager (XDM), Copyright (C) Subhra Das Gupta,
// GNU GPL with no version limit (used here under version 3, GPL-2.0 §9): SegmentDownloader.java, AbstractChannel.java, HttpChannel.java.
// Changed for Gravix: rewritten in Rust, 2027.

//! Runs one direct-file download: prepares the part file and journal, keeps up
//! to `max_segments` connections busy (XDM's `SegmentDownloader`), checkpoints
//! the journal, and restarts once if the file changes on the server.
//!
//! Workers are tokio tasks, one per active segment. They share the segment
//! table (a `std` mutex, never held across `.await`) and the part file, which
//! they write at positions from `spawn_blocking`. The scheduler loop owns
//! everything else: retries, splits, progress, checkpoints, stop.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use reqwest::header::{CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::limiter::{Limiter, MAX_BATCH};
use super::naming;
use super::probe::{Probe, Target, with_login};
use super::segments::{SegmentRecord, SegmentTable, UNKNOWN_END, backoff};
use super::{parse_content_range, retryable_status, status_error, transport_error};
use crate::categories::category_of;
use crate::credentials::{Credentials, Logins};
use crate::error::{CoreError, ErrorCode, Result};
use crate::model::{CategoryFolders, SegmentProgress};
use crate::store::Store;

/// XDM's `minSegmentSize`: a remainder smaller than this is not split.
pub(crate) const MIN_SEGMENT: u64 = 256 * 1024;
const TICK: Duration = Duration::from_millis(250);
/// The journal is checkpointed this often (and on pause).
const SAVE_INTERVAL: Duration = Duration::from_secs(2);
/// A segment failing this many times in a row, with nothing else active,
/// fails the download (HTTP statuses, responses that break off).
const MAX_FAILS: u32 = 7;
/// Without any response at all (network down), XDM retried every 5 s until
/// stopped; Gravix does the same until no byte has arrived for this long.
const OFFLINE_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 6 } else { 300 });
const SPEED_WINDOW: Duration = Duration::from_secs(3);

/// What survives a restart of the app: enough to continue where the bytes on
/// disk end. Never holds the (possibly expiring) redirected URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Journal {
    pub part_path: PathBuf,
    /// The final name (the part file is this plus `.part`).
    pub file_name: String,
    pub total: Option<u64>,
    pub resumable: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub segments: Vec<SegmentRecord>,
}

/// One download's inputs.
pub(crate) struct FileJob<'a> {
    pub id: &'a str,
    /// The URL the user gave (redirects are resolved again on every run).
    pub url: &'a Url,
    /// The download's folder; with `category_folders`, only the base for a
    /// new part file, which goes to its category's folder.
    pub output_dir: &'a Path,
    /// Set while the download's folder is still to be chosen from its
    /// category (`sortByCategory` on).
    pub category_folders: Option<&'a CategoryFolders>,
    /// The user's file name without extension.
    pub stem: Option<&'a str>,
    /// `overwriteExisting`: a file already at the final name doesn't make
    /// the part file take a numbered name.
    pub overwrite: bool,
    /// The user's `maxSegments`, read on every planning pass, so a change
    /// applies to a running download.
    pub max_segments: &'a AtomicUsize,
    pub client: &'a Client,
    /// Saved logins, read when the site asks for one.
    pub logins: &'a Arc<Logins>,
    /// The global speed limit, then this download's own.
    pub limiters: [&'a Arc<Limiter>; 2],
    pub store: &'a Store,
}

/// What the engine reports while it runs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Event {
    /// The server answered and the part file is ready (again after a restart).
    Confirmed {
        name: String,
        /// The part file's folder, where the finished file goes.
        dir: PathBuf,
        total: Option<u64>,
        resumable: bool,
        downloaded: u64,
    },
    /// About every 250 ms.
    Progress {
        downloaded: u64,
        total: Option<u64>,
        speed: Option<f64>,
        connections: u32,
        segments: Vec<SegmentProgress>,
    },
    /// The journal was saved with this many bytes on disk.
    Saved { downloaded: u64 },
}

/// How a run ended.
#[derive(Debug)]
pub(crate) enum Outcome<S> {
    /// Every byte is in `part`; it should become `name`.
    Completed {
        part: PathBuf,
        name: String,
    },
    /// `stop` fired; the journal is saved.
    Stopped(S),
    Failed(CoreError),
}

/// Download one file until it completes, fails, or `stop` resolves.
/// `first` is the probe the caller already made (or its error).
pub(crate) async fn run<F, E>(
    job: &FileJob<'_>,
    first: Result<Probe>,
    stop: &mut F,
    emit: &mut E,
) -> Outcome<F::Output>
where
    F: Future + Unpin,
    E: FnMut(Event) + Send,
{
    let mut probe = first;
    let mut restarted = false;
    loop {
        probe = match wait_for_an_answer(job, probe, stop).await {
            Ok(p) => p,
            Err(s) => return Outcome::Stopped(s),
        };
        let prepared = match prepare(job, probe).await {
            Ok(p) => p,
            Err(e) => return Outcome::Failed(e),
        };
        let part = &prepared.journal.part_path;
        emit(Event::Confirmed {
            name: prepared.journal.file_name.clone(),
            dir: part
                .parent()
                .map_or_else(|| job.output_dir.to_path_buf(), Path::to_path_buf),
            total: prepared.journal.total,
            resumable: prepared.journal.resumable,
            downloaded: prepared.table.written_total(),
        });
        match transfer(job, prepared, stop, emit).await {
            Transfer::Done(journal) => {
                return Outcome::Completed {
                    part: journal.part_path,
                    name: journal.file_name,
                };
            }
            Transfer::Stopped(s) => return Outcome::Stopped(s),
            Transfer::Failed(e) => return Outcome::Failed(e),
            Transfer::Changed if restarted => {
                return Outcome::Failed(CoreError::new(
                    ErrorCode::Unavailable,
                    "the server's answers don't match the file (it changed during the download)",
                ));
            }
            Transfer::Changed => {
                // Ask again: `prepare` starts over only when a file answer
                // differs from the journal; a page or an error keeps the part.
                tracing::info!(id = job.id, "an answer didn't match the file; checking again");
                restarted = true;
                probe = tokio::select! {
                    s = &mut *stop => return Outcome::Stopped(s),
                    p = super::probe(job.client, job.url, job.logins) => p,
                };
            }
        }
    }
}

/// A probe error means no response (the network is down), so probe again,
/// with the segments' backoff, until [`OFFLINE_LIMIT`] has passed: the rule a
/// run follows for an outage. A refused certificate or login (the site's or
/// the proxy's) is returned at once.
/// `Err` is `stop`'s output.
async fn wait_for_an_answer<F: Future + Unpin>(
    job: &FileJob<'_>,
    mut probe: Result<Probe>,
    stop: &mut F,
) -> std::result::Result<Result<Probe>, F::Output> {
    let started = Instant::now();
    let mut fails = 0;
    while probe.as_ref().is_err_and(|e| {
        !matches!(
            e.code,
            ErrorCode::Certificate | ErrorCode::CredentialsRequired | ErrorCode::ProxyLoginRequired
        )
    }) && started.elapsed() < OFFLINE_LIMIT
    {
        fails += 1;
        tracing::info!(id = job.id, fails, "no answer from the server; trying again");
        let again = async {
            tokio::time::sleep(backoff(fails)).await;
            super::probe(job.client, job.url, job.logins).await
        };
        probe = tokio::select! {
            s = &mut *stop => return Err(s),
            p = again => p,
        };
    }
    Ok(probe)
}

/// Delete a download's part file and journal (cancel, retry, remove, restart).
pub(crate) async fn discard(store: &Store, id: &str) {
    if let Some(journal) = load_journal(store, id) {
        match tokio::fs::remove_file(&journal.part_path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(id, error = %e, "could not delete the part file");
            }
            _ => {}
        }
    }
    if let Err(e) = store.delete_journal(id) {
        tracing::warn!(id, error = %e, "could not delete the journal");
    }
}

fn load_journal(store: &Store, id: &str) -> Option<Journal> {
    let json = match store.load_journal(id) {
        Ok(json) => json?,
        Err(e) => {
            tracing::warn!(id, error = %e, "could not read the journal");
            return None;
        }
    };
    serde_json::from_str(&json)
        .inspect_err(|e| tracing::warn!(id, error = %e, "unreadable journal; starting again"))
        .ok()
}

fn save_journal(store: &Store, id: &str, journal: &Journal) -> Result<()> {
    store.save_journal(id, &serde_json::to_string(journal)?)
}

struct Prepared {
    journal: Journal,
    file: Arc<File>,
    table: SegmentTable,
    /// The probe's response, streamed by the first segment of a fresh download.
    first: Option<Response>,
    final_url: Url,
    login: Option<Credentials>,
}

/// Whether a server answer still describes the journal's file: same length,
/// and the same ETag (or, without ETags on both sides, the same Last-Modified).
fn same_file(total: Option<u64>, etag: Option<&str>, last_modified: Option<&str>, probe: &Probe) -> bool {
    total == probe.total
        && validators_agree(
            (etag, last_modified),
            (probe.etag.as_deref(), probe.last_modified.as_deref()),
        )
}

/// Two `(ETag, Last-Modified)` pairs describe the same file: the ETags match
/// when both have one, otherwise the dates when both have one.
fn validators_agree(a: (Option<&str>, Option<&str>), b: (Option<&str>, Option<&str>)) -> bool {
    match (a.0, b.0, a.1, b.1) {
        (Some(x), Some(y), _, _) => x == y,
        (_, _, Some(x), Some(y)) => x == y,
        _ => true,
    }
}

/// Continue from the journal when the server still serves the same file, or
/// start fresh. An inconclusive answer (error status, a page instead of the
/// file) fails the run and keeps the part file and journal.
async fn prepare(job: &FileJob<'_>, probe: Result<Probe>) -> Result<Prepared> {
    let journal = load_journal(job.store, job.id);
    let mut probe = probe?;
    match probe.target(false) {
        None => return Err(status_error(probe.status)),
        Some(Target::Page) => {
            return Err(CoreError::new(
                ErrorCode::Unavailable,
                "the link no longer points at the file (the server sent a web page)",
            ));
        }
        Some(Target::File) => {}
    }
    if let Some(journal) = journal {
        let same = same_file(
            journal.total,
            journal.etag.as_deref(),
            journal.last_modified.as_deref(),
            &probe,
        );
        if same && probe.resumable && journal.resumable {
            match OpenOptions::new().write(true).open(&journal.part_path) {
                Ok(file) => {
                    let table = SegmentTable::from_records(&journal.segments);
                    if let Some(total) = journal.total {
                        let dir = journal.part_path.parent().unwrap_or(job.output_dir);
                        ensure_space(dir, total.saturating_sub(table.written_total()))?;
                    }
                    return Ok(Prepared {
                        journal,
                        file: Arc::new(file),
                        table,
                        first: None,
                        final_url: probe.final_url,
                        login: probe.login,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tracing::info!(id = job.id, "the part file is gone; starting again");
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            tracing::info!(
                id = job.id,
                same,
                resumable = probe.resumable,
                "cannot resume; starting again"
            );
        }
        discard(job.store, job.id).await;
    }
    let name = probe.file_name(job.stem);
    let dir = match job.category_folders {
        Some(folders) => folders.folder(category_of(&name), job.output_dir),
        None => job.output_dir.to_path_buf(),
    };
    tokio::fs::create_dir_all(&dir).await?;
    if let Some(total) = probe.total {
        ensure_space(&dir, total)?;
    }
    let (total, overwrite) = (probe.total, job.overwrite);
    let (part_path, file) = tokio::task::spawn_blocking(move || create_part(&dir, &name, total, overwrite))
        .await
        .map_err(|e| CoreError::new(ErrorCode::Io, format!("creating the part file failed: {e}")))??;
    let table = SegmentTable::new(total);
    let journal = Journal {
        file_name: file_name_of(&part_path),
        part_path,
        total,
        resumable: probe.resumable,
        etag: probe.etag.clone(),
        last_modified: probe.last_modified.clone(),
        segments: table.records(),
    };
    // Recorded before any byte is fetched, so a crash can't orphan the file.
    if let Err(e) = save_journal(job.store, job.id, &journal) {
        let _ = std::fs::remove_file(&journal.part_path);
        return Err(e);
    }
    Ok(Prepared {
        journal,
        file: Arc::new(file),
        table,
        first: probe.response.take(),
        final_url: probe.final_url,
        login: probe.login,
    })
}

/// The final name a part path stands for (`a.zip.part` → `a.zip`).
fn file_name_of(part: &Path) -> String {
    let name = part
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.strip_suffix(".part").map(String::from).unwrap_or(name)
}

/// Reserve `<name>.part` and preallocate it. `set_len` makes a sparse file
/// on APFS.
fn create_part(dir: &Path, name: &str, total: Option<u64>, overwrite: bool) -> Result<(PathBuf, File)> {
    let (part, file) = reserve_part(dir, name, overwrite)?;
    if let Some(total) = total
        && let Err(e) = file.set_len(total)
    {
        let _ = std::fs::remove_file(&part);
        return Err(e.into());
    }
    Ok((part, file))
}

/// Create an empty `<name>.part`, or a numbered one free as both file and
/// part (only as a part with `overwrite`).
fn reserve_part(dir: &Path, name: &str, overwrite: bool) -> Result<(PathBuf, File)> {
    for n in 0..10_000u32 {
        let candidate = naming::numbered(name, n);
        if !overwrite && dir.join(&candidate).exists() {
            continue;
        }
        let part = dir.join(format!("{candidate}.part"));
        match OpenOptions::new().write(true).create_new(true).open(&part) {
            Ok(file) => return Ok((part, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(CoreError::new(
        ErrorCode::Io,
        format!("no free file name for {name} in {}", dir.display()),
    ))
}

/// XDM's "save as" for a stopped file download: move its part file to `dir`,
/// named `stem` plus the file's extension (or under its current name), and
/// record that in the journal, so the next run continues there. Returns the
/// final name, or `None` when there is no part file to move: the next run
/// then starts in `dir`.
///
/// # Errors
/// `Io` when the part file can't be moved (it stays where it was).
pub(crate) async fn relocate(
    store: &Store,
    id: &str,
    dir: PathBuf,
    stem: Option<&str>,
    overwrite: bool,
) -> Result<Option<String>> {
    let Some(mut journal) = load_journal(store, id) else {
        return Ok(None);
    };
    let name = match stem.map(naming::sanitize).filter(|s| !s.is_empty()) {
        Some(stem) => match naming::extension(&journal.file_name) {
            Some(ext) => format!("{stem}.{ext}"),
            None => stem,
        },
        None => journal.file_name.clone(),
    };
    if dir.join(format!("{name}.part")) == journal.part_path {
        return Ok(Some(name));
    }
    if !journal.part_path.exists() {
        discard(store, id).await;
        return Ok(None);
    }
    let from = journal.part_path.clone();
    let part = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)?;
        let (part, _) = reserve_part(&dir, &name, overwrite)?;
        move_onto(&from, &part)?;
        Ok::<_, CoreError>(part)
    })
    .await
    .map_err(|e| CoreError::new(ErrorCode::Io, format!("moving the part file failed: {e}")))??;
    journal.file_name = file_name_of(&part);
    journal.part_path = part;
    save_journal(store, id, &journal)?;
    Ok(Some(journal.file_name))
}

/// Move `src` onto `target`, a file reserved for it: a rename, or a copy
/// across volumes. On failure `target` is deleted and `src` stays.
pub(crate) fn move_onto(src: &Path, target: &Path) -> Result<()> {
    let moved = match std::fs::rename(src, target) {
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => std::fs::copy(src, target).map(|_| {
            let _ = std::fs::remove_file(src);
        }),
        other => other,
    };
    if let Err(e) = moved {
        // Don't leave a truncated file in the user's folder.
        let _ = std::fs::remove_file(target);
        return Err(e.into());
    }
    Ok(())
}

/// XDM's free-space check: fail before downloading what won't fit.
fn ensure_space(dir: &Path, needed: u64) -> Result<()> {
    if let Some(free) = free_space(dir)
        && free < needed
    {
        return Err(CoreError::new(
            ErrorCode::DiskFull,
            format!("not enough free space: {needed} bytes needed, {free} available"),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a valid C string and `stat` is written by statvfs
    // before it is read (only on success).
    let rc = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: statvfs returned 0, so it filled `stat`.
    let stat = unsafe { stat.assume_init() };
    #[expect(
        clippy::useless_conversion,
        reason = "the field types differ between platforms"
    )]
    let free = u64::from(stat.f_bavail).saturating_mul(u64::from(stat.f_frsize));
    Some(free)
}

#[cfg(not(unix))]
fn free_space(_dir: &Path) -> Option<u64> {
    None
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], at: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, at)
}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], at: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let n = file.seek_write(&buf[done..], at + done as u64)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        done += n;
    }
    Ok(())
}

/// State shared by the scheduler and the workers of one run.
struct Shared {
    table: Mutex<SegmentTable>,
    file: Arc<File>,
    client: Client,
    logins: Arc<Logins>,
    original: Url,
    /// The probe's final URL and the login its site accepted, pinned
    /// together for the run; re-resolved on 401/403/404/410.
    pinned: Mutex<(Url, Option<Credentials>)>,
    total: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    /// Every write waits for both: the global limit and the download's own.
    limiters: [Arc<Limiter>; 2],
}

impl Shared {
    /// Bytes to buffer per write: the smaller of the limits' batches.
    fn batch(&self) -> usize {
        self.limiters.iter().map(|l| l.batch()).min().unwrap_or(MAX_BATCH)
    }

    fn table(&self) -> MutexGuard<'_, SegmentTable> {
        self.table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn pinned(&self) -> (Url, Option<Credentials>) {
        self.pinned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn pin(&self, url: Url, login: Option<Credentials>) {
        *self
            .pinned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (url, login);
    }

    /// `If-Range` needs a strong ETag (RFC 9110 §13.1.5); otherwise
    /// Last-Modified, otherwise nothing (Content-Range is still checked).
    fn if_range(&self) -> Option<&str> {
        match self.etag.as_deref() {
            Some(e) if !e.starts_with("W/") => Some(e),
            _ => self.last_modified.as_deref(),
        }
    }
}

enum Transfer<S> {
    Done(Journal),
    Stopped(S),
    Failed(CoreError),
    /// The server now serves a different file.
    Changed,
}

/// Why a worker stopped.
#[derive(Debug)]
enum End {
    /// Its segment is complete.
    Finished,
    /// Its segment was absorbed by the one before it.
    Gone,
    Cancelled,
    Failed(Failure),
}

#[derive(Debug)]
enum Failure {
    /// Local I/O: fails the download at once.
    Io(CoreError),
    /// The file on the server changed.
    Changed,
    /// No response at all (DNS, connect, timeout): the network may be down,
    /// so retry until no byte has arrived for [`OFFLINE_LIMIT`].
    Offline(CoreError),
    /// A response that broke off (reset, early end): retry up to
    /// [`MAX_FAILS`] times in a row.
    Broken(CoreError),
    /// An HTTP status. Servers that cap connections answer extra ones with
    /// 403/429/503, so it lowers the connection cap while others still run.
    Status { error: CoreError, retryable: bool },
}

async fn transfer<F, E>(
    job: &FileJob<'_>,
    prepared: Prepared,
    stop: &mut F,
    emit: &mut E,
) -> Transfer<F::Output>
where
    F: Future + Unpin,
    E: FnMut(Event) + Send,
{
    let Prepared {
        mut journal,
        file,
        table,
        mut first,
        final_url,
        login,
    } = prepared;
    let split = journal.resumable && journal.total.is_some();
    // The connections the server accepts, learned from refusals; the user's
    // `maxSegments` limits it further on each pass.
    let mut cap = if split { usize::MAX } else { 1 };
    let shared = Arc::new(Shared {
        table: Mutex::new(table),
        file,
        client: job.client.clone(),
        logins: Arc::clone(job.logins),
        original: job.url.clone(),
        pinned: Mutex::new((final_url, login)),
        total: journal.total,
        etag: journal.etag.clone(),
        last_modified: journal.last_modified.clone(),
        limiters: job.limiters.map(Arc::clone),
    });
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let mut workers: JoinSet<(u32, End)> = JoinSet::new();
    let mut speed = Speed::default();
    let mut last_save = Instant::now();
    let (mut last_data, mut last_bytes) = (Instant::now(), shared.table().written_total());
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let outcome = loop {
        if shared.table().all_finished() {
            break Transfer::Done(journal.clone());
        }
        let max = cap.min(job.max_segments.load(Ordering::Relaxed).max(1));
        let planned = shared.table().plan(max, MIN_SEGMENT, split, Instant::now());
        for id in planned {
            let stream = if id == 0 { first.take() } else { None };
            workers.spawn(worker(Arc::clone(&shared), id, stream, cancel_rx.clone()));
        }
        // The probe's response is only useful to the first segment's first attempt.
        first = None;
        tokio::select! {
            s = &mut *stop => break Transfer::Stopped(s),
            Some(joined) = workers.join_next(), if !workers.is_empty() => {
                let (id, end) = joined.unwrap_or_else(|e| {
                    (u32::MAX, End::Failed(Failure::Io(CoreError::new(ErrorCode::Unknown, format!("a download task failed: {e}")))))
                });
                match end {
                    End::Finished => shared.table().release(id),
                    End::Gone | End::Cancelled => {}
                    End::Failed(Failure::Io(e)) => break Transfer::Failed(e),
                    End::Failed(Failure::Changed) => break Transfer::Changed,
                    End::Failed(Failure::Offline(e)) => {
                        let rule = Rule::Offline(last_data.elapsed());
                        if let Some(e) = segment_failed(&shared, id, e, rule, split, &mut cap) {
                            break Transfer::Failed(e);
                        }
                    }
                    End::Failed(Failure::Broken(e)) => {
                        if let Some(e) = segment_failed(&shared, id, e, Rule::Broken, split, &mut cap) {
                            break Transfer::Failed(e);
                        }
                    }
                    End::Failed(Failure::Status { error, retryable }) => {
                        let rule = Rule::Status(retryable);
                        if let Some(e) = segment_failed(&shared, id, error, rule, split, &mut cap) {
                            break Transfer::Failed(e);
                        }
                    }
                }
            }
            _ = tick.tick() => {
                let (downloaded, connections, segments) = {
                    let t = shared.table();
                    (t.written_total(), u32::try_from(t.active_count()).unwrap_or(u32::MAX), t.progress())
                };
                if downloaded != last_bytes {
                    (last_data, last_bytes) = (Instant::now(), downloaded);
                }
                emit(Event::Progress {
                    downloaded,
                    total: journal.total,
                    speed: speed.update(Instant::now(), downloaded),
                    connections,
                    segments,
                });
                if last_save.elapsed() >= SAVE_INTERVAL {
                    match checkpoint(job, &shared, &mut journal).await {
                        Ok(downloaded) => emit(Event::Saved { downloaded }),
                        Err(e) => break Transfer::Failed(e),
                    }
                    last_save = Instant::now();
                }
            }
        }
    };

    // Stop every worker and wait for in-flight writes before the last snapshot.
    let _ = cancel_tx.send(true);
    while workers.join_next().await.is_some() {}
    shared.table().release_all();
    match outcome {
        Transfer::Done(mut journal) => {
            let file = Arc::clone(&shared.file);
            // Unknown length: an earlier, longer attempt may have left bytes
            // past the end the last attempt reached.
            let truncate = journal.total.is_none().then(|| shared.table().written_total());
            let finish = move || {
                if let Some(len) = truncate {
                    file.set_len(len)?;
                }
                file.sync_all()
            };
            if let Err(e) = blocking_io(finish).await {
                return Transfer::Failed(e);
            }
            journal.segments = shared.table().records();
            // The unknown length is now known.
            journal.total = Some(shared.table().written_total());
            Transfer::Done(journal)
        }
        Transfer::Stopped(s) => {
            if let Err(e) = checkpoint(job, &shared, &mut journal).await {
                tracing::warn!(id = job.id, error = %e, "could not save the journal");
            }
            Transfer::Stopped(s)
        }
        Transfer::Failed(e) => {
            if let Err(e) = checkpoint(job, &shared, &mut journal).await {
                tracing::warn!(id = job.id, error = %e, "could not save the journal");
            }
            Transfer::Failed(e)
        }
        Transfer::Changed => {
            // `prepare` resumes from this if the file turns out unchanged.
            if let Err(e) = checkpoint(job, &shared, &mut journal).await {
                tracing::warn!(id = job.id, error = %e, "could not save the journal");
            }
            Transfer::Changed
        }
    }
}

/// When a failed segment gives up (with nothing else active).
#[derive(Debug, Clone, Copy)]
enum Rule {
    /// No response: after [`OFFLINE_LIMIT`] without data (this long so far).
    Offline(Duration),
    /// A broken response: after [`MAX_FAILS`] in a row.
    Broken,
    /// An HTTP status: at once unless retryable, then after [`MAX_FAILS`].
    Status(bool),
}

/// Handle a failed segment. Returns the error when the download must fail:
/// nothing else is active and `rule` says the segment can't go on.
fn segment_failed(
    shared: &Shared,
    id: u32,
    error: CoreError,
    rule: Rule,
    split: bool,
    cap: &mut usize,
) -> Option<CoreError> {
    let mut t = shared.table();
    if !split {
        // No ranges: the next attempt starts over.
        t.rewind(id);
    }
    let fails = t.fail(id, Instant::now());
    let active = t.active_count();
    drop(t);
    tracing::debug!(id, fails, active, error = %error.message, "segment failed");
    if matches!(rule, Rule::Status(_)) && active > 0 {
        *cap = (*cap).min(active).max(1);
    }
    let give_up = active == 0
        && match rule {
            Rule::Offline(idle) => idle >= OFFLINE_LIMIT,
            Rule::Broken | Rule::Status(true) => fails >= MAX_FAILS,
            Rule::Status(false) => true,
        };
    give_up.then_some(error)
}

/// Save the journal: snapshot what is written, sync the file, then save that
/// snapshot, so the journal never claims bytes that aren't on disk.
async fn checkpoint(job: &FileJob<'_>, shared: &Shared, journal: &mut Journal) -> Result<u64> {
    let (records, downloaded) = {
        let t = shared.table();
        (t.records(), t.written_total())
    };
    let file = Arc::clone(&shared.file);
    blocking_io(move || file.sync_data()).await?;
    journal.segments = records;
    save_journal(job.store, job.id, journal)?;
    Ok(downloaded)
}

async fn blocking_io(f: impl FnOnce() -> std::io::Result<()> + Send + 'static) -> Result<()> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| CoreError::new(ErrorCode::Io, format!("file task failed: {e}")))?
        .map_err(CoreError::from)
}

/// Bytes per second over the last few seconds.
#[derive(Default)]
struct Speed {
    samples: VecDeque<(Instant, u64)>,
}

impl Speed {
    fn update(&mut self, now: Instant, bytes: u64) -> Option<f64> {
        self.samples.push_back((now, bytes));
        while let Some(&(t, _)) = self.samples.front()
            && now.duration_since(t) > SPEED_WINDOW
        {
            self.samples.pop_front();
        }
        let &(t0, b0) = self.samples.front()?;
        let secs = now.duration_since(t0).as_secs_f64();
        (secs >= 0.5).then(|| bytes.saturating_sub(b0) as f64 / secs)
    }
}

async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    let _ = cancel.wait_for(|c| *c).await;
}

async fn worker(
    shared: Arc<Shared>,
    id: u32,
    first: Option<Response>,
    mut cancel: watch::Receiver<bool>,
) -> (u32, End) {
    let end = work(&shared, id, first, &mut cancel).await;
    (id, end)
}

/// One segment's connection loop (XDM's `AbstractChannel.run`).
async fn work(
    shared: &Shared,
    id: u32,
    mut first: Option<Response>,
    cancel: &mut watch::Receiver<bool>,
) -> End {
    let mut reresolved = false;
    'connect: loop {
        let Some((from, end)) = shared.table().restart_point(id) else {
            return End::Gone;
        };
        if from == end {
            return End::Finished;
        }
        let response = match first.take() {
            Some(r) => r,
            None => {
                let range = if end == UNKNOWN_END {
                    format!("bytes={from}-")
                } else {
                    format!("bytes={from}-{}", end - 1)
                };
                let (url, login) = shared.pinned();
                let mut req = with_login(shared.client.get(url), login.as_ref()).header(RANGE, range);
                if let Some(v) = shared.if_range() {
                    req = req.header(IF_RANGE, v);
                }
                tokio::select! {
                    biased;
                    () = cancelled(cancel) => return End::Cancelled,
                    r = req.send() => match r {
                        Ok(r) => r,
                        Err(e) => return End::Failed(no_answer(&e)),
                    },
                }
            }
        };
        let sent_to = match check(shared, &response, from) {
            Ok(end) => end,
            Err(Check::Reresolve(status)) if !reresolved => {
                reresolved = true;
                if reresolve(shared, cancel).await {
                    continue 'connect;
                }
                return End::Failed(Failure::Status {
                    error: status_error(status),
                    retryable: false,
                });
            }
            Err(Check::Reresolve(status)) => {
                return End::Failed(Failure::Status {
                    error: status_error(status),
                    retryable: false,
                });
            }
            Err(Check::Fail(f)) => return End::Failed(f),
        };
        match stream(shared, id, response, sent_to, cancel).await {
            Streamed::Extended => continue 'connect,
            Streamed::End(end) => return end,
        }
    }
}

/// No response: an outage, waited out; but a proxy that refused its login
/// fails at once, as a refusing status does.
fn no_answer(e: &reqwest::Error) -> Failure {
    let error = transport_error(e);
    if error.code == ErrorCode::ProxyLoginRequired {
        Failure::Status {
            error,
            retryable: false,
        }
    } else {
        Failure::Offline(error)
    }
}

enum Check {
    Fail(Failure),
    /// 401/403/404/410: the pinned URL may have expired.
    Reresolve(StatusCode),
}

/// Does this response carry the segment's bytes, starting at `from`? Returns
/// where its body ends (exclusive; [`UNKNOWN_END`] when it runs to the end of
/// a file of unknown length).
fn check(shared: &Shared, response: &Response, from: u64) -> std::result::Result<u64, Check> {
    let status = response.status();
    match status.as_u16() {
        206 => {
            let range = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range);
            match range {
                Some((start, end, total))
                    if start == from
                        && (shared.total.is_none() || total == shared.total)
                        && same_validators(shared, response) =>
                {
                    Ok(end)
                }
                _ => Err(Check::Fail(Failure::Changed)),
            }
        }
        200 => {
            let length_matches = shared.total.is_none() || response.content_length() == shared.total;
            if !(same_validators(shared, response) && length_matches) {
                Err(Check::Fail(Failure::Changed))
            } else if from == 0 {
                Ok(shared.total.unwrap_or(UNKNOWN_END))
            } else {
                // Same file, but the server ignored the range.
                Err(Check::Fail(Failure::Status {
                    error: CoreError::new(ErrorCode::Network, "the server ignored the range request"),
                    retryable: true,
                }))
            }
        }
        416 => Err(Check::Fail(Failure::Changed)),
        401 | 403 | 404 | 410 => Err(Check::Reresolve(status)),
        _ => Err(Check::Fail(Failure::Status {
            error: status_error(status),
            retryable: retryable_status(status),
        })),
    }
}

/// The response's validators describe the file being downloaded (the same
/// rule as [`same_file`]).
fn same_validators(shared: &Shared, response: &Response) -> bool {
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
    };
    validators_agree(
        (shared.etag.as_deref(), shared.last_modified.as_deref()),
        (header(ETAG), header(LAST_MODIFIED)),
    )
}

/// Follow the original URL again (a signed link may have expired). Pins the
/// new final URL, with its login, when it still serves the same file.
async fn reresolve(shared: &Shared, cancel: &mut watch::Receiver<bool>) -> bool {
    let probe = tokio::select! {
        biased;
        () = cancelled(cancel) => return false,
        p = super::probe(&shared.client, &shared.original, &shared.logins) => p,
    };
    match probe {
        Ok(p)
            if p.target(false) == Some(Target::File)
                && same_file(
                    shared.total,
                    shared.etag.as_deref(),
                    shared.last_modified.as_deref(),
                    &p,
                ) =>
        {
            shared.pin(p.final_url, p.login);
            true
        }
        _ => false,
    }
}

enum Streamed {
    /// The segment absorbed its neighbour and the stream ended: reconnect.
    Extended,
    End(End),
}

/// Copy the response body into the segment (XDM's `copyStream1` / `copyStream2`).
/// `sent_to` is where the body ends, as [`check`] returned it.
async fn stream(
    shared: &Shared,
    id: u32,
    mut response: Response,
    sent_to: u64,
    cancel: &mut watch::Receiver<bool>,
) -> Streamed {
    let mut buf: Vec<u8> = Vec::with_capacity(shared.batch());
    loop {
        let chunk = tokio::select! {
            biased;
            () = cancelled(cancel) => return Streamed::End(End::Cancelled),
            c = response.chunk() => c,
        };
        match chunk {
            Ok(Some(bytes)) => {
                buf.extend_from_slice(&bytes);
                // Read each time: a limit may change while the stream runs.
                if buf.len() >= shared.batch() {
                    match flush(shared, id, &mut buf, cancel).await {
                        Flushed::More => {}
                        Flushed::Done => return Streamed::End(End::Finished),
                        Flushed::End(end) => return Streamed::End(end),
                    }
                }
            }
            Ok(None) => {
                match flush(shared, id, &mut buf, cancel).await {
                    Flushed::More => {}
                    Flushed::Done => return Streamed::End(End::Finished),
                    Flushed::End(end) => return Streamed::End(end),
                }
                let mut t = shared.table();
                let Some((written, end)) = t.position(id) else {
                    return Streamed::End(End::Gone);
                };
                return if end == UNKNOWN_END {
                    t.finish_unknown(id);
                    Streamed::End(End::Finished)
                } else if written >= sent_to {
                    // The whole response arrived, but the segment grew past it
                    // by absorbing its neighbour: ask for the rest.
                    Streamed::Extended
                } else {
                    Streamed::End(End::Failed(Failure::Broken(CoreError::new(
                        ErrorCode::Network,
                        "the connection closed early",
                    ))))
                };
            }
            Err(e) => {
                // Keep what arrived; the retry starts after it.
                if let Flushed::End(end) = flush(shared, id, &mut buf, cancel).await {
                    return Streamed::End(end);
                }
                return Streamed::End(End::Failed(Failure::Broken(transport_error(&e))));
            }
        }
    }
}

enum Flushed {
    /// Keep reading this stream.
    More,
    /// The segment is complete and nothing follows it: drop the stream.
    Done,
    End(End),
}

/// Write the buffered bytes at the segment's position: wait for the limiter,
/// claim, write, commit. A segment that reaches its end absorbs the untouched
/// neighbour after it when it can (XDM's needy-chunk merge) and keeps streaming.
async fn flush(shared: &Shared, id: u32, buf: &mut Vec<u8>, cancel: &mut watch::Receiver<bool>) -> Flushed {
    if !buf.is_empty() {
        let n = buf.len();
        let allowed = async {
            for limiter in &shared.limiters {
                limiter.acquire(n).await;
            }
        };
        tokio::select! {
            biased;
            () = cancelled(cancel) => return Flushed::End(End::Cancelled),
            () = allowed => {}
        }
    }
    let mut data = std::mem::take(buf);
    let mut done = 0;
    while done < data.len() {
        let claimed = shared.table().reserve(id, (data.len() - done) as u64);
        let Some((at, n)) = claimed else {
            return Flushed::End(End::Gone);
        };
        if n == 0 {
            // The segment is complete with bytes left over: they belong to the
            // next segment, so take it over when it is untouched; otherwise
            // its own worker fetches them.
            if shared.table().absorb_next(id).is_some() {
                continue;
            }
            return Flushed::Done;
        }
        let len = usize::try_from(n).unwrap_or(usize::MAX);
        let file = Arc::clone(&shared.file);
        let written = tokio::task::spawn_blocking(move || {
            let r = write_at(&file, &data[done..done + len], at);
            (data, r)
        })
        .await;
        match written {
            Ok((back, Ok(()))) => data = back,
            Ok((_, Err(e))) => return Flushed::End(End::Failed(Failure::Io(e.into()))),
            Err(e) => {
                return Flushed::End(End::Failed(Failure::Io(CoreError::new(
                    ErrorCode::Io,
                    format!("write task failed: {e}"),
                ))));
            }
        }
        shared.table().commit(id, n);
        done += len;
    }
    data.clear();
    *buf = data;
    let mut t = shared.table();
    match t.position(id) {
        None => Flushed::End(End::Gone),
        Some((written, end)) if written == end => {
            if t.absorb_next(id).is_some() {
                Flushed::More
            } else {
                Flushed::Done
            }
        }
        Some(_) => Flushed::More,
    }
}

#[cfg(test)]
mod tests;
