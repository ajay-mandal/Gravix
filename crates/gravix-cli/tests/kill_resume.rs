//! The phase 2 exit check, scaled down: a file download killed with SIGKILL
//! resumes from its journal to a byte-identical file.
#![cfg(unix)]
#![expect(clippy::unwrap_used, reason = "test helpers panic on setup failure by design")]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[path = "../../gravix-core/tests/support/server.rs"]
mod server;

use server::{Resource, TestServer, body};

const GRAVIX: &str = env!("CARGO_BIN_EXE_gravix");
const MIB: usize = 1024 * 1024;

fn gravix(data: &Path) -> Command {
    let mut cmd = Command::new(GRAVIX);
    cmd.arg("--data-dir").arg(data);
    cmd
}

/// Bytes the database says are downloaded (saved every 2 s).
fn saved_bytes(data: &Path) -> u64 {
    let out = gravix(data).args(["--json", "list"]).output().unwrap();
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    list[0]["downloadedBytes"].as_u64().unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn sigkill_then_resume_gives_a_byte_identical_file() {
    let server = TestServer::start().await;
    let mut r = Resource::new(16 * MIB);
    r.delay = Duration::from_millis(50);
    let url = server.file("/big.iso", r);
    let dir = tempfile::tempdir().unwrap();
    let (data, out) = (dir.path().join("data"), dir.path().join("out"));

    let mut child = gravix(&data)
        .args(["get", &url, "-o"])
        .arg(&out)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let _ = tx.send(line.trim().strip_prefix("id ").unwrap().to_string());
        // Keep draining, or progress output fills the pipe and blocks the child.
        std::io::copy(&mut reader, &mut std::io::sink()).ok();
    });
    // Requests from the start of the file: each run's probe, and a restart.
    let from_zero = || {
        server
            .requests("/big.iso")
            .iter()
            .filter(|l| l.range.as_deref() == Some("bytes=0-"))
            .count()
    };
    let id = rx.await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while saved_bytes(&data) < 2 * MIB as u64 {
        assert!(Instant::now() < deadline, "no progress saved");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    child.kill().unwrap(); // SIGKILL: no shutdown, no final checkpoint
    child.wait().unwrap();
    // One probe, or two without yt-dlp and ffmpeg, which make `get` check
    // first that the link is a plain file.
    let before = from_zero();

    let status = tokio::task::spawn_blocking({
        let data = data.clone();
        move || {
            gravix(&data)
                .args(["resume", &id])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        }
    })
    .await
    .unwrap()
    .unwrap();

    assert!(status.success());
    assert!(std::fs::read(out.join("big.iso")).unwrap() == body(16 * MIB));
    // The resume continued from the journal instead of starting over.
    assert_eq!(from_zero() - before, 1, "one probe for the resume, no restart");
}
