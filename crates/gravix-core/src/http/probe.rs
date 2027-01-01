// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from Xtreme Download Manager (XDM), Copyright (C) Subhra Das Gupta,
// GNU GPL with no version limit (used here under version 3, GPL-2.0 §9): HttpDownloader.java, HttpChannel.java.
// Changed for Gravix: rewritten in Rust, 2027.

//! The first request of a download (XDM's `Range: bytes=0-`): learns the
//! length, range support, validators and name, and decides whether the URL is
//! a file for the engine or a page for yt-dlp. On a fresh download its
//! response becomes the first segment's stream.

use std::time::Duration;

use reqwest::header::{
    CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap, LAST_MODIFIED, RANGE, WWW_AUTHENTICATE,
};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url};

use super::naming;
use crate::credentials::{Credentials, Logins, origin_of};
use crate::error::{CoreError, ErrorCode, Result};
use crate::ytdlp::parse::is_media_ext;

/// How long the probe waits for response headers.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Where a URL's download goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    /// A plain file: Gravix's engine.
    File,
    /// A page, manifest, or media yt-dlp must convert: yt-dlp.
    Page,
}

/// What the first response said.
#[derive(Debug)]
pub(crate) struct Probe {
    /// The response, with its body unread.
    pub response: Option<Response>,
    pub status: StatusCode,
    /// After redirects. Used for every request of this run, never stored.
    pub final_url: Url,
    pub total: Option<u64>,
    /// 206 with a known total: segments and resume work.
    pub resumable: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub disposition: Option<String>,
    /// The login `final_url`'s site accepted; every request of the run
    /// sends it. `None` when the site that took it redirected to another.
    pub login: Option<Credentials>,
    /// The answer came only with a login, sent on or not.
    pub logged_in: bool,
}

/// Send the first request. A site that asks for a Basic login gets the one
/// saved for it, once; only then are `logins` read.
///
/// # Errors
/// `Network` or `Timeout` when no response arrives; `CredentialsRequired`
/// when the site wants a login and none is saved or it refuses the saved one;
/// `UnsupportedUrl` when it takes the login and redirects to another site
/// that asks for one.
/// Any other error status is not an error here: see [`Probe::target`].
pub(crate) async fn probe(client: &Client, url: &Url, logins: &Logins) -> Result<Probe> {
    let response = send(client, url, None).await?;
    if response.status() != StatusCode::UNAUTHORIZED || !offers_basic(response.headers()) {
        return Ok(Probe::from_response(response));
    }
    let final_url = response.url().clone();
    let origin = origin_of(&final_url);
    let Some(login) = logins.get(&origin).await else {
        return Err(CoreError::credentials_required(
            origin,
            "the site asks for a user name and password",
        ));
    };
    let response = send(client, &final_url, Some(&login)).await?;
    // reqwest leaves the login out of a redirect to another site; so does the run.
    let same_site = origin_of(response.url()) == origin;
    if response.status() == StatusCode::UNAUTHORIZED {
        return Err(if same_site {
            CoreError::credentials_required(origin, "the site refused the saved user name and password")
        } else {
            CoreError::new(
                ErrorCode::UnsupportedUrl,
                "the site's login leads to another site that asks for one too",
            )
        });
    }
    let mut probe = Probe::from_response(response);
    probe.logged_in = true;
    probe.login = same_site.then_some(login);
    Ok(probe)
}

async fn send(client: &Client, url: &Url, login: Option<&Credentials>) -> Result<Response> {
    let send = with_login(client.get(url.clone()).header(RANGE, "bytes=0-"), login).send();
    tokio::time::timeout(PROBE_TIMEOUT, send)
        .await
        .map_err(|_| CoreError::new(ErrorCode::Timeout, "the server did not answer in time"))?
        .map_err(|e| super::transport_error(&e))
}

/// Adds the login's `Authorization: Basic` header.
pub(crate) fn with_login(request: RequestBuilder, login: Option<&Credentials>) -> RequestBuilder {
    match login {
        Some(l) => request.basic_auth(&l.username, Some(&l.password)),
        None => request,
    }
}

/// Whether a `WWW-Authenticate` header offers the Basic scheme. Challenges
/// and their parameters share one comma-separated list
/// (`Digest realm="a", nonce="b", Basic realm="c"`): a scheme is an item's
/// first word, unless `=` follows it. Commas inside quotes don't count.
fn offers_basic(headers: &HeaderMap) -> bool {
    headers
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|value| {
            let mut items = Vec::new();
            let (mut start, mut quoted) = (0, false);
            for (i, c) in value.char_indices() {
                match c {
                    '"' => quoted = !quoted,
                    ',' if !quoted => {
                        items.push(&value[start..i]);
                        start = i + 1;
                    }
                    _ => {}
                }
            }
            items.push(&value[start..]);
            items.iter().any(|item| {
                let item = item.trim_start();
                let token_end = item.find([' ', '\t']).unwrap_or(item.len());
                item[..token_end].eq_ignore_ascii_case("basic")
                    && !item[token_end..].trim_start().starts_with('=')
            })
        })
}

fn header(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(String::from)
}

impl Probe {
    pub(crate) fn from_response(response: Response) -> Self {
        let status = response.status();
        let headers = response.headers();
        let (total, resumable) = if status == StatusCode::PARTIAL_CONTENT {
            match header(headers, CONTENT_RANGE).and_then(|v| super::parse_content_range(&v)) {
                Some((0, _, Some(total))) => (Some(total), true),
                _ => (None, false),
            }
        } else {
            (response.content_length(), false)
        };
        Self {
            status,
            final_url: response.url().clone(),
            total,
            resumable,
            etag: header(headers, ETAG),
            last_modified: header(headers, LAST_MODIFIED),
            content_type: header(headers, CONTENT_TYPE),
            disposition: header(headers, CONTENT_DISPOSITION),
            login: None,
            logged_in: false,
            response: Some(response),
        }
    }

    fn mime(&self) -> String {
        self.content_type
            .as_deref()
            .and_then(|c| c.split(';').next())
            .map(|m| m.trim().to_ascii_lowercase())
            .unwrap_or_default()
    }

    /// The name the file would get (before the user's stem).
    pub(crate) fn file_name(&self, stem: Option<&str>) -> String {
        naming::resolve(
            self.disposition.as_deref(),
            self.content_type.as_deref(),
            &self.final_url,
            stem,
        )
    }

    /// Audio or video, by MIME type or by extension.
    pub(crate) fn is_media(&self) -> bool {
        let mime = self.mime();
        mime.starts_with("audio/")
            || mime.starts_with("video/")
            || naming::extension(&self.file_name(None)).is_some_and(is_media_ext)
    }

    /// Where the download goes, or `None` when the answer says nothing
    /// (an error status). `audio_only` sends media to yt-dlp, which converts.
    pub(crate) fn target(&self, audio_only: bool) -> Option<Target> {
        if !self.status.is_success() {
            return None;
        }
        let mime = self.mime();
        let manifest = matches!(
            mime.as_str(),
            "application/vnd.apple.mpegurl"
                | "application/x-mpegurl"
                | "audio/mpegurl"
                | "application/dash+xml"
        ) || {
            let path = self.final_url.path().to_ascii_lowercase();
            path.ends_with(".m3u8") || path.ends_with(".mpd")
        };
        let html = matches!(mime.as_str(), "text/html" | "application/xhtml+xml");
        let download = self
            .disposition
            .as_deref()
            .is_some_and(naming::disposition_is_download);
        if manifest || (html && !download) || (audio_only && self.is_media()) {
            Some(Target::Page)
        } else {
            Some(Target::File)
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn probe_with(status: u16, content_type: Option<&str>, disposition: Option<&str>, url: &str) -> Probe {
        Probe {
            response: None,
            status: StatusCode::from_u16(status).unwrap(),
            final_url: Url::parse(url).unwrap(),
            total: None,
            resumable: false,
            etag: None,
            last_modified: None,
            content_type: content_type.map(String::from),
            disposition: disposition.map(String::from),
            login: None,
            logged_in: false,
        }
    }

    fn challenges(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for v in values {
            headers.append(WWW_AUTHENTICATE, v.parse().unwrap());
        }
        headers
    }

    #[rstest]
    #[case::basic(&[r#"Basic realm="files""#], true)]
    #[case::bare(&["Basic"], true)]
    #[case::lowercase(&[r#"basic realm="files""#], true)]
    #[case::uppercase(&[r#"BASIC realm="files""#], true)]
    #[case::tab(&["Basic\trealm=x"], true)]
    #[case::after_digest(&[r#"Digest realm="a", nonce="b", Basic realm="c""#], true)]
    #[case::before_digest(&[r#"Basic realm="c", Digest realm="a", nonce="b""#], true)]
    #[case::second_header(&[r#"Digest realm="a""#, r#"Basic realm="c""#], true)]
    #[case::digest(&[r#"Digest realm="a", nonce="b""#], false)]
    #[case::bearer(&["Bearer"], false)]
    #[case::none(&[], false)]
    #[case::param_named_basic(&[r#"Digest realm="a", basic="1""#], false)]
    #[case::param_spaced(&[r#"Digest realm="a", basic = 1"#], false)]
    #[case::quoted(&[r#"Digest realm="x, Basic y""#], false)]
    #[case::prefix(&["Basicish realm=x"], false)]
    fn basic_is_offered(#[case] values: &[&str], #[case] expected: bool) {
        assert_eq!(offers_basic(&challenges(values)), expected);
    }

    #[rstest]
    #[case::zip(
        200,
        Some("application/zip"),
        None,
        "https://e.com/a.zip",
        false,
        Some(Target::File)
    )]
    #[case::partial(
        206,
        Some("application/zip"),
        None,
        "https://e.com/a.zip",
        false,
        Some(Target::File)
    )]
    #[case::no_type(200, None, None, "https://e.com/a.bin", false, Some(Target::File))]
    #[case::html(
        200,
        Some("text/html; charset=utf-8"),
        None,
        "https://e.com/watch",
        false,
        Some(Target::Page)
    )]
    #[case::xhtml(
        200,
        Some("application/xhtml+xml"),
        None,
        "https://e.com/p",
        false,
        Some(Target::Page)
    )]
    #[case::html_attachment(
        200,
        Some("text/html"),
        Some("attachment"),
        "https://e.com/p",
        false,
        Some(Target::File)
    )]
    #[case::html_named(
        200,
        Some("text/html"),
        Some("inline; filename=a.htm"),
        "https://e.com/p",
        false,
        Some(Target::File)
    )]
    #[case::html_inline(
        200,
        Some("text/html"),
        Some("inline"),
        "https://e.com/p",
        false,
        Some(Target::Page)
    )]
    #[case::hls(
        200,
        Some("application/vnd.apple.mpegurl"),
        None,
        "https://e.com/x",
        false,
        Some(Target::Page)
    )]
    #[case::hls_x(
        200,
        Some("application/x-mpegURL"),
        None,
        "https://e.com/x",
        false,
        Some(Target::Page)
    )]
    #[case::hls_audio(
        200,
        Some("audio/mpegurl"),
        None,
        "https://e.com/x",
        false,
        Some(Target::Page)
    )]
    #[case::dash(
        200,
        Some("application/dash+xml"),
        None,
        "https://e.com/x",
        false,
        Some(Target::Page)
    )]
    #[case::m3u8_ext(
        200,
        Some("text/plain"),
        None,
        "https://e.com/a/index.M3U8",
        false,
        Some(Target::Page)
    )]
    #[case::mpd_ext(
        200,
        Some("application/octet-stream"),
        None,
        "https://e.com/a.mpd",
        false,
        Some(Target::Page)
    )]
    #[case::video(
        200,
        Some("video/mp4"),
        None,
        "https://e.com/a.mp4",
        false,
        Some(Target::File)
    )]
    #[case::video_audio_only(200, Some("video/mp4"), None, "https://e.com/v", true, Some(Target::Page))]
    #[case::audio_audio_only(200, Some("audio/mpeg"), None, "https://e.com/v", true, Some(Target::Page))]
    #[case::ext_audio_only(
        200,
        Some("application/octet-stream"),
        None,
        "https://e.com/a.webm",
        true,
        Some(Target::Page)
    )]
    #[case::aac_unmapped_audio_only(
        200,
        Some("audio/aac"),
        None,
        "https://e.com/v",
        true,
        Some(Target::Page)
    )]
    #[case::custom_audio_audio_only(
        200,
        Some("audio/x-custom"),
        None,
        "https://e.com/v",
        true,
        Some(Target::Page)
    )]
    #[case::mp2t_unmapped_audio_only(
        200,
        Some("video/mp2t"),
        None,
        "https://e.com/v",
        true,
        Some(Target::Page)
    )]
    #[case::custom_video_audio_only(
        200,
        Some("video/x-custom"),
        None,
        "https://e.com/v",
        true,
        Some(Target::Page)
    )]
    #[case::zip_audio_only(
        200,
        Some("application/zip"),
        None,
        "https://e.com/a.zip",
        true,
        Some(Target::File)
    )]
    #[case::not_found(404, Some("text/html"), None, "https://e.com/a.zip", false, None)]
    #[case::forbidden(403, None, None, "https://e.com/a.zip", false, None)]
    #[case::server_error(503, None, None, "https://e.com/a.zip", false, None)]
    fn target_is(
        #[case] status: u16,
        #[case] content_type: Option<&str>,
        #[case] disposition: Option<&str>,
        #[case] url: &str,
        #[case] audio_only: bool,
        #[case] expected: Option<Target>,
    ) {
        let p = probe_with(status, content_type, disposition, url);
        assert_eq!(p.target(audio_only), expected);
    }
}
