//! The yt-dlp and Deno Gravix installs itself: the latest release's macOS
//! build, checked against the release's SHA-256 sums and unpacked into the
//! data folder's `bin`, which the tool search reads before PATH.
//!
//! yt-dlp's one-folder build (`yt-dlp_macos.zip`) is used, not the one-file
//! `yt-dlp_macos`: that one unpacks itself on every run (about 5 s each, and
//! Gravix runs yt-dlp for every page); the folder build starts in about
//! 0.15 s once macOS has seen it. Deno's zip holds just its program.
//!
//! In `bin`, per tool: a `<link>-<version>` folder per release, and `<link>`
//! (`yt-dlp`, `deno`), a link to the current one's program. Replacing the
//! link is atomic; the previous release's folder stays, since a download may
//! still be running it, and older ones are deleted.

use std::path::{Path, PathBuf};

use aws_lc_rs::digest;
use reqwest::{Client, Url};
use tokio::io::AsyncWriteExt;

use crate::error::{CoreError, ErrorCode, Result};
use crate::http;

/// A tool installed from its GitHub releases.
pub(crate) struct Tool {
    /// For messages.
    name: &'static str,
    /// Its releases on GitHub.
    pub releases: &'static str,
    /// What a release's tag puts before its version (Deno's: `v2.9.10`).
    tag_prefix: &'static str,
    /// The macOS build.
    asset: &'static str,
    /// The file listing the build's SHA-256, one `<sha256>  <file>` line
    /// per file; `None` for one beside the build, `<asset>.sha256sum`.
    sums: Option<&'static str>,
    /// The program inside the build.
    program: &'static str,
    /// The link the tool search finds; each release's folder is this, `-`
    /// and the version.
    pub link: &'static str,
}

pub(crate) const YT_DLP: Tool = Tool {
    name: "yt-dlp",
    releases: "https://github.com/yt-dlp/yt-dlp/releases",
    tag_prefix: "",
    asset: "yt-dlp_macos.zip",
    sums: Some("SHA2-256SUMS"),
    program: "yt-dlp_macos",
    link: "yt-dlp",
};

/// yt-dlp's JavaScript runtime for YouTube.
pub(crate) const DENO: Tool = Tool {
    name: "Deno",
    releases: "https://github.com/denoland/deno/releases",
    tag_prefix: "v",
    asset: if cfg!(target_arch = "aarch64") {
        "deno-aarch64-apple-darwin.zip"
    } else {
        "deno-x86_64-apple-darwin.zip"
    },
    sums: None,
    program: "deno",
    link: "deno",
};

impl Tool {
    fn release_dir(&self, version: &str) -> String {
        format!("{}-{version}", self.link)
    }

    /// A work file in `bin`, deleted whatever happens.
    fn work_file(&self, what: &str) -> String {
        format!(".{}-{what}", self.link)
    }

    fn sums_file(&self) -> String {
        self.sums
            .map_or_else(|| format!("{}.sha256sum", self.asset), str::to_owned)
    }
}

/// macOS's bsdtar, which reads zip files too.
const TAR: &str = "/usr/bin/tar";

/// The latest release's version: the tag `releases/latest` redirects to,
/// without its prefix.
///
/// # Errors
/// `Network`, `Timeout` or the status's error when GitHub doesn't answer;
/// `Unavailable` when the redirect names no version.
pub(crate) async fn latest_version(client: &Client, tool: &Tool, releases: &str) -> Result<String> {
    let response = get(client, releases, "latest").await?;
    let tag = response
        .url()
        .path_segments()
        .and_then(Iterator::last)
        .unwrap_or_default();
    // Only digits and dots: the version also names a folder.
    match tag.strip_prefix(tool.tag_prefix).filter(|v| parts(v).is_some()) {
        Some(version) => Ok(version.to_owned()),
        None => Err(CoreError::new(
            ErrorCode::Unavailable,
            format!("the latest {} release has no version number: {tag:?}", tool.name),
        )),
    }
}

/// Whether `latest` is newer than `installed`. Dotted numbers compare part
/// by part, so a nightly (`2026.12.12.232923`) is newer than its release;
/// anything else counts as newer when it differs.
pub(crate) fn is_newer(latest: &str, installed: &str) -> bool {
    match (parts(latest), parts(installed)) {
        (Some(latest), Some(installed)) => latest > installed,
        _ => latest != installed,
    }
}

fn parts(version: &str) -> Option<Vec<u64>> {
    version
        .split('.')
        .map(|part| {
            part.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| part.parse().ok())
                .flatten()
        })
        .collect()
}

/// Whether `bin`'s `tool` is one this module installed.
pub(crate) fn is_installed(tool: &Tool, bin: &Path) -> bool {
    current(tool, bin).is_some()
}

/// The release folder `bin`'s link for `tool` points into.
fn current(tool: &Tool, bin: &Path) -> Option<String> {
    let target = std::fs::read_link(bin.join(tool.link)).ok()?;
    let mut components = target.components();
    let dir = components.next()?.as_os_str().to_str()?;
    let program = components.next()?.as_os_str();
    (dir.starts_with(&tool.release_dir("")) && program == tool.program && components.next().is_none())
        .then(|| dir.to_owned())
}

/// Install `version` of `tool` into `bin`, unless it is the current one
/// already. On any failure `bin`'s `tool` is left as it was.
///
/// # Errors
/// `Network`, `Timeout` or the status's error while downloading;
/// `Unavailable` when the release lists no checksum for the build, or
/// holds no program; `Network` when the download doesn't match its
/// checksum; `Io`.
pub(crate) async fn install(
    client: &Client,
    tool: &Tool,
    releases: &str,
    bin: &Path,
    version: &str,
) -> Result<()> {
    if !cfg!(target_os = "macos") {
        return Err(CoreError::new(
            ErrorCode::Unknown,
            format!("Gravix installs {} only on macOS so far", tool.name),
        ));
    }
    let dir = tool.release_dir(version);
    let previous = current(tool, bin);
    if previous.as_deref() == Some(dir.as_str()) && bin.join(&dir).join(tool.program).is_file() {
        return Ok(());
    }
    tokio::fs::create_dir_all(bin).await?;
    let unpacking = bin.join(tool.work_file("unpacking"));
    let unpacked = download_and_unpack(client, tool, releases, bin, version, &unpacking).await;
    let _ = tokio::fs::remove_file(bin.join(tool.work_file("download.zip"))).await;
    if let Err(e) = unpacked {
        let _ = tokio::fs::remove_dir_all(&unpacking).await;
        return Err(e);
    }
    replace_dir(&unpacking, &bin.join(&dir)).await?;
    let new_link = bin.join(tool.work_file("link"));
    let _ = tokio::fs::remove_file(&new_link).await;
    link(&Path::new(&dir).join(tool.program), &new_link)?;
    tokio::fs::rename(&new_link, bin.join(tool.link)).await?;
    prune(tool, bin, &[Some(dir), previous]).await;
    Ok(())
}

/// Fetch the release's build into `bin`, check it, and unpack it into `into`.
async fn download_and_unpack(
    client: &Client,
    tool: &Tool,
    releases: &str,
    bin: &Path,
    version: &str,
    into: &Path,
) -> Result<()> {
    let asset = tool.asset;
    let download_dir = format!("download/{}{version}", tool.tag_prefix);
    let sums = get(client, releases, &format!("{download_dir}/{}", tool.sums_file()))
        .await?
        .text()
        .await
        .map_err(|e| http::transport_error(&e))?;
    let expected = expected_sum(tool, &sums)?;
    let archive = bin.join(tool.work_file("download.zip"));
    let actual = download(client, releases, &format!("{download_dir}/{asset}"), &archive).await?;
    if actual != expected {
        return Err(CoreError::new(
            ErrorCode::Network,
            format!("the downloaded {asset} doesn't match the release's SHA-256; nothing was installed"),
        ));
    }
    replace_dir_with_empty(into).await?;
    unpack(&archive, asset, into).await?;
    if tokio::fs::metadata(into.join(tool.program))
        .await
        .is_ok_and(|m| m.is_file())
    {
        Ok(())
    } else {
        Err(CoreError::new(
            ErrorCode::Unavailable,
            format!("the release's {asset} holds no {}", tool.program),
        ))
    }
}

/// The SHA-256 the sums file gives `tool`'s build, in lowercase hex. The
/// name must match whole: yt-dlp's file names are prefixes of one another.
fn expected_sum(tool: &Tool, sums: &str) -> Result<String> {
    let name = tool.asset;
    sums.lines()
        .find_map(|line| {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                // `*` marks a file hashed in binary mode.
                (Some(hash), Some(file), None) if file.trim_start_matches('*') == name => Some(hash),
                _ => None,
            }
        })
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            CoreError::new(
                ErrorCode::Unavailable,
                format!("the {} release lists no SHA-256 for {name}", tool.name),
            )
        })
}

/// Download `tail` of the releases into `to`, returning its SHA-256 in hex.
async fn download(client: &Client, releases: &str, tail: &str, to: &Path) -> Result<String> {
    let mut response = get(client, releases, tail).await?;
    let mut file = tokio::fs::File::create(to).await?;
    let mut hash = digest::Context::new(&digest::SHA256);
    while let Some(chunk) = response.chunk().await.map_err(|e| http::transport_error(&e))? {
        hash.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(hash
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// GET `tail` of the releases, refusing an error status.
async fn get(client: &Client, releases: &str, tail: &str) -> Result<reqwest::Response> {
    let url = format!("{}/{tail}", releases.trim_end_matches('/'));
    let url = Url::parse(&url).map_err(|e| CoreError::new(ErrorCode::InvalidUrl, e.to_string()))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| http::transport_error(&e))?;
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(http::status_error(response.status()))
    }
}

async fn unpack(archive: &Path, asset: &str, into: &Path) -> Result<()> {
    // bsdtar refuses entries with `..` or an absolute path unless told otherwise.
    let out = tokio::process::Command::new(TAR)
        .arg("-x")
        .arg("-f")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .kill_on_drop(true)
        .output()
        .await?;
    if out.status.success() {
        Ok(())
    } else {
        Err(CoreError::new(
            ErrorCode::Io,
            format!(
                "could not unpack {asset}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ))
    }
}

/// Make `dir` an empty folder, deleting what was there.
async fn replace_dir_with_empty(dir: &Path) -> Result<()> {
    remove_dir(dir).await?;
    Ok(tokio::fs::create_dir(dir).await?)
}

/// Move `from` to `to`, deleting what was at `to`.
async fn replace_dir(from: &Path, to: &Path) -> Result<()> {
    remove_dir(to).await?;
    Ok(tokio::fs::rename(from, to).await?)
}

async fn remove_dir(dir: &Path) -> Result<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Delete every release folder of `tool` in `bin` but `keep`.
async fn prune(tool: &Tool, bin: &Path, keep: &[Option<String>]) {
    let Ok(mut entries) = tokio::fs::read_dir(bin).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(&tool.release_dir("")) && !keep.iter().flatten().any(|k| k == name) {
            let path: PathBuf = entry.path();
            if let Err(e) = remove_dir(&path).await {
                tracing::warn!(path = %path.display(), error = %e, tool = tool.name, "could not delete an old release");
            }
        }
    }
}

// One function with both bodies, so cargo-mutants on macOS sees one `link`
// whose mutant the tests catch, not a second that isn't compiled there.
fn link(target: &Path, at: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, at)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, at);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "1f5896e8d8f6a29c97ce1b9831923284cbe852d086a52b9d7286065e5bbed619";
    const ZIP_HASH: &str = "29148ce37b511c90c7df1972b0c42746b20eef22dfc307224a1364ca3b5e1991";

    #[rstest::rstest]
    #[case::listed_after_a_longer_name(
        &format!("{HASH}  yt-dlp_macos.zip.sig\n{ZIP_HASH}  yt-dlp_macos.zip\n"),
        Some(ZIP_HASH)
    )]
    #[case::listed_after_a_shorter_name(
        &format!("{HASH}  yt-dlp_macos\n{ZIP_HASH}  yt-dlp_macos.zip\n"),
        Some(ZIP_HASH)
    )]
    #[case::binary_mode(&format!("{ZIP_HASH} *yt-dlp_macos.zip"), Some(ZIP_HASH))]
    #[case::upper_case(&format!("{}  yt-dlp_macos.zip", ZIP_HASH.to_uppercase()), Some(ZIP_HASH))]
    #[case::only_a_longer_name(&format!("{ZIP_HASH}  yt-dlp_macos.zip.sig"), None)]
    #[case::only_a_shorter_name(&format!("{ZIP_HASH}  yt-dlp_macos"), None)]
    #[case::name_in_a_folder(&format!("{ZIP_HASH}  x/yt-dlp_macos.zip"), None)]
    #[case::short_hash("1f58  yt-dlp_macos.zip", None)]
    #[case::not_hex(&format!("{}  yt-dlp_macos.zip", "g".repeat(64)), None)]
    #[case::extra_word(&format!("{ZIP_HASH}  yt-dlp_macos.zip x"), None)]
    #[case::empty("", None)]
    fn checksum_is_read_for_the_exact_file_name(#[case] sums: &str, #[case] expected: Option<&str>) {
        let found = expected_sum(&YT_DLP, sums);

        assert_eq!(
            found.map_err(|e| e.code),
            expected.map(str::to_owned).ok_or(ErrorCode::Unavailable)
        );
    }

    #[tokio::test]
    async fn removing_a_missing_folder_is_no_error() {
        let dir = tempfile::tempdir().unwrap();

        assert!(remove_dir(&dir.path().join("none")).await.is_ok());
    }

    #[tokio::test]
    async fn removing_a_folder_that_is_a_file_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();

        assert_eq!(remove_dir(&file).await.map_err(|e| e.code), Err(ErrorCode::Io));
    }

    /// Only a link to a release folder's program is the installed yt-dlp.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case::release_program(Some("yt-dlp-2099.01.01/yt-dlp_macos"), true)]
    #[case::elsewhere(Some("/opt/homebrew/bin/yt-dlp"), false)]
    #[case::release_folder_only(Some("yt-dlp-2099.01.01"), false)]
    #[case::other_folder(Some("tools/yt-dlp_macos"), false)]
    #[case::other_program(Some("yt-dlp-2099.01.01/yt-dlp"), false)]
    #[case::deeper(Some("yt-dlp-2099.01.01/yt-dlp_macos/x"), false)]
    #[case::plain_file(None, false)]
    fn installed_yt_dlp_is_a_link_into_a_release(#[case] target: Option<&str>, #[case] installed: bool) {
        let bin = tempfile::tempdir().unwrap();
        match target {
            Some(target) => std::os::unix::fs::symlink(target, bin.path().join(YT_DLP.link)).unwrap(),
            None => std::fs::write(bin.path().join(YT_DLP.link), b"").unwrap(),
        }

        assert_eq!(is_installed(&YT_DLP, bin.path()), installed);
    }

    #[rstest::rstest]
    #[case::newer_day("2026.12.13", "2026.12.12", true)]
    #[case::same("2026.12.12", "2026.12.12", false)]
    #[case::older("2026.12.11", "2026.12.12", false)]
    #[case::newer_by_number_not_text("2026.12.10", "2026.12.9", true)]
    #[case::nightly_of_the_release("2026.12.12", "2026.12.12.232923", false)]
    #[case::release_after_a_nightly("2026.12.13", "2026.12.12.232923", true)]
    #[case::unparsable_installed("2026.12.12", "unknown", true)]
    #[case::unparsable_same("x", "x", false)]
    #[case::signed_part("2026.12.12", "2026.+12.12", true)]
    fn versions_compare_by_number(#[case] latest: &str, #[case] installed: &str, #[case] newer: bool) {
        assert_eq!(is_newer(latest, installed), newer);
    }
}
