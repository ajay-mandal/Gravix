//! Gravix desktop app: thin Tauri commands over `gravix_core::Manager`, plus
//! the bridge that turns core events into frontend events. All logic lives in
//! `gravix-core`; see `docs/api/api.md` for the contract.

use gravix_core::{
    CoreError, CoreEvent, Download, DownloadOptions, LaunchRequest, Manager, MediaInfo, Settings,
    ToolsStatus, YtDlpUpdate, events,
};
use tauri::{AppHandle, Emitter, Manager as _, RunEvent, Runtime, State};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

type CmdResult<T> = Result<T, CoreError>;

/// Title, formats and playlist entries of a page.
#[tauri::command]
async fn fetch_metadata(
    manager: State<'_, Manager>,
    url: String,
    ignore_certificate_errors: Option<bool>,
) -> CmdResult<MediaInfo> {
    manager
        .fetch_metadata(&url, ignore_certificate_errors.unwrap_or(false))
        .await
}

/// Queue a download; progress arrives as events.
#[tauri::command]
async fn start_download(
    manager: State<'_, Manager>,
    url: String,
    options: Option<DownloadOptions>,
) -> CmdResult<Download> {
    manager.start_download(&url, options.unwrap_or_default()).await
}

/// Pause a queued or running download (keeps partial data).
#[tauri::command]
async fn pause_download(manager: State<'_, Manager>, id: String) -> CmdResult<Download> {
    manager.pause(&id).await
}

/// Resume a paused or failed download.
#[tauri::command]
async fn resume_download(manager: State<'_, Manager>, id: String) -> CmdResult<Download> {
    manager.resume(&id).await
}

/// Cancel a download and delete its partial data.
#[tauri::command]
async fn cancel_download(manager: State<'_, Manager>, id: String) -> CmdResult<Download> {
    manager.cancel(&id).await
}

/// Start a download again from scratch: failed, canceled, paused or completed.
#[tauri::command]
async fn retry_download(manager: State<'_, Manager>, id: String) -> CmdResult<Download> {
    manager.retry(&id).await
}

/// Set a download's own speed limit in KiB/s (0 = none); a running file
/// download follows at once.
#[tauri::command]
async fn set_speed_limit(manager: State<'_, Manager>, id: String, speed_limit: u64) -> CmdResult<Download> {
    manager.set_speed_limit(&id, speed_limit).await
}

/// Remove a download from the list, optionally deleting the finished file.
#[tauri::command]
async fn remove_download(manager: State<'_, Manager>, id: String, delete_file: bool) -> CmdResult<()> {
    manager.remove(&id, delete_file).await
}

/// Change the folder and/or name (without extension) of a download that
/// isn't completed; a running one carries on.
#[tauri::command]
async fn set_output(
    manager: State<'_, Manager>,
    id: String,
    output_dir: Option<String>,
    filename: Option<String>,
) -> CmdResult<Download> {
    manager.set_output(&id, output_dir, filename).await
}

/// Remove every completed download from the list; their files stay.
#[tauri::command]
async fn remove_completed(manager: State<'_, Manager>) -> CmdResult<()> {
    manager.remove_completed().await
}

/// Every download, newest first.
#[tauri::command]
async fn list_downloads(manager: State<'_, Manager>) -> CmdResult<Vec<Download>> {
    manager.list().await
}

/// One download.
#[tauri::command]
async fn get_download(manager: State<'_, Manager>, id: String) -> CmdResult<Download> {
    manager.get(&id).await
}

/// Current settings.
#[tauri::command]
async fn get_settings(manager: State<'_, Manager>) -> CmdResult<Settings> {
    Ok(manager.settings().await)
}

/// Validate, save and apply settings.
#[tauri::command]
async fn update_settings(manager: State<'_, Manager>, settings: Settings) -> CmdResult<Settings> {
    manager.update_settings(settings).await
}

/// Save a site's user name and password (`origin`: any link to the site);
/// `remember` keeps it in the Keychain, otherwise it lasts for this session.
#[tauri::command]
async fn save_credentials(
    manager: State<'_, Manager>,
    origin: String,
    username: String,
    password: String,
    remember: bool,
) -> CmdResult<()> {
    manager
        .save_credentials(&origin, &username, &password, remember)
        .await
}

/// Forget a site's user name and password.
#[tauri::command]
async fn remove_credentials(manager: State<'_, Manager>, origin: String) -> CmdResult<()> {
    manager.remove_credentials(&origin).await
}

/// Save the manual proxy's user name and password; `remember` keeps them in
/// the Keychain, otherwise they last for this session.
#[tauri::command]
async fn save_proxy_credentials(
    manager: State<'_, Manager>,
    username: String,
    password: String,
    remember: bool,
) -> CmdResult<()> {
    manager
        .save_proxy_credentials(&username, &password, remember)
        .await
}

/// Forget the manual proxy's user name and password.
#[tauri::command]
async fn remove_proxy_credentials(manager: State<'_, Manager>) -> CmdResult<()> {
    manager.remove_proxy_credentials().await
}

/// Save the account yt-dlp logs in with on a site's pages (`origin`: any
/// link to the site); `remember` keeps it in the Keychain, otherwise it lasts
/// for this session.
#[tauri::command]
async fn save_page_credentials(
    manager: State<'_, Manager>,
    origin: String,
    username: String,
    password: String,
    remember: bool,
) -> CmdResult<()> {
    manager
        .save_page_credentials(&origin, &username, &password, remember)
        .await
}

/// Forget a site's account for its pages.
#[tauri::command]
async fn remove_page_credentials(manager: State<'_, Manager>, origin: String) -> CmdResult<()> {
    manager.remove_page_credentials(&origin).await
}

/// Start the download queue: its paused and failed members run one at a time.
#[tauri::command]
async fn start_queue(manager: State<'_, Manager>) -> CmdResult<()> {
    manager.start_queue().await
}

/// Stop the download queue and pause its queued and running members.
#[tauri::command]
async fn stop_queue(manager: State<'_, Manager>) -> CmdResult<()> {
    manager.stop_queue().await
}

/// Whether the download queue is started.
#[tauri::command]
async fn queue_running(manager: State<'_, Manager>) -> CmdResult<bool> {
    Ok(manager.queue_running())
}

/// Where yt-dlp, ffmpeg and Deno were found; `refresh` searches again first.
#[tauri::command]
async fn tools_status(manager: State<'_, Manager>, refresh: Option<bool>) -> CmdResult<ToolsStatus> {
    Ok(if refresh.unwrap_or(false) {
        manager.refresh_tools().await
    } else {
        manager.tools_status().await
    })
}

/// Install the latest yt-dlp in the app's data folder (checked against the
/// release's SHA-256 sums) and use it; then where the tools were found.
#[tauri::command]
async fn install_yt_dlp(manager: State<'_, Manager>) -> CmdResult<ToolsStatus> {
    manager.install_yt_dlp().await
}

/// The latest yt-dlp release, and whether it is newer than the one in use.
#[tauri::command]
async fn check_yt_dlp_update(manager: State<'_, Manager>) -> CmdResult<YtDlpUpdate> {
    manager.check_yt_dlp_update().await
}

/// Register every command. Shared by the app and the IPC tests, so a command
/// missing here fails its test.
fn with_commands<R: Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    builder.invoke_handler(tauri::generate_handler![
        fetch_metadata,
        start_download,
        pause_download,
        resume_download,
        cancel_download,
        retry_download,
        remove_download,
        remove_completed,
        set_output,
        set_speed_limit,
        list_downloads,
        get_download,
        get_settings,
        update_settings,
        save_credentials,
        remove_credentials,
        save_proxy_credentials,
        remove_proxy_credentials,
        save_page_credentials,
        remove_page_credentials,
        start_queue,
        stop_queue,
        queue_running,
        tools_status,
        install_yt_dlp,
        check_yt_dlp_update,
    ])
}

/// Forward core events to the frontend. If this task falls behind the core's
/// buffer, it re-sends every download so a dropped final state can't leave
/// the UI stuck.
fn spawn_event_bridge<R: Runtime>(app: AppHandle<R>, manager: Manager) {
    let mut rx = manager.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            let sent = match rx.recv().await {
                Ok(CoreEvent::DownloadUpdated { download }) => app.emit(events::DOWNLOAD_UPDATED, &*download),
                Ok(CoreEvent::DownloadRemoved { id }) => {
                    app.emit(events::DOWNLOAD_REMOVED, serde_json::json!({ "id": id }))
                }
                Ok(CoreEvent::Progress { updates }) => app.emit(events::PROGRESS, &updates),
                Ok(CoreEvent::QueueChanged { running }) => {
                    app.emit(events::QUEUE_CHANGED, serde_json::json!({ "running": running }))
                }
                Err(RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "event bridge lagged; resending all downloads");
                    let running = serde_json::json!({ "running": manager.queue_running() });
                    if let Err(e) = app.emit(events::QUEUE_CHANGED, running) {
                        tracing::warn!(error = %e, "could not emit event");
                    }
                    match manager.list().await {
                        Ok(all) => all.iter().try_for_each(|d| app.emit(events::DOWNLOAD_UPDATED, d)),
                        Err(e) => {
                            tracing::error!(error = %e, "could not list downloads for resync");
                            Ok(())
                        }
                    }
                }
                Err(RecvError::Closed) => break,
            };
            if let Err(e) = sent {
                tracing::warn!(error = %e, "could not emit event");
            }
        }
    });
}

/// Start the desktop app.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    // This launch's arguments and every hand-off go through one channel,
    // read once the manager is attached: a hand-off can arrive before.
    let (launches, received) = mpsc::unbounded_channel::<Launch>();
    let handed = launches.clone();
    // The first plugin: a second launch hands its arguments to the running
    // app and exits here, in build(), before it would open the data folder
    // (and find it `busy`). Not in `with_commands`, which the IPC tests share.
    let builder =
        tauri::Builder::default().plugin(tauri_plugin_single_instance::init(move |_app, argv, _cwd| {
            let _ = handed.send((LaunchRequest::parse(argv.into_iter().skip(1)), false));
        }));
    // The manager is attached between build() and run(), not in a setup hook:
    // Tauri panics when a setup hook fails, and opening can fail with `busy`.
    let started = with_commands(builder)
        .build(tauri::generate_context!())
        .map_err(|e| e.to_string())
        .and_then(|app| attach_manager(&app).map(|()| app));
    match started {
        Ok(app) => {
            // args_os: a non-UTF-8 argument must not stop the launch.
            let own = std::env::args_os()
                .skip(1)
                .map(|a| a.to_string_lossy().into_owned());
            let _ = launches.send((LaunchRequest::parse(own), true));
            spawn_launches(app.handle().clone(), received);
            app.run(on_run_event);
        }
        Err(e) => {
            tracing::error!("Gravix failed to start: {e}");
            eprintln!("Gravix failed to start: {e}");
            std::process::exit(1);
        }
    }
}

/// What the app does as its event loop runs.
fn on_run_event<R: Runtime>(handle: &AppHandle<R>, event: RunEvent) {
    match event {
        RunEvent::Exit => {
            if let Some(manager) = handle.try_state::<Manager>() {
                // Pause every download so no yt-dlp outlives the app.
                tauri::async_runtime::block_on(manager.inner().clone().shutdown());
            }
        }
        // The Dock icon shows a window hidden by `-m` (there is no tray yet).
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => show_main_window(handle),
        _ => {}
    }
}

/// Launch arguments, and whether they are this process's own (`true`) or
/// handed over by a second launch.
type Launch = (LaunchRequest, bool);

/// Act on each launch's arguments, in order.
fn spawn_launches<R: Runtime>(app: AppHandle<R>, mut received: mpsc::UnboundedReceiver<Launch>) {
    tauri::async_runtime::spawn(async move {
        while let Some((request, first_launch)) = received.recv().await {
            handle_launch(&app, &request, first_launch).await;
        }
    });
}

/// Show the window unless the launch says not to, and start the download it
/// asks for. A refusal has no one to go to yet but the log.
async fn handle_launch<R: Runtime>(app: &AppHandle<R>, request: &LaunchRequest, first_launch: bool) {
    if request.shows_window(first_launch) {
        show_main_window(app);
    }
    let Some(manager) = app.try_state::<Manager>() else {
        return;
    };
    if let Err(e) = manager.start_launch(request).await {
        // The code only: the link may carry a login.
        tracing::warn!(code = ?e.code, "the download asked for at launch was refused");
    }
}

fn show_main_window<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Open the manager on the app's data folder, start the event bridge, and
/// make the manager available to commands.
fn attach_manager<R: Runtime>(app: &tauri::App<R>) -> Result<(), String> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    // Opening only touches SQLite and the file system. block_on runs it on
    // Tauri's runtime, which the manager's background tasks need.
    let manager = tauri::async_runtime::block_on(Manager::open(&data_dir)).map_err(|e| e.to_string())?;
    spawn_event_bridge(app.handle().clone(), manager.clone());
    app.manage(manager);
    Ok(())
}

/// The core's fault-injecting test server; its unknown paths answer a web
/// page, so they go to the fake yt-dlp.
#[cfg(test)]
#[path = "../../crates/gravix-core/tests/support/server.rs"]
mod test_server;

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tauri::test::{INVOKE_KEY, MockRuntime, get_ipc_response, mock_builder, mock_context, noop_assets};
    use tauri::webview::InvokeRequest;
    use tauri::{Listener, WebviewWindow, WebviewWindowBuilder};

    use super::*;

    use crate::test_server as server;

    const FAKE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../crates/gravix-core/tests/fixtures/fake-yt-dlp"
    );

    type Seen = Arc<Mutex<Vec<(&'static str, Value)>>>;

    struct Harness {
        dir: tempfile::TempDir,
        app: tauri::App<MockRuntime>,
        webview: WebviewWindow<MockRuntime>,
        server: server::TestServer,
        /// Stands in for the Keychain.
        logins: Arc<keyring_core::CredentialStore>,
    }

    fn harness() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        // The fake yt-dlp and a dummy ffmpeg in the manager's own bin folder.
        std::fs::create_dir_all(data.join("bin")).unwrap();
        std::fs::copy(FAKE, data.join("bin/yt-dlp")).unwrap();
        std::fs::write(data.join("bin/ffmpeg"), "#!/bin/sh\nexit 0\n").unwrap();
        for tool in ["yt-dlp", "ffmpeg"] {
            std::fs::set_permissions(
                data.join("bin").join(tool),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        // Tests never touch the Keychain.
        let logins: Arc<keyring_core::CredentialStore> = keyring_core::mock::Store::new().unwrap();
        let manager =
            tauri::async_runtime::block_on(Manager::open_with(&data, Some(Arc::clone(&logins)))).unwrap();
        let app = with_commands(mock_builder())
            .build(mock_context(noop_assets()))
            .unwrap();
        spawn_event_bridge(app.handle().clone(), manager.clone());
        app.manage(manager);
        let webview = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let server = tauri::async_runtime::block_on(server::TestServer::start());
        Harness {
            dir,
            app,
            webview,
            server,
            logins,
        }
    }

    /// Every event emitted under `names`, as (name, payload) in arrival order.
    fn record(h: &Harness, names: &[&'static str]) -> Seen {
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        for &name in names {
            let seen = Arc::clone(&seen);
            h.app.listen_any(name, move |event| {
                let payload = serde_json::from_str(event.payload()).unwrap();
                seen.lock().unwrap().push((name, payload));
            });
        }
        seen
    }

    fn wait_until(seen: &Seen, found: impl Fn(&(&'static str, Value)) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !seen.lock().unwrap().iter().any(&found) {
            assert!(
                Instant::now() < deadline,
                "event never arrived: {:?}",
                seen.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn start_slow(h: &Harness) -> String {
        let out = h.dir.path().join("out").to_string_lossy().into_owned();
        let args = json!({ "url": h.server.url("/slow"), "options": { "outputDir": out } });
        invoke(h, "start_download", args).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn bridge_emits_the_completed_download() {
        let h = harness();
        let seen = record(&h, &[events::DOWNLOAD_UPDATED]);

        let id = start_slow(&h);

        wait_until(&seen, |(_, d)| {
            d["id"] == id.as_str() && d["state"] == "completed"
        });
    }

    #[test]
    fn bridge_emits_progress_batches() {
        let h = harness();
        let seen = record(&h, &[events::PROGRESS]);

        let id = start_slow(&h);

        wait_until(&seen, |(_, batch)| {
            batch
                .as_array()
                .is_some_and(|b| b.iter().any(|p| p["id"] == id.as_str()))
        });
    }

    #[test]
    fn bridge_emits_removed_with_the_id() {
        let h = harness();
        let seen = record(&h, &[events::DOWNLOAD_REMOVED]);
        let id = start_slow(&h);

        invoke(&h, "remove_download", json!({ "id": id, "deleteFile": false })).unwrap();

        wait_until(&seen, |(_, p)| *p == json!({ "id": id }));
    }

    #[test]
    fn set_output_of_unknown_id_is_not_found() {
        let h = harness();

        assert_eq!(
            error_code(invoke(&h, "set_output", json!({ "id": "x", "filename": "y" }))),
            json!("not_found")
        );
    }

    #[test]
    fn set_output_renames_a_held_download() {
        let h = harness();
        let out = h.dir.path().join("out").to_string_lossy().into_owned();
        let args = json!({ "url": h.server.url("/ok"), "options": { "outputDir": out, "later": true } });
        let id = invoke(&h, "start_download", args).unwrap()["id"].clone();

        let moved = invoke(&h, "set_output", json!({ "id": id, "filename": "clip" })).unwrap();

        assert_eq!(moved["filename"], "clip");
    }

    #[test]
    fn remove_completed_removes_a_finished_download() {
        let h = harness();
        let seen = record(&h, &[events::DOWNLOAD_UPDATED]);
        let id = start_slow(&h);
        wait_until(&seen, |(_, d)| {
            d["id"] == id.as_str() && d["state"] == "completed"
        });

        invoke(&h, "remove_completed", json!({})).unwrap();

        assert_eq!(invoke(&h, "list_downloads", json!({})), Ok(json!([])));
    }

    #[test]
    fn start_queue_runs_a_download_added_for_later() {
        let h = harness();
        let seen = record(&h, &[events::DOWNLOAD_UPDATED]);
        let out = h.dir.path().join("out").to_string_lossy().into_owned();
        let args = json!({ "url": h.server.url("/ok"), "options": { "outputDir": out, "later": true } });
        let id = invoke(&h, "start_download", args).unwrap()["id"].clone();

        invoke(&h, "start_queue", json!({})).unwrap();

        wait_until(&seen, |(_, d)| d["id"] == id && d["state"] == "completed");
    }

    #[test]
    fn bridge_emits_the_queue_starting_and_stopping() {
        let h = harness();
        let seen = record(&h, &[events::QUEUE_CHANGED]);

        invoke(&h, "start_queue", json!({})).unwrap();
        invoke(&h, "stop_queue", json!({})).unwrap();

        wait_until(&seen, |(_, p)| *p == json!({ "running": false }));
    }

    #[test]
    fn queue_running_reports_a_started_queue() {
        let h = harness();
        invoke(&h, "start_queue", json!({})).unwrap();

        assert_eq!(invoke(&h, "queue_running", json!({})), Ok(json!(true)));
    }

    fn invoke(h: &Harness, cmd: &str, args: Value) -> Result<Value, Value> {
        get_ipc_response(
            &h.webview,
            InvokeRequest {
                cmd: cmd.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: "tauri://localhost".parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(args),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .map(|body| body.deserialize::<Value>().unwrap())
    }

    fn error_code(result: Result<Value, Value>) -> Value {
        result.unwrap_err()["code"].clone()
    }

    #[test]
    fn list_downloads_returns_an_empty_list() {
        let h = harness();

        assert_eq!(invoke(&h, "list_downloads", json!({})), Ok(json!([])));
    }

    #[test]
    fn get_settings_returns_camel_case_settings() {
        let h = harness();

        assert_eq!(
            invoke(&h, "get_settings", json!({})).unwrap()["maxConcurrent"],
            json!(3)
        );
    }

    #[test]
    fn update_settings_returns_the_saved_settings() {
        let h = harness();
        let mut settings = invoke(&h, "get_settings", json!({})).unwrap();
        settings["maxConcurrent"] = json!(5);

        let saved = invoke(&h, "update_settings", json!({ "settings": settings })).unwrap();

        assert_eq!(saved["maxConcurrent"], json!(5));
    }

    #[test]
    fn category_sorting_is_off_by_default() {
        let h = harness();
        let s = invoke(&h, "get_settings", json!({})).unwrap();

        assert_eq!(
            (s["sortByCategory"].clone(), s["categoryFolders"].clone()),
            (json!(false), json!({}))
        );
    }

    #[test]
    fn update_settings_takes_category_folders() {
        let h = harness();
        let mut settings = invoke(&h, "get_settings", json!({})).unwrap();
        settings["sortByCategory"] = json!(true);
        settings["categoryFolders"] = json!({ "music": "/tmp/music" });

        let saved = invoke(&h, "update_settings", json!({ "settings": settings })).unwrap();

        assert_eq!(
            (saved["sortByCategory"].clone(), saved["categoryFolders"].clone()),
            (json!(true), json!({ "music": "/tmp/music" }))
        );
    }

    #[test]
    fn default_proxy_is_the_systems() {
        let h = harness();

        assert_eq!(
            invoke(&h, "get_settings", json!({})).unwrap()["proxy"],
            json!({ "mode": "system" })
        );
    }

    #[test]
    fn update_settings_takes_a_manual_proxy() {
        let h = harness();
        let mut settings = invoke(&h, "get_settings", json!({})).unwrap();
        let proxy = json!({ "mode": "manual", "url": "socks5h://127.0.0.1:1080" });
        settings["proxy"] = proxy.clone();

        let saved = invoke(&h, "update_settings", json!({ "settings": settings })).unwrap();

        assert_eq!(saved["proxy"], proxy);
    }

    #[test]
    fn update_settings_error_is_a_code_and_message_object() {
        let h = harness();
        let mut settings = invoke(&h, "get_settings", json!({})).unwrap();
        settings["maxConcurrent"] = json!(0);

        let err = invoke(&h, "update_settings", json!({ "settings": settings })).unwrap_err();

        assert_eq!(
            (err["code"].clone(), err["message"].is_string()),
            (json!("invalid_settings"), true)
        );
    }

    /// A file that wants the Basic login me:pw.
    fn locked_file(h: &Harness) -> String {
        let mut r = server::Resource::new(1024);
        r.auth = Some(server::Auth::basic("Basic bWU6cHc="));
        h.server.file("/app.bin", r)
    }

    fn save_login(h: &Harness) -> Result<Value, Value> {
        let args = json!({ "origin": h.server.base, "username": "me", "password": "pw", "remember": true });
        invoke(h, "save_credentials", args)
    }

    #[test]
    fn credentials_required_error_names_the_site() {
        let h = harness();
        let url = locked_file(&h);

        let err = invoke(&h, "fetch_metadata", json!({ "url": url })).unwrap_err();

        assert_eq!(
            (err["code"].clone(), err["origin"].clone()),
            (json!("credentials_required"), json!(h.server.base))
        );
    }

    #[test]
    fn other_errors_have_no_origin() {
        let h = harness();

        let err = invoke(&h, "fetch_metadata", json!({ "url": "ftp://x" })).unwrap_err();

        assert_eq!(err.get("origin"), None);
    }

    #[test]
    fn save_credentials_opens_a_locked_file() {
        let h = harness();
        let url = locked_file(&h);

        let saved = save_login(&h);

        assert_eq!(
            (
                saved,
                invoke(&h, "fetch_metadata", json!({ "url": url })).unwrap()["kind"].clone()
            ),
            (Ok(Value::Null), json!("file"))
        );
    }

    /// `remember: true` reaches the Keychain: another manager on the same
    /// store finds the login.
    #[test]
    fn remembered_credentials_reach_the_keychain() {
        let h = harness();
        let url = locked_file(&h);
        save_login(&h).unwrap();

        let other = tauri::async_runtime::block_on(async {
            let m = Manager::open_with(&h.dir.path().join("other"), Some(Arc::clone(&h.logins))).await?;
            m.fetch_metadata(&url, false).await
        });

        assert_eq!(other.map(|info| info.title), Ok(Some("app.bin".into())));
    }

    #[test]
    fn remove_credentials_forgets_the_login() {
        let h = harness();
        let url = locked_file(&h);
        save_login(&h).unwrap();

        let removed = invoke(&h, "remove_credentials", json!({ "origin": h.server.base }));

        assert_eq!(
            (
                removed,
                error_code(invoke(&h, "fetch_metadata", json!({ "url": url })))
            ),
            (Ok(Value::Null), json!("credentials_required"))
        );
    }

    /// The test server as a manual proxy that wants the login me:pw; returns
    /// a link only it serves.
    fn locked_proxy(h: &Harness) -> String {
        h.server.file("/app.bin", server::Resource::new(1024));
        h.server.require_proxy_login("me", "pw");
        let mut settings = invoke(h, "get_settings", json!({})).unwrap();
        settings["proxy"] = json!({ "mode": "manual", "url": h.server.base });
        invoke(h, "update_settings", json!({ "settings": settings })).unwrap();
        "http://files.invalid/app.bin".into()
    }

    fn save_proxy_login(h: &Harness) -> Result<Value, Value> {
        let args = json!({ "username": "me", "password": "pw", "remember": true });
        invoke(h, "save_proxy_credentials", args)
    }

    #[test]
    fn proxy_without_a_login_asks_for_one() {
        let h = harness();
        let url = locked_proxy(&h);

        assert_eq!(
            error_code(invoke(&h, "fetch_metadata", json!({ "url": url }))),
            json!("proxy_login_required")
        );
    }

    #[test]
    fn save_proxy_credentials_logs_in_to_the_proxy() {
        let h = harness();
        let url = locked_proxy(&h);

        let saved = save_proxy_login(&h);

        assert_eq!(
            (
                saved,
                invoke(&h, "fetch_metadata", json!({ "url": url })).unwrap()["kind"].clone()
            ),
            (Ok(Value::Null), json!("file"))
        );
    }

    #[test]
    fn remove_proxy_credentials_forgets_the_login() {
        let h = harness();
        let url = locked_proxy(&h);
        save_proxy_login(&h).unwrap();

        let removed = invoke(&h, "remove_proxy_credentials", json!({}));

        assert_eq!(
            (
                removed,
                error_code(invoke(&h, "fetch_metadata", json!({ "url": url })))
            ),
            (Ok(Value::Null), json!("proxy_login_required"))
        );
    }

    fn save_page_login(h: &Harness) -> Result<Value, Value> {
        let args = json!({ "origin": h.server.base, "username": "me", "password": "pw", "remember": true });
        invoke(h, "save_page_credentials", args)
    }

    /// The account the fake yt-dlp got on its last run.
    fn page_login_sent(h: &Harness) -> String {
        let log = std::fs::read_to_string(h.dir.path().join("data/bin/page-logins")).unwrap();
        let last = log.lines().last().unwrap();
        last.split_once('\t').unwrap().1.to_string()
    }

    #[test]
    fn save_page_credentials_gives_yt_dlp_the_login() {
        let h = harness();

        let saved = save_page_login(&h);
        invoke(&h, "fetch_metadata", json!({ "url": h.server.url("/ok") })).unwrap();

        assert_eq!(
            (saved, page_login_sent(&h)),
            (Ok(Value::Null), "me\tpw".to_string())
        );
    }

    #[test]
    fn remove_page_credentials_forgets_the_login() {
        let h = harness();
        save_page_login(&h).unwrap();

        let removed = invoke(&h, "remove_page_credentials", json!({ "origin": h.server.base }));
        invoke(&h, "fetch_metadata", json!({ "url": h.server.url("/ok") })).unwrap();

        assert_eq!(
            (removed, page_login_sent(&h)),
            (Ok(Value::Null), "<none>\t<none>".to_string())
        );
    }

    #[test]
    fn refused_page_login_is_login_required() {
        let h = harness();
        save_page_login(&h).unwrap();

        assert_eq!(
            error_code(invoke(
                &h,
                "fetch_metadata",
                json!({ "url": h.server.url("/login-refused") })
            )),
            json!("login_required")
        );
    }

    #[test]
    fn fetch_metadata_rejects_a_non_web_link() {
        let h = harness();

        assert_eq!(
            error_code(invoke(&h, "fetch_metadata", json!({ "url": "ftp://x" }))),
            json!("invalid_url")
        );
    }

    #[test]
    fn fetch_metadata_takes_ignore_certificate_errors() {
        let h = harness();
        let args = json!({ "url": h.server.url("/ok"), "ignoreCertificateErrors": true });

        assert_eq!(
            invoke(&h, "fetch_metadata", args).unwrap()["title"],
            json!("Fake Video")
        );
    }

    #[test]
    fn start_download_keeps_ignore_certificate_errors() {
        let h = harness();
        let out = h.dir.path().join("out").to_string_lossy().into_owned();
        let options = json!({ "outputDir": out, "ignoreCertificateErrors": true });
        let args = json!({ "url": h.server.url("/slow"), "options": options });

        let d = invoke(&h, "start_download", args).unwrap();

        assert_eq!(d["ignoreCertificateErrors"], json!(true));
    }

    /// A new download has no category yet and, without an `outputDir`, its
    /// folder is still to be chosen.
    #[test]
    fn started_download_has_its_folder_pending() {
        let h = harness();
        let args = json!({ "url": h.server.url("/slow") });

        let d = invoke(&h, "start_download", args).unwrap();

        assert_eq!(
            (d["category"].clone(), d["folderPending"].clone()),
            (json!(null), json!(true))
        );
    }

    #[test]
    fn start_download_rejects_a_non_web_link() {
        let h = harness();

        assert_eq!(
            error_code(invoke(&h, "start_download", json!({ "url": "nope" }))),
            json!("invalid_url")
        );
    }

    #[test]
    fn start_download_accepts_options_in_camel_case() {
        let h = harness();
        let args = json!({ "url": "nope", "options": { "outputDir": "/tmp", "format": { "kind": "maxHeight", "height": 720 } } });

        // Reaching URL validation proves the options deserialized.
        assert_eq!(
            error_code(invoke(&h, "start_download", args)),
            json!("invalid_url")
        );
    }

    #[test]
    fn get_download_of_unknown_id_is_not_found() {
        let h = harness();

        assert_eq!(
            error_code(invoke(&h, "get_download", json!({ "id": "x" }))),
            json!("not_found")
        );
    }

    #[test]
    fn set_speed_limit_of_unknown_id_is_not_found() {
        let h = harness();
        let args = json!({ "id": "x", "speedLimit": 100 });

        // Not an argument error: the camelCase names deserialized.
        assert_eq!(
            error_code(invoke(&h, "set_speed_limit", args)),
            json!("not_found")
        );
    }

    #[test]
    fn pause_download_of_unknown_id_is_not_found() {
        let h = harness();

        assert_eq!(
            error_code(invoke(&h, "pause_download", json!({ "id": "x" }))),
            json!("not_found")
        );
    }

    #[test]
    fn resume_download_of_unknown_id_is_not_found() {
        let h = harness();

        assert_eq!(
            error_code(invoke(&h, "resume_download", json!({ "id": "x" }))),
            json!("not_found")
        );
    }

    #[test]
    fn cancel_download_of_unknown_id_is_not_found() {
        let h = harness();

        assert_eq!(
            error_code(invoke(&h, "cancel_download", json!({ "id": "x" }))),
            json!("not_found")
        );
    }

    #[test]
    fn retry_download_of_unknown_id_is_not_found() {
        let h = harness();

        assert_eq!(
            error_code(invoke(&h, "retry_download", json!({ "id": "x" }))),
            json!("not_found")
        );
    }

    #[test]
    fn remove_download_takes_delete_file_in_camel_case() {
        let h = harness();

        let result = invoke(&h, "remove_download", json!({ "id": "x", "deleteFile": true }));

        assert_eq!(error_code(result), json!("not_found"));
    }

    /// Point the manager's yt-dlp releases at the test server.
    fn releases(h: &Harness, latest: server::Route) {
        h.server.route("/releases/latest", latest);
        let manager = h.app.state::<Manager>();
        manager.use_yt_dlp_releases(&h.server.url("/releases"));
        manager.use_deno_releases(&h.server.url("/deno"));
    }

    #[test]
    fn install_yt_dlp_reports_a_failed_download() {
        let h = harness();
        releases(&h, server::Route::Status(503));

        assert_eq!(
            error_code(invoke(&h, "install_yt_dlp", json!({}))),
            json!("network")
        );
    }

    #[test]
    fn check_yt_dlp_update_answers_in_camel_case() {
        let h = harness();
        releases(
            &h,
            server::Route::Redirect(vec!["/releases/tag/2099.02.01".into()]),
        );

        assert_eq!(
            invoke(&h, "check_yt_dlp_update", json!({})).unwrap(),
            json!({
                "latest": "2099.02.01",
                "installed": "2099.01.01",
                "managed": false,
                "updateAvailable": true
            })
        );
    }

    fn wait_for_downloads(h: &Harness, count: usize) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let list = invoke(h, "list_downloads", json!({})).unwrap();
            let list = list.as_array().unwrap().clone();
            if list.len() >= count {
                return list;
            }
            assert!(Instant::now() < deadline, "no download appeared");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A hand-off goes through the same channel as the app's own arguments.
    #[test]
    fn launch_arguments_start_the_named_download() {
        let h = harness();
        let url = h.server.file("/a.zip", server::Resource::new(1000));
        let (launches, received) = mpsc::unbounded_channel();
        spawn_launches(h.app.handle().clone(), received);

        let request = LaunchRequest::parse(["-u", url.as_str(), "-o", "clip.zip", "-q"]);
        launches.send((request, false)).unwrap();

        let list = wait_for_downloads(&h, 1);
        assert_eq!(
            (&list[0]["url"], &list[0]["filename"]),
            (&json!(url), &json!("clip"))
        );
    }

    #[test]
    fn refused_launch_link_starts_nothing() {
        let h = harness();

        tauri::async_runtime::block_on(handle_launch(
            h.app.handle(),
            &LaunchRequest::parse(["-u", "not a link"]),
            true,
        ));

        assert_eq!(invoke(&h, "list_downloads", json!({})).unwrap(), json!([]));
    }

    #[test]
    fn launch_before_the_manager_is_attached_is_ignored() {
        let app = with_commands(mock_builder())
            .build(mock_context(noop_assets()))
            .unwrap();

        tauri::async_runtime::block_on(handle_launch(
            app.handle(),
            &LaunchRequest::parse(["-u", "https://e.test/a.zip"]),
            true,
        ));

        assert!(app.try_state::<Manager>().is_none());
    }

    #[test]
    fn quitting_pauses_a_running_download() {
        let h = harness();
        let seen = record(&h, &[events::DOWNLOAD_UPDATED]);
        let resource = server::Resource {
            delay: Duration::from_millis(200),
            ..server::Resource::new(1_000_000)
        };
        let url = h.server.file("/long.zip", resource);
        let out = h.dir.path().join("out").to_string_lossy().into_owned();
        let args = json!({ "url": url, "options": { "outputDir": out } });
        let id = invoke(&h, "start_download", args).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_until(&seen, |(_, d)| {
            d["id"] == id.as_str() && d["state"] == "downloading"
        });

        on_run_event(h.app.handle(), RunEvent::Exit);

        let download = invoke(&h, "get_download", json!({ "id": id })).unwrap();
        assert_eq!(download["state"], json!("paused"));
    }

    #[test]
    fn quitting_before_the_manager_is_attached_is_quiet() {
        let app = with_commands(mock_builder())
            .build(mock_context(noop_assets()))
            .unwrap();

        on_run_event(app.handle(), RunEvent::Exit);

        assert!(app.try_state::<Manager>().is_none());
    }

    #[test]
    fn tools_status_reports_readiness() {
        let h = harness();

        assert!(invoke(&h, "tools_status", json!({ "refresh": true })).unwrap()["ready"].is_boolean());
    }
}
