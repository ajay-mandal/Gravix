//! Locating yt-dlp, ffmpeg and deno.
//!
//! An app launched from Finder does not get the user's shell PATH, so
//! Homebrew and other common install locations are searched explicitly.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::Command;

use crate::model::{Settings, ToolInfo, ToolsStatus};

/// Resolved tool paths used to build commands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ToolPaths {
    pub yt_dlp: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
    pub deno: Option<PathBuf>,
}

impl ToolPaths {
    /// Find every tool. `bin_dir` is the app-managed tools folder (searched first,
    /// after explicit overrides in settings).
    pub(crate) fn resolve(settings: &Settings, bin_dir: &Path) -> Self {
        Self {
            yt_dlp: find("yt-dlp", settings.yt_dlp_path.as_deref(), bin_dir),
            ffmpeg: find("ffmpeg", settings.ffmpeg_path.as_deref(), bin_dir),
            deno: find("deno", settings.deno_path.as_deref(), bin_dir),
        }
    }

    /// PATH for child processes: the tools' own folders first (so yt-dlp finds
    /// ffprobe next to ffmpeg), then the standard system folders.
    pub(crate) fn child_path(&self) -> String {
        let mut dirs: Vec<String> = Vec::new();
        for p in [&self.ffmpeg, &self.deno, &self.yt_dlp].into_iter().flatten() {
            if let Some(d) = p.parent() {
                let d = d.to_string_lossy().into_owned();
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
        for d in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
            if !dirs.iter().any(|x| x == d) {
                dirs.push(d.to_string());
            }
        }
        dirs.join(if cfg!(windows) { ";" } else { ":" })
    }

    /// Find versions (runs each tool once).
    pub(crate) async fn status(&self) -> ToolsStatus {
        let (yt_dlp, ffmpeg, deno) = tokio::join!(
            info(self.yt_dlp.as_deref(), &["--version"]),
            info(self.ffmpeg.as_deref(), &["-version"]),
            info(self.deno.as_deref(), &["--version"]),
        );
        ToolsStatus {
            ready: yt_dlp.is_some(),
            yt_dlp,
            ffmpeg,
            deno,
        }
    }
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Candidate folders, in search order, after the override and the managed bin dir.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    if cfg!(target_os = "macos") {
        dirs.push("/opt/homebrew/bin".into());
        dirs.push("/usr/local/bin".into());
        dirs.push("/opt/local/bin".into()); // MacPorts
    }
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/bin")); // pipx / pip --user
        dirs.push(home.join(".deno/bin"));
    }
    dirs.push("/usr/bin".into());
    dirs
}

fn find(name: &str, override_path: Option<&str>, bin_dir: &Path) -> Option<PathBuf> {
    if let Some(p) = override_path.filter(|p| !p.trim().is_empty()) {
        let p = PathBuf::from(p);
        return is_executable(&p).then_some(p);
    }
    let exe = exe_name(name);
    std::iter::once(bin_dir.to_path_buf())
        .chain(search_dirs())
        .map(|d| d.join(&exe))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

async fn info(path: Option<&Path>, args: &[&str]) -> Option<ToolInfo> {
    let path = path?;
    let version = async {
        let out = Command::new(path)
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let first = text.lines().next()?.trim();
        (!first.is_empty()).then(|| parse_version(first))
    };
    let version = tokio::time::timeout(Duration::from_secs(10), version)
        .await
        .ok()
        .flatten();
    Some(ToolInfo {
        path: path.to_string_lossy().into_owned(),
        version,
    })
}

/// "ffmpeg version 9.0.1 Copyright ..." → "9.0.1"; "deno 2.9.6 (stable…)" → "2.9.6";
/// "2026.08.19" → "2026.08.19".
fn parse_version(line: &str) -> String {
    let mut words = line.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (Some(_), Some("version"), Some(v)) => v.to_string(),
        (Some(w), Some(v), _) if !w.chars().next().is_some_and(|c| c.is_ascii_digit()) => v.to_string(),
        (Some(v), _, _) => v.to_string(),
        _ => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::bare("2026.08.19", "2026.08.19")]
    #[case::ffmpeg("ffmpeg version 9.0.1 Copyright (c) 2000-2026", "9.0.1")]
    #[case::deno("deno 2.9.6 (stable, release, aarch64-apple-darwin)", "2.9.6")]
    fn parse_version_extracts_number(#[case] line: &str, #[case] expected: &str) {
        assert_eq!(parse_version(line), expected);
    }

    #[test]
    fn override_that_is_not_executable_resolves_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings {
            yt_dlp_path: Some("/nonexistent/yt-dlp".into()),
            ..Settings::default()
        };

        assert_eq!(ToolPaths::resolve(&s, dir.path()).yt_dlp, None);
    }

    #[cfg(unix)]
    #[test]
    fn managed_bin_dir_is_searched_first() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("yt-dlp");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let paths = ToolPaths::resolve(&Settings::default(), dir.path());

        assert_eq!(paths.yt_dlp.as_deref(), Some(exe.as_path()));
    }

    #[cfg(unix)]
    #[test]
    fn file_without_execute_bit_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("yt-dlp");
        std::fs::write(&exe, "").unwrap();
        let s = Settings {
            yt_dlp_path: Some(exe.to_string_lossy().into_owned()),
            ..Settings::default()
        };

        assert_eq!(ToolPaths::resolve(&s, dir.path()).yt_dlp, None);
    }

    #[test]
    fn child_path_starts_with_tool_folder() {
        let t = ToolPaths {
            ffmpeg: Some("/opt/homebrew/bin/ffmpeg".into()),
            ..Default::default()
        };

        assert!(t.child_path().starts_with("/opt/homebrew/bin:"));
    }

    #[test]
    fn child_path_lists_system_folder_once() {
        let t = ToolPaths {
            ffmpeg: Some("/usr/bin/ffmpeg".into()),
            ..Default::default()
        };

        assert_eq!(t.child_path().split(':').filter(|d| *d == "/usr/bin").count(), 1);
    }
}
