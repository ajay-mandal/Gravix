//! `gravix tools`: where the tools were found, as text and as JSON.
#![cfg(unix)]
#![expect(clippy::unwrap_used, reason = "test helpers panic on setup failure by design")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const GRAVIX: &str = env!("CARGO_BIN_EXE_gravix");
const FAKE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gravix-core/tests/fixtures/fake-yt-dlp"
);

/// A data folder whose `bin` holds the fake yt-dlp, found before PATH.
fn data_with_fake() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::copy(FAKE, bin.join("yt-dlp")).unwrap();
    std::fs::set_permissions(bin.join("yt-dlp"), std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

fn tools(data: &Path, json: bool) -> String {
    let mut cmd = Command::new(GRAVIX);
    cmd.arg("--data-dir").arg(data);
    if json {
        cmd.arg("--json");
    }
    let out = cmd.arg("tools").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn tools_shows_yt_dlp_with_its_version() {
    let data = data_with_fake();

    let text = tools(data.path(), false);

    let expected = format!(
        "yt-dlp  {} (2099.01.01)",
        data.path().join("bin/yt-dlp").display()
    );
    assert!(text.lines().any(|l| l == expected), "{text}");
}

#[test]
fn tools_as_json_gives_the_status() {
    let data = data_with_fake();

    let status: serde_json::Value = serde_json::from_str(&tools(data.path(), true)).unwrap();

    assert_eq!(
        (&status["ytDlp"]["version"], &status["ready"]),
        (&serde_json::json!("2099.01.01"), &serde_json::json!(true))
    );
}
