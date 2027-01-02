//! `Manager` end to end, with a fake yt-dlp (`tests/fixtures/fake-yt-dlp`)
//! installed in the data folder's `bin`, which is searched before PATH, and a
//! local HTTP server (`tests/support/server.rs`): its unknown paths answer a
//! web page, so they go to the fake yt-dlp; files go to the engine.
#![cfg(unix)]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers panic on setup failure by design"
)]

use std::assert_matches;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gravix_core::{
    CoreError, CoreEvent, Download, DownloadOptions, DownloadState, ErrorCode, Manager, MediaKind, Settings,
    YtDlpUpdate,
};
use keyring_core::CredentialStore;
use tokio::sync::broadcast::Receiver;

#[path = "support/server.rs"]
mod server;
#[path = "support/tls.rs"]
mod tls;

use server::{Resource, TestServer};

const FAKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-yt-dlp");
const WAIT: Duration = Duration::from_secs(15);

struct Env {
    _dir: tempfile::TempDir,
    data: PathBuf,
    out: PathBuf,
    manager: Manager,
    events: Receiver<CoreEvent>,
    server: TestServer,
    /// Stands in for the Keychain, which tests never touch; kept across
    /// `reopen`.
    logins: Arc<CredentialStore>,
}

fn install(bin: &Path, name: &str, source: Option<&str>) {
    let path = bin.join(name);
    match source {
        Some(src) => std::fs::copy(src, &path).map(|_| ()).unwrap(),
        None => std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap(),
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

async fn env_with(settings: impl FnOnce(Settings) -> Settings) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let out = dir.path().join("out");
    let bin = data.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    install(&bin, "yt-dlp", Some(FAKE));
    install(&bin, "ffmpeg", None);
    let logins: Arc<CredentialStore> = keyring_core::mock::Store::new().unwrap();
    let manager = Manager::open_with(&data, Some(Arc::clone(&logins)))
        .await
        .unwrap();
    let defaults = Settings {
        download_dir: out.to_string_lossy().into_owned(),
        ..manager.settings().await
    };
    manager.update_settings(settings(defaults)).await.unwrap();
    let events = manager.subscribe();
    Env {
        _dir: dir,
        data,
        out,
        manager,
        events,
        server: TestServer::start().await,
        logins,
    }
}

async fn env() -> Env {
    env_with(|s| s).await
}

impl Env {
    /// A page URL whose last segment picks the fake yt-dlp's scenario.
    fn url(&self, scenario: &str) -> String {
        self.server.url(&format!("/{scenario}"))
    }

    async fn start(&self, scenario: &str) -> Download {
        self.manager
            .start_download(&self.url(scenario), DownloadOptions::default())
            .await
            .unwrap()
    }

    fn work_dir(&self, id: &str) -> PathBuf {
        self.data.join("tmp").join(id)
    }

    /// Wait for a `download-updated` event putting `id` in `state`.
    async fn wait_for(&mut self, id: &str, state: DownloadState) -> Download {
        let events = &mut self.events;
        let found = tokio::time::timeout(WAIT, async {
            loop {
                match events.recv().await {
                    Ok(CoreEvent::DownloadUpdated { download })
                        if download.id == id && download.state == state =>
                    {
                        return *download;
                    }
                    Ok(_) => {}
                    Err(e) => panic!("event stream ended: {e}"),
                }
            }
        })
        .await;
        found.unwrap_or_else(|_| panic!("timed out waiting for {state:?}"))
    }

    /// Wait until the fake has recorded its process group (it does so once downloading).
    async fn wait_for_pids(&self, id: &str) -> Vec<libc::pid_t> {
        let file = self.work_dir(id).join("pids");
        tokio::time::timeout(WAIT, async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&file)
                    && text.ends_with('\n')
                {
                    return text.split_whitespace().map(|p| p.parse().unwrap()).collect();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fake never recorded its pids")
    }

    /// The events sent since the last read.
    fn seen_events(&mut self) -> Vec<CoreEvent> {
        let mut seen = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            seen.push(event);
        }
        seen
    }

    /// The ids of the download-removed events sent since the last read.
    fn removed_events(&mut self) -> Vec<String> {
        self.seen_events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::DownloadRemoved { id } => Some(id),
                _ => None,
            })
            .collect()
    }
}

fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn code(result: Result<impl std::fmt::Debug, CoreError>) -> ErrorCode {
    result.expect_err("expected an error").code
}

mod downloading {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn two_stream_download_completes_into_destination() {
        let mut env = env().await;
        let d = env.start("ok").await;

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(
            done.file_path.map(PathBuf::from),
            Some(env.out.join("Fake Video [ok].mp4"))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn completed_download_records_resolved_format() {
        let mut env = env().await;
        let d = env.start("ok").await;

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(done.resolved_format.as_deref(), Some("137+140"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn completed_download_deletes_its_work_folder() {
        let mut env = env().await;
        let d = env.start("ok").await;

        env.wait_for(&d.id, DownloadState::Completed).await;

        assert!(!env.work_dir(&d.id).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn same_video_twice_gets_a_numbered_second_file() {
        let mut env = env().await;
        let first = env.start("ok").await;
        env.wait_for(&first.id, DownloadState::Completed).await;
        let second = env.start("ok").await;

        let done = env.wait_for(&second.id, DownloadState::Completed).await;

        assert_eq!(
            done.file_path.map(PathBuf::from),
            Some(env.out.join("Fake Video [ok] (1).mp4"))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn same_video_twice_leaves_the_first_file_in_place() {
        let mut env = env().await;
        let first = env.start("ok").await;
        let first = env.wait_for(&first.id, DownloadState::Completed).await;
        let second = env.start("ok").await;

        env.wait_for(&second.id, DownloadState::Completed).await;

        assert!(Path::new(&first.file_path.unwrap()).exists());
    }

    /// The stored row follows a running download (every 2 s), so a crash
    /// keeps its progress.
    #[tokio::test(flavor = "multi_thread")]
    async fn running_media_download_saves_its_progress() {
        let mut env = env().await;
        let d = env.start("trickle").await;
        env.wait_for(&d.id, DownloadState::Downloading).await;

        tokio::time::sleep(Duration::from_secs(3)).await;

        assert!(env.manager.get(&d.id).await.unwrap().downloaded_bytes > 0);
        env.manager.cancel(&d.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn same_video_twice_with_overwrite_replaces_the_first() {
        let mut env = env_with(|s| Settings {
            overwrite_existing: true,
            ..s
        })
        .await;
        let first = env.start("ok").await;
        env.wait_for(&first.id, DownloadState::Completed).await;
        let second = env.start("ok").await;

        let done = env.wait_for(&second.id, DownloadState::Completed).await;

        let files = std::fs::read_dir(&env.out).unwrap().count();
        assert_eq!(
            (done.file_path.map(PathBuf::from), files),
            (Some(env.out.join("Fake Video [ok].mp4")), 1)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_with_invalid_utf8_still_completes() {
        let mut env = env().await;
        let d = env.start("bad-utf8").await;

        env.wait_for(&d.id, DownloadState::Completed).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_progress_event_follows_completion() {
        let mut env = env().await;
        let d = env.start("quick").await;
        env.wait_for(&d.id, DownloadState::Completed).await;

        assert!(!progress_arrives_later(&mut env, &d.id).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_progress_event_follows_failure() {
        let mut env = env().await;
        let d = env.start("quick-fail").await;
        env.wait_for(&d.id, DownloadState::Failed).await;

        assert!(!progress_arrives_later(&mut env, &d.id).await);
    }

    /// Whether a progress event for `id` arrives within three progress batches.
    async fn progress_arrives_later(env: &mut Env, id: &str) -> bool {
        tokio::time::sleep(Duration::from_millis(800)).await;
        std::iter::from_fn(|| env.events.try_recv().ok())
            .any(|e| matches!(e, CoreEvent::Progress { updates } if updates.iter().any(|u| u.id == id)))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn user_file_name_is_used() {
        let mut env = env().await;
        let opts = DownloadOptions {
            filename: Some("My clip".into()),
            ..DownloadOptions::default()
        };
        let d = env.manager.start_download(&env.url("ok"), opts).await.unwrap();

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(
            done.file_path.map(PathBuf::from),
            Some(env.out.join("My clip.mp4"))
        );
    }
}

mod failures {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn private_video_fails_as_unavailable() {
        let mut env = env().await;
        let d = env.start("private").await;

        let failed = env.wait_for(&d.id, DownloadState::Failed).await;

        assert_eq!(failed.error.map(|e| e.code), Some(ErrorCode::Unavailable));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn playlist_with_two_entries_is_rejected() {
        let mut env = env().await;
        let d = env.start("playlist2").await;

        let failed = env.wait_for(&d.id, DownloadState::Failed).await;

        assert_eq!(
            failed.error.map(|e| e.code),
            Some(ErrorCode::PlaylistNotSupported)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn playlist_with_one_entry_downloads() {
        let mut env = env().await;
        let d = env.start("playlist1").await;

        env.wait_for(&d.id, DownloadState::Completed).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn direct_zip_link_is_unsupported() {
        let mut env = env().await;
        let d = env.start("zip").await;

        let failed = env.wait_for(&d.id, DownloadState::Failed).await;

        assert_eq!(failed.error.map(|e| e.code), Some(ErrorCode::UnsupportedUrl));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn live_stream_is_rejected() {
        let mut env = env().await;
        let d = env.start("live").await;

        let failed = env.wait_for(&d.id, DownloadState::Failed).await;

        assert_eq!(failed.error.map(|e| e.code), Some(ErrorCode::LiveStream));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retry_right_after_the_failed_event_is_accepted() {
        let mut env = env().await;
        let d = env.start("private").await;

        for _ in 0..5 {
            env.wait_for(&d.id, DownloadState::Failed).await;
            assert_matches!(
                env.manager.retry(&d.id).await,
                Ok(Download {
                    state: DownloadState::Queued,
                    ..
                })
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retry_clears_the_resolved_format() {
        let mut env = env().await;
        let d = env.start("fail-after-start").await;
        env.wait_for(&d.id, DownloadState::Failed).await;

        let retried = env.manager.retry(&d.id).await.unwrap();

        assert_eq!(retried.resolved_format, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_url_is_refused() {
        let env = env().await;

        assert_eq!(
            code(
                env.manager
                    .start_download("ftp://x/y", DownloadOptions::default())
                    .await
            ),
            ErrorCode::InvalidUrl
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn missing_ffmpeg_is_refused_before_launch() {
        let env = env_with(|s| Settings {
            ffmpeg_path: Some("/nonexistent/ffmpeg".into()),
            ..s
        })
        .await;

        assert_eq!(
            code(
                env.manager
                    .start_download(&env.url("ok"), DownloadOptions::default())
                    .await
            ),
            ErrorCode::ToolMissing
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn relative_output_folder_is_refused() {
        let env = env().await;
        let opts = DownloadOptions {
            output_dir: Some("relative/dir".into()),
            ..DownloadOptions::default()
        };

        assert_eq!(
            code(env.manager.start_download(&env.url("ok"), opts).await),
            ErrorCode::InvalidSettings
        );
    }
}

mod control {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_stops_every_process_in_the_group() {
        let mut env = env().await;
        let d = env.start("hang").await;
        env.wait_for(&d.id, DownloadState::Downloading).await;
        let pids = env.wait_for_pids(&d.id).await;

        env.manager.pause(&d.id).await.unwrap();

        assert_eq!(pids.iter().filter(|p| alive(**p)).count(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_returns_paused_and_keeps_partial_data() {
        let mut env = env().await;
        let d = env.start("hang").await;
        env.wait_for(&d.id, DownloadState::Downloading).await;
        env.wait_for_pids(&d.id).await;

        let paused = env.manager.pause(&d.id).await.unwrap();

        assert_eq!(
            (paused.state, env.work_dir(&d.id).exists()),
            (DownloadState::Paused, true)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resume_reuses_the_resolved_format() {
        let mut env = env().await;
        let d = env.start("resumable").await;
        env.wait_for_pids(&d.id).await;
        env.manager.pause(&d.id).await.unwrap();

        env.manager.resume(&d.id).await.unwrap();
        env.wait_for(&d.id, DownloadState::Completed).await;

        let formats =
            std::fs::read_to_string(env.data.join("tmp").join(format!("{}.formats", d.id))).unwrap();
        assert_eq!(formats.lines().nth(1), Some("137+140"));
    }

    /// XDM's restart: a paused page starts over, choosing the format again
    /// (a resume reuses the chosen one).
    #[tokio::test(flavor = "multi_thread")]
    async fn restarted_paused_page_chooses_the_format_again() {
        let env = env().await;
        let d = env.start("resumable").await;
        env.wait_for_pids(&d.id).await;
        env.manager.pause(&d.id).await.unwrap();

        env.manager.retry(&d.id).await.unwrap();
        env.wait_for_pids(&d.id).await;

        let formats =
            std::fs::read_to_string(env.data.join("tmp").join(format!("{}.formats", d.id))).unwrap();
        let runs: Vec<&str> = formats.lines().collect();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[1], runs[0]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restarted_completed_page_is_downloaded_again() {
        let mut env = env().await;
        let d = env.start("ok").await;
        let first = env.wait_for(&d.id, DownloadState::Completed).await;

        env.manager.retry(&d.id).await.unwrap();
        let second = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_ne!(first.file_path, second.file_path);
        assert!(Path::new(&first.file_path.unwrap()).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removing_completed_downloads_keeps_the_others() {
        let mut env = env().await;
        // One after another: waiting skips other downloads' events.
        let done = env.start("ok").await;
        env.wait_for(&done.id, DownloadState::Completed).await;
        let failed = env.start("private").await;
        env.wait_for(&failed.id, DownloadState::Failed).await;
        let paused = env.start("hang").await;
        env.wait_for(&paused.id, DownloadState::Downloading).await;
        env.manager.pause(&paused.id).await.unwrap();

        env.manager.remove_completed().await.unwrap();

        let mut left: Vec<String> = env
            .manager
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect();
        left.sort();
        let mut expected = vec![failed.id, paused.id];
        expected.sort();
        assert_eq!(left, expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removing_completed_downloads_tells_subscribers_of_those_only() {
        let mut env = env().await;
        let done = env.start("ok").await;
        env.wait_for(&done.id, DownloadState::Completed).await;
        let failed = env.start("private").await;
        env.wait_for(&failed.id, DownloadState::Failed).await;

        env.manager.remove_completed().await.unwrap();

        assert_eq!(env.removed_events(), [done.id]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removing_completed_downloads_keeps_their_files() {
        let mut env = env().await;
        let d = env.start("ok").await;
        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        env.manager.remove_completed().await.unwrap();

        assert!(Path::new(&done.file_path.unwrap()).exists());
    }

    /// XDM's "save as" on a paused page: yt-dlp resumes its partial files
    /// (the same template every run), and the finished file gets the new
    /// name in the new folder.
    #[tokio::test(flavor = "multi_thread")]
    async fn page_saved_elsewhere_resumes_under_its_new_name() {
        let mut env = env().await;
        let d = env.start("resumable").await;
        env.wait_for_pids(&d.id).await;
        env.manager.pause(&d.id).await.unwrap();
        let to = env.out.with_file_name("elsewhere");
        env.manager
            .set_output(
                &d.id,
                Some(to.to_string_lossy().into_owned()),
                Some("clip".into()),
            )
            .await
            .unwrap();

        env.manager.resume(&d.id).await.unwrap();
        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        let formats =
            std::fs::read_to_string(env.data.join("tmp").join(format!("{}.formats", d.id))).unwrap();
        assert_eq!(
            (formats.lines().nth(1), done.file_path),
            (
                Some("137+140"),
                Some(to.join("clip.mp4").to_string_lossy().into_owned())
            )
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn running_page_saved_elsewhere_carries_on() {
        let mut env = env().await;
        let d = env.start("resumable").await;
        env.wait_for_pids(&d.id).await;
        let to = env.out.with_file_name("elsewhere");

        env.manager
            .set_output(&d.id, Some(to.to_string_lossy().into_owned()), None)
            .await
            .unwrap();
        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(done.output_dir, to.to_string_lossy());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resume_during_second_stream_reaches_full_size() {
        let mut env = env().await;
        let d = env.start("resumable").await;
        env.wait_for_pids(&d.id).await;
        env.manager.pause(&d.id).await.unwrap();

        env.manager.resume(&d.id).await.unwrap();
        let processing = env.wait_for(&d.id, DownloadState::Processing).await;

        assert_eq!(
            (processing.downloaded_bytes, processing.total_bytes),
            (1000, Some(1000))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_deletes_the_work_folder() {
        let mut env = env().await;
        let d = env.start("hang").await;
        env.wait_for(&d.id, DownloadState::Downloading).await;
        env.wait_for_pids(&d.id).await;

        env.manager.cancel(&d.id).await.unwrap();

        assert!(!env.work_dir(&d.id).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_of_a_paused_download_is_canceled() {
        let env = env().await;
        let d = env.start("hang").await;
        env.wait_for_pids(&d.id).await;
        env.manager.pause(&d.id).await.unwrap();

        let canceled = env.manager.cancel(&d.id).await.unwrap();

        assert_eq!(canceled.state, DownloadState::Canceled);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_of_a_failed_download_clears_its_error() {
        let mut env = env().await;
        let d = env.start("private").await;
        env.wait_for(&d.id, DownloadState::Failed).await;

        let canceled = env.manager.cancel(&d.id).await.unwrap();

        assert_eq!(canceled.error, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resume_of_a_completed_download_is_invalid() {
        let mut env = env().await;
        let d = env.start("ok").await;
        env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(code(env.manager.resume(&d.id).await), ErrorCode::InvalidState);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remove_deletes_the_row_and_stops_the_job() {
        let env = env().await;
        let d = env.start("hang").await;
        let pids = env.wait_for_pids(&d.id).await;

        env.manager.remove(&d.id, false).await.unwrap();

        assert_eq!(
            (code(env.manager.get(&d.id).await), pids.iter().any(|p| alive(*p))),
            (ErrorCode::NotFound, false)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remove_tells_subscribers() {
        let mut env = env().await;
        let d = env.start("hang").await;

        env.manager.remove(&d.id, false).await.unwrap();

        assert_eq!(env.removed_events(), [d.id]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remove_with_delete_file_deletes_the_finished_file() {
        let mut env = env().await;
        let d = env.start("ok").await;
        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        env.manager.remove(&d.id, true).await.unwrap();

        assert!(!Path::new(&done.file_path.unwrap()).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_id_is_not_found() {
        let env = env().await;

        assert_eq!(code(env.manager.pause("nope").await), ErrorCode::NotFound);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn max_concurrent_one_queues_the_second_download() {
        let env = env_with(|s| Settings {
            max_concurrent: 1,
            ..s
        })
        .await;
        let first = env.start("hang").await;
        let second = env.start("hang").await;
        env.wait_for_pids(&first.id).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let state = env.manager.get(&second.id).await.unwrap().state;

        assert_eq!(state, DownloadState::Queued);
        env.manager.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_pauses_running_downloads() {
        let env = env().await;
        let d = env.start("hang").await;
        env.wait_for_pids(&d.id).await;

        env.manager.shutdown().await;

        assert_eq!(env.manager.get(&d.id).await.unwrap().state, DownloadState::Paused);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn start_after_shutdown_is_refused() {
        let env = env().await;
        env.manager.shutdown().await;

        assert_eq!(
            code(
                env.manager
                    .start_download(&env.url("ok"), DownloadOptions::default())
                    .await
            ),
            ErrorCode::InvalidState
        );
    }
}

/// The download queue ("Download later").
mod queue {
    use gravix_core::DEFAULT_QUEUE;

    use super::*;

    impl Env {
        /// A download added to the queue instead of started.
        async fn later(&self, scenario: &str) -> Download {
            let options = DownloadOptions {
                later: Some(true),
                ..DownloadOptions::default()
            };
            self.manager
                .start_download(&self.url(scenario), options)
                .await
                .unwrap()
        }

        fn state_of(&self, d: &Download) -> DownloadState {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(self.manager.get(&d.id))
            })
            .unwrap()
            .state
        }

        /// The queue-changed events seen so far.
        fn queue_events(&mut self) -> Vec<bool> {
            self.seen_events()
                .into_iter()
                .filter_map(|event| match event {
                    CoreEvent::QueueChanged { running } => Some(running),
                    _ => None,
                })
                .collect()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn later_download_is_held_in_the_queue() {
        let env = env().await;

        let d = env.later("ok").await;

        assert_eq!(
            (d.state, d.queue.as_deref()),
            (DownloadState::Paused, Some(DEFAULT_QUEUE))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn download_started_now_is_in_no_queue() {
        let env = env().await;

        let d = env.start("ok").await;

        assert_eq!((d.state, d.queue), (DownloadState::Queued, None));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn held_download_waits_while_others_run() {
        let mut env = env().await;
        let held = env.later("ok").await;
        let now = env.start("ok").await;

        env.wait_for(&now.id, DownloadState::Completed).await;

        assert_eq!(env.state_of(&held), DownloadState::Paused);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn started_queue_runs_its_members_oldest_first() {
        let mut env = env().await;
        let first = env.later("hang").await;
        let second = env.later("ok").await;

        env.manager.start_queue().await.unwrap();
        env.wait_for(&first.id, DownloadState::Downloading).await;

        assert_eq!(env.state_of(&second), DownloadState::Paused);
    }

    /// One member at a time, whatever `maxConcurrent` allows (3 here): the
    /// next starts once the current one is paused, and the paused one isn't
    /// started again in this run.
    #[tokio::test(flavor = "multi_thread")]
    async fn queue_moves_on_when_its_member_is_paused() {
        let mut env = env().await;
        let first = env.later("hang").await;
        let second = env.later("ok").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&first.id, DownloadState::Downloading).await;

        env.manager.pause(&first.id).await.unwrap();
        env.wait_for(&second.id, DownloadState::Completed).await;

        assert_eq!(env.state_of(&first), DownloadState::Paused);
    }

    /// A failed member is skipped for the rest of the run: a member added
    /// later runs before it, though it is older.
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_member_is_not_started_again_in_the_run() {
        let mut env = env().await;
        let failing = env.later("private").await;
        let next = env.later("ok").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&failing.id, DownloadState::Failed).await;
        env.wait_for(&next.id, DownloadState::Completed).await;

        let added = env.later("ok").await;
        env.wait_for(&added.id, DownloadState::Completed).await;

        assert_eq!(env.state_of(&failing), DownloadState::Failed);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queue_retries_a_member_that_failed_before_it_started() {
        let mut env = env().await;
        let member = env.later("private").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&member.id, DownloadState::Failed).await;
        env.manager.stop_queue().await.unwrap();

        env.manager.start_queue().await.unwrap();

        env.wait_for(&member.id, DownloadState::Starting).await;
    }

    /// A member the user resumed and then paused (or that failed) while the
    /// queue ran counts as started in this run: a newer member runs instead.
    #[rstest::rstest]
    #[case::paused("hang")]
    #[case::failed("private")]
    #[tokio::test(flavor = "multi_thread")]
    async fn member_started_by_hand_is_not_started_again_in_the_run(#[case] scenario: &str) {
        let mut env = env().await;
        let current = env.later("hang").await;
        let by_hand = env.later(scenario).await;
        let newer = env.later("ok").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&current.id, DownloadState::Downloading).await;
        env.manager.resume(&by_hand.id).await.unwrap();
        let settled = if scenario == "hang" {
            env.wait_for(&by_hand.id, DownloadState::Downloading).await;
            env.manager.pause(&by_hand.id).await.unwrap()
        } else {
            env.wait_for(&by_hand.id, DownloadState::Failed).await
        };

        env.manager.pause(&current.id).await.unwrap();
        env.wait_for(&newer.id, DownloadState::Completed).await;

        // A run in between would have changed its state or its time.
        let now = env.manager.get(&by_hand.id).await.unwrap();
        assert_eq!((now.state, now.updated_at), (settled.state, settled.updated_at));
    }

    /// With the only slot taken, the member waits as `queued`; stopping it
    /// ends no job, and the queue still moves on to the next member.
    #[rstest::rstest]
    #[case::paused("pause")]
    #[case::canceled("cancel")]
    #[case::removed("remove")]
    #[tokio::test(flavor = "multi_thread")]
    async fn queue_moves_on_from_a_waiting_member(#[case] action: &str) {
        let mut env = env_with(|s| Settings {
            max_concurrent: 1,
            ..s
        })
        .await;
        let busy = env.start("hang").await;
        env.wait_for(&busy.id, DownloadState::Downloading).await;
        let first = env.later("ok").await;
        let second = env.later("ok").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&first.id, DownloadState::Queued).await;

        match action {
            "pause" => env.manager.pause(&first.id).await.map(|_| ()),
            "cancel" => env.manager.cancel(&first.id).await.map(|_| ()),
            _ => env.manager.remove(&first.id, false).await,
        }
        .unwrap();

        env.wait_for(&second.id, DownloadState::Queued).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopped_queue_pauses_its_running_member() {
        let mut env = env().await;
        let member = env.later("hang").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&member.id, DownloadState::Downloading).await;

        env.manager.stop_queue().await.unwrap();

        assert_eq!(env.state_of(&member), DownloadState::Paused);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopped_queue_leaves_other_downloads_running() {
        let mut env = env().await;
        // One after another: waiting skips other downloads' events.
        let other = env.start("hang").await;
        env.wait_for(&other.id, DownloadState::Downloading).await;
        let member = env.later("hang").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&member.id, DownloadState::Downloading).await;

        env.manager.stop_queue().await.unwrap();

        assert_eq!(env.state_of(&other), DownloadState::Downloading);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopped_queue_pauses_a_waiting_member() {
        let mut env = env_with(|s| Settings {
            max_concurrent: 1,
            ..s
        })
        .await;
        let busy = env.start("hang").await;
        env.wait_for(&busy.id, DownloadState::Downloading).await;
        let member = env.later("ok").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&member.id, DownloadState::Queued).await;

        env.manager.stop_queue().await.unwrap();

        assert_eq!(env.state_of(&member), DownloadState::Paused);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopped_queue_starts_nothing_more() {
        let mut env = env_with(|s| Settings {
            max_concurrent: 1,
            ..s
        })
        .await;
        let busy = env.start("hang").await;
        env.wait_for(&busy.id, DownloadState::Downloading).await;
        let member = env.later("ok").await;
        env.manager.start_queue().await.unwrap();
        env.manager.stop_queue().await.unwrap();

        env.manager.pause(&busy.id).await.unwrap();
        let after = env.start("ok").await;
        env.wait_for(&after.id, DownloadState::Completed).await;

        assert_eq!(env.state_of(&member), DownloadState::Paused);
    }

    /// Starting it again starts a new run: its paused member runs again.
    #[tokio::test(flavor = "multi_thread")]
    async fn restarted_queue_resumes_its_paused_member() {
        let mut env = env().await;
        let member = env.later("hang").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&member.id, DownloadState::Downloading).await;
        env.manager.stop_queue().await.unwrap();

        env.manager.start_queue().await.unwrap();

        env.wait_for(&member.id, DownloadState::Downloading).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queue_running_follows_start_and_stop() {
        let env = env().await;
        env.manager.start_queue().await.unwrap();
        let started = env.manager.queue_running();

        env.manager.stop_queue().await.unwrap();

        assert_eq!((started, env.manager.queue_running()), (true, false));
    }

    /// One event per change: starting a started queue or stopping a stopped
    /// one sends none.
    #[tokio::test(flavor = "multi_thread")]
    async fn queue_changes_are_announced_once() {
        let mut env = env().await;

        env.manager.stop_queue().await.unwrap();
        env.manager.start_queue().await.unwrap();
        env.manager.start_queue().await.unwrap();
        env.manager.stop_queue().await.unwrap();
        env.manager.stop_queue().await.unwrap();

        assert_eq!(env.queue_events(), [true, false]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn held_download_runs_when_resumed() {
        let mut env = env().await;
        let held = env.later("ok").await;

        env.manager.resume(&held.id).await.unwrap();

        env.wait_for(&held.id, DownloadState::Completed).await;
    }

    /// A held download stays in the queue, and the queue is stopped, after
    /// a restart (as in XDM, whose running flag isn't saved).
    #[tokio::test(flavor = "multi_thread")]
    async fn held_download_is_still_held_after_a_restart() {
        let env = env().await;
        let held = env.later("ok").await;
        env.manager.start_queue().await.unwrap();
        env.manager.stop_queue().await.unwrap();

        let env = env.reopen().await;
        let after = env.manager.get(&held.id).await.unwrap();

        assert_eq!(
            (after.state, after.queue.as_deref(), env.manager.queue_running()),
            (DownloadState::Paused, Some(DEFAULT_QUEUE), false)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn running_queue_is_stopped_after_a_restart() {
        let mut env = env().await;
        let member = env.later("hang").await;
        env.manager.start_queue().await.unwrap();
        env.wait_for(&member.id, DownloadState::Downloading).await;

        let env = env.reopen().await;

        assert_eq!(
            (env.state_of(&member), env.manager.queue_running()),
            (DownloadState::Paused, false)
        );
    }

    /// A member paused or removed while stopping the queue waits for a
    /// running one is skipped: it no longer needs stopping.
    #[rstest::rstest]
    #[case::paused("pause")]
    #[case::removed("remove")]
    #[tokio::test(flavor = "multi_thread")]
    async fn stopping_the_queue_skips_a_member_stopped_meanwhile(#[case] action: &str) {
        let mut env = env_with(|s| Settings {
            max_concurrent: 1,
            ..s
        })
        .await;
        // The list is newest first: the running member is stopped first.
        let older = env.later("hang").await;
        let newer = env.later("hang").await;
        env.manager.resume(&newer.id).await.unwrap();
        env.wait_for(&newer.id, DownloadState::Downloading).await;
        // Waits as `queued`: the only slot is taken.
        env.manager.resume(&older.id).await.unwrap();

        // `stop_queue` goes first: it reads the list, then waits for the
        // running member's job to end while the other call runs.
        let (stopped, acted) = tokio::join!(biased; env.manager.stop_queue(), async {
            match action {
                "pause" => env.manager.pause(&older.id).await.map(|_| ()),
                _ => env.manager.remove(&older.id, false).await,
            }
        });
        acted.unwrap();

        assert_eq!(
            (stopped.map_err(|e| e.code), env.state_of(&newer)),
            (Ok(()), DownloadState::Paused)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queue_is_refused_after_shutdown() {
        let env = env().await;
        env.manager.shutdown().await;

        assert_eq!(
            (
                code(env.manager.start_queue().await),
                code(env.manager.stop_queue().await)
            ),
            (ErrorCode::InvalidState, ErrorCode::InvalidState)
        );
    }
}

/// A page's account for yt-dlp (`save_page_credentials`): given on stdin to
/// the runs for its origin's pages only.
mod page_logins {
    use super::*;

    pub(super) const USER: &str = "me";
    /// Every character yt-dlp's config parser treats specially, and more.
    pub(super) const PASSWORD: &str = "p'\"\\$`# -x é";

    /// One run of the fake: its URL, and the account it got.
    #[derive(Debug, PartialEq)]
    pub(super) struct Run {
        pub(super) url: String,
        pub(super) login: Option<(String, String)>,
    }

    impl Env {
        fn origin(&self) -> String {
            self.server.base.clone()
        }

        pub(super) async fn save_page_login(&self, origin: &str, remember: bool) {
            self.manager
                .save_page_credentials(origin, USER, PASSWORD, remember)
                .await
                .unwrap();
        }

        /// Every yt-dlp run so far, in order.
        pub(super) fn runs(&self) -> Vec<Run> {
            let log = std::fs::read_to_string(self.data.join("bin/page-logins")).unwrap_or_default();
            log.lines()
                .map(|line| {
                    let mut f = line.split('\t');
                    let url = f.next().unwrap().to_string();
                    let (user, password) = (f.next().unwrap(), f.next().unwrap());
                    let login = (user != "<none>").then(|| (user.to_string(), password.to_string()));
                    Run { url, login }
                })
                .collect()
        }

        async fn fetch(&self, scenario: &str) -> Result<gravix_core::MediaInfo, CoreError> {
            self.manager.fetch_metadata(&self.url(scenario), false).await
        }
    }

    fn login() -> Option<(String, String)> {
        Some((USER.to_string(), PASSWORD.to_string()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn page_login_reaches_yt_dlp_when_fetching() {
        let env = env().await;
        env.save_page_login(&env.origin(), true).await;

        env.fetch("ok").await.unwrap();

        assert_eq!(
            env.runs(),
            [Run {
                url: env.url("ok"),
                login: login()
            }]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn page_login_reaches_yt_dlp_when_downloading() {
        let mut env = env().await;
        env.save_page_login(&env.origin(), false).await;

        let d = env.start("ok").await;
        env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(env.runs().last().unwrap().login, login());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn page_login_is_not_on_the_command_line() {
        let mut env = env().await;
        env.save_page_login(&env.origin(), true).await;
        env.fetch("ok").await.unwrap();
        let d = env.start("ok").await;
        env.wait_for(&d.id, DownloadState::Completed).await;

        let argv = std::fs::read_to_string(env.data.join("bin/argv")).unwrap();

        assert_eq!(
            (
                argv.contains(PASSWORD),
                argv.contains("--password"),
                argv.contains("--username")
            ),
            (false, false, false)
        );
    }

    #[rstest::rstest]
    #[case::another_site("https://other.test")]
    #[case::another_port("http://127.0.0.1:1")]
    #[tokio::test(flavor = "multi_thread")]
    async fn page_login_of_another_origin_is_not_sent(#[case] origin: &str) {
        let env = env().await;
        env.save_page_login(origin, true).await;

        env.fetch("ok").await.unwrap();

        assert_eq!(env.runs()[0].login, None);
    }

    /// A single-entry playlist is fetched again at its entry's URL, on
    /// another site (`https://fake.test`): that run gets that site's account,
    /// never the page's.
    #[rstest::rstest]
    #[case::page_login_stays(false, None)]
    #[case::entry_gets_its_own(true, login())]
    #[tokio::test(flavor = "multi_thread")]
    async fn playlist_entry_gets_its_own_site_login(
        #[case] save_for_entry: bool,
        #[case] expected: Option<(String, String)>,
    ) {
        let env = env().await;
        env.save_page_login(&env.origin(), true).await;
        if save_for_entry {
            env.save_page_login("https://fake.test", true).await;
        }

        env.fetch("playlist-proxy").await.unwrap();

        let runs = env.runs();
        assert_eq!(
            (
                runs.len(),
                runs[0].login.clone(),
                runs[1].url.as_str(),
                runs[1].login.clone()
            ),
            (2, login(), "https://fake.test/proxy", expected)
        );
    }

    /// Basic logins (`save_credentials`) are kept apart: yt-dlp never gets one.
    #[tokio::test(flavor = "multi_thread")]
    async fn site_login_is_not_given_to_yt_dlp() {
        let env = env().await;
        env.manager
            .save_credentials(&env.origin(), USER, PASSWORD, true)
            .await
            .unwrap();

        env.fetch("ok").await.unwrap();

        assert_eq!(env.runs()[0].login, None);
    }

    #[rstest::rstest]
    #[case::remembered(true, login())]
    #[case::session_only(false, None)]
    #[tokio::test(flavor = "multi_thread")]
    async fn page_login_after_a_restart(#[case] remember: bool, #[case] expected: Option<(String, String)>) {
        let env = env().await;
        env.save_page_login(&env.origin(), remember).await;

        let env = env.reopen().await;
        env.fetch("ok").await.unwrap();

        assert_eq!(env.runs()[0].login, expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removed_page_login_is_not_sent() {
        let env = env().await;
        env.save_page_login(&env.origin(), true).await;
        env.manager.remove_page_credentials(&env.origin()).await.unwrap();

        env.fetch("ok").await.unwrap();

        assert_eq!(env.runs()[0].login, None);
    }

    /// The site refused the account: `login_required`, when fetching and
    /// when downloading.
    #[tokio::test(flavor = "multi_thread")]
    async fn refused_page_login_is_login_required() {
        let mut env = env().await;
        env.save_page_login(&env.origin(), true).await;
        let fetched = env.fetch("login-refused").await;

        let d = env.start("login-refused").await;
        let failed = env.wait_for(&d.id, DownloadState::Failed).await;

        assert_eq!(
            (code(fetched), failed.error.unwrap().code),
            (ErrorCode::LoginRequired, ErrorCode::LoginRequired)
        );
    }

    #[rstest::rstest]
    #[case::not_a_link("nowhere", ErrorCode::InvalidUrl)]
    #[case::colon_in_user_name("https://e.test", ErrorCode::InvalidSettings)]
    #[tokio::test(flavor = "multi_thread")]
    async fn bad_page_login_is_refused(#[case] origin: &str, #[case] expected: ErrorCode) {
        let env = env().await;
        let user = if expected == ErrorCode::InvalidSettings {
            "a:b"
        } else {
            USER
        };

        assert_eq!(
            code(
                env.manager
                    .save_page_credentials(origin, user, PASSWORD, false)
                    .await
            ),
            expected
        );
    }

    #[rstest::rstest]
    #[case::not_a_link("nowhere")]
    #[case::ftp("ftp://e.test")]
    #[tokio::test(flavor = "multi_thread")]
    async fn removing_a_page_login_for_no_site_is_refused(#[case] origin: &str) {
        let env = env().await;

        assert_eq!(
            code(env.manager.remove_page_credentials(origin).await),
            ErrorCode::InvalidUrl
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn page_login_is_refused_after_shutdown() {
        let env = env().await;
        env.manager.shutdown().await;

        assert_eq!(
            (
                code(
                    env.manager
                        .save_page_credentials(&env.origin(), USER, PASSWORD, false)
                        .await
                ),
                code(env.manager.remove_page_credentials(&env.origin()).await)
            ),
            (ErrorCode::InvalidState, ErrorCode::InvalidState)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn page_login_is_kept_nowhere() {
        let mut env = env().await;
        env.save_page_login(&env.origin(), true).await;
        let mut seen = Vec::new();
        let d = env.start("ok").await;
        loop {
            let event = tokio::time::timeout(WAIT, env.events.recv())
                .await
                .unwrap()
                .unwrap();
            seen.push(serde_json::to_string(&event).unwrap());
            if let CoreEvent::DownloadUpdated { download } = event
                && download.id == d.id
                && download.state == DownloadState::Completed
            {
                break;
            }
        }
        env.manager.shutdown().await;

        let mut kept = seen.join("\n").into_bytes();
        for entry in std::fs::read_dir(&env.data).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                kept.extend(std::fs::read(path).unwrap());
            }
        }
        assert!(!kept.windows(PASSWORD.len()).any(|w| w == PASSWORD.as_bytes()));
    }
}

/// Keeping the Mac from idle sleep while downloads run (`preventSleep`).
mod sleep {
    use super::*;

    impl Env {
        /// Wait until the assertion is held (`true`) or released.
        async fn awake_becomes(&self, held: bool) -> bool {
            tokio::time::timeout(WAIT, async {
                while self.manager.keeps_awake() != held {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .is_ok()
        }

        /// A running download: a page through yt-dlp, or a slow file.
        async fn running(&mut self, kind: &str) -> Download {
            let d = if kind == "page" {
                self.start("hang").await
            } else {
                let mut r = Resource::new(64 * 1024 * 1024);
                r.delay = Duration::from_millis(20);
                let url = self.server.file("/big.bin", r);
                self.manager
                    .start_download(&url, DownloadOptions::default())
                    .await
                    .unwrap()
            };
            self.wait_for(&d.id, DownloadState::Downloading).await;
            d
        }

        async fn set_prevent_sleep(&self, on: bool) {
            let s = self.manager.settings().await;
            self.manager
                .update_settings(Settings {
                    prevent_sleep: on,
                    ..s
                })
                .await
                .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_manager_lets_the_mac_sleep() {
        let env = env().await;

        assert!(!env.manager.keeps_awake());
    }

    #[rstest::rstest]
    #[case::page("page")]
    #[case::file("file")]
    #[tokio::test(flavor = "multi_thread")]
    async fn running_download_keeps_the_mac_awake(#[case] kind: &str) {
        let mut env = env().await;

        env.running(kind).await;

        assert!(env.manager.keeps_awake());
    }

    #[rstest::rstest]
    #[case::page("page")]
    #[case::file("file")]
    #[tokio::test(flavor = "multi_thread")]
    async fn paused_download_lets_the_mac_sleep(#[case] kind: &str) {
        let mut env = env().await;
        let d = env.running(kind).await;

        env.manager.pause(&d.id).await.unwrap();

        assert!(env.awake_becomes(false).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn finished_download_lets_the_mac_sleep() {
        let mut env = env().await;
        let d = env.start("ok").await;
        env.wait_for(&d.id, DownloadState::Completed).await;

        assert!(env.awake_becomes(false).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mac_stays_awake_while_one_download_still_runs() {
        let mut env = env().await;
        let done = env.start("ok").await;
        env.wait_for(&done.id, DownloadState::Completed).await;
        env.running("page").await;
        let other = env.start("ok").await;

        env.wait_for(&other.id, DownloadState::Completed).await;
        // The scheduler reacts to the end after the event: give it time.
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(env.manager.keeps_awake());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn running_download_may_let_the_mac_sleep_when_set() {
        let mut env = env().await;
        env.set_prevent_sleep(false).await;

        env.running("page").await;

        assert!(!env.manager.keeps_awake());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn turning_it_off_mid_download_lets_the_mac_sleep() {
        let mut env = env().await;
        env.running("page").await;

        env.set_prevent_sleep(false).await;

        assert!(env.awake_becomes(false).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn turning_it_on_mid_download_keeps_the_mac_awake() {
        let mut env = env().await;
        env.set_prevent_sleep(false).await;
        env.running("page").await;

        env.set_prevent_sleep(true).await;

        assert!(env.awake_becomes(true).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_lets_the_mac_sleep() {
        let mut env = env().await;
        env.running("page").await;

        env.manager.shutdown().await;

        assert!(!env.manager.keeps_awake());
    }
}

mod data_folder {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn second_open_of_the_same_folder_is_busy() {
        let env = env().await;

        assert_eq!(code(Manager::open(&env.data).await.map(|_| ())), ErrorCode::Busy);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_downloads_works_while_the_folder_is_open() {
        let env = env().await;
        let d = env.start("private").await;

        let ids: Vec<String> = gravix_core::read_downloads(&env.data)
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect();

        assert_eq!(ids, [d.id]);
    }

    #[rstest::rstest]
    #[case::never(0, true)]
    #[case::an_hour(3600, true)]
    #[case::over_an_hour(3601, false)]
    #[tokio::test(flavor = "multi_thread")]
    async fn network_timeout_is_an_hour_at_most(#[case] seconds: u32, #[case] accepted: bool) {
        let env = env().await;
        let s = Settings {
            network_timeout: seconds,
            ..env.manager.settings().await
        };

        assert_eq!(env.manager.update_settings(s).await.is_ok(), accepted);
    }

    /// yt-dlp waits as long as the file engine for a silent connection.
    #[rstest::rstest]
    #[case::metadata("metadata")]
    #[case::download("download")]
    #[tokio::test(flavor = "multi_thread")]
    async fn network_timeout_reaches_yt_dlp(#[case] run: &str) {
        let mut env = env_with(|s| Settings {
            network_timeout: 45,
            ..s
        })
        .await;

        if run == "metadata" {
            env.manager.fetch_metadata(&env.url("ok"), false).await.unwrap();
        } else {
            let d = env.start("ok").await;
            env.wait_for(&d.id, DownloadState::Completed).await;
        }

        let argv = std::fs::read_to_string(env.data.join("bin/argv")).unwrap();
        assert!(
            argv.lines().all(|run| run.contains("--socket-timeout 45 ")),
            "{argv}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_outside_range_are_refused() {
        let env = env().await;
        let s = Settings {
            max_concurrent: 11,
            ..env.manager.settings().await
        };

        assert_eq!(
            code(env.manager.update_settings(s).await),
            ErrorCode::InvalidSettings
        );
    }
}

mod metadata {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn video_lists_its_formats() {
        let env = env().await;

        let info = env.manager.fetch_metadata(&env.url("ok"), false).await.unwrap();

        assert_eq!(info.formats.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_entry_playlist_is_unwrapped_to_the_video() {
        let env = env().await;

        let info = env
            .manager
            .fetch_metadata(&env.url("playlist1"), false)
            .await
            .unwrap();

        assert_eq!((info.kind, info.formats.len()), (MediaKind::Video, 2));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_entry_playlist_lists_its_entries() {
        let env = env().await;

        let info = env
            .manager
            .fetch_metadata(&env.url("playlist2"), false)
            .await
            .unwrap();

        assert_eq!((info.kind, info.entries.len()), (MediaKind::Playlist, 2));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn direct_zip_link_is_unsupported() {
        let env = env().await;

        assert_eq!(
            code(env.manager.fetch_metadata(&env.url("zip"), false).await),
            ErrorCode::UnsupportedUrl
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn private_video_is_unavailable() {
        let env = env().await;

        assert_eq!(
            code(env.manager.fetch_metadata(&env.url("private"), false).await),
            ErrorCode::Unavailable
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tools_status_reports_the_fake_version() {
        let env = env().await;

        let status = env.manager.tools_status().await;

        assert_eq!(
            status.yt_dlp.and_then(|t| t.version).as_deref(),
            Some("2099.01.01")
        );
    }
}

mod files {
    use gravix_core::{AudioFormat, DownloadKind, FormatChoice};
    use server::{Route, body};

    use super::*;

    const MIB: usize = 1024 * 1024;

    /// About 800 KB/s per connection: slow enough to act mid-download.
    fn paced(len: usize) -> Resource {
        let mut r = Resource::new(len);
        r.delay = Duration::from_millis(20);
        r
    }

    fn part_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.extension().is_some_and(|x| x == "part"))
                    .collect()
            })
            .unwrap_or_default()
    }

    impl Env {
        /// Shut the manager down and open the same data folder again. The
        /// background tasks may hold the folder for up to one more tick.
        pub(super) async fn reopen(self) -> Env {
            let Env {
                _dir,
                data,
                out,
                manager,
                events,
                server,
                logins,
            } = self;
            manager.shutdown().await;
            drop((manager, events));
            let manager = tokio::time::timeout(WAIT, async {
                loop {
                    match Manager::open_with(&data, Some(Arc::clone(&logins))).await {
                        Err(e) if e.code == ErrorCode::Busy => {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        other => return other.unwrap(),
                    }
                }
            })
            .await
            .expect("the data folder stayed busy");
            let events = manager.subscribe();
            Env {
                _dir,
                data,
                out,
                manager,
                events,
                server,
                logins,
            }
        }

        async fn start_url(&self, url: &str) -> Download {
            self.manager
                .start_download(url, DownloadOptions::default())
                .await
                .unwrap()
        }

        /// Wait for a progress row for `id` with at least `bytes` downloaded.
        async fn wait_for_bytes(&mut self, id: &str, bytes: u64) -> gravix_core::ProgressUpdate {
            self.wait_for_progress(id, |u| u.downloaded_bytes >= bytes).await
        }

        /// Wait for a progress row for `id` that `ok` accepts.
        async fn wait_for_progress(
            &mut self,
            id: &str,
            ok: impl Fn(&gravix_core::ProgressUpdate) -> bool,
        ) -> gravix_core::ProgressUpdate {
            let events = &mut self.events;
            tokio::time::timeout(WAIT, async {
                loop {
                    if let Ok(CoreEvent::Progress { updates }) = events.recv().await
                        && let Some(u) = updates.into_iter().find(|u| u.id == id && ok(u))
                    {
                        return u;
                    }
                }
            })
            .await
            .expect("no progress")
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_link_with_overwrite_replaces_an_existing_file() {
        let mut env = env_with(|s| Settings {
            overwrite_existing: true,
            ..s
        })
        .await;
        std::fs::create_dir_all(&env.out).unwrap();
        std::fs::write(env.out.join("app.dmg"), b"old").unwrap();
        let url = env.server.file("/files/app.dmg", Resource::new(MIB));
        let d = env.start_url(&url).await;

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        let files = std::fs::read_dir(&env.out).unwrap().count();
        assert_eq!(
            (done.file_path.map(PathBuf::from), files),
            (Some(env.out.join("app.dmg")), 1)
        );
        assert!(std::fs::read(env.out.join("app.dmg")).unwrap() == body(MIB));
    }

    /// The stored row follows a running download (every 2 s), so a crash
    /// keeps its progress.
    #[tokio::test(flavor = "multi_thread")]
    async fn running_file_download_saves_its_progress() {
        let mut env = env_with(|s| Settings { max_segments: 1, ..s }).await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 1).await;

        tokio::time::sleep(Duration::from_secs(3)).await;

        assert!(env.manager.get(&d.id).await.unwrap().downloaded_bytes > 0);
        env.manager.cancel(&d.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn speed_limit_option_holds_the_rate() {
        let mut env = env().await;
        let url = env.server.file("/l.bin", Resource::new(384 * 1024));
        let start = std::time::Instant::now();
        let options = DownloadOptions {
            speed_limit: Some(128),
            ..Default::default()
        };
        let d = env.manager.start_download(&url, options).await.unwrap();

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        // A full 128 KiB bucket, then 256 KiB at 128 KiB/s: about 2 s.
        assert_eq!(done.speed_limit, 128);
        assert!(
            start.elapsed() >= Duration::from_millis(1800),
            "{:?}",
            start.elapsed()
        );
    }

    /// The limit changed while the download runs slows it at once, and the
    /// job's own saves keep the new value.
    #[tokio::test(flavor = "multi_thread")]
    async fn speed_limit_changed_mid_download_applies_and_is_kept() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 256 * 1024).await;

        let set = env.manager.set_speed_limit(&d.id, 64).await.unwrap();
        let announced = env.wait_for(&d.id, DownloadState::Downloading).await;
        // Past the bucket and the batches already in flight.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let from = env.manager.get(&d.id).await.unwrap().downloaded_bytes;
        let before = env.wait_for_bytes(&d.id, from).await.downloaded_bytes;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let after = env.wait_for_bytes(&d.id, before).await.downloaded_bytes;
        let paused = env.manager.pause(&d.id).await.unwrap();

        // About 128 KiB in 2 s at 64 KiB/s; unlimited it would be megabytes.
        assert!(after - before < 512 * 1024, "{} bytes", after - before);
        assert_eq!(
            (set.speed_limit, announced.speed_limit, paused.speed_limit),
            (64, 64, 64)
        );
        assert_eq!(env.manager.get(&d.id).await.unwrap().speed_limit, 64);
    }

    /// Clearing a limit wakes the connections waiting at the old rate.
    #[tokio::test(flavor = "multi_thread")]
    async fn speed_limit_cleared_mid_download_applies_at_once() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 256 * 1024).await;
        env.manager.set_speed_limit(&d.id, 8).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;

        env.manager.set_speed_limit(&d.id, 0).await.unwrap();

        // At 8 KiB/s the rest would take many minutes.
        let done = tokio::time::timeout(
            Duration::from_secs(3),
            env.wait_for(&d.id, DownloadState::Completed),
        )
        .await;
        assert!(done.is_ok(), "still limited");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn speed_limit_of_an_idle_download_is_kept_for_its_next_start() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 1).await;
        env.manager.pause(&d.id).await.unwrap();

        env.manager.set_speed_limit(&d.id, 32).await.unwrap();
        let resumed = env.manager.resume(&d.id).await.unwrap();

        assert_eq!(resumed.speed_limit, 32);
        let running = env.wait_for(&d.id, DownloadState::Downloading).await;
        assert_eq!(running.speed_limit, 32);
        env.manager.cancel(&d.id).await.unwrap();
    }

    /// `set_speed_limit` racing `remove` (parallel tasks) never brings the
    /// removed download back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn speed_limit_racing_remove_never_restores_the_download() {
        let env = env_with(|s| Settings {
            max_concurrent: 1,
            ..s
        })
        .await;
        // Holds the only slot, so the downloads below stay queued.
        env.start("hang").await;
        let mut restored = 0;
        for _ in 0..300 {
            let d = env.start("hang").await;
            let (a, b) = (env.manager.clone(), env.manager.clone());
            let (id_a, id_b) = (d.id.clone(), d.id.clone());
            let set = tokio::spawn(async move { a.set_speed_limit(&id_a, 64).await });
            let remove = tokio::spawn(async move { b.remove(&id_b, false).await });
            let _ = set.await.unwrap();
            remove.await.unwrap().unwrap();
            if env.manager.get(&d.id).await.is_ok() {
                restored += 1;
            }
        }
        assert_eq!(restored, 0);
    }

    /// `set_speed_limit` racing `resume` (parallel tasks) is never lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn speed_limit_racing_resume_is_kept() {
        let env = env_with(|s| Settings {
            max_concurrent: 1,
            ..s
        })
        .await;
        // Holds the only slot, so the download below stays queued when resumed.
        env.start("hang").await;
        let d = env.start("hang").await;
        let mut lost = 0;
        for limit in 1..=300 {
            env.manager.pause(&d.id).await.unwrap();
            let (a, b) = (env.manager.clone(), env.manager.clone());
            let (id_a, id_b) = (d.id.clone(), d.id.clone());
            let set = tokio::spawn(async move { a.set_speed_limit(&id_a, limit).await });
            let resume = tokio::spawn(async move { b.resume(&id_b).await });
            set.await.unwrap().unwrap();
            resume.await.unwrap().unwrap();
            if env.manager.get(&d.id).await.unwrap().speed_limit != limit {
                lost += 1;
            }
        }
        assert_eq!(lost, 0);
    }

    /// `set_speed_limit` racing a job's start (parallel tasks) is never lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn speed_limit_racing_a_start_is_kept() {
        let env = env().await;
        let d = env.start("hang").await;
        let mut lost = 0;
        for limit in 1..=100 {
            env.manager.pause(&d.id).await.unwrap();
            let (a, b) = (env.manager.clone(), env.manager.clone());
            let (id_a, id_b) = (d.id.clone(), d.id.clone());
            let set = tokio::spawn(async move { a.set_speed_limit(&id_a, limit).await });
            let resume = tokio::spawn(async move { b.resume(&id_b).await });
            set.await.unwrap().unwrap();
            resume.await.unwrap().unwrap();
            // Stopping the job saves it one last time, with its limit.
            if env.manager.pause(&d.id).await.unwrap().speed_limit != limit {
                lost += 1;
            }
            env.manager.resume(&d.id).await.unwrap();
        }
        assert_eq!(lost, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn speed_limit_of_an_unknown_download_is_not_found() {
        let env = env().await;

        assert_eq!(
            code(env.manager.set_speed_limit("nope", 1).await),
            ErrorCode::NotFound
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_link_downloads_into_the_output_folder() {
        let mut env = env().await;
        let url = env.server.file("/files/app.dmg", Resource::new(3 * MIB));
        let d = env.start_url(&url).await;

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(
            done.file_path,
            Some(env.out.join("app.dmg").to_string_lossy().into_owned())
        );
        assert!(std::fs::read(env.out.join("app.dmg")).unwrap() == body(3 * MIB));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_link_is_marked_as_a_resumable_file() {
        let mut env = env().await;
        let url = env.server.file("/files/app.dmg", Resource::new(MIB));
        let d = env.start_url(&url).await;

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(
            (done.kind, done.resumable, done.title.as_deref()),
            (Some(DownloadKind::File), Some(true), Some("app.dmg"))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_link_leaves_no_part_file_or_work_folder() {
        let mut env = env().await;
        let url = env.server.file("/files/app.dmg", Resource::new(MIB));
        let d = env.start_url(&url).await;

        env.wait_for(&d.id, DownloadState::Completed).await;

        assert!(part_files(&env.out).is_empty() && !env.work_dir(&d.id).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_link_never_reaches_yt_dlp() {
        let mut env = env().await;
        // A scenario the fake yt-dlp would fail: only the engine can complete it.
        let url = env.server.file("/private", Resource::new(MIB));
        let d = env.start_url(&url).await;

        env.wait_for(&d.id, DownloadState::Completed).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_link_starts_without_yt_dlp() {
        let mut env = env_with(|s| Settings {
            yt_dlp_path: Some("/nonexistent/yt-dlp".into()),
            ..s
        })
        .await;
        let url = env.server.file("/files/app.dmg", Resource::new(MIB));
        let d = env.start_url(&url).await;

        env.wait_for(&d.id, DownloadState::Completed).await;

        assert!(std::fs::read(env.out.join("app.dmg")).unwrap() == body(MIB));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_link_starts_without_ffmpeg() {
        let mut env = env_with(|s| Settings {
            ffmpeg_path: Some("/nonexistent/ffmpeg".into()),
            ..s
        })
        .await;
        let url = env.server.file("/files/app.dmg", Resource::new(MIB));
        let d = env.start_url(&url).await;

        env.wait_for(&d.id, DownloadState::Completed).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn page_link_without_yt_dlp_is_refused() {
        let env = env_with(|s| Settings {
            yt_dlp_path: Some("/nonexistent/yt-dlp".into()),
            ..s
        })
        .await;

        let result = env
            .manager
            .start_download(&env.url("ok"), DownloadOptions::default())
            .await;

        assert_eq!(code(result), ErrorCode::ToolMissing);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn audio_file_as_audio_only_without_yt_dlp_is_refused() {
        let env = env_with(|s| Settings {
            yt_dlp_path: Some("/nonexistent/yt-dlp".into()),
            ..s
        })
        .await;
        let mut r = Resource::new(MIB);
        r.content_type = "audio/mpeg".into();
        let url = env.server.file("/files/song.mp3", r);
        let opts = DownloadOptions {
            format: Some(FormatChoice::AudioOnly {
                format: AudioFormat::Best,
            }),
            ..DownloadOptions::default()
        };

        let result = env.manager.start_download(&url, opts).await;

        assert_eq!(code(result), ErrorCode::ToolMissing);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn page_link_goes_to_yt_dlp() {
        let mut env = env().await;
        let d = env.start("ok").await;

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(done.kind, Some(DownloadKind::Media));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn error_status_on_the_first_start_does_not_decide_the_kind() {
        let mut env = env().await;
        env.server.route("/ok", Route::Status(503));
        let d = env.start("ok").await;

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(done.kind, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn undecided_download_with_bytes_stays_on_yt_dlp() {
        let mut env = env().await;
        // The first start can't tell (503), so yt-dlp runs and kind stays unset.
        env.server.route("/slow", Route::Status(503));
        let d = env.start("slow").await;
        env.wait_for_bytes(&d.id, 100).await;
        env.manager.pause(&d.id).await.unwrap();
        // Now the same URL answers with a file: yt-dlp's partial data must not be dropped.
        env.server.file("/slow", Resource::new(1000));

        env.manager.resume(&d.id).await.unwrap();
        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(done.kind, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retry_after_an_undecided_failure_reaches_the_engine() {
        let mut env = env().await;
        // 503 on the first start: yt-dlp runs this time, and fails on this path.
        env.server.route("/private", Route::Status(503));
        let d = env.start("private").await;
        env.wait_for(&d.id, DownloadState::Failed).await;
        env.server.file("/private", Resource::new(MIB));

        env.manager.retry(&d.id).await.unwrap();
        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(done.kind, Some(DownloadKind::File));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn audio_only_media_file_goes_to_yt_dlp() {
        let mut env = env().await;
        let mut r = Resource::new(1000);
        r.content_type = "video/mp4".into();
        env.server.file("/ok", r);
        let opts = DownloadOptions {
            format: Some(FormatChoice::AudioOnly {
                format: AudioFormat::Mp3,
            }),
            ..DownloadOptions::default()
        };
        let d = env.manager.start_download(&env.url("ok"), opts).await.unwrap();

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(done.kind, Some(DownloadKind::Media));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn media_file_with_a_video_format_goes_to_the_engine() {
        let mut env = env().await;
        let mut r = Resource::new(1000);
        r.content_type = "video/mp4".into();
        let url = env.server.file("/clip.mp4", r);
        let d = env.start_url(&url).await;

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(done.kind, Some(DownloadKind::File));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn progress_reports_connections() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;

        let p = env.wait_for_bytes(&d.id, 1).await;

        assert!(p.connections.is_some_and(|c| c >= 1));
        env.manager.cancel(&d.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn progress_reports_the_segment_map() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;

        let p = env
            .wait_for_progress(&d.id, |u| u.segments.as_ref().is_some_and(|s| s.len() > 1))
            .await;

        let written: u64 = p.segments.unwrap().iter().map(|s| s.written).sum();
        assert_eq!(written, p.downloaded_bytes);
        env.manager.cancel(&d.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saved_max_segments_applies_after_a_restart() {
        let env = env_with(|s| Settings { max_segments: 1, ..s }).await;
        let mut env = env.reopen().await;
        let url = env.server.file("/big.bin", paced(2 * MIB));
        let d = env.start_url(&url).await;

        let busy = env
            .wait_for_progress(&d.id, |u| {
                u.connections.is_some_and(|c| c > 1) || u.downloaded_bytes >= MIB as u64
            })
            .await;

        assert_eq!(busy.connections, Some(1));
        env.manager.cancel(&d.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn raised_max_segments_applies_to_a_running_download() {
        let mut env = env_with(|s| Settings { max_segments: 1, ..s }).await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        let before = env.wait_for_bytes(&d.id, 256 * 1024).await;
        let s = env.manager.settings().await;

        env.manager
            .update_settings(Settings { max_segments: 4, ..s })
            .await
            .unwrap();

        let after = env
            .wait_for_progress(&d.id, |u| u.connections.is_some_and(|c| c > 1))
            .await;
        assert_eq!((before.connections, after.connections.is_some()), (Some(1), true));
        env.manager.cancel(&d.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_and_resume_complete_the_same_bytes() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, MIB as u64).await;

        let paused = env.manager.pause(&d.id).await.unwrap();
        assert_eq!(paused.state, DownloadState::Paused);
        assert_eq!(part_files(&env.out).len(), 1);
        env.manager.resume(&d.id).await.unwrap();
        env.wait_for(&d.id, DownloadState::Completed).await;

        assert!(std::fs::read(env.out.join("big.bin")).unwrap() == body(8 * MIB));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn paused_download_keeps_its_progress() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, MIB as u64).await;

        let paused = env.manager.pause(&d.id).await.unwrap();

        assert!(
            paused.downloaded_bytes >= MIB as u64,
            "{}",
            paused.downloaded_bytes
        );
    }

    /// XDM's restart: the paused file is downloaded again from its first
    /// byte, not resumed from the 4 MiB it had.
    #[tokio::test(flavor = "multi_thread")]
    async fn restarted_paused_file_starts_from_zero() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 4 * MIB as u64).await;
        env.manager.pause(&d.id).await.unwrap();

        env.manager.retry(&d.id).await.unwrap();
        let first = env.wait_for_progress(&d.id, |_| true).await;

        assert!(
            first.downloaded_bytes < 4 * MIB as u64,
            "{}",
            first.downloaded_bytes
        );
        env.manager.cancel(&d.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restarted_paused_file_completes_the_same_bytes() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, MIB as u64).await;
        env.manager.pause(&d.id).await.unwrap();

        env.manager.retry(&d.id).await.unwrap();
        env.wait_for(&d.id, DownloadState::Completed).await;

        assert!(std::fs::read(env.out.join("big.bin")).unwrap() == body(8 * MIB));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restarted_completed_file_is_downloaded_again_beside_it() {
        let mut env = env().await;
        let url = env.server.file("/small.bin", Resource::new(1000));
        let d = env.start_url(&url).await;
        let first = env.wait_for(&d.id, DownloadState::Completed).await;

        env.manager.retry(&d.id).await.unwrap();
        let second = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(
            (
                std::fs::read(first.file_path.unwrap()).unwrap() == body(1000),
                std::fs::read(second.file_path.unwrap()).unwrap() == body(1000),
            ),
            (true, true)
        );
    }

    /// XDM's "save as": a download that isn't completed can be given another
    /// folder and name; its part file moves with it.
    mod save_as {
        use super::*;

        fn elsewhere(env: &Env) -> PathBuf {
            env.out.with_file_name("elsewhere")
        }

        fn dir_of(path: &Path) -> String {
            path.to_string_lossy().into_owned()
        }

        /// A paused 8 MiB file, at least 4 MiB in: more than a restart
        /// fetches before its first progress report.
        async fn paused(env: &mut Env) -> Download {
            let url = env.server.file("/big.bin", paced(8 * MIB));
            let d = env.start_url(&url).await;
            env.wait_for_bytes(&d.id, 4 * MIB as u64).await;
            env.manager.pause(&d.id).await.unwrap()
        }

        async fn move_it(env: &Env, d: &Download, dir: Option<&Path>, name: Option<&str>) -> Download {
            env.manager
                .set_output(&d.id, dir.map(dir_of), name.map(String::from))
                .await
                .unwrap()
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn part_file_moves_with_the_download() {
            let mut env = env().await;
            let d = paused(&mut env).await;
            let to = elsewhere(&env);

            move_it(&env, &d, Some(&to), Some("renamed")).await;

            assert_eq!(
                (part_files(&env.out).len(), part_files(&to)),
                (0, vec![to.join("renamed.bin.part")])
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn moved_download_resumes_where_it_stopped() {
            let mut env = env().await;
            let d = paused(&mut env).await;
            let to = elsewhere(&env);
            move_it(&env, &d, Some(&to), Some("renamed")).await;

            env.manager.resume(&d.id).await.unwrap();
            let first = env.wait_for_progress(&d.id, |_| true).await;

            assert!(
                first.downloaded_bytes >= d.downloaded_bytes,
                "{} < {}",
                first.downloaded_bytes,
                d.downloaded_bytes
            );
            env.manager.cancel(&d.id).await.unwrap();
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn moved_download_completes_in_its_new_place() {
            let mut env = env().await;
            let d = paused(&mut env).await;
            let to = elsewhere(&env);
            let moved = move_it(&env, &d, Some(&to), Some("renamed")).await;

            env.manager.resume(&d.id).await.unwrap();
            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(
                (moved.title.as_deref(), done.file_path),
                (Some("renamed.bin"), Some(dir_of(&to.join("renamed.bin"))))
            );
            assert!(std::fs::read(to.join("renamed.bin")).unwrap() == body(8 * MIB));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn running_download_carries_on_in_its_new_place() {
            let mut env = env().await;
            let url = env.server.file("/big.bin", paced(8 * MIB));
            let d = env.start_url(&url).await;
            env.wait_for_bytes(&d.id, MIB as u64).await;
            let to = elsewhere(&env);

            let moved = move_it(&env, &d, Some(&to), None).await;
            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(
                (moved.state, done.file_path),
                (DownloadState::Queued, Some(dir_of(&to.join("big.bin"))))
            );
            assert!(std::fs::read(to.join("big.bin")).unwrap() == body(8 * MIB));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn download_not_started_yet_starts_in_its_new_place() {
            let mut env = env().await;
            let url = env.server.file("/small.bin", Resource::new(1000));
            let options = DownloadOptions {
                later: Some(true),
                ..DownloadOptions::default()
            };
            let d = env.manager.start_download(&url, options).await.unwrap();
            let to = elsewhere(&env);
            move_it(&env, &d, Some(&to), Some("renamed")).await;

            env.manager.resume(&d.id).await.unwrap();
            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(done.file_path, Some(dir_of(&to.join("renamed.bin"))));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn new_name_alone_keeps_the_folder() {
            let mut env = env().await;
            let d = paused(&mut env).await;

            move_it(&env, &d, None, Some("renamed")).await;

            assert_eq!(part_files(&env.out), vec![env.out.join("renamed.bin.part")]);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn taken_name_gets_a_number() {
            let mut env = env().await;
            let d = paused(&mut env).await;
            let to = elsewhere(&env);
            std::fs::create_dir_all(&to).unwrap();
            std::fs::write(to.join("renamed.bin"), "mine").unwrap();

            move_it(&env, &d, Some(&to), Some("renamed")).await;

            assert_eq!(part_files(&to), vec![to.join("renamed (1).bin.part")]);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn same_place_and_name_change_nothing() {
            let mut env = env().await;
            let d = paused(&mut env).await;

            move_it(&env, &d, Some(&env.out.clone()), None).await;

            assert_eq!(part_files(&env.out), vec![env.out.join("big.bin.part")]);
        }

        /// The part file was deleted meanwhile: the next run starts over, in
        /// the new place.
        #[tokio::test(flavor = "multi_thread")]
        async fn lost_part_file_starts_over_in_the_new_place() {
            let mut env = env().await;
            let d = paused(&mut env).await;
            std::fs::remove_file(env.out.join("big.bin.part")).unwrap();
            let to = elsewhere(&env);
            move_it(&env, &d, Some(&to), None).await;

            env.manager.resume(&d.id).await.unwrap();
            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(done.file_path, Some(dir_of(&to.join("big.bin"))));
        }

        /// The new folder can't be written: nothing moves, and the running
        /// download carries on where it was.
        #[tokio::test(flavor = "multi_thread")]
        async fn failed_move_of_a_running_download_changes_nothing() {
            let mut env = env().await;
            let url = env.server.file("/big.bin", paced(8 * MIB));
            let d = env.start_url(&url).await;
            env.wait_for_bytes(&d.id, MIB as u64).await;
            let to = elsewhere(&env);
            std::fs::create_dir_all(&to).unwrap();
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o500)).unwrap();

            let refused = env.manager.set_output(&d.id, Some(dir_of(&to)), None).await;
            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                (code(refused), done.file_path),
                (ErrorCode::Io, Some(dir_of(&env.out.join("big.bin"))))
            );
        }

        /// A folder that can't be written, or can't be made (the path goes
        /// through a file): the paused download stays as it was.
        #[rstest::rstest]
        #[case::read_only("read-only")]
        #[case::through_a_file("through-a-file")]
        #[tokio::test(flavor = "multi_thread")]
        async fn failed_move_of_a_paused_download_changes_nothing(#[case] blocked: &str) {
            let mut env = env().await;
            let d = paused(&mut env).await;
            let base = elsewhere(&env);
            let to = if blocked == "read-only" {
                std::fs::create_dir_all(&base).unwrap();
                std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o500)).unwrap();
                base.clone()
            } else {
                std::fs::write(&base, "a file").unwrap();
                base.join("sub")
            };

            let refused = env
                .manager
                .set_output(&d.id, Some(dir_of(&to)), Some("renamed".into()))
                .await;

            if blocked == "read-only" {
                std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let after = env.manager.get(&d.id).await.unwrap();
            assert_eq!(
                (code(refused), after.state, after.filename, part_files(&env.out)),
                (
                    ErrorCode::Io,
                    DownloadState::Paused,
                    None,
                    vec![env.out.join("big.bin.part")]
                )
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn file_without_extension_takes_the_bare_name() {
            let mut env = env().await;
            let mut r = paced(8 * MIB);
            r.content_type = "application/x-unknown".into();
            let url = env.server.file("/README", r);
            let d = env.start_url(&url).await;
            env.wait_for_bytes(&d.id, MIB as u64).await;
            env.manager.pause(&d.id).await.unwrap();

            move_it(&env, &d, None, Some("notes")).await;

            assert_eq!(part_files(&env.out), vec![env.out.join("notes.part")]);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn save_as_is_refused_after_shutdown() {
            let mut env = env().await;
            let d = paused(&mut env).await;
            env.manager.shutdown().await;

            assert_eq!(
                code(env.manager.set_output(&d.id, None, Some("x".into())).await),
                ErrorCode::InvalidState
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn completed_download_is_refused() {
            let mut env = env().await;
            let url = env.server.file("/small.bin", Resource::new(1000));
            let d = env.start_url(&url).await;
            env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(
                code(env.manager.set_output(&d.id, None, Some("x".into())).await),
                ErrorCode::InvalidState
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn relative_folder_is_refused() {
            let mut env = env().await;
            let d = paused(&mut env).await;

            assert_eq!(
                code(env.manager.set_output(&d.id, Some("rel/dir".into()), None).await),
                ErrorCode::InvalidSettings
            );
        }
    }

    /// A lowered `networkTimeout` applies to the next download: its connection,
    /// silent for 3 s before each 16 KiB, is dropped after 1 s and opened
    /// again. The file is below one segment: one probe, then one connection
    /// at a time, so a third request is a reconnection (the default minute
    /// would allow none within the wait).
    #[tokio::test(flavor = "multi_thread")]
    async fn network_timeout_drops_a_silent_connection() {
        let env = env().await;
        let s = env.manager.settings().await;
        env.manager
            .update_settings(Settings {
                network_timeout: 1,
                ..s
            })
            .await
            .unwrap();
        let mut r = Resource::new(64 * 1024);
        r.delay = Duration::from_secs(3);
        let url = env.server.file("/stall.bin", r);
        let d = env.start_url(&url).await;

        let reconnected = tokio::time::timeout(WAIT, async {
            while env.server.requests("/stall.bin").len() < 3 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;

        assert!(reconnected.is_ok(), "{:?}", env.server.requests("/stall.bin"));
        env.manager.cancel(&d.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_deletes_the_part_file() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 1).await;

        env.manager.cancel(&d.id).await.unwrap();

        assert!(part_files(&env.out).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remove_deletes_the_part_file() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 1).await;
        env.manager.pause(&d.id).await.unwrap();

        env.manager.remove(&d.id, false).await.unwrap();

        assert!(part_files(&env.out).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retry_probes_the_url_again() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 1).await;
        env.manager.cancel(&d.id).await.unwrap();

        let retried = env.manager.retry(&d.id).await.unwrap();

        assert_eq!((retried.kind, retried.resumable), (None, None));
        env.manager.cancel(&d.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn link_that_turns_into_a_page_fails_and_keeps_the_part_file() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 1).await;
        env.manager.pause(&d.id).await.unwrap();
        env.server.route("/big.bin", Route::Html);

        env.manager.resume(&d.id).await.unwrap();
        let failed = env.wait_for(&d.id, DownloadState::Failed).await;

        assert_eq!(failed.error.map(|e| e.code), Some(ErrorCode::Unavailable));
        assert_eq!(part_files(&env.out).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn changed_file_on_resume_downloads_the_new_one() {
        let mut env = env().await;
        let url = env.server.file("/big.bin", paced(8 * MIB));
        let d = env.start_url(&url).await;
        env.wait_for_bytes(&d.id, 1).await;
        env.manager.pause(&d.id).await.unwrap();
        let new_body: Vec<u8> = body(2 * MIB).into_iter().map(|b| b ^ 0xFF).collect();
        env.server.update("/big.bin", |r| {
            r.body = Arc::new(new_body.clone());
            r.etag = Some("\"v2\"".into());
            r.delay = Duration::ZERO;
        });

        env.manager.resume(&d.id).await.unwrap();
        env.wait_for(&d.id, DownloadState::Completed).await;

        assert!(std::fs::read(env.out.join("big.bin")).unwrap() == new_body);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn users_file_name_keeps_the_extension() {
        let mut env = env().await;
        let url = env.server.file("/files/app.dmg", Resource::new(1000));
        let opts = DownloadOptions {
            filename: Some("Installer".into()),
            ..DownloadOptions::default()
        };
        let d = env.manager.start_download(&url, opts).await.unwrap();

        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(
            done.file_path,
            Some(env.out.join("Installer.dmg").to_string_lossy().into_owned())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_metadata_describes_a_file() {
        let env = env().await;
        let url = env.server.file("/files/app.dmg", Resource::new(1234));

        let info = env.manager.fetch_metadata(&url, false).await.unwrap();

        assert_eq!(info.kind, MediaKind::File);
        let file = info.file.unwrap();
        assert_eq!(
            (file.name.as_str(), file.size, file.resumable),
            ("app.dmg", Some(1234), true)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_metadata_of_a_media_file_asks_yt_dlp() {
        let env = env().await;
        let mut r = Resource::new(1000);
        r.content_type = "video/mp4".into();
        env.server.file("/ok", r);

        let info = env.manager.fetch_metadata(&env.url("ok"), false).await.unwrap();

        assert_eq!(info.kind, MediaKind::Video);
    }

    #[rstest::rstest]
    #[case::video("video/mp4", "/clip.mp4")]
    #[case::audio("audio/mpeg", "/song.mp3")]
    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_metadata_of_a_media_file_without_yt_dlp_describes_a_file(
        #[case] mime: &str,
        #[case] path: &str,
    ) {
        let env = env_with(|s| Settings {
            yt_dlp_path: Some("/nonexistent/yt-dlp".into()),
            ..s
        })
        .await;
        let mut r = Resource::new(1000);
        r.content_type = mime.into();
        let url = env.server.file(path, r);

        let info = env.manager.fetch_metadata(&url, false).await.unwrap();

        assert_eq!(info.kind, MediaKind::File);
    }

    #[rstest::rstest]
    #[case(0)]
    #[case(33)]
    #[tokio::test(flavor = "multi_thread")]
    async fn max_segments_outside_range_is_refused(#[case] max_segments: u32) {
        let env = env().await;
        let s = Settings {
            max_segments,
            ..env.manager.settings().await
        };

        assert_eq!(
            code(env.manager.update_settings(s).await),
            ErrorCode::InvalidSettings
        );
    }

    #[rstest::rstest]
    #[case(1)]
    #[case(32)]
    #[tokio::test(flavor = "multi_thread")]
    async fn max_segments_in_range_is_accepted(#[case] max_segments: u32) {
        let env = env().await;
        let s = Settings {
            max_segments,
            ..env.manager.settings().await
        };

        assert!(env.manager.update_settings(s).await.is_ok());
    }

    mod proxy {
        use gravix_core::ProxySetting;

        use super::*;

        fn manual(url: &str) -> ProxySetting {
            ProxySetting::Manual { url: url.into() }
        }

        impl Env {
            /// The test server's `host:port`.
            fn server_addr(&self) -> &str {
                self.server.base.trim_start_matches("http://")
            }

            async fn set_proxy(&self, proxy: ProxySetting) {
                let s = Settings {
                    proxy,
                    ..self.manager.settings().await
                };
                self.manager.update_settings(s).await.unwrap();
            }

            /// How each request for `path` reached the server.
            fn vias(&self, path: &str) -> Vec<Option<String>> {
                self.server.requests(path).into_iter().map(|l| l.via).collect()
            }

            /// Download `url` (served as `/app.bin`) and return how it was reached.
            async fn download_app(&mut self, url: &str) -> Vec<Option<String>> {
                self.server.file("/app.bin", Resource::new(MIB));
                let d = self.start_url(url).await;
                self.wait_for(&d.id, DownloadState::Completed).await;
                let mut vias = self.vias("/app.bin");
                vias.dedup();
                vias
            }
        }

        /// The test server is also the proxy: it serves the path of a request
        /// for another host, so the file only arrives through the proxy.
        #[rstest::rstest]
        #[case::http("http://{addr}", "http://files.invalid/app.bin", "http://files.invalid")]
        #[case::socks5h(
            "socks5h://{addr}",
            "http://files.invalid/app.bin",
            "socks5://files.invalid:80"
        )]
        #[case::socks5("socks5://{addr}", "http://127.0.0.1:9/app.bin", "socks5://127.0.0.1:9")]
        #[tokio::test(flavor = "multi_thread")]
        async fn manual_proxy_carries_file_downloads(
            #[case] proxy: &str,
            #[case] url: &str,
            #[case] via: &str,
        ) {
            let mut env = env().await;
            env.set_proxy(manual(&proxy.replace("{addr}", env.server_addr())))
                .await;

            assert_eq!(env.download_app(url).await, [Some(via.to_owned())]);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn turning_the_proxy_off_connects_directly() {
            let mut env = env().await;
            env.set_proxy(manual(&env.server.base)).await;
            env.set_proxy(ProxySetting::None).await;
            let url = env.server.url("/app.bin");

            assert_eq!(env.download_app(&url).await, [None]);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn saved_proxy_applies_after_a_restart() {
            let env = env().await;
            env.set_proxy(manual(&env.server.base)).await;
            let mut env = env.reopen().await;

            assert_eq!(
                env.download_app("http://files.invalid/app.bin").await,
                [Some("http://files.invalid".to_owned())]
            );
        }

        /// A stored proxy the check refuses (the database edited by hand, or a
        /// stricter check in a later version) still lets the app open: it
        /// connects as the system settings say until the setting is fixed.
        #[tokio::test(flavor = "multi_thread")]
        async fn unusable_saved_proxy_falls_back_to_the_systems() {
            let env = env().await;
            rusqlite::Connection::open(env.data.join("gravix.db"))
                .unwrap()
                .execute(
                    "UPDATE settings SET value = json_set(value, '$.proxy', \
                     json('{\"mode\":\"manual\",\"url\":\"ftp://127.0.0.1:21\"}'))",
                    [],
                )
                .unwrap();
            let mut env = env.reopen().await;
            let url = env.server.url("/app.bin");

            let file = env.download_app(&url).await;
            let page = env
                .manager
                .fetch_metadata(&env.url("proxy"), false)
                .await
                .unwrap()
                .title;
            assert_eq!(
                (file, page, env.manager.settings().await.proxy),
                (vec![None], Some("proxy unset".to_owned()), ProxySetting::System)
            );
        }

        /// The fake yt-dlp names the `--proxy` it got in the title: fetching a
        /// page, fetching a playlist's entry again, and downloading.
        #[rstest::rstest]
        #[case::system(None, "proxy unset")]
        #[case::none(Some(ProxySetting::None), "proxy direct")]
        #[case::manual(Some(manual("socks5h://127.0.0.1:1080")), "proxy socks5h://127.0.0.1:1080")]
        #[case::manual_padded(Some(manual(" socks5h://127.0.0.1:1080 ")), "proxy socks5h://127.0.0.1:1080")]
        #[tokio::test(flavor = "multi_thread")]
        async fn proxy_setting_reaches_yt_dlp(#[case] proxy: Option<ProxySetting>, #[case] title: &str) {
            let mut env = env().await;
            if let Some(proxy) = proxy {
                env.set_proxy(proxy).await;
            }
            // No proxy listens at 1080: the probe ahead of yt-dlp fails and
            // leaves the page to yt-dlp.
            let url = env.url("proxy");

            let page = env.manager.fetch_metadata(&url, false).await.unwrap().title;
            let entry = env
                .manager
                .fetch_metadata(&env.url("playlist-proxy"), false)
                .await
                .unwrap()
                .title;
            let d = env.start("proxy").await;
            let done = env.wait_for(&d.id, DownloadState::Completed).await.title;

            let title = Some(title.to_owned());
            assert_eq!((page, entry, done), (title.clone(), title.clone(), title));
        }

        #[rstest::rstest]
        #[case::not_a_url("127.0.0.1:1080 proxy")]
        #[case::no_scheme_host("http://")]
        #[case::ftp("ftp://127.0.0.1:21")]
        #[case::socks4("socks4://127.0.0.1:1080")]
        #[case::no_host("socks5://:1080")]
        #[case::one_slash("socks5:/127.0.0.1:1080")]
        #[case::no_port("socks5://127.0.0.1")]
        #[case::user("http://me@127.0.0.1:8080")]
        #[case::password("http://:secret@127.0.0.1:8080")]
        #[case::user_and_password("socks5h://me:secret@127.0.0.1:1080")]
        #[tokio::test(flavor = "multi_thread")]
        async fn unusable_proxy_is_refused(#[case] url: &str) {
            let env = env().await;
            let s = Settings {
                proxy: manual(url),
                ..env.manager.settings().await
            };

            assert_eq!(
                code(env.manager.update_settings(s).await),
                ErrorCode::InvalidSettings
            );
        }

        mod logins {
            use std::time::Instant;

            use super::super::super::tls::TlsFront;
            use super::*;

            const USER: &str = "me";
            /// Every kind of byte a login can trip on: `%`, a space, quotes,
            /// URL delimiters and a non-ASCII letter.
            const PASSWORD: &str = "p%40 w'\"#/:@é";
            /// `PASSWORD` percent-encoded, as yt-dlp's proxy URL carries it.
            const ENCODED: &str = "p%2540%20w%27%22%23%2F%3A%40%C3%A9";

            fn login() -> Option<String> {
                Some(format!("{USER}:{PASSWORD}"))
            }

            impl Env {
                async fn save_proxy_login(&self, remember: bool) {
                    self.manager
                        .save_proxy_credentials(USER, PASSWORD, remember)
                        .await
                        .unwrap();
                }

                /// The proxy login each request for `path` came with.
                fn proxy_logins_of(server: &TestServer, path: &str) -> Vec<Option<String>> {
                    server.requests(path).into_iter().map(|l| l.proxy_login).collect()
                }

                /// Download `url` through the test server (served as `/app.bin`).
                async fn fetch_app(&mut self, url: &str) -> Result<Vec<u8>, CoreError> {
                    self.server.file("/app.bin", Resource::new(4 * MIB));
                    self.result_of(url, DownloadOptions::default()).await
                }
            }

            #[rstest::rstest]
            #[case::http("http://{addr}", "http://files.invalid/app.bin")]
            #[case::socks5h("socks5h://{addr}", "http://files.invalid/app.bin")]
            #[case::socks5("socks5://{addr}", "http://127.0.0.1:9/app.bin")]
            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_reaches_the_proxy(#[case] proxy: &str, #[case] url: &str) {
                let mut env = env().await;
                env.server.require_proxy_login(USER, PASSWORD);
                env.set_proxy(manual(&proxy.replace("{addr}", env.server_addr())))
                    .await;
                env.save_proxy_login(false).await;

                let got = env.fetch_app(url).await;

                let sent = Env::proxy_logins_of(&env.server, "/app.bin");
                assert_eq!(
                    (
                        got.unwrap() == body(4 * MIB),
                        sent.len() > 1,
                        sent.iter().all(|l| *l == login())
                    ),
                    (true, true, true)
                );
            }

            /// An https link goes through CONNECT, with the login; the client
            /// of a download that skips certificate checks has it too.
            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_opens_a_tunnel_for_https() {
                let mut env = env().await;
                let front = TlsFront::start(&env.server.base).await;
                env.server.require_proxy_login(USER, PASSWORD);
                env.set_proxy(manual(&env.server.base)).await;
                env.save_proxy_login(false).await;
                env.server.file("/app.bin", Resource::new(MIB));
                let options = DownloadOptions {
                    ignore_certificate_errors: Some(true),
                    ..Default::default()
                };

                let got = env.result_of(&format!("{}/app.bin", front.base), options).await;

                let tunnels = Env::proxy_logins_of(&env.server, "CONNECT");
                assert_eq!(
                    (
                        got.unwrap() == body(MIB),
                        !tunnels.is_empty(),
                        tunnels.iter().all(|l| *l == login())
                    ),
                    (true, true, true)
                );
            }

            /// A proxy that wants a login, or refuses the saved one, fails the
            /// download at once instead of being waited out as an outage: a
            /// 407 answer, a 407 to CONNECT, or a SOCKS5 handshake.
            #[rstest::rstest]
            #[case::http_none("http://{addr}", "http://files.invalid/app.bin", None)]
            #[case::http_wrong("http://{addr}", "http://files.invalid/app.bin", Some("wrong"))]
            #[case::tunnel_none("http://{addr}", "https://127.0.0.1:9/app.bin", None)]
            #[case::tunnel_wrong("http://{addr}", "https://127.0.0.1:9/app.bin", Some("wrong"))]
            #[case::socks5_none("socks5://{addr}", "http://127.0.0.1:9/app.bin", None)]
            #[case::socks5_wrong("socks5://{addr}", "http://127.0.0.1:9/app.bin", Some("wrong"))]
            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_asking_for_a_login_fails_at_once(
                #[case] proxy: &str,
                #[case] url: &str,
                #[case] saved: Option<&str>,
            ) {
                let mut env = env().await;
                env.server.require_proxy_login(USER, PASSWORD);
                env.set_proxy(manual(&proxy.replace("{addr}", env.server_addr())))
                    .await;
                if let Some(password) = saved {
                    env.manager
                        .save_proxy_credentials(USER, password, false)
                        .await
                        .unwrap();
                }
                let started = Instant::now();

                let e = env.fetch_app(url).await.unwrap_err();

                // The test offline limit is 6 s.
                assert_eq!(
                    (e.code, started.elapsed() < Duration::from_secs(3)),
                    (ErrorCode::ProxyLoginRequired, true)
                );
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_stays_with_its_proxy() {
                let mut env = env().await;
                let other = TestServer::start().await;
                other.file("/app.bin", Resource::new(MIB));
                env.set_proxy(manual(&env.server.base)).await;
                env.save_proxy_login(false).await;
                env.set_proxy(manual(&other.base)).await;

                let got = env
                    .result_of("http://files.invalid/app.bin", DownloadOptions::default())
                    .await;

                let mut sent = Env::proxy_logins_of(&other, "/app.bin");
                sent.dedup();
                assert_eq!((got.is_ok(), sent), (true, vec![None]));
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_returns_with_its_proxy() {
                let mut env = env().await;
                let other = TestServer::start().await;
                env.set_proxy(manual(&env.server.base)).await;
                env.save_proxy_login(false).await;
                env.set_proxy(manual(&other.base)).await;
                env.set_proxy(manual(&env.server.base)).await;

                env.fetch_app("http://files.invalid/app.bin").await.unwrap();

                let mut sent = Env::proxy_logins_of(&env.server, "/app.bin");
                sent.dedup();
                assert_eq!(sent, [login()]);
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn removed_proxy_login_is_not_sent() {
                let mut env = env().await;
                env.set_proxy(manual(&env.server.base)).await;
                env.save_proxy_login(true).await;
                env.manager.remove_proxy_credentials().await.unwrap();

                env.fetch_app("http://files.invalid/app.bin").await.unwrap();

                let mut sent = Env::proxy_logins_of(&env.server, "/app.bin");
                sent.dedup();
                assert_eq!(sent, [None]);
            }

            #[rstest::rstest]
            #[case::remembered(true, login())]
            #[case::session_only(false, None)]
            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_after_a_restart(#[case] remember: bool, #[case] expected: Option<String>) {
                let env = env().await;
                env.set_proxy(manual(&env.server.base)).await;
                env.save_proxy_login(remember).await;
                let mut env = env.reopen().await;

                env.fetch_app("http://files.invalid/app.bin").await.unwrap();

                let mut sent = Env::proxy_logins_of(&env.server, "/app.bin");
                sent.dedup();
                assert_eq!(sent, [expected]);
            }

            #[rstest::rstest]
            #[case::system(ProxySetting::System, false)]
            #[case::none(ProxySetting::None, false)]
            #[case::system_remove(ProxySetting::System, true)]
            #[case::none_remove(ProxySetting::None, true)]
            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_needs_a_manual_proxy(#[case] proxy: ProxySetting, #[case] remove: bool) {
                let env = env().await;
                env.set_proxy(proxy).await;

                let got = if remove {
                    env.manager.remove_proxy_credentials().await
                } else {
                    env.manager.save_proxy_credentials(USER, PASSWORD, false).await
                };

                assert_eq!(code(got), ErrorCode::InvalidSettings);
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_user_name_with_a_colon_is_refused() {
                let env = env().await;
                env.set_proxy(manual(&env.server.base)).await;

                let got = env
                    .manager
                    .save_proxy_credentials("me:you", PASSWORD, false)
                    .await;

                assert_eq!(code(got), ErrorCode::InvalidSettings);
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_after_shutdown_is_refused() {
                let env = env().await;
                env.set_proxy(manual(&env.server.base)).await;
                env.manager.shutdown().await;

                let saved = env.manager.save_proxy_credentials(USER, PASSWORD, false).await;
                let removed = env.manager.remove_proxy_credentials().await;

                assert_eq!(
                    (code(saved), code(removed)),
                    (ErrorCode::InvalidState, ErrorCode::InvalidState)
                );
            }

            /// The fake yt-dlp names the proxy it got in the title: from a
            /// config on stdin, as Gravix passes a proxy with a login, when
            /// fetching a page, a playlist's entry again, and downloading.
            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_and_page_login_reach_yt_dlp_together() {
                let env = env().await;
                env.set_proxy(manual("http://127.0.0.1:1080")).await;
                env.save_proxy_login(false).await;
                env.save_page_login(&env.server.base, false).await;

                let title = env
                    .manager
                    .fetch_metadata(&env.url("proxy"), false)
                    .await
                    .unwrap()
                    .title;

                assert_eq!(
                    (title, env.runs()[0].login.clone()),
                    (
                        Some(format!("proxy http://{USER}:{ENCODED}@127.0.0.1:1080/")),
                        Some((
                            crate::page_logins::USER.to_string(),
                            crate::page_logins::PASSWORD.to_string()
                        ))
                    )
                );
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_reaches_yt_dlp() {
                let mut env = env().await;
                // No proxy listens at 1080: the probe fails and leaves the page to yt-dlp.
                env.set_proxy(manual("http://127.0.0.1:1080")).await;
                env.save_proxy_login(false).await;

                let page = env
                    .manager
                    .fetch_metadata(&env.url("proxy"), false)
                    .await
                    .unwrap()
                    .title;
                let entry = env
                    .manager
                    .fetch_metadata(&env.url("playlist-proxy"), false)
                    .await
                    .unwrap()
                    .title;
                let d = env.start("proxy").await;
                let done = env.wait_for(&d.id, DownloadState::Completed).await.title;

                let title = Some(format!("proxy http://{USER}:{ENCODED}@127.0.0.1:1080/"));
                assert_eq!((page, entry, done), (title.clone(), title.clone(), title));
            }

            /// yt-dlp's "Reading options from STDIN" line, printed first, never
            /// stands in for its error.
            #[tokio::test(flavor = "multi_thread")]
            async fn failing_page_through_a_proxy_login_keeps_its_error() {
                let env = env().await;
                env.set_proxy(manual("http://127.0.0.1:1080")).await;
                env.save_proxy_login(false).await;

                let e = env
                    .manager
                    .fetch_metadata(&env.url("private"), false)
                    .await
                    .unwrap_err();

                assert_eq!(
                    (e.code, e.message.contains("STDIN")),
                    (ErrorCode::Unavailable, false)
                );
            }

            /// The proxy's login reaches neither the database nor events, for
            /// a file download or a page (whose title doesn't echo the proxy).
            #[tokio::test(flavor = "multi_thread")]
            async fn proxy_login_is_kept_nowhere() {
                let mut env = env().await;
                env.server.require_proxy_login(USER, PASSWORD);
                env.set_proxy(manual(&env.server.base)).await;
                env.save_proxy_login(true).await;
                env.server.file("/app.bin", Resource::new(MIB));
                let mut seen = Vec::new();

                for url in ["http://files.invalid/app.bin", env.url("ok").as_str()] {
                    let d = env.start_url(url).await;
                    loop {
                        let event = tokio::time::timeout(WAIT, env.events.recv())
                            .await
                            .unwrap()
                            .unwrap();
                        seen.push(serde_json::to_string(&event).unwrap());
                        if let CoreEvent::DownloadUpdated { download } = event
                            && download.id == d.id
                            && download.state == DownloadState::Completed
                        {
                            break;
                        }
                    }
                }
                env.manager.shutdown().await;

                let mut kept = seen.join("\n").into_bytes();
                for entry in std::fs::read_dir(&env.data).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_file() {
                        kept.extend(std::fs::read(path).unwrap());
                    }
                }
                let found: Vec<&str> = [PASSWORD, ENCODED, "p%40"]
                    .into_iter()
                    .filter(|needle| kept.windows(needle.len()).any(|w| w == needle.as_bytes()))
                    .collect();
                assert_eq!(found, Vec::<&str>::new());
            }
        }

        /// A refused proxy's password stays out of the error, which is shown
        /// and logged: each refusal, not only the one for credentials.
        #[rstest::rstest]
        #[case::not_a_url("http://me:secret@")]
        #[case::scheme("ftp://me:secret@127.0.0.1:21")]
        #[case::no_port("socks5://me:secret@127.0.0.1")]
        #[case::credentials("socks5h://me:secret@127.0.0.1:1080")]
        #[tokio::test(flavor = "multi_thread")]
        async fn refused_proxy_error_leaves_out_the_password(#[case] url: &str) {
            let env = env().await;
            let s = Settings {
                proxy: manual(url),
                ..env.manager.settings().await
            };

            let e = env.manager.update_settings(s).await.unwrap_err();

            assert_eq!(
                (e.code, e.message.contains("secret")),
                (ErrorCode::InvalidSettings, false)
            );
        }

        /// http and https have a default port.
        #[rstest::rstest]
        #[case("http://127.0.0.1:8080")]
        #[case("http://proxy.test")]
        #[case("https://proxy.test")]
        #[case("socks5://127.0.0.1:1080")]
        #[case("socks5h://proxy.test:1080")]
        #[case(" http://127.0.0.1:8080 ")]
        #[tokio::test(flavor = "multi_thread")]
        async fn usable_proxy_is_saved(#[case] url: &str) {
            let env = env().await;
            let s = Settings {
                proxy: manual(url),
                ..env.manager.settings().await
            };

            assert_eq!(env.manager.update_settings(s).await.unwrap().proxy, manual(url));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn refused_proxy_keeps_the_saved_settings() {
            let env = env().await;
            let before = env.manager.settings().await;
            let s = Settings {
                proxy: manual("ftp://127.0.0.1:21"),
                max_concurrent: 5,
                ..before.clone()
            };
            let _ = env.manager.update_settings(s).await;

            assert_eq!(env.manager.settings().await, before);
        }
    }

    /// A self-signed HTTPS front (`tests/support/tls.rs`) on the test server.
    mod certificates {
        use std::time::Instant;

        use gravix_core::ProxySetting;

        use super::super::tls::TlsFront;
        use super::*;

        impl Env {
            async fn front(&self) -> TlsFront {
                TlsFront::start(&self.server.base).await
            }

            async fn start_with(&self, url: &str, ignore: bool) -> Download {
                let options = DownloadOptions {
                    ignore_certificate_errors: Some(ignore),
                    ..DownloadOptions::default()
                };
                self.manager.start_download(url, options).await.unwrap()
            }

            /// Wait for `id` to complete or fail.
            pub(super) async fn finish(&mut self, id: &str) -> Download {
                let events = &mut self.events;
                tokio::time::timeout(WAIT, async {
                    loop {
                        if let Ok(CoreEvent::DownloadUpdated { download }) = events.recv().await
                            && download.id == id
                            && matches!(download.state, DownloadState::Completed | DownloadState::Failed)
                        {
                            return *download;
                        }
                    }
                })
                .await
                .expect("the download never finished")
            }

            /// Start `url` and return how it ended.
            async fn outcome_of(&mut self, url: &str, ignore: bool) -> Result<(), ErrorCode> {
                let d = self.start_with(url, ignore).await;
                outcome(&self.finish(&d.id).await)
            }
        }

        fn outcome(d: &Download) -> Result<(), ErrorCode> {
            match d.state {
                DownloadState::Completed => Ok(()),
                _ => Err(d.error.as_ref().map_or(ErrorCode::Unknown, |e| e.code)),
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn self_signed_file_fails_with_a_certificate_error() {
            let mut env = env().await;
            let front = env.front().await;
            env.server.file("/app.bin", Resource::new(MIB));

            let outcome = env.outcome_of(&front.url("/app.bin"), false).await;

            assert_eq!(
                (outcome, env.server.requests("/app.bin").len()),
                (Err(ErrorCode::Certificate), 0)
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn self_signed_file_downloads_when_certificate_errors_are_ignored() {
            let mut env = env().await;
            let front = env.front().await;
            env.server.file("/app.bin", Resource::new(MIB));
            let d = env.start_with(&front.url("/app.bin"), true).await;

            let done = env.finish(&d.id).await;

            assert_eq!(outcome(&done), Ok(()));
            assert!(std::fs::read(done.file_path.unwrap()).unwrap() == body(MIB));
        }

        /// The option's client is the download's own: the next download to
        /// the same site, without it, is still refused.
        #[tokio::test(flavor = "multi_thread")]
        async fn ignoring_certificate_errors_stays_with_its_download() {
            let mut env = env().await;
            let front = env.front().await;
            env.server.file("/app.bin", Resource::new(MIB));
            let url = front.url("/app.bin");

            let first = env.outcome_of(&url, true).await;
            let second = env.outcome_of(&url, false).await;

            assert_eq!((first, second), (Ok(()), Err(ErrorCode::Certificate)));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn ignored_certificate_errors_survive_a_pause_and_a_restart() {
            let mut env = env_with(|s| Settings { max_segments: 1, ..s }).await;
            let front = env.front().await;
            env.server.file("/big.bin", paced(2 * MIB));
            let d = env.start_with(&front.url("/big.bin"), true).await;
            env.wait_for_bytes(&d.id, 1).await;
            env.manager.pause(&d.id).await.unwrap();
            env.wait_for(&d.id, DownloadState::Paused).await;
            env.server.update("/big.bin", |r| r.delay = Duration::ZERO);
            let mut env = env.reopen().await;

            env.manager.resume(&d.id).await.unwrap();

            assert_eq!(outcome(&env.finish(&d.id).await), Ok(()));
        }

        /// Waiting out an outage can't fix a certificate: a resume refused by
        /// one fails at once (here the proxy's, an https one).
        #[tokio::test(flavor = "multi_thread")]
        async fn resume_refused_by_a_certificate_fails_at_once() {
            let mut env = env_with(|s| Settings { max_segments: 1, ..s }).await;
            let front = env.front().await;
            let url = env.server.file("/big.bin", paced(2 * MIB));
            let d = env.start_url(&url).await;
            env.wait_for_bytes(&d.id, 1).await;
            env.manager.pause(&d.id).await.unwrap();
            env.wait_for(&d.id, DownloadState::Paused).await;
            let s = Settings {
                proxy: ProxySetting::Manual {
                    url: front.base.clone(),
                },
                ..env.manager.settings().await
            };
            env.manager.update_settings(s).await.unwrap();
            let started = Instant::now();

            env.manager.resume(&d.id).await.unwrap();

            let outcome = outcome(&env.finish(&d.id).await);
            assert_eq!(
                (outcome, started.elapsed() < Duration::from_secs(3)),
                (Err(ErrorCode::Certificate), true)
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn ignoring_certificate_errors_covers_an_https_proxy() {
            let mut env = env().await;
            let front = env.front().await;
            let s = Settings {
                proxy: ProxySetting::Manual {
                    url: front.base.clone(),
                },
                ..env.manager.settings().await
            };
            env.manager.update_settings(s).await.unwrap();
            env.server.file("/app.bin", Resource::new(MIB));

            let outcome = env.outcome_of("http://files.invalid/app.bin", true).await;

            let via = env.server.requests("/app.bin").into_iter().map(|l| l.via).next();
            assert_eq!(
                (outcome, via),
                (Ok(()), Some(Some("http://files.invalid".to_owned())))
            );
        }

        /// Without yt-dlp a link is checked before it is queued (only a file
        /// can go without it): the option applies to that check too.
        #[rstest::rstest]
        #[case(true, Ok(()))]
        #[case(false, Err(ErrorCode::ToolMissing))]
        #[tokio::test(flavor = "multi_thread")]
        async fn self_signed_file_without_yt_dlp(
            #[case] ignore: bool,
            #[case] expected: Result<(), ErrorCode>,
        ) {
            let mut env = env_with(|s| Settings {
                yt_dlp_path: Some("/nonexistent/yt-dlp".into()),
                ..s
            })
            .await;
            let front = env.front().await;
            env.server.file("/app.bin", Resource::new(MIB));
            let options = DownloadOptions {
                ignore_certificate_errors: Some(ignore),
                ..DownloadOptions::default()
            };

            let got = match env.manager.start_download(&front.url("/app.bin"), options).await {
                Ok(d) => outcome(&env.finish(&d.id).await),
                Err(e) => Err(e.code),
            };

            assert_eq!(got, expected);
        }

        #[rstest::rstest]
        #[case(false, Err(ErrorCode::Certificate))]
        #[case(true, Ok(MediaKind::File))]
        #[tokio::test(flavor = "multi_thread")]
        async fn metadata_of_a_self_signed_file(
            #[case] ignore: bool,
            #[case] expected: Result<MediaKind, ErrorCode>,
        ) {
            let env = env().await;
            let front = env.front().await;
            env.server.file("/app.bin", Resource::new(1000));

            let got = env.manager.fetch_metadata(&front.url("/app.bin"), ignore).await;

            assert_eq!(got.map(|i| i.kind).map_err(|e| e.code), expected);
        }

        /// yt-dlp checks certificates unless told not to: fetching a page,
        /// fetching a playlist's entry again, and downloading.
        #[rstest::rstest]
        #[case(true, Ok(()))]
        #[case(false, Err(ErrorCode::Certificate))]
        #[tokio::test(flavor = "multi_thread")]
        async fn yt_dlp_follows_the_option(#[case] ignore: bool, #[case] expected: Result<(), ErrorCode>) {
            let mut env = env().await;
            let front = env.front().await;
            let fetch = async |path: &str| {
                env.manager
                    .fetch_metadata(&front.url(path), ignore)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.code)
            };
            let page = fetch("/ok").await;
            let entry = fetch("/playlist-tls").await;

            let download = env.outcome_of(&front.url("/ok"), ignore).await;

            assert_eq!([page, entry, download], [expected; 3]);
        }
    }

    /// `sortByCategory`: each download without an `outputDir` goes to its
    /// category's folder, chosen once its file name is known.
    mod sorting {
        use gravix_core::{Category, CategoryFolders};

        use super::*;

        async fn sorted() -> Env {
            env_with(|s| Settings {
                sort_by_category: true,
                ..s
            })
            .await
        }

        impl Env {
            async fn start_with_options(&self, url: &str, options: DownloadOptions) -> Download {
                self.manager.start_download(url, options).await.unwrap()
            }

            async fn set_category_folders(&self, folders: CategoryFolders) {
                let s = Settings {
                    category_folders: folders,
                    ..self.manager.settings().await
                };
                self.manager.update_settings(s).await.unwrap();
            }
        }

        /// A completed download's file, folder, category and whether its
        /// folder is still pending.
        fn placed(d: &Download) -> (Option<PathBuf>, PathBuf, Option<Category>, bool) {
            (
                d.file_path.as_ref().map(PathBuf::from),
                PathBuf::from(&d.output_dir),
                d.category,
                d.folder_pending,
            )
        }

        /// What [`placed`] gives for a file at `path` in `category`.
        fn at(path: PathBuf, category: Category) -> (Option<PathBuf>, PathBuf, Option<Category>, bool) {
            let dir = path.parent().unwrap().to_path_buf();
            (Some(path), dir, Some(category), false)
        }

        /// A file's category and folder are known as soon as the server
        /// answers, before it finishes.
        #[tokio::test(flavor = "multi_thread")]
        async fn downloading_file_already_has_its_category_and_folder() {
            let mut env = env_with(|s| Settings {
                sort_by_category: true,
                max_segments: 1,
                ..s
            })
            .await;
            let url = env.server.file("/files/big.zip", paced(4 * MIB));
            let d = env.start_url(&url).await;

            let running = env.wait_for(&d.id, DownloadState::Downloading).await;

            assert_eq!(
                (
                    running.category,
                    PathBuf::from(&running.output_dir),
                    running.folder_pending
                ),
                (Some(Category::Compressed), env.out.join("Compressed"), false)
            );
            env.manager.cancel(&d.id).await.unwrap();
        }

        #[rstest::rstest]
        #[case::compressed("/files/app.zip", "Compressed/app.zip", Category::Compressed)]
        #[case::programs("/files/Setup.DMG", "Programs/Setup.DMG", Category::Programs)]
        #[case::other_stays_in_the_base("/files/data.xyz", "data.xyz", Category::Other)]
        #[tokio::test(flavor = "multi_thread")]
        async fn file_goes_to_its_category_folder(
            #[case] path: &str,
            #[case] file: &str,
            #[case] category: Category,
        ) {
            let mut env = sorted().await;
            let url = env.server.file(path, Resource::new(MIB));
            let d = env.start_url(&url).await;

            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(placed(&done), at(env.out.join(file), category));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn video_goes_to_videos() {
            let mut env = sorted().await;
            let d = env.start("ok").await;

            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(
                placed(&done),
                at(env.out.join("Videos/Fake Video [ok].mp4"), Category::Videos)
            );
        }

        /// Best audio may come as .webm (the fake writes .mp4): the format decides.
        #[tokio::test(flavor = "multi_thread")]
        async fn audio_only_download_goes_to_music() {
            let mut env = sorted().await;
            let options = DownloadOptions {
                format: Some(FormatChoice::AudioOnly {
                    format: AudioFormat::Best,
                }),
                ..DownloadOptions::default()
            };
            let d = env.start_with_options(&env.url("ok"), options).await;

            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(
                placed(&done),
                at(env.out.join("Music/Fake Video [ok].mp4"), Category::Music)
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn chosen_output_folder_wins() {
            let mut env = sorted().await;
            let url = env.server.file("/files/app.zip", Resource::new(MIB));
            let chosen = env.out.join("chosen");
            let options = DownloadOptions {
                output_dir: Some(chosen.to_string_lossy().into_owned()),
                ..DownloadOptions::default()
            };
            let d = env.start_with_options(&url, options).await;

            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(placed(&done), at(chosen.join("app.zip"), Category::Compressed));
        }

        /// The category is still set, for the sidebar.
        #[tokio::test(flavor = "multi_thread")]
        async fn unsorted_file_stays_in_the_download_folder() {
            let mut env = env().await;
            let url = env.server.file("/files/app.zip", Resource::new(MIB));
            let d = env.start_url(&url).await;

            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(placed(&done), at(env.out.join("app.zip"), Category::Compressed));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn own_category_folder_is_used() {
            let mut env = sorted().await;
            let own = env.out.join("archives");
            env.set_category_folders(CategoryFolders {
                compressed: Some(own.to_string_lossy().into_owned()),
                ..CategoryFolders::default()
            })
            .await;
            let url = env.server.file("/files/app.zip", Resource::new(MIB));
            let d = env.start_url(&url).await;

            let done = env.wait_for(&d.id, DownloadState::Completed).await;

            assert_eq!(placed(&done), at(own.join("app.zip"), Category::Compressed));
        }

        /// Once chosen, a folder stays: a settings change and a restart don't
        /// move a download in progress.
        #[tokio::test(flavor = "multi_thread")]
        async fn chosen_folder_survives_a_settings_change_and_a_restart() {
            let mut env = env_with(|s| Settings {
                sort_by_category: true,
                max_segments: 1,
                ..s
            })
            .await;
            env.server.file("/files/big.zip", paced(2 * MIB));
            let d = env.start_url(&env.server.url("/files/big.zip")).await;
            env.wait_for_bytes(&d.id, 1).await;
            env.manager.pause(&d.id).await.unwrap();
            env.wait_for(&d.id, DownloadState::Paused).await;
            let elsewhere = env.out.join("elsewhere");
            env.set_category_folders(CategoryFolders {
                compressed: Some(elsewhere.to_string_lossy().into_owned()),
                ..CategoryFolders::default()
            })
            .await;
            env.server.update("/files/big.zip", |r| r.delay = Duration::ZERO);
            let mut env = env.reopen().await;

            env.manager.resume(&d.id).await.unwrap();

            let done = env.wait_for(&d.id, DownloadState::Completed).await;
            let compressed = env.out.join("Compressed");
            assert_eq!(
                (
                    done.file_path.map(PathBuf::from),
                    part_files(&compressed),
                    elsewhere.exists()
                ),
                (Some(compressed.join("big.zip")), vec![], false)
            );
        }

        /// A download saved before categories has no `folderPending`: it keeps
        /// its stored folder even with sorting on.
        #[tokio::test(flavor = "multi_thread")]
        async fn download_saved_before_categories_keeps_its_folder() {
            let mut env = sorted().await;
            let d = env.start("resumable").await;
            env.wait_for_pids(&d.id).await;
            env.manager.pause(&d.id).await.unwrap();
            env.wait_for(&d.id, DownloadState::Paused).await;
            rusqlite::Connection::open(env.data.join("gravix.db"))
                .unwrap()
                .execute(
                    "UPDATE downloads SET data = json_remove(data, '$.folderPending', '$.category')",
                    [],
                )
                .unwrap();
            let mut env = env.reopen().await;

            env.manager.resume(&d.id).await.unwrap();

            let done = env.wait_for(&d.id, DownloadState::Completed).await;
            assert_eq!(
                done.file_path.map(PathBuf::from),
                Some(env.out.join("Fake Video [resumable].mp4"))
            );
        }

        #[rstest::rstest]
        #[case("documents")]
        #[case("compressed")]
        #[case("music")]
        #[case("programs")]
        #[case("videos")]
        #[case("other")]
        #[tokio::test(flavor = "multi_thread")]
        async fn relative_category_folder_is_refused(#[case] category: &str) {
            let env = env().await;
            let folders: CategoryFolders =
                serde_json::from_value(serde_json::json!({ category: "relative/dir" })).unwrap();
            let s = Settings {
                category_folders: folders,
                ..env.manager.settings().await
            };

            assert_eq!(
                code(env.manager.update_settings(s).await),
                ErrorCode::InvalidSettings
            );
        }
    }

    mod logins {
        use std::any::Any;
        use std::collections::HashMap;

        use keyring_core::api::CredentialStoreApi;
        use keyring_core::{CredentialStore, Entry};
        use server::Auth;

        /// The Keychain services, pinned: renaming one loses every saved login.
        const SITE_SERVICE: &str = "Gravix site login";
        const PROXY_SERVICE: &str = "Gravix proxy login";
        const PAGE_SERVICE: &str = "Gravix page login";

        use super::*;

        /// `Authorization` for me:pw.
        const ME_PW: &str = "Basic bWU6cHc=";

        fn locked(len: usize) -> Resource {
            let mut r = Resource::new(len);
            r.auth = Some(Auth::basic(ME_PW));
            r
        }

        impl Env {
            async fn save_login(&self, user: &str, password: &str, remember: bool) {
                self.manager
                    .save_credentials(&self.server.base, user, password, remember)
                    .await
                    .unwrap();
            }

            /// Start `url` and return how it ended: `Ok` with the file's
            /// bytes, or the download's error.
            pub(super) async fn result_of(
                &mut self,
                url: &str,
                options: DownloadOptions,
            ) -> Result<Vec<u8>, CoreError> {
                let d = self.manager.start_download(url, options).await.unwrap();
                let done = self.finish(&d.id).await;
                match done.state {
                    DownloadState::Completed => Ok(std::fs::read(done.file_path.unwrap()).unwrap()),
                    _ => Err(done.error.unwrap()),
                }
            }

            /// The `Authorization` headers the server got for `path`, in order.
            fn authorizations(&self, path: &str) -> Vec<Option<String>> {
                self.server
                    .requests(path)
                    .into_iter()
                    .map(|r| r.authorization)
                    .collect()
            }
        }

        /// Records the service of each entry asked of a store: every read or
        /// write of a login builds one.
        struct Counting {
            inner: Arc<CredentialStore>,
            services: std::sync::Mutex<Vec<String>>,
        }

        impl Counting {
            /// How many entries of `service` were asked for.
            fn builds(&self, service: &str) -> usize {
                self.services
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|s| *s == service)
                    .count()
            }
        }

        impl CredentialStoreApi for Counting {
            fn vendor(&self) -> String {
                self.inner.vendor()
            }

            fn id(&self) -> String {
                self.inner.id()
            }

            fn build(
                &self,
                service: &str,
                user: &str,
                modifiers: Option<&HashMap<&str, &str>>,
            ) -> keyring_core::Result<Entry> {
                self.services.lock().unwrap().push(service.to_string());
                self.inner.build(service, user, modifiers)
            }

            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        /// An environment whose Manager counts its store calls.
        async fn counted() -> (Env, Arc<Counting>) {
            let env = env().await;
            let counting = Arc::new(Counting {
                inner: keyring_core::mock::Store::new().unwrap(),
                services: std::sync::Mutex::default(),
            });
            let store: Arc<CredentialStore> = counting.clone();
            let env = Env { logins: store, ..env }.reopen().await;
            (env, counting)
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn file_behind_a_login_asks_for_one() {
            let mut env = env().await;
            let url = env.server.file("/app.bin", locked(MIB));

            let e = env.result_of(&url, DownloadOptions::default()).await.unwrap_err();

            assert_eq!(
                (e.code, e.origin),
                (ErrorCode::CredentialsRequired, Some(env.server.base.clone()))
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn saving_the_login_then_retrying_completes() {
            let mut env = env().await;
            let url = env.server.file("/app.bin", locked(4 * MIB));
            let d = env.start_url(&url).await;
            env.wait_for(&d.id, DownloadState::Failed).await;
            env.save_login("me", "pw", false).await;

            env.manager.retry(&d.id).await.unwrap();
            let done = env.finish(&d.id).await;

            assert!(std::fs::read(done.file_path.unwrap()).unwrap() == body(4 * MIB));
        }

        /// Only each run's first request goes without the login; every
        /// segment, after a pause too, carries it.
        #[tokio::test(flavor = "multi_thread")]
        async fn every_segment_carries_the_login_across_a_pause() {
            let mut env = env().await;
            let mut r = paced(8 * MIB);
            r.auth = Some(Auth::basic(ME_PW));
            let url = env.server.file("/app.bin", r);
            env.save_login("me", "pw", true).await;
            let d = env.start_url(&url).await;
            env.wait_for_bytes(&d.id, 256 * 1024).await;
            env.manager.pause(&d.id).await.unwrap();
            env.server.update("/app.bin", |r| r.delay = Duration::ZERO);

            env.manager.resume(&d.id).await.unwrap();
            let done = env.finish(&d.id).await;

            let signed = env.authorizations("/app.bin");
            assert!(std::fs::read(done.file_path.unwrap()).unwrap() == body(8 * MIB));
            assert_eq!(
                (
                    signed.iter().filter(|a| a.is_none()).count(),
                    signed.iter().filter(|a| a.as_deref() == Some(ME_PW)).count() > 2,
                    signed.iter().flatten().all(|a| a == ME_PW)
                ),
                (2, true, true),
                "{signed:?}"
            );
        }

        /// A segment refused part-way (the server forgot the session) follows
        /// the link again, logs in again, and goes on with the login.
        #[tokio::test(flavor = "multi_thread")]
        async fn refused_segment_logs_in_again() {
            let mut env = env().await;
            let mut r = locked(4 * MIB);
            r.fail_resumes = [401].into();
            let url = env.server.file("/app.bin", r);
            env.save_login("me", "pw", false).await;

            let got = env.result_of(&url, DownloadOptions::default()).await;

            assert!(got.unwrap() == body(4 * MIB));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn refused_login_is_sent_once() {
            let mut env = env().await;
            let url = env.server.file("/app.bin", locked(MIB));
            env.save_login("me", "wrong", false).await;

            let e = env.result_of(&url, DownloadOptions::default()).await.unwrap_err();

            assert_eq!(
                (
                    e.code,
                    e.message.contains("refused"),
                    env.authorizations("/app.bin")
                ),
                (
                    ErrorCode::CredentialsRequired,
                    true,
                    vec![None, Some("Basic bWU6d3Jvbmc=".into())]
                )
            );
        }

        /// A login goes to its own site only: a redirect to another site
        /// asks for that site's.
        #[tokio::test(flavor = "multi_thread")]
        async fn login_stays_with_its_site_across_a_redirect() {
            let mut env = env().await;
            let other = TestServer::start().await;
            other.file("/app.bin", locked(MIB));
            env.server
                .route("/go", Route::Redirect(vec![other.url("/app.bin")]));
            env.save_login("me", "pw", false).await;

            let e = env
                .result_of(&env.server.url("/go"), DownloadOptions::default())
                .await
                .unwrap_err();

            let sent: Vec<_> = other
                .requests("/app.bin")
                .into_iter()
                .map(|r| r.authorization)
                .collect();
            assert_eq!(
                (e.code, e.origin, sent),
                (
                    ErrorCode::CredentialsRequired,
                    Some(other.base.clone()),
                    vec![None]
                )
            );
        }

        /// The login is looked up for the site that asked, after redirects.
        #[tokio::test(flavor = "multi_thread")]
        async fn redirected_site_gets_its_own_login() {
            let mut env = env().await;
            let other = TestServer::start().await;
            other.file("/app.bin", locked(MIB));
            env.server
                .route("/go", Route::Redirect(vec![other.url("/app.bin")]));
            env.manager
                .save_credentials(&other.url("/anything"), "me", "pw", false)
                .await
                .unwrap();

            let got = env
                .result_of(&env.server.url("/go"), DownloadOptions::default())
                .await;

            assert!(got.unwrap() == body(MIB));
        }

        /// A site that takes the login, then redirects to another (a signed
        /// CDN link, say), never has its login sent there.
        #[tokio::test(flavor = "multi_thread")]
        async fn login_stays_behind_when_the_site_redirects_after_it() {
            let mut env = env().await;
            let other = TestServer::start().await;
            other.file("/app.bin", Resource::new(4 * MIB));
            env.server.route(
                "/go",
                Route::LockedRedirect(Auth::basic(ME_PW), other.url("/app.bin")),
            );
            env.save_login("me", "pw", false).await;

            let got = env
                .result_of(&env.server.url("/go"), DownloadOptions::default())
                .await;

            let sent = other.requests("/app.bin");
            assert_eq!(
                (
                    got.unwrap() == body(4 * MIB),
                    sent.len() > 1,
                    sent.iter().filter(|r| r.authorization.is_some()).count()
                ),
                (true, true, 0)
            );
        }

        /// The first site's login can't be sent on, and a chain of logins is
        /// not supported.
        #[tokio::test(flavor = "multi_thread")]
        async fn site_asking_for_a_login_after_another_is_unsupported() {
            let mut env = env().await;
            let other = TestServer::start().await;
            other.file("/app.bin", locked(MIB));
            env.server.route(
                "/go",
                Route::LockedRedirect(Auth::basic(ME_PW), other.url("/app.bin")),
            );
            env.save_login("me", "pw", false).await;

            let e = env
                .result_of(&env.server.url("/go"), DownloadOptions::default())
                .await
                .unwrap_err();

            let sent: Vec<_> = other
                .requests("/app.bin")
                .into_iter()
                .map(|r| r.authorization)
                .collect();
            assert_eq!(
                (e.code, e.origin, sent),
                (ErrorCode::UnsupportedUrl, None, vec![None])
            );
        }

        /// A page reached through a login still needs it, though the login
        /// stays behind at the redirect: not for yt-dlp.
        #[tokio::test(flavor = "multi_thread")]
        async fn page_reached_through_a_login_and_a_redirect_is_not_for_yt_dlp() {
            let mut env = env().await;
            let other = TestServer::start().await;
            env.server.route(
                "/go",
                Route::LockedRedirect(Auth::basic(ME_PW), other.url("/watch")),
            );
            env.save_login("me", "pw", false).await;

            let e = env
                .result_of(&env.server.url("/go"), DownloadOptions::default())
                .await
                .unwrap_err();

            assert_eq!(e.code, ErrorCode::UnsupportedUrl);
        }

        #[rstest::rstest]
        #[case::remembered(true, true)]
        #[case::session_only(false, false)]
        #[tokio::test(flavor = "multi_thread")]
        async fn login_after_a_restart(#[case] remember: bool, #[case] kept: bool) {
            let env = env().await;
            let url = env.server.file("/app.bin", locked(MIB));
            env.save_login("me", "pw", remember).await;
            let mut env = env.reopen().await;

            let got = env.result_of(&url, DownloadOptions::default()).await;

            assert_eq!(got.map(|_| ()).map_err(|e| e.code).is_ok(), kept);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn removed_login_is_asked_for_again() {
            let mut env = env().await;
            let url = env.server.file("/app.bin", locked(MIB));
            env.save_login("me", "pw", true).await;
            env.save_login("me", "pw", false).await;

            env.manager.remove_credentials(&env.server.base).await.unwrap();

            let e = env.result_of(&url, DownloadOptions::default()).await.unwrap_err();
            assert_eq!(e.code, ErrorCode::CredentialsRequired);
        }

        /// Only a Basic challenge is answered with a login; others keep
        /// going to yt-dlp, which doesn't know the (fake) site.
        #[rstest::rstest]
        #[case::lowercase(&[r#"basic realm="files""#], Ok(()))]
        #[case::after_digest(&[r#"Digest realm="a", nonce="b", Basic realm="c""#], Ok(()))]
        #[case::second_header(&[r#"Digest realm="a""#, r#"Basic realm="c""#], Ok(()))]
        #[case::digest_only(&[r#"Digest realm="a", nonce="b""#], Err(ErrorCode::UnsupportedUrl))]
        #[case::no_challenge(&[], Err(ErrorCode::UnsupportedUrl))]
        #[tokio::test(flavor = "multi_thread")]
        async fn challenge_decides_whether_the_login_is_sent(
            #[case] challenges: &[&str],
            #[case] expected: Result<(), ErrorCode>,
        ) {
            let mut env = env().await;
            let mut r = locked(MIB);
            r.auth = Some(Auth {
                expected: ME_PW.into(),
                challenges: challenges.iter().map(|c| (*c).to_owned()).collect(),
            });
            let url = env.server.file("/app.bin", r);
            env.save_login("me", "pw", false).await;

            let got = env.result_of(&url, DownloadOptions::default()).await;

            assert_eq!(got.map(|_| ()).map_err(|e| e.code), expected);
        }

        /// A link's user name and password (percent-encoded here) log in,
        /// and neither they nor their Basic form are kept anywhere.
        #[tokio::test(flavor = "multi_thread")]
        async fn pasted_login_logs_in_and_is_kept_nowhere() {
            let mut env = env().await;
            let expected = "Basic bWVAaG9tZS5uZXQ6czNjcjN0OnB3";
            let mut r = Resource::new(MIB);
            r.auth = Some(Auth::basic(expected));
            env.server.file("/app.bin", r);
            let url = env
                .server
                .url("/app.bin")
                .replacen("://", "://me%40home.net:s3cr3t%3Apw@", 1);
            let mut seen = Vec::new();

            let info = env.manager.fetch_metadata(&url, false).await.unwrap();
            let d = env.start_url(&url).await;
            let done = loop {
                let event = tokio::time::timeout(WAIT, env.events.recv())
                    .await
                    .unwrap()
                    .unwrap();
                seen.push(serde_json::to_string(&event).unwrap());
                if let CoreEvent::DownloadUpdated { download } = event
                    && download.id == d.id
                    && download.state == DownloadState::Completed
                {
                    break *download;
                }
            };
            env.manager.shutdown().await;

            let mut kept = seen.join("\n").into_bytes();
            kept.extend(serde_json::to_vec(&(&info, &d, &done)).unwrap());
            for entry in std::fs::read_dir(&env.data).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    kept.extend(std::fs::read(path).unwrap());
                }
            }
            let found: Vec<&str> = ["s3cr3t", "czNjcjN0", "bWVAaG9tZS5uZXQ6czNjcjN0OnB3", "home.net"]
                .into_iter()
                .filter(|needle| kept.windows(needle.len()).any(|w| w == needle.as_bytes()))
                .collect();
            assert_eq!(
                (
                    info.kind,
                    d.url,
                    found,
                    env.authorizations("/app.bin").contains(&Some(expected.into()))
                ),
                (
                    MediaKind::File,
                    env.server.url("/app.bin"),
                    Vec::<&str>::new(),
                    true
                )
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn pasted_login_lasts_for_the_session_only() {
            let env = env().await;
            let url = env.server.file("/app.bin", locked(MIB));
            let pasted = url.replacen("://", "://me:pw@", 1);
            env.manager.fetch_metadata(&pasted, false).await.unwrap();
            let env = env.reopen().await;

            let e = env.manager.fetch_metadata(&url, false).await.unwrap_err();

            assert_eq!(e.code, ErrorCode::CredentialsRequired);
        }

        /// A file whose session login is gone after a restart asks for it at
        /// once on resume, without the outage retries, and keeps its part.
        #[tokio::test(flavor = "multi_thread")]
        async fn resume_after_a_restart_asks_for_the_session_login_at_once() {
            let mut env = env().await;
            let mut r = paced(8 * MIB);
            r.auth = Some(Auth::basic(ME_PW));
            let url = env.server.file("/app.bin", r);
            env.save_login("me", "pw", false).await;
            let d = env.start_url(&url).await;
            env.wait_for_bytes(&d.id, 256 * 1024).await;
            env.manager.pause(&d.id).await.unwrap();
            let mut env = env.reopen().await;
            env.server.clear_log();

            env.manager.resume(&d.id).await.unwrap();
            let done = env.finish(&d.id).await;

            assert_eq!(
                (
                    done.error.map(|e| e.code),
                    env.authorizations("/app.bin"),
                    part_files(&env.out).len()
                ),
                (Some(ErrorCode::CredentialsRequired), vec![None], 1)
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn metadata_of_a_file_behind_a_login_asks_for_one() {
            let env = env().await;
            let url = env.server.file("/app.bin", locked(MIB));

            let e = env.manager.fetch_metadata(&url, false).await.unwrap_err();

            assert_eq!(
                (e.code, e.origin),
                (ErrorCode::CredentialsRequired, Some(env.server.base.clone()))
            );
        }

        /// yt-dlp never gets a login, so a media file behind one is a plain
        /// file, even though yt-dlp is installed.
        #[tokio::test(flavor = "multi_thread")]
        async fn metadata_of_media_behind_a_login_describes_a_file() {
            let env = env().await;
            let mut r = locked(MIB);
            r.content_type = "video/mp4".into();
            let url = env.server.file("/clip.mp4", r);
            env.save_login("me", "pw", false).await;

            let info = env.manager.fetch_metadata(&url, false).await.unwrap();

            assert_eq!(info.kind, MediaKind::File);
        }

        /// A page or a stream behind a login would need yt-dlp, which never
        /// gets the login.
        #[rstest::rstest]
        #[case::page("text/html", FormatChoice::Best)]
        #[case::audio_only("video/mp4", FormatChoice::AudioOnly { format: AudioFormat::Mp3 })]
        #[tokio::test(flavor = "multi_thread")]
        async fn page_behind_a_login_is_not_for_yt_dlp(
            #[case] content_type: &str,
            #[case] format: FormatChoice,
        ) {
            let mut env = env().await;
            let mut r = locked(MIB);
            r.content_type = content_type.into();
            let url = env.server.file("/watch", r);
            env.save_login("me", "pw", false).await;
            let options = DownloadOptions {
                format: Some(format),
                ..DownloadOptions::default()
            };

            let e = env.result_of(&url, options).await.unwrap_err();

            assert_eq!(
                (e.code, e.message.contains("login")),
                (ErrorCode::UnsupportedUrl, true)
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn metadata_of_a_page_behind_a_login_is_not_for_yt_dlp() {
            let env = env().await;
            let mut r = locked(MIB);
            r.content_type = "text/html".into();
            let url = env.server.file("/watch", r);
            env.save_login("me", "pw", false).await;

            let e = env.manager.fetch_metadata(&url, false).await.unwrap_err();

            assert_eq!(
                (e.code, e.message.contains("login")),
                (ErrorCode::UnsupportedUrl, true)
            );
        }

        /// A login that gets in to a link that then fails says how it failed.
        #[tokio::test(flavor = "multi_thread")]
        async fn failing_link_behind_a_login_keeps_its_status() {
            let env = env().await;
            let mut r = locked(MIB);
            // Checked after the login: logged in, the link answers 404.
            r.require_query = Some("signed".into());
            r.expired_status = 404;
            let url = env.server.file("/app.bin", r);
            env.save_login("me", "pw", false).await;

            let e = env.manager.fetch_metadata(&url, false).await.unwrap_err();

            assert_eq!(e.code, ErrorCode::Unavailable);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn file_behind_a_login_without_yt_dlp_asks_for_one() {
            let env = env_with(|s| Settings {
                yt_dlp_path: Some("/nonexistent/yt-dlp".into()),
                ..s
            })
            .await;
            let url = env.server.file("/app.bin", locked(MIB));

            let e = env
                .manager
                .start_download(&url, DownloadOptions::default())
                .await
                .unwrap_err();

            assert_eq!(
                (e.code, e.origin),
                (ErrorCode::CredentialsRequired, Some(env.server.base.clone()))
            );
        }

        /// Downloads that no site asks a login for never read the site or
        /// proxy logins. (yt-dlp runs look up their page's account, which
        /// can't wait for a challenge: yt-dlp asks for none.)
        #[rstest::rstest]
        #[case::site_logins(SITE_SERVICE)]
        #[case::proxy_logins(PROXY_SERVICE)]
        #[tokio::test(flavor = "multi_thread")]
        async fn ordinary_downloads_never_read_the_logins(#[case] service: &str) {
            let (mut env, counting) = counted().await;
            let file = env.server.file("/app.bin", Resource::new(MIB));
            let page = env.url("ok");

            env.result_of(&file, DownloadOptions::default()).await.unwrap();
            env.result_of(&page, DownloadOptions::default()).await.unwrap();
            env.manager.fetch_metadata(&file, false).await.unwrap();

            assert_eq!(counting.builds(service), 0);
        }

        /// File downloads never read the pages' accounts either.
        #[tokio::test(flavor = "multi_thread")]
        async fn file_downloads_never_read_the_page_accounts() {
            let (mut env, counting) = counted().await;
            let file = env.server.file("/app.bin", Resource::new(MIB));

            env.result_of(&file, DownloadOptions::default()).await.unwrap();
            env.manager.fetch_metadata(&file, false).await.unwrap();

            assert_eq!(counting.builds(PAGE_SERVICE), 0);
        }

        /// The counter above sees a lookup: a site that asks is looked up.
        #[tokio::test(flavor = "multi_thread")]
        async fn site_asking_for_a_login_reads_the_logins() {
            let (mut env, counting) = counted().await;
            let url = env.server.file("/app.bin", locked(MIB));

            let _ = env.result_of(&url, DownloadOptions::default()).await;

            assert_eq!(counting.builds(SITE_SERVICE), 1);
        }

        #[rstest::rstest]
        #[case::not_a_link("files.test", ErrorCode::InvalidUrl)]
        #[case::ftp("ftp://files.test", ErrorCode::InvalidUrl)]
        #[tokio::test(flavor = "multi_thread")]
        async fn login_for_something_that_is_no_site_is_refused(
            #[case] origin: &str,
            #[case] expected: ErrorCode,
        ) {
            let env = env().await;

            let saved = env.manager.save_credentials(origin, "me", "pw", false).await;
            let removed = env.manager.remove_credentials(origin).await;

            assert_eq!((code(saved), code(removed)), (expected, expected));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn logins_after_shutdown_are_refused() {
            let env = env().await;
            env.manager.shutdown().await;

            let saved = env
                .manager
                .save_credentials(&env.server.base, "me", "pw", false)
                .await;
            let removed = env.manager.remove_credentials(&env.server.base).await;

            assert_eq!(
                (code(saved), code(removed)),
                (ErrorCode::InvalidState, ErrorCode::InvalidState)
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn user_name_with_a_colon_is_refused() {
            let env = env().await;

            let saved = env
                .manager
                .save_credentials(&env.server.base, "me:you", "pw", false)
                .await;

            assert_eq!(code(saved), ErrorCode::InvalidSettings);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn pasted_user_name_with_a_colon_is_refused() {
            let env = env().await;
            let url = env.server.url("/app.bin").replacen("://", "://me%3Ayou:pw@", 1);

            let started = env.manager.start_download(&url, DownloadOptions::default()).await;

            assert_eq!(code(started), ErrorCode::InvalidSettings);
        }
    }
}

/// `install_yt_dlp` and `check_yt_dlp_update` against a release served by the
/// test server: the fake yt-dlp, zipped as the macOS one-folder build.
#[cfg(target_os = "macos")]
mod yt_dlp_install {
    use super::*;
    use server::{Resource, Route};

    /// What the fake answers to `--version`.
    const FAKE_VERSION: &str = "2099.01.01";

    /// What the fake Deno answers to `--version`, and its release's tag.
    const DENO_VERSION: &str = "2099.1.1";
    const DENO_TAG: &str = "v2099.1.1";
    /// Deno's build for this Mac.
    const DENO_ZIP: &str = if cfg!(target_arch = "aarch64") {
        "deno-aarch64-apple-darwin.zip"
    } else {
        "deno-x86_64-apple-darwin.zip"
    };

    /// The release zip: `yt-dlp_macos` (the fake) and `_internal`, zipped
    /// with the system's zip.
    fn release(dir: &Path, program: bool) -> Vec<u8> {
        let src = dir.join(format!("release-{program}"));
        std::fs::create_dir_all(src.join("_internal")).unwrap();
        std::fs::write(src.join("_internal/base_library.zip"), b"lib").unwrap();
        if program {
            install(&src, "yt-dlp_macos", Some(FAKE));
        }
        zipped(&src)
    }

    /// Deno's release zip: just `deno`, which answers `--version`.
    fn deno_release(dir: &Path) -> Vec<u8> {
        let src = dir.join("deno-release");
        std::fs::create_dir_all(&src).unwrap();
        let deno = src.join("deno");
        std::fs::write(
            &deno,
            format!("#!/bin/sh\necho 'deno {DENO_VERSION} (stable, release, aarch64-apple-darwin)'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&deno, std::fs::Permissions::from_mode(0o755)).unwrap();
        zipped(&src)
    }

    /// `src`'s files, zipped with the system's zip.
    fn zipped(src: &Path) -> Vec<u8> {
        let zip = src.with_extension("zip");
        let status = std::process::Command::new("/usr/bin/zip")
            .args(["-q", "-r"])
            .arg(&zip)
            .arg(".")
            .current_dir(src)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::read(zip).unwrap()
    }

    fn sha256(bytes: &[u8]) -> String {
        aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn served(body: Vec<u8>) -> Resource {
        Resource {
            body: Arc::new(body),
            ..Resource::new(0)
        }
    }

    impl Env {
        fn bin(&self) -> PathBuf {
            self.data.join("bin")
        }

        /// Make `version` the latest release, its zip `zip` listed in its
        /// sums as `sums`, and fetch releases from the test server.
        fn release(&self, version: &str, zip: Vec<u8>, sums: &str) {
            self.server.route(
                "/releases/latest",
                Route::Redirect(vec![format!("/releases/tag/{version}")]),
            );
            let download = format!("/releases/download/{version}");
            self.server.file(
                &format!("{download}/SHA2-256SUMS"),
                served(sums.as_bytes().to_vec()),
            );
            self.server
                .file(&format!("{download}/yt-dlp_macos.zip"), served(zip));
            self.manager.use_yt_dlp_releases(&self.server.url("/releases"));
            self.manager.use_deno_releases(&self.server.url("/deno"));
        }

        /// Make `tag` Deno's latest release, its zip `zip`, its sums file
        /// beside it `sums`.
        fn deno(&self, tag: &str, zip: Vec<u8>, sums: &str) {
            self.server
                .route("/deno/latest", Route::Redirect(vec![format!("/deno/tag/{tag}")]));
            let download = format!("/deno/download/{tag}");
            self.server.file(
                &format!("{download}/{DENO_ZIP}.sha256sum"),
                served(sums.as_bytes().to_vec()),
            );
            self.server.file(&format!("{download}/{DENO_ZIP}"), served(zip));
            self.manager.use_deno_releases(&self.server.url("/deno"));
        }

        fn good_deno(&self) {
            let zip = deno_release(&self.data);
            let sums = format!("{}  {DENO_ZIP}\n", sha256(&zip));
            self.deno(DENO_TAG, zip, &sums);
        }

        /// A good release `version`.
        fn good_release(&self, version: &str) {
            let zip = release(&self.data, true);
            let sums = format!("{}  yt-dlp_macos.zip\n", sha256(&zip));
            self.release(version, zip, &sums);
        }

        /// What `bin` holds, sorted.
        fn bin_names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.bin())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        /// Where `bin/yt-dlp` links to.
        fn link(&self) -> PathBuf {
            std::fs::read_link(self.bin().join("yt-dlp")).unwrap()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn latest_release_is_installed_and_used() {
        let env = env().await;
        env.good_release("2099.01.01");

        let status = env.manager.install_yt_dlp().await.unwrap();

        let tool = status.yt_dlp.unwrap();
        assert_eq!(
            (
                PathBuf::from(tool.path),
                tool.version.as_deref(),
                env.link(),
                env.bin_names()
            ),
            (
                env.bin().join("yt-dlp"),
                Some(FAKE_VERSION),
                PathBuf::from("yt-dlp-2099.01.01/yt-dlp_macos"),
                vec!["ffmpeg".into(), "yt-dlp".into(), "yt-dlp-2099.01.01".into()]
            )
        );
    }

    /// The previous release's folder stays for downloads still running it;
    /// the one before is deleted.
    #[tokio::test(flavor = "multi_thread")]
    async fn newer_release_replaces_the_installed_one() {
        let env = env().await;
        for version in ["2099.01.01", "2099.02.01", "2099.03.01"] {
            env.good_release(version);
            env.manager.install_yt_dlp().await.unwrap();
        }

        assert_eq!(
            (env.link(), env.bin_names()),
            (
                PathBuf::from("yt-dlp-2099.03.01/yt-dlp_macos"),
                vec![
                    "ffmpeg".into(),
                    "yt-dlp".into(),
                    "yt-dlp-2099.02.01".into(),
                    "yt-dlp-2099.03.01".into()
                ]
            )
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn installed_release_is_not_downloaded_again() {
        let env = env().await;
        env.good_release("2099.01.01");
        env.manager.install_yt_dlp().await.unwrap();

        env.manager.install_yt_dlp().await.unwrap();

        assert_eq!(
            env.server
                .requests("/releases/download/2099.01.01/yt-dlp_macos.zip")
                .len(),
            1
        );
    }

    /// One install at a time: the second finds the release installed.
    #[tokio::test(flavor = "multi_thread")]
    async fn installs_at_once_download_the_release_once() {
        let env = env().await;
        env.good_release("2099.01.01");

        let (first, second) = tokio::join!(env.manager.install_yt_dlp(), env.manager.install_yt_dlp());

        assert_eq!(
            (
                first.is_ok(),
                second.is_ok(),
                env.server
                    .requests("/releases/download/2099.01.01/yt-dlp_macos.zip")
                    .len()
            ),
            (true, true, 1)
        );
    }

    /// A deleted program is installed again, though its release is current.
    #[tokio::test(flavor = "multi_thread")]
    async fn installed_release_without_its_program_is_installed_again() {
        let env = env().await;
        env.good_release("2099.01.01");
        env.manager.install_yt_dlp().await.unwrap();
        std::fs::remove_file(env.bin().join("yt-dlp-2099.01.01/yt-dlp_macos")).unwrap();

        let status = env.manager.install_yt_dlp().await.unwrap();

        assert_eq!(status.yt_dlp.unwrap().version.as_deref(), Some(FAKE_VERSION));
    }

    /// Whatever goes wrong, `bin` keeps its yt-dlp (here the fake, a plain
    /// file) and no work files.
    #[rstest::rstest]
    #[case::wrong_checksum("wrong", ErrorCode::Network)]
    #[case::no_checksum("missing", ErrorCode::Unavailable)]
    #[case::checksum_of_a_similar_name("similar", ErrorCode::Unavailable)]
    #[case::no_sums_file("no-sums", ErrorCode::Unavailable)]
    #[case::no_zip("no-zip", ErrorCode::Unavailable)]
    #[case::cut_off("cut-off", ErrorCode::Network)]
    #[case::sums_cut_off("sums-cut-off", ErrorCode::Network)]
    #[case::not_a_zip("not-a-zip", ErrorCode::Io)]
    #[case::no_program("no-program", ErrorCode::Unavailable)]
    #[case::no_version("no-version", ErrorCode::Unavailable)]
    #[case::no_answer("no-answer", ErrorCode::Network)]
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_install_leaves_yt_dlp_as_it_was(#[case] fault: &str, #[case] expected: ErrorCode) {
        let env = env().await;
        let version = "2099.01.01";
        let download = format!("/releases/download/{version}");
        let zip = release(&env.data, fault != "no-program");
        let good = sha256(&zip);
        let (zip, sums) = match fault {
            "wrong" => (zip, format!("{}  yt-dlp_macos.zip\n", sha256(b"other"))),
            "missing" => (zip, String::new()),
            "similar" => (
                zip,
                format!("{good}  yt-dlp_macos.zip.sig\n{good}  yt-dlp_macos\n"),
            ),
            "not-a-zip" => (
                b"not a zip".to_vec(),
                format!("{}  yt-dlp_macos.zip\n", sha256(b"not a zip")),
            ),
            _ => (zip, format!("{good}  yt-dlp_macos.zip\n")),
        };
        env.release(version, zip, &sums);
        match fault {
            "no-sums" => env
                .server
                .route(&format!("{download}/SHA2-256SUMS"), Route::Status(404)),
            "no-zip" => env
                .server
                .route(&format!("{download}/yt-dlp_macos.zip"), Route::Status(404)),
            "cut-off" => env.server.update(&format!("{download}/yt-dlp_macos.zip"), |r| {
                r.drop_after = Some((100, usize::MAX));
            }),
            "sums-cut-off" => env.server.update(&format!("{download}/SHA2-256SUMS"), |r| {
                r.drop_after = Some((10, usize::MAX));
            }),
            "no-version" => env.server.route(
                "/releases/latest",
                Route::Redirect(vec!["/releases/tag/latest".into()]),
            ),
            "no-answer" => env.server.route("/releases/latest", Route::Status(503)),
            _ => {}
        }
        let before = std::fs::read(env.bin().join("yt-dlp")).unwrap();

        let installed = env.manager.install_yt_dlp().await;

        assert_eq!(
            (
                code(installed),
                std::fs::read(env.bin().join("yt-dlp")).unwrap() == before,
                env.bin_names()
            ),
            (expected, true, vec!["ffmpeg".to_string(), "yt-dlp".into()])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deno_is_installed_with_yt_dlp() {
        let env = env().await;
        env.good_release("2099.01.01");
        env.good_deno();

        let status = env.manager.install_yt_dlp().await.unwrap();

        let deno = status.deno.unwrap();
        assert_eq!(
            (
                PathBuf::from(deno.path),
                deno.version.as_deref(),
                std::fs::read_link(env.bin().join("deno")).unwrap(),
                env.bin_names()
            ),
            (
                env.bin().join("deno"),
                Some(DENO_VERSION),
                PathBuf::from("deno-2099.1.1/deno"),
                vec![
                    "deno".into(),
                    "deno-2099.1.1".into(),
                    "ffmpeg".into(),
                    "yt-dlp".into(),
                    "yt-dlp-2099.01.01".into()
                ]
            )
        );
    }

    /// yt-dlp is installed whatever goes wrong with Deno, which leaves
    /// nothing in `bin`.
    #[rstest::rstest]
    #[case::wrong_checksum("wrong")]
    #[case::tag_without_its_prefix("no-prefix")]
    #[case::no_sums_beside_the_build("no-sums")]
    #[case::no_answer("no-answer")]
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_deno_install_still_installs_yt_dlp(#[case] fault: &str) {
        let env = env().await;
        env.good_release("2099.01.01");
        let zip = deno_release(&env.data);
        let good = format!("{}  {DENO_ZIP}\n", sha256(&zip));
        match fault {
            "wrong" => env.deno(DENO_TAG, zip, &format!("{}  {DENO_ZIP}\n", sha256(b"other"))),
            "no-prefix" => env.deno(DENO_VERSION, zip, &good),
            "no-sums" => {
                env.deno(DENO_TAG, zip, &good);
                env.server.route(
                    &format!("/deno/download/{DENO_TAG}/{DENO_ZIP}.sha256sum"),
                    Route::Status(404),
                );
            }
            _ => {
                env.deno(DENO_TAG, zip, &good);
                env.server.route("/deno/latest", Route::Status(503));
            }
        }

        let installed = env.manager.install_yt_dlp().await;

        assert_eq!(
            (installed.is_ok(), env.link(), env.bin_names()),
            (
                true,
                PathBuf::from("yt-dlp-2099.01.01/yt-dlp_macos"),
                vec!["ffmpeg".into(), "yt-dlp".into(), "yt-dlp-2099.01.01".into()]
            )
        );
    }

    /// yt-dlp doesn't wait for Deno's download: here Deno's build stalls.
    #[tokio::test(flavor = "multi_thread")]
    async fn new_yt_dlp_is_used_before_deno_is_in() {
        let env = env().await;
        std::fs::remove_file(env.bin().join("yt-dlp")).unwrap();
        env.manager.refresh_tools().await;
        env.good_release("2099.01.01");
        env.good_deno();
        env.server
            .update(&format!("/deno/download/{DENO_TAG}/{DENO_ZIP}"), |r| {
                r.body = Arc::new(vec![0; 64 * 1024]);
                r.delay = Duration::from_secs(60);
            });
        let used = async {
            while env
                .manager
                .tools_status()
                .await
                .yt_dlp
                .map(|t| PathBuf::from(t.path))
                != Some(env.bin().join("yt-dlp"))
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };

        let first = tokio::select! {
            installed = env.manager.install_yt_dlp() => Err(installed.map(|_| ())),
            done = tokio::time::timeout(WAIT, used) => Ok(done.is_ok()),
        };

        assert_eq!(first, Ok(true));
    }

    /// The tools are searched again after a failed yt-dlp install too.
    #[tokio::test(flavor = "multi_thread")]
    async fn deno_is_used_though_yt_dlp_fails() {
        let env = env().await;
        env.good_release("2099.01.01");
        env.server.route("/releases/latest", Route::Status(503));
        env.good_deno();

        let installed = env.manager.install_yt_dlp().await;

        let deno = env.manager.tools_status().await.deno.unwrap();
        assert_eq!(
            (code(installed), PathBuf::from(deno.path)),
            (ErrorCode::Network, env.bin().join("deno"))
        );
    }

    /// A Deno path in settings wins over an installed Deno, so none is fetched.
    #[tokio::test(flavor = "multi_thread")]
    async fn deno_path_in_settings_skips_deno() {
        let env = env().await;
        let own = env.bin().join("ffmpeg").to_string_lossy().into_owned();
        let settings = Settings {
            deno_path: Some(own),
            ..env.manager.settings().await
        };
        env.manager.update_settings(settings).await.unwrap();
        env.good_release("2099.01.01");
        env.good_deno();

        env.manager.install_yt_dlp().await.unwrap();

        assert_eq!(
            (env.server.requests("/deno/latest").len(), env.bin_names()),
            (
                0,
                vec!["ffmpeg".into(), "yt-dlp".into(), "yt-dlp-2099.01.01".into()]
            )
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_update_keeps_the_installed_release() {
        let env = env().await;
        env.good_release("2099.01.01");
        env.manager.install_yt_dlp().await.unwrap();
        let zip = release(&env.data, true);
        env.release(
            "2099.02.01",
            zip,
            &format!("{}  yt-dlp_macos.zip\n", sha256(b"other")),
        );

        let updated = env.manager.install_yt_dlp().await;

        assert_eq!(
            (code(updated), env.link(), env.bin_names()),
            (
                ErrorCode::Network,
                PathBuf::from("yt-dlp-2099.01.01/yt-dlp_macos"),
                vec!["ffmpeg".into(), "yt-dlp".into(), "yt-dlp-2099.01.01".into()]
            )
        );
    }

    /// A path in settings wins over the installed yt-dlp, so installing is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn install_is_refused_while_settings_name_a_yt_dlp() {
        let env = env().await;
        let fake = env.bin().join("yt-dlp").to_string_lossy().into_owned();
        let settings = Settings {
            yt_dlp_path: Some(fake),
            ..env.manager.settings().await
        };
        env.manager.update_settings(settings).await.unwrap();
        env.good_release("2099.01.01");

        assert_eq!(
            code(env.manager.install_yt_dlp().await),
            ErrorCode::InvalidSettings
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn install_and_update_check_are_refused_after_shutdown() {
        let env = env().await;
        env.good_release("2099.01.01");
        env.manager.shutdown().await;

        assert_eq!(
            (
                code(env.manager.install_yt_dlp().await),
                code(env.manager.check_yt_dlp_update().await)
            ),
            (ErrorCode::InvalidState, ErrorCode::InvalidState)
        );
    }

    /// The fake in `bin` is a plain file: found first, but not installed by Gravix.
    #[rstest::rstest]
    #[case::same_version(FAKE_VERSION, false)]
    #[case::newer_version("2099.02.01", true)]
    #[case::older_version("2098.12.31", false)]
    #[tokio::test(flavor = "multi_thread")]
    async fn update_check_compares_the_latest_with_the_yt_dlp_in_use(
        #[case] latest: &str,
        #[case] available: bool,
    ) {
        let env = env().await;
        env.good_release(latest);

        let update = env.manager.check_yt_dlp_update().await.unwrap();

        assert_eq!(
            update,
            YtDlpUpdate {
                latest: latest.into(),
                installed: Some(FAKE_VERSION.into()),
                managed: false,
                update_available: available,
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_check_knows_the_installed_yt_dlp() {
        let env = env().await;
        env.good_release(FAKE_VERSION);
        env.manager.install_yt_dlp().await.unwrap();

        let update = env.manager.check_yt_dlp_update().await.unwrap();

        assert_eq!((update.managed, update.update_available), (true, false));
    }

    #[rstest::rstest]
    #[case::no_version("no-version", ErrorCode::Unavailable)]
    #[case::no_answer("no-answer", ErrorCode::Network)]
    #[case::unreachable("unreachable", ErrorCode::Network)]
    #[case::bad_address("bad-address", ErrorCode::InvalidUrl)]
    #[tokio::test(flavor = "multi_thread")]
    async fn update_check_without_a_latest_version_fails(#[case] fault: &str, #[case] expected: ErrorCode) {
        let env = env().await;
        let releases = match fault {
            // Port 1 on loopback: nothing listens there.
            "unreachable" => "http://127.0.0.1:1/releases".to_owned(),
            "bad-address" => "not a link".to_owned(),
            _ => env.server.url("/releases"),
        };
        env.manager.use_yt_dlp_releases(&releases);
        let latest = match fault {
            "no-version" => Route::Redirect(vec!["/releases/tag/".into()]),
            _ => Route::Status(503),
        };
        env.server.route("/releases/latest", latest);

        assert_eq!(code(env.manager.check_yt_dlp_update().await), expected);
    }
}

/// `start_launch`: the download `-u` / `-o` ask for.
mod launch {
    use super::*;
    use gravix_core::LaunchRequest;
    use server::Resource;

    #[rstest::rstest]
    #[case::name("clip.zip", "", "clip.zip")]
    #[case::name_without_the_server_extension("clip", "", "clip.zip")]
    #[case::relative_folder("sub/clip.zip", "sub", "clip.zip")]
    #[tokio::test(flavor = "multi_thread")]
    async fn launched_link_is_downloaded_under_its_output_name(
        #[case] output: &str,
        #[case] folder: &str,
        #[case] name: &str,
    ) {
        let mut env = env().await;
        let url = env.server.file("/a.zip", Resource::new(1000));
        let request = LaunchRequest::parse(["-u", url.as_str(), "-o", output]);

        let d = env.manager.start_launch(&request).await.unwrap().unwrap();
        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(
            PathBuf::from(done.file_path.unwrap()),
            env.out.join(folder).join(name)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn launched_link_goes_to_an_absolute_output_folder() {
        let mut env = env().await;
        let url = env.server.file("/a.zip", Resource::new(1000));
        let elsewhere = env.out.with_file_name("elsewhere");
        let output = elsewhere.join("clip.zip").to_string_lossy().into_owned();
        let request = LaunchRequest::parse(["-u", url.as_str(), "-o", output.as_str()]);

        let d = env.manager.start_launch(&request).await.unwrap().unwrap();
        let done = env.wait_for(&d.id, DownloadState::Completed).await;

        assert_eq!(PathBuf::from(done.file_path.unwrap()), elsewhere.join("clip.zip"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn launch_without_a_link_downloads_nothing() {
        let env = env().await;

        let started = env
            .manager
            .start_launch(&LaunchRequest::parse(["-q", "-m"]))
            .await;

        assert_eq!(
            (started.unwrap(), env.manager.list().await.unwrap().len()),
            (None, 0)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn launched_link_is_checked_as_any_other() {
        let env = env().await;

        let started = env
            .manager
            .start_launch(&LaunchRequest::parse(["-u", "not a link"]))
            .await;

        assert_eq!(code(started), ErrorCode::InvalidUrl);
    }
}
