//! yt-dlp: argument building, output parsing, and metadata fetching.

pub(crate) mod args;
pub(crate) mod install;
pub(crate) mod parse;

use std::path::Path;
use std::time::Duration;

use reqwest::Url;
use serde_json::Value;

use crate::credentials::{Credentials, Logins, origin_of};
use crate::error::{CoreError, ErrorCode, Result};
use crate::model::{MediaInfo, MediaKind};
use crate::process;
use crate::tools::ToolPaths;

/// `-J` on a slow site can take a while, but never this long.
const METADATA_TIMEOUT: Duration = Duration::from_secs(90);

/// The yt-dlp path, or `ToolMissing`.
///
/// # Errors
/// `ToolMissing` when yt-dlp wasn't found.
pub(crate) fn require_yt_dlp(tools: &ToolPaths) -> Result<&Path> {
    tools.yt_dlp.as_deref().ok_or_else(|| {
        CoreError::new(
            ErrorCode::ToolMissing,
            "yt-dlp was not found; let Gravix install it, or set its path",
        )
    })
}

/// Map a failure to launch a tool.
pub(crate) fn spawn_error(tool: &str, e: &std::io::Error) -> CoreError {
    let code = if e.kind() == std::io::ErrorKind::NotFound {
        ErrorCode::ToolMissing
    } else {
        ErrorCode::Io
    };
    CoreError::new(code, format!("could not start {tool}: {e}"))
}

/// Fetch metadata for a page. A playlist that wraps a single entry is
/// unwrapped, so its formats are returned as for a plain video.
///
/// # Errors
/// `ToolMissing`, `Timeout`, a classified yt-dlp error, or `UnsupportedUrl`
/// for a plain file link that isn't audio or video.
/// `proxy` is yt-dlp's `--proxy` value, with the proxy's login if it has one
/// ([`crate::http::yt_dlp_proxy`]). Each run gets the account saved in
/// `page_logins` for its own URL's origin, if any.
pub(crate) async fn fetch_metadata(
    url: &str,
    tools: &ToolPaths,
    cookies: Option<&str>,
    proxy: Option<&str>,
    page_logins: &Logins,
    ignore_certificate_errors: bool,
    network_timeout: u32,
) -> Result<MediaInfo> {
    let login = page_login(page_logins, url).await;
    let json = run_json(
        url,
        tools,
        cookies,
        proxy,
        login.as_ref(),
        ignore_certificate_errors,
        network_timeout,
    )
    .await?;
    let info = parse::parse_media_info(&json)?;
    if info.kind != MediaKind::Playlist {
        return Ok(info);
    }
    match json.get("entries").and_then(Value::as_array).map(Vec::as_slice) {
        // Already extracted (common for embeds, whose URL is the same page).
        Some([entry]) if entry.get("formats").is_some() => parse::parse_media_info(entry),
        Some([_]) => match info.entries.first() {
            // The entry may be on another site: it gets that site's account.
            Some(entry) => {
                let login = page_login(page_logins, &entry.url).await;
                parse::parse_media_info(
                    &run_json(
                        &entry.url,
                        tools,
                        cookies,
                        proxy,
                        login.as_ref(),
                        ignore_certificate_errors,
                        network_timeout,
                    )
                    .await?,
                )
            }
            None => Ok(info),
        },
        _ => Ok(info),
    }
}

/// The account saved for `url`'s origin, if any.
pub(crate) async fn page_login(page_logins: &Logins, url: &str) -> Option<Credentials> {
    let origin = origin_of(&Url::parse(url).ok()?);
    page_logins.get(&origin).await
}

async fn run_json(
    url: &str,
    tools: &ToolPaths,
    cookies: Option<&str>,
    proxy: Option<&str>,
    login: Option<&Credentials>,
    ignore_certificate_errors: bool,
    network_timeout: u32,
) -> Result<Value> {
    let program = require_yt_dlp(tools)?;
    let argv = args::metadata_args(
        url,
        tools,
        cookies,
        proxy,
        login,
        ignore_certificate_errors,
        network_timeout,
    );
    let cmd = process::command(program, &argv, &tools.child_path());
    let mut child = process::spawn_with_input(cmd, args::stdin_config(proxy, login).as_deref())
        .await
        .map_err(|e| spawn_error("yt-dlp", &e))?;
    let pgid = child.id().unwrap_or_default();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let run = async {
        tokio::join!(
            child.wait(),
            process::read_all(stdout),
            process::tail_lines(stderr)
        )
    };
    let Ok((status, out, err)) = tokio::time::timeout(METADATA_TIMEOUT, run).await else {
        process::terminate(&mut child, pgid).await;
        return Err(CoreError::new(
            ErrorCode::Timeout,
            "the site took too long to answer",
        ));
    };
    let status = status?;
    if !status.success() {
        return Err(parse::classify_error(&err, status.code()));
    }
    serde_json::from_slice(&out).map_err(|e| {
        CoreError::new(
            ErrorCode::Unknown,
            format!("yt-dlp returned unreadable metadata: {e}"),
        )
    })
}
