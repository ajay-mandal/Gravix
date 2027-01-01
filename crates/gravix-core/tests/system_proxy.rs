//! The `system` proxy setting follows the system's proxy, and `none` ignores
//! it. The system proxy here is `HTTP_PROXY`, which takes precedence over the
//! macOS settings. A test binary of its own: the variable would reach every
//! test sharing the process.
#![cfg(unix)]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers panic on setup failure by design"
)]

use std::time::Duration;

use gravix_core::{DownloadOptions, DownloadState, Manager, ProxySetting, Settings};

#[path = "support/server.rs"]
mod server;

use server::{Resource, TestServer};

const WAIT: Duration = Duration::from_secs(15);

/// Download `url` (served as `/app.bin`) and return how each request reached
/// the server.
async fn download(manager: &Manager, server: &TestServer, url: &str) -> Vec<Option<String>> {
    server.clear_log();
    let id = manager
        .start_download(url, DownloadOptions::default())
        .await
        .unwrap()
        .id;
    tokio::time::timeout(WAIT, async {
        loop {
            match manager.get(&id).await.unwrap().state {
                DownloadState::Completed => break,
                DownloadState::Failed => panic!("the download failed"),
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("the download did not finish");
    let mut vias: Vec<_> = server.requests("/app.bin").into_iter().map(|l| l.via).collect();
    vias.dedup();
    vias
}

#[test]
fn system_setting_follows_the_system_proxy_and_none_ignores_it() {
    // One thread until the variable is set, so no other thread reads the
    // environment meanwhile.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let server = TestServer::start().await;
        server.file("/app.bin", Resource::new(64 * 1024));
        // SAFETY: the runtime runs on this thread alone and nothing has
        // started a blocking task yet: no other thread exists.
        unsafe {
            std::env::set_var("HTTP_PROXY", &server.base);
            std::env::remove_var("NO_PROXY");
            std::env::remove_var("no_proxy");
        }
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::open(&dir.path().join("data")).await.unwrap();
        let s = Settings {
            download_dir: dir.path().join("out").to_string_lossy().into_owned(),
            ..manager.settings().await
        };
        manager.update_settings(s.clone()).await.unwrap();

        let system = download(&manager, &server, "http://files.invalid/app.bin").await;
        manager
            .update_settings(Settings {
                proxy: ProxySetting::None,
                ..s
            })
            .await
            .unwrap();
        let none = download(&manager, &server, &server.url("/app.bin")).await;

        assert_eq!(
            (system, none),
            (vec![Some("http://files.invalid".to_owned())], vec![None])
        );
        manager.shutdown().await;
    });
}
