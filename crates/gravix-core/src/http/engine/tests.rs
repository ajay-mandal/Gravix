//! The engine against the fault-injecting server (MIGRATION_PLAN §8).

#[cfg(target_os = "macos")]
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use reqwest::Url;
use tokio::sync::oneshot;

use super::*;
use crate::test_server::{BadRange, Resource, Route, TestServer, body};

const KIB: usize = 1024;
const MIB: usize = 1024 * 1024;
/// A size that doesn't line up with chunks, batches or segment halves.
const ODD: usize = 2 * MIB + 12_345;
const ID: &str = "d1";
/// Requests a server capped at 2 connections may see for one 4 MiB download.
/// Measured: 14 with the cap lowered on refusals, over 100 without.
const CAP_REQUESTS_MAX: usize = 30;

struct Env {
    server: TestServer,
    _dir: tempfile::TempDir,
    out: PathBuf,
    store: Store,
    client: Client,
    logins: Arc<Logins>,
    limiter: Arc<Limiter>,
    /// The download's own limit.
    own_limiter: Arc<Limiter>,
    max_segments: AtomicUsize,
    overwrite: bool,
}

type Stop = oneshot::Receiver<()>;

impl Env {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gravix.db")).unwrap();
        Self {
            server: TestServer::start().await,
            out: dir.path().join("out"),
            _dir: dir,
            store,
            client: super::super::client(&crate::model::Settings::default(), None, false).unwrap(),
            logins: Arc::new(Logins::new(None)),
            limiter: Arc::new(Limiter::new(0)),
            own_limiter: Arc::new(Limiter::new(0)),
            max_segments: AtomicUsize::new(8),
            overwrite: false,
        }
    }

    fn job<'a>(&'a self, url: &'a Url) -> FileJob<'a> {
        FileJob {
            id: ID,
            url,
            output_dir: &self.out,
            category_folders: None,
            stem: None,
            overwrite: self.overwrite,
            max_segments: &self.max_segments,
            client: &self.client,
            logins: &self.logins,
            limiters: [&self.limiter, &self.own_limiter],
            store: &self.store,
        }
    }

    /// Probe, then run to the end.
    async fn run(&self, url: &str) -> (Outcome<()>, Vec<Event>) {
        let url = Url::parse(url).unwrap();
        let first = super::super::probe(&self.client, &url, &self.logins).await;
        let mut events = Vec::new();
        let mut stop = std::future::pending::<()>();
        let out = run(&self.job(&url), first, &mut stop, &mut |e| events.push(e)).await;
        (out, events)
    }

    /// Probe, then run until `bytes` are on disk, then stop (pause). Panics
    /// if the download ends first (the test's file is too fast).
    async fn run_until(&self, url: &str, bytes: u64) {
        let url = Url::parse(url).unwrap();
        let first = super::super::probe(&self.client, &url, &self.logins).await;
        let (tx, mut stop): (_, Stop) = oneshot::channel();
        let mut tx = Some(tx);
        let mut on_event = |e: Event| {
            if let Event::Progress { downloaded, .. } = e
                && downloaded >= bytes
                && let Some(tx) = tx.take()
            {
                let _ = tx.send(());
            }
        };
        let out = run(&self.job(&url), first, &mut stop, &mut on_event).await;
        assert!(
            matches!(out, Outcome::Stopped(_)),
            "expected a pause, got {out:?}"
        );
    }

    /// Probe, then run to the end, setting `maxSegments` to `to` at the first
    /// progress report `at` accepts. Also returns the connection counts
    /// reported after the change.
    async fn run_changing_segments(
        &self,
        url: &str,
        at: impl Fn(&Event) -> bool + Sync,
        to: usize,
    ) -> (Outcome<()>, Vec<u32>) {
        let url = Url::parse(url).unwrap();
        let first = super::super::probe(&self.client, &url, &self.logins).await;
        let (mut changed, mut after) = (false, Vec::new());
        let mut on_event = |e: Event| {
            if let Event::Progress { connections, .. } = &e {
                if changed {
                    after.push(*connections);
                } else if at(&e) {
                    self.max_segments.store(to, std::sync::atomic::Ordering::Relaxed);
                    changed = true;
                }
            }
        };
        let mut stop = std::future::pending::<()>();
        let out = run(&self.job(&url), first, &mut stop, &mut on_event).await;
        (out, after)
    }

    fn journal(&self) -> Option<Journal> {
        load_journal(&self.store, ID)
    }
}

/// A file slow enough for splits to happen mid-download.
fn slow(len: usize) -> Resource {
    let mut r = Resource::new(len);
    r.delay = Duration::from_millis(2);
    r
}

/// A file slow enough to pause mid-download (about 800 KB/s per connection).
fn paced(len: usize) -> Resource {
    let mut r = Resource::new(len);
    r.delay = Duration::from_millis(20);
    r
}

fn completed(out: Outcome<()>) -> (PathBuf, String) {
    match out {
        Outcome::Completed { part, name } => (part, name),
        other => panic!("expected completion, got {other:?}"),
    }
}

fn failed<S: std::fmt::Debug>(out: Outcome<S>) -> CoreError {
    match out {
        Outcome::Failed(e) => e,
        other => panic!("expected failure, got {other:?}"),
    }
}

fn contents(part: &Path) -> Vec<u8> {
    std::fs::read(part).unwrap()
}

/// Range requests after the probe (the probe asks for `bytes=0-`).
fn segment_requests(server: &TestServer, path: &str) -> Vec<String> {
    server
        .requests(path)
        .into_iter()
        .filter_map(|l| l.range)
        .filter(|r| r != "bytes=0-")
        .collect()
}

#[tokio::test]
async fn multi_connection_download_is_byte_identical() {
    let env = Env::new().await;
    let url = env.server.file("/f.bin", slow(4 * MIB));

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(4 * MIB));
}

#[tokio::test]
async fn splits_reach_max_segments() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 4;
    let url = env.server.file("/f.bin", slow(4 * MIB));

    env.run(&url).await;

    assert!(segment_requests(&env.server, "/f.bin").len() >= 3);
}

#[tokio::test]
async fn connections_never_exceed_max_segments() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 3;
    let url = env.server.file("/f.bin", slow(4 * MIB));

    let (_, events) = env.run(&url).await;

    let most = events
        .iter()
        .filter_map(|e| match e {
            Event::Progress { connections, .. } => Some(*connections),
            _ => None,
        })
        .max();
    assert!(most.is_some_and(|m| m <= 3), "{most:?}");
}

/// Each progress report's bytes, connections and segment map.
fn progress_maps(events: &[Event]) -> impl Iterator<Item = (u64, u32, &[SegmentProgress])> {
    events.iter().filter_map(|e| match e {
        Event::Progress {
            downloaded,
            connections,
            segments,
            ..
        } => Some((*downloaded, *connections, segments.as_slice())),
        _ => None,
    })
}

#[tokio::test]
async fn segment_map_covers_the_file_and_adds_up() {
    let env = Env::new().await;
    let len = 8 * MIB as u64;
    let url = env.server.file("/f.bin", paced(8 * MIB));

    let (_, events) = env.run(&url).await;

    let maps: Vec<_> = progress_maps(&events).collect();
    assert!(maps.iter().any(|(_, _, s)| s.len() > 1), "never split");
    for (downloaded, connections, s) in maps {
        let starts: Vec<u64> = s.iter().map(|x| x.start).collect();
        let ends: Vec<u64> = s.iter().map(|x| x.end.unwrap()).collect();
        assert!(starts[0] == 0 && ends.last() == Some(&len) && starts[1..] == ends[..ends.len() - 1]);
        assert_eq!(s.iter().map(|x| x.written).sum::<u64>(), downloaded);
        assert_eq!(s.iter().filter(|x| x.active).count(), connections as usize);
    }
}

fn downloaded_at_least(bytes: usize) -> impl Fn(&Event) -> bool + Sync {
    move |e| matches!(e, Event::Progress { downloaded, .. } if *downloaded >= bytes as u64)
}

#[tokio::test]
async fn raised_max_segments_applies_to_a_running_download() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let url = env.server.file("/f.bin", paced(8 * MIB));

    let (out, after) = env
        .run_changing_segments(&url, downloaded_at_least(256 * KIB), 4)
        .await;

    assert!(after.iter().any(|&c| c > 1), "{after:?}");
    assert!(contents(&completed(out).0) == body(8 * MIB));
}

/// Two connections, lowered to one; then the first connection drops after
/// 1 MiB. Its retry must wait for the other segment (about 5 s at 800 KB/s)
/// instead of reconnecting 50 ms later.
#[tokio::test]
async fn lowered_max_segments_starts_no_connection_and_stops_none() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 2;
    let mut r = paced(8 * MIB);
    r.drop_after = Some((MIB as u64, 1));
    let url = env.server.file("/f.bin", r);
    let busy = |e: &Event| matches!(e, Event::Progress { connections, .. } if *connections >= 2);

    let (out, after) = env.run_changing_segments(&url, busy, 1).await;

    // The running connections go on; the drop isn't replaced while the other runs.
    let on_one = after.iter().filter(|&&c| c == 1).count();
    assert!(after.first() == Some(&2) && on_one >= 8, "{after:?}");
    assert!(after.windows(2).all(|w| w[1] <= w[0]), "{after:?}");
    assert!(contents(&completed(out).0) == body(8 * MIB));
}

#[tokio::test]
async fn raised_max_segments_keeps_the_servers_connection_cap() {
    let env = Env::new().await;
    let mut r = paced(4 * MIB);
    r.max_conns = Some((2, 503));
    let url = env.server.file("/cap.bin", r);

    let (out, after) = env
        .run_changing_segments(&url, downloaded_at_least(MIB), 16)
        .await;

    assert!(!after.is_empty() && after.iter().all(|&c| c <= 2), "{after:?}");
    assert!(contents(&completed(out).0) == body(4 * MIB));
}

#[tokio::test]
async fn tiny_file_uses_one_connection() {
    let env = Env::new().await;
    let url = env.server.file("/t.txt", Resource::new(1000));

    let (part, _) = completed(env.run(&url).await.0);

    assert_eq!(
        (contents(&part), env.server.requests("/t.txt").len()),
        (body(1000), 1)
    );
}

#[tokio::test]
async fn server_without_ranges_downloads_on_one_connection() {
    let env = Env::new().await;
    let mut r = slow(2 * MIB);
    r.ranges = false;
    let url = env.server.file("/n.bin", r);

    let (out, events) = env.run(&url).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == body(2 * MIB));
    assert!(matches!(events[0], Event::Confirmed { resumable: false, .. }));
    assert_eq!(env.server.requests("/n.bin").len(), 1);
}

#[tokio::test]
async fn chunked_body_of_unknown_length_downloads() {
    let env = Env::new().await;
    let mut r = Resource::new(300 * KIB);
    r.length = false;
    r.chunked = true;
    r.ranges = false;
    let url = env.server.file("/c.bin", r);

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(300 * KIB));
}

#[tokio::test]
async fn unknown_length_reports_one_segment_without_an_end() {
    let env = Env::new().await;
    let mut r = paced(512 * KIB);
    r.length = false;
    r.chunked = true;
    r.ranges = false;
    let url = env.server.file("/c.bin", r);

    let (_, events) = env.run(&url).await;

    let maps: Vec<_> = progress_maps(&events).collect();
    assert!(!maps.is_empty());
    assert!(
        maps.iter()
            .all(|(_, _, s)| s.len() == 1 && s[0].start == 0 && s[0].end.is_none())
    );
}

#[tokio::test]
async fn close_delimited_body_of_unknown_length_downloads() {
    let env = Env::new().await;
    let mut r = Resource::new(300 * KIB);
    r.length = false;
    r.ranges = false;
    let url = env.server.file("/c.bin", r);

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(300 * KIB));
}

#[tokio::test]
async fn dropped_connections_are_resumed() {
    let env = Env::new().await;
    let mut r = slow(2 * MIB);
    r.drop_after = Some((100 * KIB as u64, 4));
    let url = env.server.file("/d.bin", r);

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(2 * MIB));
}

#[tokio::test]
async fn dropped_connection_without_ranges_starts_over() {
    let env = Env::new().await;
    let mut r = Resource::new(MIB);
    r.ranges = false;
    r.drop_after = Some((200 * KIB as u64, 2));
    let url = env.server.file("/d.bin", r);

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(MIB));
}

#[tokio::test]
async fn burst_of_503_is_retried() {
    let env = Env::new().await;
    let mut r = slow(2 * MIB);
    r.drop_after = Some((64 * KIB as u64, 1));
    let url = env.server.file("/b.bin", r);
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    env.server
        .update("/b.bin", |r| r.fail_first = [503, 503, 503].into_iter().collect());
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&probe_url), first, &mut stop, &mut |_| {}).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == body(2 * MIB));
}

#[tokio::test]
async fn not_found_on_the_only_connection_fails_as_unavailable() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let mut r = Resource::new(2 * MIB);
    r.drop_after = Some((64 * KIB as u64, 1));
    let url = env.server.file("/g.bin", r);
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    env.server.route("/g.bin", Route::Status(404));
    let mut stop = std::future::pending::<()>();

    let start = Instant::now();

    let out = run(&env.job(&probe_url), first, &mut stop, &mut |_| {}).await;

    assert_eq!(failed(out).code, ErrorCode::Unavailable);
    // Not retried 7 times with backoff: a 404 with nothing else running is final.
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
}

#[tokio::test]
async fn failed_download_keeps_the_part_file_and_journal() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let mut r = Resource::new(MIB);
    r.drop_after = Some((64 * KIB as u64, 1));
    let url = env.server.file("/g.bin", r);
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    env.server.route("/g.bin", Route::Status(403));
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&probe_url), first, &mut stop, &mut |_| {}).await;

    assert_eq!(failed(out).code, ErrorCode::Forbidden);
    let journal = env.journal().unwrap();
    assert!(journal.part_path.exists() && journal.segments[0].written > 0);
}

#[tokio::test]
async fn pause_saves_the_journal_and_resume_continues() {
    let env = Env::new().await;
    let url = env.server.file("/p.bin", paced(8 * MIB));

    env.run_until(&url, MIB as u64).await;
    let saved = env
        .journal()
        .unwrap()
        .segments
        .iter()
        .map(|s| s.written)
        .sum::<u64>();
    env.server.clear_log();
    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(8 * MIB));
    assert!(saved >= MIB as u64);
    // Nothing already on disk was fetched again: every resumed range starts past the start.
    assert!(
        segment_requests(&env.server, "/p.bin")
            .iter()
            .all(|r| r != "bytes=0-")
    );
}

#[tokio::test]
async fn resume_requests_only_what_is_missing() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let url = env.server.file("/p.bin", paced(2 * MIB));

    env.run_until(&url, MIB as u64).await;
    let saved = env.journal().unwrap().segments[0].written;
    env.server.clear_log();
    env.run(&url).await;

    assert_eq!(
        segment_requests(&env.server, "/p.bin"),
        vec![format!("bytes={saved}-{}", 2 * MIB - 1)]
    );
}

#[tokio::test]
async fn resume_sends_the_strong_etag_as_if_range() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let url = env.server.file("/p.bin", paced(2 * MIB));

    env.run_until(&url, MIB as u64).await;
    env.server.clear_log();
    env.run(&url).await;

    let if_range: Vec<_> = env
        .server
        .requests("/p.bin")
        .into_iter()
        .filter_map(|l| l.if_range)
        .collect();
    assert_eq!(if_range, vec!["\"v1\"".to_string()]);
}

#[tokio::test]
async fn weak_etag_resumes_with_last_modified() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let mut r = paced(2 * MIB);
    r.etag = Some("W/\"weak\"".into());
    let url = env.server.file("/w.bin", r);

    env.run_until(&url, MIB as u64).await;
    env.server.clear_log();
    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(2 * MIB));
    let log = env.server.requests("/w.bin");
    assert_eq!(
        log.last().and_then(|l| l.if_range.clone()).as_deref(),
        Some("Wed, 01 Jan 2025 00:00:00 GMT")
    );
}

#[tokio::test]
async fn changed_etag_on_resume_starts_over() {
    let env = Env::new().await;
    let url = env.server.file("/e.bin", paced(8 * MIB));
    env.run_until(&url, MIB as u64).await;
    let new_body: Vec<u8> = body(8 * MIB).into_iter().map(|b| b ^ 0xFF).collect();
    env.server.update("/e.bin", |r| {
        r.body = Arc::new(new_body.clone());
        r.etag = Some("\"v2\"".into());
    });

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == new_body);
}

#[tokio::test]
async fn changed_length_on_resume_starts_over() {
    let env = Env::new().await;
    let url = env.server.file("/e.bin", paced(8 * MIB));
    env.run_until(&url, MIB as u64).await;
    env.server.update("/e.bin", |r| r.body = Arc::new(body(9 * MIB)));

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(9 * MIB));
}

#[tokio::test]
async fn file_changing_mid_download_starts_over_once() {
    let env = Env::new().await;
    let url = env.server.file("/m.bin", slow(4 * MIB));
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    let new_body: Vec<u8> = body(4 * MIB).into_iter().map(|b| b ^ 0x55).collect();
    env.server.update("/m.bin", |r| {
        r.body = Arc::new(new_body.clone());
        r.etag = Some("\"v2\"".into());
    });
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&probe_url), first, &mut stop, &mut |_| {}).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == new_body);
}

#[tokio::test]
async fn html_answer_on_resume_fails_and_keeps_the_part_file() {
    let env = Env::new().await;
    let url = env.server.file("/h.bin", paced(8 * MIB));
    env.run_until(&url, MIB as u64).await;
    env.server.route("/h.bin", Route::Html);

    let (out, _) = env.run(&url).await;

    assert_eq!(failed(out).code, ErrorCode::Unavailable);
    assert!(env.journal().unwrap().part_path.exists());
}

#[tokio::test]
async fn error_status_on_resume_keeps_the_part_file() {
    let env = Env::new().await;
    let url = env.server.file("/s.bin", paced(8 * MIB));
    env.run_until(&url, MIB as u64).await;
    env.server.route("/s.bin", Route::Status(503));

    let (out, _) = env.run(&url).await;

    assert_eq!(failed(out).code, ErrorCode::Network);
    assert!(env.journal().unwrap().part_path.exists());
}

#[tokio::test]
async fn content_disposition_names_the_file() {
    let env = Env::new().await;
    let mut r = Resource::new(1000);
    r.disposition = Some("attachment; filename=\"report 2026.pdf\"".into());
    let url = env.server.file("/download", r);

    let (part, name) = completed(env.run(&url).await.0);

    assert_eq!(
        (name.as_str(), part.file_name().unwrap().to_str().unwrap()),
        ("report 2026.pdf", "report 2026.pdf.part")
    );
}

#[tokio::test]
async fn redirect_target_names_the_file() {
    let env = Env::new().await;
    env.server.file("/files/real.iso", Resource::new(1000));
    env.server
        .route("/go", Route::Redirect(vec!["/files/real.iso".into()]));

    let (_, name) = completed(env.run(&env.server.url("/go")).await.0);

    assert_eq!(name, "real.iso");
}

#[tokio::test]
async fn users_stem_keeps_the_resolved_extension() {
    let env = Env::new().await;
    let url_s = env.server.file("/a.zip", Resource::new(1000));
    let url = Url::parse(&url_s).unwrap();
    let first = super::super::probe(&env.client, &url, &env.logins).await;
    let mut job = env.job(&url);
    job.stem = Some("mine");
    let mut stop = std::future::pending::<()>();

    let (_, name) = completed(run(&job, first, &mut stop, &mut |_| {}).await);

    assert_eq!(name, "mine.zip");
}

#[rstest::rstest]
#[case::numbered(false, "a (1).zip")]
#[case::overwrite(true, "a.zip")]
#[tokio::test]
async fn taken_name_gets_a_number_unless_overwriting(#[case] overwrite: bool, #[case] expected: &str) {
    let mut env = Env::new().await;
    env.overwrite = overwrite;
    std::fs::create_dir_all(&env.out).unwrap();
    std::fs::write(env.out.join("a.zip"), b"old").unwrap();
    let url = env.server.file("/a.zip", Resource::new(1000));

    let (_, name) = completed(env.run(&url).await.0);

    assert_eq!(name, expected);
}

#[tokio::test]
async fn segments_stay_on_the_first_mirror() {
    let env = Env::new().await;
    let mut a = slow(2 * MIB);
    a.etag = Some("\"a\"".into());
    let mut b = slow(2 * MIB);
    b.etag = Some("\"b\"".into());
    env.server.file("/a/f.bin", a);
    env.server.file("/b/f.bin", b);
    env.server.route(
        "/mirror",
        Route::Redirect(vec!["/a/f.bin".into(), "/b/f.bin".into()]),
    );

    let (part, _) = completed(env.run(&env.server.url("/mirror")).await.0);

    assert!(contents(&part) == body(2 * MIB));
    assert!(env.server.requests("/b/f.bin").is_empty());
}

#[tokio::test]
async fn connection_cap_completes_with_fewer_connections() {
    let env = Env::new().await;
    let mut r = slow(2 * MIB);
    r.max_conns = Some((2, 503));
    let url = env.server.file("/cap.bin", r);

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(2 * MIB));
}

#[tokio::test]
async fn connection_cap_with_403_completes() {
    let env = Env::new().await;
    let mut r = slow(2 * MIB);
    r.max_conns = Some((2, 403));
    let url = env.server.file("/cap.bin", r);

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(2 * MIB));
}

#[rstest::rstest]
#[case(401)]
#[case(403)]
#[case(404)]
#[case(410)]
#[tokio::test]
async fn expired_signed_url_is_resolved_again(#[case] status: u16) {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let mut r = slow(MIB);
    r.require_query = Some("sig=1".into());
    r.expired_status = status;
    r.drop_after = Some((100 * KIB as u64, 1));
    env.server.file("/f.bin", r);
    env.server
        .route("/sign", Route::Redirect(vec!["/f.bin?sig=1".into()]));
    let url = Url::parse(&env.server.url("/sign")).unwrap();
    let first = super::super::probe(&env.client, &url, &env.logins).await;
    // The signature expires: the old link now gets 403, the redirector hands out a new one.
    env.server
        .update("/f.bin", |r| r.require_query = Some("sig=2".into()));
    env.server
        .route("/sign", Route::Redirect(vec!["/f.bin?sig=2".into()]));
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&url), first, &mut stop, &mut |_| {}).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == body(MIB));
}

#[tokio::test]
async fn server_that_stops_honouring_ranges_completes_on_the_first_connection() {
    let env = Env::new().await;
    let url = env.server.file("/r.bin", slow(ODD));
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    env.server.update("/r.bin", |r| r.ranges = false);
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&probe_url), first, &mut stop, &mut |_| {}).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == body(ODD));
}

#[tokio::test]
async fn shrunken_file_mid_download_starts_over() {
    let env = Env::new().await;
    let url = env.server.file("/s.bin", slow(2 * MIB));
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    // Range requests past the new end get 416.
    env.server.update("/s.bin", |r| r.body = Arc::new(body(64 * KIB)));
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&probe_url), first, &mut stop, &mut |_| {}).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == body(64 * KIB));
}

/// A segment's connection that a proxy refuses at the handshake fails at
/// once, as a refusing status does, instead of being waited out as an outage.
#[rstest::rstest]
#[case::refused(Some("me:wrong"), true)]
#[case::down(None, false)]
#[tokio::test]
async fn segment_refused_by_the_proxy_fails_at_once(#[case] login: Option<&str>, #[case] at_once: bool) {
    let server = TestServer::start().await;
    server.require_proxy_login("me", "pw");
    // A refused login, or no proxy at all: nothing listens on port 9.
    let proxy = match login {
        Some(login) => format!("socks5h://{login}@{}", server.base.trim_start_matches("http://")),
        None => "socks5h://127.0.0.1:9".to_owned(),
    };
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(&proxy).unwrap())
        .build()
        .unwrap();
    let e = client.get("http://files.invalid/x").send().await.unwrap_err();

    let failure = no_answer(&e);

    assert_eq!(
        matches!(failure, Failure::Status { retryable: false, .. }),
        at_once
    );
}

#[tokio::test]
async fn permanent_503_fails_as_a_network_error() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let mut r = Resource::new(MIB);
    r.drop_after = Some((64 * KIB as u64, 1));
    let url = env.server.file("/u.bin", r);
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    env.server.route("/u.bin", Route::Status(503));
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&probe_url), first, &mut stop, &mut |_| {}).await;

    assert_eq!(failed(out).code, ErrorCode::Network);
}

#[tokio::test]
async fn server_that_always_closes_early_fails_instead_of_looping() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    // Close-delimited (no Content-Length): the body ends cleanly but empty,
    // which only the segment's own length check can catch.
    let mut r = Resource::new(MIB);
    r.length = false;
    r.drop_after = Some((0, usize::MAX));
    let url = env.server.file("/z.bin", r);
    let started = Instant::now();

    let (out, _) = env.run(&url).await;

    assert_eq!(failed(out).code, ErrorCode::Network);
    assert!(started.elapsed() < OFFLINE_LIMIT);
}

#[tokio::test]
async fn server_that_always_breaks_off_mid_body_fails_after_the_failure_limit() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    // With Content-Length, a short body is a transport error, not a clean
    // end. No byte arrives, so the failures count up.
    let mut r = Resource::new(MIB);
    r.drop_after = Some((0, usize::MAX));
    let url = env.server.file("/b.bin", r);
    let started = Instant::now();

    let (out, _) = env.run(&url).await;

    assert_eq!(failed(out).code, ErrorCode::Network);
    assert!(started.elapsed() < OFFLINE_LIMIT);
}

#[tokio::test]
async fn short_close_delimited_responses_are_resumed() {
    let env = Env::new().await;
    let mut r = slow(2 * MIB);
    r.length = false;
    r.drop_after = Some((100 * KIB as u64, 4));
    let url = env.server.file("/y.bin", r);

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(2 * MIB));
}

#[tokio::test]
async fn connection_cap_is_not_hammered() {
    let env = Env::new().await;
    let mut r = paced(4 * MIB);
    r.max_conns = Some((2, 503));
    let url = env.server.file("/cap.bin", r);

    completed(env.run(&url).await.0);

    // After the first refusals the engine keeps to the connections that work.
    let requests = env.server.requests("/cap.bin").len();
    assert!(requests <= CAP_REQUESTS_MAX, "{requests} requests");
}

#[tokio::test]
async fn resume_after_the_server_drops_range_support_starts_over() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let url = env.server.file("/q.bin", paced(2 * MIB));
    env.run_until(&url, MIB as u64).await;
    env.server.update("/q.bin", |r| {
        r.ranges = false;
        r.delay = Duration::ZERO;
    });

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(2 * MIB));
}

#[tokio::test]
async fn download_started_without_ranges_starts_over_when_ranges_appear() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let mut r = paced(2 * MIB);
    r.ranges = false;
    let url = env.server.file("/q.bin", r);
    env.run_until(&url, MIB as u64).await;
    env.server.update("/q.bin", |r| r.ranges = true);
    env.server.clear_log();

    env.run(&url).await;

    assert!(segment_requests(&env.server, "/q.bin").is_empty());
}

#[tokio::test]
async fn changed_file_on_resume_is_not_requested_from_the_old_position() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let url = env.server.file("/o.bin", paced(2 * MIB));
    env.run_until(&url, MIB as u64).await;
    env.server.update("/o.bin", |r| {
        r.etag = Some("\"v2\"".into());
        r.delay = Duration::ZERO;
    });
    env.server.clear_log();

    env.run(&url).await;

    assert!(segment_requests(&env.server, "/o.bin").is_empty());
}

/// A 206 that doesn't match the request is never written; after one restart
/// the download fails rather than completing with shifted or foreign bytes.
#[rstest::rstest]
#[case::wrong_start(BadRange::WrongStart)]
#[case::wrong_total(BadRange::WrongTotal)]
#[tokio::test]
async fn mismatched_partial_content_fails_instead_of_corrupting(#[case] bad: BadRange) {
    let env = Env::new().await;
    let mut r = slow(2 * MIB);
    r.bad_range = Some(bad);
    let url = env.server.file("/bad.bin", r);

    let (out, _) = env.run(&url).await;

    assert_eq!(failed(out).code, ErrorCode::Unavailable);
}

#[tokio::test]
async fn every_request_asks_for_identity_encoding() {
    let env = Env::new().await;
    let url = env.server.file("/i.bin", slow(2 * MIB));

    env.run(&url).await;

    assert!(
        env.server
            .requests("/i.bin")
            .iter()
            .all(|l| l.accept_encoding.as_deref() == Some("identity"))
    );
}

/// The global limit and the download's own: the smaller one holds.
#[rstest::rstest]
#[case::global(128, 0)]
#[case::own(0, 128)]
#[case::own_below_global(512, 128)]
#[case::global_below_own(128, 512)]
#[tokio::test]
async fn speed_limit_holds_the_rate(#[case] global_kib: u64, #[case] own_kib: u64) {
    let env = Env::new().await;
    env.limiter.set_rate(global_kib * 1024);
    env.own_limiter.set_rate(own_kib * 1024);
    let url = env.server.file("/l.bin", Resource::new(384 * KIB));
    let start = Instant::now();

    let (part, _) = completed(env.run(&url).await.0);

    // A full 128 KiB bucket, then 256 KiB at 128 KiB/s: about 2 s.
    assert!(contents(&part) == body(384 * KIB));
    assert!(
        start.elapsed() >= Duration::from_millis(1800),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn completion_reports_the_name_and_the_journal_is_kept_for_the_caller() {
    let env = Env::new().await;
    let url = env.server.file("/k.bin", Resource::new(1000));

    completed(env.run(&url).await.0);

    assert!(env.journal().is_some());
}

#[tokio::test]
async fn discard_deletes_the_part_file_and_journal() {
    let env = Env::new().await;
    let url = env.server.file("/x.bin", paced(8 * MIB));
    env.run_until(&url, MIB as u64).await;
    let part = env.journal().unwrap().part_path;

    discard(&env.store, ID).await;

    assert_eq!((part.exists(), env.journal()), (false, None));
}

#[tokio::test]
async fn deleted_part_file_starts_over() {
    let env = Env::new().await;
    let url = env.server.file("/x.bin", paced(8 * MIB));
    env.run_until(&url, MIB as u64).await;
    std::fs::remove_file(env.journal().unwrap().part_path).unwrap();

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(8 * MIB));
}

/// A run's shared state over a preallocated part file of `len` bytes.
fn shared_state(env: &Env, url: Url, table: SegmentTable, len: u64) -> (Shared, PathBuf) {
    std::fs::create_dir_all(&env.out).unwrap();
    let part = env.out.join("w.bin.part");
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&part)
        .unwrap();
    file.set_len(len).unwrap();
    let shared = Shared {
        table: Mutex::new(table),
        file: Arc::new(file),
        client: env.client.clone(),
        logins: Arc::clone(&env.logins),
        original: url.clone(),
        pinned: Mutex::new((url, None)),
        total: Some(len),
        etag: Some("\"v1\"".into()),
        last_modified: None,
        limiters: [Arc::clone(&env.limiter), Arc::clone(&env.own_limiter)],
    };
    (shared, part)
}

/// A connection batches for the stricter limit (64 KiB/s batches 8 KiB).
#[rstest::rstest]
#[case::none(0, 0, MAX_BATCH)]
#[case::global(64, 0, 8 * KIB)]
#[case::own(0, 64, 8 * KIB)]
#[case::both(64, 128, 8 * KIB)]
#[tokio::test]
async fn batch_follows_the_stricter_limit(
    #[case] global_kib: u64,
    #[case] own_kib: u64,
    #[case] batch: usize,
) {
    let env = Env::new().await;
    env.limiter.set_rate(global_kib * 1024);
    env.own_limiter.set_rate(own_kib * 1024);
    let url = Url::parse(&env.server.url("/w.bin")).unwrap();
    let (shared, _) = shared_state(&env, url, SegmentTable::new(Some(1000)), 1000);

    assert_eq!(shared.batch(), batch);
}

/// What `check` made of a response, in words.
fn verdict(checked: std::result::Result<u64, Check>) -> String {
    match checked {
        Ok(UNKNOWN_END) => "ok to the end".into(),
        Ok(end) => format!("ok to {end}"),
        Err(Check::Fail(Failure::Changed)) => "changed".into(),
        Err(Check::Fail(Failure::Status { retryable: true, .. })) => "retry".into(),
        Err(Check::Fail(Failure::Status { retryable: false, .. })) => "final".into(),
        Err(Check::Reresolve(_)) => "reresolve".into(),
        Err(Check::Fail(f)) => format!("{f:?}"),
    }
}

/// `check` against a file of 1000 bytes (or unknown length) with ETag "v1"
/// and a Last-Modified date. `body` is the response's length.
#[rstest::rstest]
#[case::range_from_the_offset(206, &[("content-range", "bytes 100-499/1000"), ("etag", "\"v1\"")], 400, 100, Some(1000), "ok to 500")]
#[case::range_to_the_end(206, &[("content-range", "bytes 100-999/1000")], 900, 100, Some(1000), "ok to 1000")]
#[case::range_at_the_wrong_start(206, &[("content-range", "bytes 99-499/1000")], 401, 100, Some(1000), "changed")]
#[case::range_of_another_total(206, &[("content-range", "bytes 100-499/1001")], 400, 100, Some(1000), "changed")]
#[case::range_without_content_range(206, &[], 400, 100, Some(1000), "changed")]
#[case::range_with_another_etag(206, &[("content-range", "bytes 100-499/1000"), ("etag", "\"v2\"")], 400, 100, Some(1000), "changed")]
#[case::range_with_a_padded_etag(206, &[("content-range", "bytes 100-499/1000"), ("etag", " \"v1\" ")], 400, 100, Some(1000), "ok to 500")]
#[case::range_with_another_date_and_no_etag(206, &[("content-range", "bytes 100-499/1000"), ("last-modified", "Thu, 02 Jan 2025 00:00:00 GMT")], 400, 100, Some(1000), "changed")]
#[case::range_with_a_padded_date(206, &[("content-range", "bytes 100-499/1000"), ("last-modified", " Wed, 01 Jan 2025 00:00:00 GMT ")], 400, 100, Some(1000), "ok to 500")]
#[case::etag_wins_over_the_date(206, &[("content-range", "bytes 100-499/1000"), ("etag", "\"v1\""), ("last-modified", "Thu, 02 Jan 2025 00:00:00 GMT")], 400, 100, Some(1000), "ok to 500")]
#[case::whole_file(200, &[("etag", "\"v1\"")], 1000, 0, Some(1000), "ok to 1000")]
#[case::whole_file_of_unknown_length(200, &[], 700, 0, None, "ok to the end")]
#[case::whole_file_of_another_length(200, &[], 999, 0, Some(1000), "changed")]
#[case::whole_file_with_another_etag(200, &[("etag", "\"v2\"")], 1000, 0, Some(1000), "changed")]
#[case::whole_file_when_a_range_was_asked(200, &[], 1000, 100, Some(1000), "retry")]
#[case::range_past_the_end(416, &[], 0, 100, Some(1000), "changed")]
#[case::login(401, &[], 0, 100, Some(1000), "reresolve")]
#[case::forbidden(403, &[], 0, 100, Some(1000), "reresolve")]
#[case::not_found(404, &[], 0, 100, Some(1000), "reresolve")]
#[case::gone(410, &[], 0, 100, Some(1000), "reresolve")]
#[case::busy(503, &[], 0, 100, Some(1000), "retry")]
#[case::bad_request(400, &[], 0, 100, Some(1000), "final")]
#[tokio::test]
async fn check_says(
    #[case] status: u16,
    #[case] headers: &[(&str, &str)],
    #[case] body: usize,
    #[case] from: u64,
    #[case] total: Option<u64>,
    #[case] expected: &str,
) {
    let env = Env::new().await;
    let url = Url::parse("http://127.0.0.1:9/x").unwrap();
    let (mut shared, _) = shared_state(&env, url, SegmentTable::new(total), 1000);
    shared.total = total;
    shared.last_modified = Some("Wed, 01 Jan 2025 00:00:00 GMT".into());
    let mut response = http::Response::builder().status(status);
    for (name, value) in headers {
        response = response.header(*name, *value);
    }
    let response = Response::from(response.body(vec![0u8; body]).unwrap());

    assert_eq!(verdict(check(&shared, &response, from)), expected);
}

/// When the only failing segment gives up.
#[rstest::rstest]
#[case::offline_within_the_limit(Rule::Offline(OFFLINE_LIMIT - Duration::from_secs(1)), MAX_FAILS, false)]
#[case::offline_past_the_limit(Rule::Offline(OFFLINE_LIMIT), 1, true)]
#[case::broken_below_the_limit(Rule::Broken, MAX_FAILS - 1, false)]
#[case::broken_at_the_limit(Rule::Broken, MAX_FAILS, true)]
#[case::retryable_status_below_the_limit(Rule::Status(true), MAX_FAILS - 1, false)]
#[case::retryable_status_at_the_limit(Rule::Status(true), MAX_FAILS, true)]
#[case::final_status(Rule::Status(false), 1, true)]
#[tokio::test]
async fn segment_gives_up_when(#[case] rule: Rule, #[case] fails: u32, #[case] gives_up: bool) {
    let env = Env::new().await;
    let url = Url::parse("http://127.0.0.1:9/x").unwrap();
    let mut table = SegmentTable::new(Some(MIB as u64));
    table.plan(1, MIN_SEGMENT, false, Instant::now());
    let (shared, _) = shared_state(&env, url, table, MIB as u64);
    // The failures before this one.
    for _ in 1..fails {
        shared.table().fail(0, Instant::now());
    }
    let error = CoreError::new(ErrorCode::Network, "x");

    let failed = segment_failed(&shared, 0, error, rule, false, &mut 1);

    assert_eq!(failed.is_some(), gives_up);
}

/// A segment that takes over the untouched segments after it reconnects for
/// their bytes when its own bounded response ends.
#[rstest::rstest]
#[case::one_neighbour(2)]
#[case::two_neighbours(3)]
#[tokio::test]
async fn segment_that_absorbs_neighbours_fetches_past_its_response(#[case] segments: usize) {
    let env = Env::new().await;
    let len = ODD as u64;
    let url = Url::parse(&env.server.file("/w.bin", Resource::new(ODD))).unwrap();
    let mut table = SegmentTable::new(Some(len));
    let planned = table.plan(segments, MIN_SEGMENT, true, Instant::now());
    assert_eq!(planned.len(), segments);
    // Only segment 0 has a worker; the others were never started.
    for id in planned.into_iter().skip(1) {
        table.release(id);
    }
    let (shared, part) = shared_state(&env, url, table, len);
    let (_tx, mut cancel) = watch::channel(false);

    let end = work(&shared, 0, None, &mut cancel).await;

    assert!(matches!(end, End::Finished), "got {end:?}");
    assert!(shared.table().all_finished() && contents(&part) == body(ODD));
}

/// The server changes to a login page mid-download: the next request sees a
/// mismatch, the check finds a page, and the bytes so far are kept.
#[tokio::test]
async fn page_after_a_mid_download_mismatch_keeps_the_progress() {
    let env = Env::new().await;
    let mut r = paced(8 * MIB);
    // The first connection breaks off (after about 0.6 s) and reconnects.
    r.drop_after = Some((512 * KIB as u64, 1));
    let url = env.server.file("/p.bin", r);
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    let to_page = async {
        // After every segment has connected, before the first periodic save.
        tokio::time::sleep(Duration::from_millis(300)).await;
        env.server.route("/p.bin", Route::Html);
    };
    let mut stop = std::future::pending::<()>();
    let job = env.job(&probe_url);
    let mut emit = |_| {};

    let (out, ()) = tokio::join!(run(&job, first, &mut stop, &mut emit), to_page);

    assert_eq!(failed(out).code, ErrorCode::Unavailable);
    let journal = env.journal().unwrap();
    let saved = SegmentTable::from_records(&journal.segments).written_total();
    assert!(
        journal.part_path.exists() && saved >= 2 * MIB as u64,
        "saved {saved}"
    );
}

/// The first response streams for about `streaming`, then breaks off; every
/// later request is hung up on until `back_at` after the start (never, for
/// `None`).
async fn run_through_outage(
    env: &Env,
    path: &str,
    streaming: Duration,
    back_at: Option<Duration>,
) -> Outcome<()> {
    let mut r = Resource::new(8 * MIB);
    // 16 KiB per delay.
    r.delay = Duration::from_millis(40);
    let chunks = streaming.as_millis() / 40;
    r.drop_after = Some((u64::try_from(chunks).unwrap() * 16 * KIB as u64, 1));
    let url = env.server.file(path, r.clone());
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    env.server.route(path, Route::HangUp);
    r.drop_after = None;
    r.delay = Duration::ZERO;
    let restore = async {
        if let Some(d) = back_at {
            tokio::time::sleep(d).await;
            env.server.route(path, Route::File(Box::new(r)));
        }
    };
    let mut stop = std::future::pending::<()>();
    let job = env.job(&probe_url);
    let mut emit = |_| {};
    let (out, ()) = tokio::join!(run(&job, first, &mut stop, &mut emit), restore);
    out
}

#[tokio::test]
async fn network_outage_longer_than_the_failure_limit_is_survived() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    // 3 s of data, then 4.5 s without: past seven failures in a row (1.75 s
    // of backoff under test), and past the 6 s offline limit counted from the
    // start, but within it counted from the last byte.
    let (streaming, back_at) = (Duration::from_secs(3), Duration::from_millis(7_500));
    let out = run_through_outage(&env, "/o.bin", streaming, Some(back_at)).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == body(8 * MIB));
}

#[tokio::test]
async fn network_outage_fails_after_the_offline_limit() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let started = Instant::now();

    let out = run_through_outage(&env, "/o.bin", Duration::ZERO, None).await;

    assert_eq!(failed(out).code, ErrorCode::Network);
    assert!(started.elapsed() >= OFFLINE_LIMIT);
    assert!(env.journal().unwrap().part_path.exists());
}

/// Pause a download at 1 MiB, then resume it while the server hangs up on
/// every request until `back_at` (never, for `None`). `stop_at` pauses again.
/// The server's log then holds only the resume's requests.
async fn resume_into_outage(
    env: &Env,
    path: &str,
    back_at: Option<Duration>,
    stop_at: Option<Duration>,
) -> Outcome<()> {
    let r = paced(4 * MIB);
    let url = env.server.file(path, r.clone());
    env.run_until(&url, MIB as u64).await;
    env.server.route(path, Route::HangUp);
    env.server.clear_log();
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    let restore = async {
        if let Some(d) = back_at {
            tokio::time::sleep(d).await;
            env.server.route(path, Route::File(Box::new(r)));
        }
    };
    let mut stop = Box::pin(async {
        match stop_at {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending().await,
        }
    });
    let job = env.job(&probe_url);
    let mut emit = |_| {};
    let (out, ()) = tokio::join!(run(&job, first, &mut stop, &mut emit), restore);
    out
}

#[tokio::test]
async fn outage_at_the_start_of_a_resume_is_waited_out() {
    let env = Env::new().await;
    let started = Instant::now();

    let out = resume_into_outage(&env, "/w.bin", Some(Duration::from_secs(2)), None).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == body(4 * MIB));
    assert!(started.elapsed() >= Duration::from_secs(2));
}

#[tokio::test]
async fn outage_at_the_start_of_a_resume_fails_after_the_offline_limit() {
    let env = Env::new().await;
    let started = Instant::now();

    let out = resume_into_outage(&env, "/w.bin", None, None).await;

    assert_eq!(failed(out).code, ErrorCode::Network);
    assert!(started.elapsed() >= OFFLINE_LIMIT);
    let journal = env.journal().unwrap();
    assert!(journal.part_path.exists() && journal.segments.iter().any(|s| s.written > 0));
}

/// The waiting probes back off: 6 s of outage under test takes about 16
/// probes with backoff, over 100 without.
#[tokio::test]
async fn outage_at_the_start_of_a_resume_is_probed_with_backoff() {
    let env = Env::new().await;

    resume_into_outage(&env, "/w.bin", None, None).await;

    let probes = env.server.requests("/w.bin").len();
    assert!((10..=20).contains(&probes), "{probes} probes");
}

/// 1 s of outage: about 5 probes with backoff, 20 without.
#[tokio::test]
async fn first_second_of_an_outage_is_probed_with_backoff() {
    let env = Env::new().await;

    resume_into_outage(&env, "/w.bin", None, Some(Duration::from_secs(1))).await;

    let probes = env.server.requests("/w.bin").len();
    assert!((3..=8).contains(&probes), "{probes} probes");
}

#[tokio::test]
async fn pause_while_waiting_out_an_outage_stops_at_once() {
    let env = Env::new().await;
    let started = Instant::now();

    let out = resume_into_outage(&env, "/w.bin", None, Some(Duration::from_secs(1))).await;

    assert!(
        matches!(out, Outcome::Stopped(())),
        "expected a pause, got {out:?}"
    );
    assert!(started.elapsed() < OFFLINE_LIMIT);
    assert!(env.journal().unwrap().part_path.exists());
}

/// Unknown length, no ranges: the first attempt breaks off after 512 KiB and
/// the retry (from the start) gets a shorter body. Nothing of the longer
/// attempt may stay past the end.
#[rstest::rstest]
#[case::shorter(256 * KIB)]
#[case::empty(0)]
#[tokio::test]
async fn unknown_length_retry_that_ends_sooner_leaves_no_stale_tail(#[case] retry_len: usize) {
    let env = Env::new().await;
    let mut r = Resource::new(MIB);
    r.ranges = false;
    r.length = false;
    r.chunked = true;
    r.drop_after = Some((512 * KIB as u64, 1));
    let url = env.server.file("/t.bin", r);
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    env.server
        .update("/t.bin", |r| r.body = Arc::new(body(retry_len)));
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&probe_url), first, &mut stop, &mut |_| {}).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == body(retry_len));
}

/// A server that ignores `If-Range` sends ranges of a changed file; their
/// validators give it away, so no byte of the new file joins the old ones.
#[rstest::rstest]
#[case::etag(true)]
#[case::last_modified(false)]
#[tokio::test]
async fn range_of_a_changed_file_is_never_mixed_in(#[case] etag: bool) {
    let env = Env::new().await;
    let mut r = slow(2 * MIB);
    r.ignore_if_range = true;
    if !etag {
        r.etag = None;
    }
    let url = env.server.file("/v.bin", r);
    let probe_url = Url::parse(&url).unwrap();
    let first = super::super::probe(&env.client, &probe_url, &env.logins).await;
    let new_body: Vec<u8> = body(2 * MIB).into_iter().map(|b| b ^ 0x5A).collect();
    env.server.update("/v.bin", |r| {
        r.body = Arc::new(new_body.clone());
        if etag {
            r.etag = Some("\"v2\"".into());
        } else {
            r.last_modified = Some("Thu, 02 Jan 2025 00:00:00 GMT".into());
        }
    });
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&probe_url), first, &mut stop, &mut |_| {}).await;

    let (part, _) = completed(out);
    assert!(contents(&part) == new_body);
}

/// A server that compresses anyway: the bytes are stored as sent.
#[tokio::test]
async fn encoded_body_is_stored_as_sent() {
    let env = Env::new().await;
    let mut r = slow(2 * MIB);
    r.content_type = "application/gzip".into();
    r.content_encoding = Some("gzip".into());
    let url = env.server.file("/g.tar.gz", r);

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(2 * MIB));
}

#[tokio::test]
async fn unreachable_server_fails_as_network() {
    let env = Env::new().await;

    let (out, _) = env.run("http://127.0.0.1:9/x.bin").await;

    assert_eq!(failed(out).code, ErrorCode::Network);
}

#[test]
fn speed_needs_half_a_second_of_samples() {
    let mut s = Speed::default();
    let t = Instant::now();
    s.update(t, 0);
    assert_eq!(s.update(t + Duration::from_millis(250), 1000), None);
}

#[test]
fn speed_is_bytes_over_the_window() {
    let mut s = Speed::default();
    let t = Instant::now();
    s.update(t, 0);
    assert_eq!(s.update(t + Duration::from_secs(2), 2000), Some(1000.0));
}

#[test]
fn speed_forgets_old_samples() {
    let mut s = Speed::default();
    let t = Instant::now();
    s.update(t, 0);
    s.update(t + Duration::from_secs(4), 0);
    // Stalled for 4 s, then 1000 bytes in the last second: only that second counts.
    assert_eq!(s.update(t + Duration::from_secs(5), 1000), Some(1000.0));
}

#[test]
fn speed_keeps_a_sample_exactly_one_window_old() {
    let mut s = Speed::default();
    let t = Instant::now();
    s.update(t, 0);
    s.update(t + Duration::from_secs(1), 0);
    assert_eq!(s.update(t + SPEED_WINDOW, 3000), Some(1000.0));
}

#[rstest::rstest]
#[case::same(Some(10), Some("\"a\""), None, Some(10), Some("\"a\""), None, true)]
#[case::etag_differs(Some(10), Some("\"a\""), None, Some(10), Some("\"b\""), None, false)]
#[case::length_differs(Some(10), Some("\"a\""), None, Some(11), Some("\"a\""), None, false)]
#[case::lm_differs(Some(10), None, Some("x"), Some(10), None, Some("y"), false)]
#[case::lm_same(Some(10), None, Some("x"), Some(10), None, Some("x"), true)]
#[case::etag_wins_over_lm(Some(10), Some("\"a\""), Some("x"), Some(10), Some("\"a\""), Some("y"), true)]
#[case::etag_dropped_lm_checked(Some(10), Some("\"a\""), Some("x"), Some(10), None, Some("y"), false)]
#[case::no_validators(Some(10), None, None, Some(10), None, None, true)]
fn same_file_when(
    #[case] total: Option<u64>,
    #[case] etag: Option<&str>,
    #[case] lm: Option<&str>,
    #[case] p_total: Option<u64>,
    #[case] p_etag: Option<&str>,
    #[case] p_lm: Option<&str>,
    #[case] expected: bool,
) {
    let p = Probe {
        response: None,
        status: StatusCode::PARTIAL_CONTENT,
        final_url: Url::parse("https://e.com/a").unwrap(),
        total: p_total,
        resumable: true,
        etag: p_etag.map(String::from),
        last_modified: p_lm.map(String::from),
        content_type: None,
        disposition: None,
        login: None,
        logged_in: false,
    };
    assert_eq!(same_file(total, etag, lm, &p), expected);
}

#[rstest::rstest]
#[case("a.zip.part", "a.zip")]
#[case("a (1).zip.part", "a (1).zip")]
#[case("weird", "weird")]
fn file_name_of_a_part(#[case] part: &str, #[case] expected: &str) {
    assert_eq!(file_name_of(Path::new(part)), expected);
}

#[tokio::test]
async fn file_below_the_minimum_segment_is_not_split() {
    let env = Env::new().await;
    let len = usize::try_from(MIN_SEGMENT).unwrap() - KIB;
    let url = env.server.file("/m.bin", slow(len));

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(len));
    assert_eq!(env.server.requests("/m.bin").len(), 1);
}

#[tokio::test]
async fn file_of_several_minimum_segments_is_split() {
    let env = Env::new().await;
    let len = 4 * usize::try_from(MIN_SEGMENT).unwrap();
    let url = env.server.file("/s.bin", slow(len));

    let (part, _) = completed(env.run(&url).await.0);

    assert!(contents(&part) == body(len));
    assert!(env.server.requests("/s.bin").len() > 1);
}

/// Even when overwriting: two downloads can't share a part file.
#[rstest::rstest]
#[tokio::test]
async fn part_name_in_use_gets_a_number(#[values(false, true)] overwrite: bool) {
    let mut env = Env::new().await;
    env.overwrite = overwrite;
    std::fs::create_dir_all(&env.out).unwrap();
    // Another download's part file.
    std::fs::write(env.out.join("a.zip.part"), b"other").unwrap();
    let url = env.server.file("/a.zip", Resource::new(1000));

    let (_, name) = completed(env.run(&url).await.0);

    assert_eq!(name, "a (1).zip");
    assert_eq!(std::fs::read(env.out.join("a.zip.part")).unwrap(), b"other");
}

#[cfg(unix)]
#[tokio::test]
async fn unwritable_folder_reports_the_real_error() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new().await;
    std::fs::create_dir_all(&env.out).unwrap();
    std::fs::set_permissions(&env.out, std::fs::Permissions::from_mode(0o555)).unwrap();
    let url = env.server.file("/a.zip", Resource::new(1000));

    let out = env.run(&url).await.0;

    std::fs::set_permissions(&env.out, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = failed(out);
    assert_eq!(error.code, ErrorCode::Io);
    assert!(!error.message.contains("no free file name"), "{}", error.message);
}

#[cfg(unix)]
#[tokio::test]
async fn resume_with_an_unopenable_part_file_fails_instead_of_starting_over() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new().await;
    let url = env.server.file("/u.bin", paced(8 * MIB));
    env.run_until(&url, MIB as u64).await;
    let part = env.journal().unwrap().part_path;
    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o444)).unwrap();

    let out = env.run(&url).await.0;

    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(failed(out).code, ErrorCode::Io);
}

/// Only a move across volumes falls back to a copy: a refused rename fails,
/// deleting the reserved target and keeping the source.
#[cfg(unix)]
#[test]
fn refused_move_keeps_the_source_and_deletes_the_target() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    // The source can be read (and copied) but not moved out of its folder.
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    let src = locked.join("a.zip.part");
    std::fs::write(&src, b"data").unwrap();
    let target = dir.path().join("a.zip");
    std::fs::write(&target, b"").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

    let moved = move_onto(&src, &target);

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        (
            moved.map_err(|e| e.code),
            target.exists(),
            std::fs::read(&src).unwrap()
        ),
        (Err(ErrorCode::Io), false, b"data".to_vec())
    );
}

/// A disk image mounted for one test, detached when dropped (before the
/// folder holding it is deleted).
#[cfg(target_os = "macos")]
struct Volume {
    mount: PathBuf,
}

#[cfg(target_os = "macos")]
impl Volume {
    fn attach(dir: &Path) -> Self {
        let image = dir.join("volume.dmg");
        let mount = dir.join("volume");
        let run = |command: &mut Command| {
            let status = command.status().unwrap();
            assert!(status.success(), "{command:?} failed");
        };
        run(Command::new("hdiutil")
            .args(["create", "-quiet", "-size", "1m", "-fs", "HFS+"])
            .arg(&image));
        run(Command::new("hdiutil")
            .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
            .arg(&mount)
            .arg(&image));
        Self { mount }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Volume {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-quiet", "-force"])
            .arg(&self.mount)
            .status();
    }
}

/// A rename can't cross volumes: the part file is copied instead, and the
/// copy's source deleted.
#[cfg(target_os = "macos")]
#[test]
fn move_across_volumes_copies_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let volume = Volume::attach(dir.path());
    let src = dir.path().join("a.zip.part");
    std::fs::write(&src, b"data").unwrap();
    let target = volume.mount.join("a.zip");
    std::fs::write(&target, b"").unwrap();

    let moved = move_onto(&src, &target);

    assert_eq!(
        (
            moved.map_err(|e| e.code),
            std::fs::read(&target).ok(),
            src.exists()
        ),
        (Ok(()), Some(b"data".to_vec()), false)
    );
}

#[test]
fn space_check_refuses_what_cannot_fit() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        ensure_space(dir.path(), u64::MAX).unwrap_err().code,
        ErrorCode::DiskFull
    );
}

#[test]
fn space_check_allows_what_fits() {
    let dir = tempfile::tempdir().unwrap();
    assert!(ensure_space(dir.path(), 1).is_ok());
}

#[cfg(unix)]
#[test]
fn free_space_reads_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    assert!(free_space(dir.path()).is_some_and(|free| free > 0));
    assert_eq!(free_space(&dir.path().join("missing")), None);
}

/// Only refusals (statuses) lower the connection cap, and only while other
/// segments are still running.
#[rstest::rstest]
#[case::status_with_others_running(Rule::Status(true), 2, 1)]
#[case::broken_with_others_running(Rule::Broken, 2, 8)]
#[case::status_when_alone(Rule::Status(true), 1, 8)]
#[tokio::test]
async fn connection_cap_after_a_failure(
    #[case] rule: Rule,
    #[case] segments: usize,
    #[case] expected: usize,
) {
    let env = Env::new().await;
    let url = Url::parse("http://127.0.0.1:9/x").unwrap();
    let mut table = SegmentTable::new(Some(MIB as u64));
    table.plan(segments, MIN_SEGMENT, true, Instant::now());
    let (shared, _) = shared_state(&env, url, table, MIB as u64);
    let error = CoreError::new(ErrorCode::Network, "x");
    let mut cap = 8;

    segment_failed(&shared, 0, error, rule, false, &mut cap);

    assert_eq!(cap, expected);
}

#[tokio::test]
async fn link_resolved_again_to_a_changed_file_is_not_used() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let mut r = slow(MIB);
    r.etag = Some("\"v1\"".into());
    r.require_query = Some("sig=1".into());
    r.drop_after = Some((100 * KIB as u64, 1));
    env.server.file("/f.bin", r);
    env.server
        .route("/sign", Route::Redirect(vec!["/f.bin?sig=1".into()]));
    let url = Url::parse(&env.server.url("/sign")).unwrap();
    let first = super::super::probe(&env.client, &url, &env.logins).await;
    // The new link serves another version of the file.
    env.server.update("/f.bin", |r| {
        r.require_query = Some("sig=2".into());
        r.etag = Some("\"v2\"".into());
    });
    env.server
        .route("/sign", Route::Redirect(vec!["/f.bin?sig=2".into()]));
    let mut stop = std::future::pending::<()>();

    let out = run(&env.job(&url), first, &mut stop, &mut |_| {}).await;

    assert_eq!(failed(out).code, ErrorCode::Forbidden);
}

#[tokio::test]
async fn link_that_expires_again_after_resolving_fails() {
    let mut env = Env::new().await;
    *env.max_segments.get_mut() = 1;
    let mut r = slow(MIB);
    r.drop_after = Some((100 * KIB as u64, 1));
    // Refused once, resolved again, refused again.
    r.fail_resumes = [403, 403].into();
    let url = env.server.file("/e.bin", r);

    let (out, _) = env.run(&url).await;

    assert_eq!(failed(out).code, ErrorCode::Forbidden);
}
