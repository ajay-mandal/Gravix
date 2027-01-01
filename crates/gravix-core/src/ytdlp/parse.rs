//! Parsing yt-dlp output: our marker lines, `-J` metadata, and error text.

use serde::Deserialize;
use serde_json::Value;

use super::args::{FILE_MARKER, PROGRESS_MARKER, START_MARKER};
use crate::error::{CoreError, ErrorCode};
use crate::model::{MediaFormat, MediaInfo, MediaKind, PlaylistEntry};

/// Printed once just before a download starts (see `START_TEMPLATE`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct StartInfo {
    pub format_id: Option<String>,
    pub title: Option<String>,
    pub id: Option<String>,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    pub extractor: Option<String>,
    pub is_live: Option<bool>,
    pub playlist_index: Option<u64>,
    /// Number of playlist entries when the URL is a playlist.
    pub n_entries: Option<u64>,
    /// yt-dlp's generic extractor found a plain file link.
    pub direct: Option<bool>,
    pub ext: Option<String>,
    pub filename: Option<String>,
    /// Format ids of the separately downloaded streams (video+audio); empty for single-file formats.
    pub fids: Option<Vec<String>>,
    pub sizes: Option<Vec<Option<f64>>>,
    pub approx: Option<Vec<Option<f64>>>,
    pub size: Option<f64>,
    pub size_approx: Option<f64>,
}

impl StartInfo {
    /// Reject what phase 1 doesn't download: multi-entry playlists, plain file
    /// links that aren't audio or video, and live streams.
    ///
    /// # Errors
    /// `PlaylistNotSupported`, `UnsupportedUrl` or `LiveStream`.
    pub fn check(&self) -> Result<(), CoreError> {
        if self.n_entries.is_some_and(|n| n > 1) {
            return Err(playlist_error());
        }
        if self.direct == Some(true) && !is_media_ext(self.ext.as_deref().unwrap_or_default()) {
            return Err(not_media_error());
        }
        if self.is_live == Some(true) {
            return Err(live_error());
        }
        Ok(())
    }

    /// (format id, expected size) for each stream, in download order.
    pub fn streams(&self) -> Vec<(String, Option<u64>)> {
        let pick =
            |exact: Option<f64>, approx: Option<f64>| exact.or(approx).filter(|v| *v > 0.0).map(|v| v as u64);
        match &self.fids {
            Some(fids) if !fids.is_empty() => fids
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let exact = self.sizes.as_ref().and_then(|s| s.get(i).copied().flatten());
                    let approx = self.approx.as_ref().and_then(|s| s.get(i).copied().flatten());
                    (f.clone(), pick(exact, approx))
                })
                .collect(),
            _ => vec![(
                self.format_id.clone().unwrap_or_default(),
                pick(self.size, self.size_approx),
            )],
        }
    }
}

/// One progress tick (see `PROGRESS_TEMPLATE`). Numbers may be floats or null.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct RawProgress {
    pub status: Option<String>,
    pub fmt: Option<String>,
    pub downloaded: Option<f64>,
    pub total: Option<f64>,
    pub estimate: Option<f64>,
    pub speed: Option<f64>,
    pub eta: Option<f64>,
}

/// One classified stdout line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Line {
    Start(Box<StartInfo>),
    Progress(RawProgress),
    File(String),
    /// Anything else on stdout.
    Other,
}

/// yt-dlp prints `NA` for missing fields even inside JSON templates; make that valid JSON.
fn fix_na(json: &str) -> String {
    json.replace(":NA,", ":null,").replace(":NA}", ":null}")
}

/// Classify one stdout line. Malformed marker lines are `Other`.
pub(crate) fn parse_line(line: &str) -> Line {
    let line = line.trim_end_matches(['\r', '\n']);
    if let Some(rest) = line.strip_prefix(START_MARKER) {
        return serde_json::from_str(&fix_na(rest))
            .map(|s| Line::Start(Box::new(s)))
            .unwrap_or(Line::Other);
    }
    if let Some(rest) = line.strip_prefix(PROGRESS_MARKER) {
        return serde_json::from_str(&fix_na(rest))
            .map(Line::Progress)
            .unwrap_or(Line::Other);
    }
    if let Some(rest) = line.strip_prefix(FILE_MARKER) {
        let path = serde_json::from_str::<String>(rest).unwrap_or_else(|_| rest.to_string());
        return Line::File(path);
    }
    Line::Other
}

/// Extensions accepted for plain file links. Anything else (a `.zip`, or
/// yt-dlp's `unknown_video` placeholder) is left to a future file downloader.
const MEDIA_EXTS: &[&str] = &[
    "mp4", "m4v", "mov", "webm", "mkv", "avi", "flv", "wmv", "mpg", "mpeg", "ts", "m2ts", "3gp", "ogv",
    "mp3", "m4a", "aac", "opus", "ogg", "oga", "wav", "flac", "aiff", "aif", "wma", "mka", "weba",
];

/// Whether a plain file link's extension is audio or video.
pub(crate) fn is_media_ext(ext: &str) -> bool {
    MEDIA_EXTS.iter().any(|m| m.eq_ignore_ascii_case(ext))
}

pub(crate) fn playlist_error() -> CoreError {
    CoreError::new(
        ErrorCode::PlaylistNotSupported,
        "this link is a playlist; start each entry from fetch_metadata's entries",
    )
}

pub(crate) fn not_media_error() -> CoreError {
    CoreError::new(
        ErrorCode::UnsupportedUrl,
        "this link is a plain file, not audio or video",
    )
}

pub(crate) fn live_error() -> CoreError {
    CoreError::new(ErrorCode::LiveStream, "live streams can't be downloaded yet")
}

fn s(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
}

fn f(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

fn u32_of(v: &Value, key: &str) -> Option<u32> {
    v.get(key)
        .and_then(Value::as_u64)
        .and_then(|x| u32::try_from(x).ok())
}

fn codec(v: &Value, key: &str) -> Option<String> {
    s(v, key).filter(|c| c != "none")
}

/// Parse `yt-dlp -J` output.
///
/// # Errors
/// `Unknown` for JSON that isn't an object; `UnsupportedUrl` for a plain file
/// link that isn't audio or video.
pub(crate) fn parse_media_info(v: &Value) -> Result<MediaInfo, CoreError> {
    if !v.is_object() {
        return Err(CoreError::new(
            ErrorCode::Unknown,
            "yt-dlp returned unexpected JSON",
        ));
    }
    if v.get("direct").and_then(Value::as_bool) == Some(true)
        && !is_media_ext(&s(v, "ext").unwrap_or_default())
    {
        return Err(not_media_error());
    }
    let is_playlist = matches!(
        v.get("_type").and_then(Value::as_str),
        Some("playlist" | "multi_video")
    );
    let webpage_url = s(v, "webpage_url")
        .or_else(|| s(v, "original_url"))
        .unwrap_or_default();

    let mut formats: Vec<MediaFormat> = v
        .get("formats")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_format).collect())
        .unwrap_or_default();
    // A single-file video may come without a formats array.
    if formats.is_empty() && !is_playlist && v.get("format_id").is_some() {
        formats.extend(parse_format(v));
    }

    let mut heights: Vec<u32> = formats
        .iter()
        .filter(|f| f.has_video)
        .filter_map(|f| f.height)
        .collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();

    let entries = if is_playlist {
        v.get("entries")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| {
                        let url = s(e, "webpage_url").or_else(|| s(e, "url"))?;
                        Some(PlaylistEntry {
                            id: s(e, "id"),
                            title: s(e, "title"),
                            url,
                            duration: f(e, "duration"),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let thumbnail = s(v, "thumbnail").or_else(|| {
        v.get("thumbnails")
            .and_then(Value::as_array)
            .and_then(|t| t.iter().rev().find_map(|x| s(x, "url")))
    });

    Ok(MediaInfo {
        kind: if is_playlist {
            MediaKind::Playlist
        } else {
            MediaKind::Video
        },
        id: s(v, "id"),
        title: s(v, "title"),
        uploader: s(v, "uploader").or_else(|| s(v, "channel")),
        duration: f(v, "duration"),
        thumbnail,
        webpage_url,
        extractor: s(v, "extractor_key").or_else(|| s(v, "extractor")),
        is_live: v.get("is_live").and_then(Value::as_bool).unwrap_or(false)
            || s(v, "live_status").as_deref() == Some("is_live"),
        formats,
        heights,
        entries,
        file: None,
    })
}

fn parse_format(v: &Value) -> Option<MediaFormat> {
    let format_id = s(v, "format_id")?;
    let ext = s(v, "ext").unwrap_or_default();
    let note = s(v, "format_note");
    // Storyboards are thumbnail sheets, not media.
    if ext == "mhtml" || note.as_deref().is_some_and(|n| n.contains("storyboard")) {
        return None;
    }
    let vcodec = codec(v, "vcodec");
    let acodec = codec(v, "acodec");
    // yt-dlp reports missing codec info as null; "none" means the stream is absent.
    let has_video =
        vcodec.is_some() || (v.get("vcodec").is_none_or(Value::is_null) && u32_of(v, "height").is_some());
    let has_audio = acodec.is_some() || (v.get("acodec").is_none_or(Value::is_null) && !has_video);
    let filesize = f(v, "filesize")
        .or_else(|| f(v, "filesize_approx"))
        .filter(|x| *x > 0.0)
        .map(|x| x as u64);
    Some(MediaFormat {
        format_id,
        ext,
        width: u32_of(v, "width"),
        height: u32_of(v, "height"),
        fps: f(v, "fps"),
        vcodec,
        acodec,
        has_video,
        has_audio,
        filesize,
        tbr: f(v, "tbr"),
        protocol: s(v, "protocol"),
        note,
    })
}

/// Turn yt-dlp's stderr into a `CoreError`. Uses the last `ERROR:` line.
pub(crate) fn classify_error(stderr: &[String], exit_code: Option<i32>) -> CoreError {
    let raw = stderr
        .iter()
        .rev()
        .find(|l| l.starts_with("ERROR:"))
        .cloned()
        .or_else(|| stderr.iter().rev().find(|l| !l.trim().is_empty()).cloned())
        .unwrap_or_else(|| {
            format!(
                "yt-dlp exited with code {}",
                exit_code.map_or("?".into(), |c| c.to_string())
            )
        });
    let message = clean_message(&raw);
    let all = stderr.join("\n").to_lowercase();
    let lower = raw.to_lowercase();

    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    let code = if has(&["unsupported url"]) {
        ErrorCode::UnsupportedUrl
    } else if has(&["no space left", "errno 28", "disk full"]) || all.contains("no space left on device") {
        ErrorCode::DiskFull
    } else if has(&[
        "requested format is not available",
        "requested format not available",
    ]) {
        ErrorCode::FormatUnavailable
    } else if has(&[
        "sign in to confirm",
        "login required",
        "requires authentication",
        "use --cookies",
        "--cookies-from-browser",
        "age-restricted",
        "confirm your age",
        "members-only",
        "join this channel",
        // A page account (`save_page_credentials`) the site refused.
        "unable to log in",
        "unable to login",
        "login failed",
        "wrong password",
        "incorrect password",
        "incorrect username",
        "invalid username or password",
        "bad username or password",
    ]) {
        ErrorCode::LoginRequired
    } else if has(&["is live", "premieres in", "live stream"]) {
        ErrorCode::LiveStream
    } else if has(&[
        "private video",
        "video unavailable",
        "this video is unavailable",
        "has been removed",
        "not available in your country",
        "no video formats found",
        "does not exist",
        "http error 404",
        "copyright",
    ]) {
        ErrorCode::Unavailable
    } else if has(&["http error 403", "forbidden"]) {
        ErrorCode::Forbidden
    } else if has(&[
        // Python's ssl module (urllib, requests), yt-dlp's own error class, curl.
        "certificate verify failed",
        "certificateverifyerror",
        "ssl certificate problem",
    ]) {
        ErrorCode::Certificate
    } else if has(&[
        "unable to download",
        "getaddrinfo",
        "name or service not known",
        "nodename nor servname",
        "timed out",
        "connection",
        "network is unreachable",
        "http error 5",
        "ssl",
        "temporary failure in name resolution",
    ]) {
        ErrorCode::Network
    } else {
        ErrorCode::Unknown
    };
    CoreError::new(code, message)
}

/// "ERROR: [youtube] abc123: Video unavailable" → "Video unavailable".
fn clean_message(line: &str) -> String {
    let mut m = line.trim().strip_prefix("ERROR:").unwrap_or(line).trim();
    if m.starts_with('[')
        && let Some(end) = m.find(']')
    {
        m = m[end + 1..].trim();
        // drop "<id>: " that follows the extractor tag
        if let Some(colon) = m.find(": ")
            && !m[..colon].contains(' ')
        {
            m = m[colon + 2..].trim();
        }
    }
    m.to_string()
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use rstest::rstest;

    use super::*;

    const TWO_STREAMS: &str = r#"GRAVIX_START {"format_id":"398+251","title":"Big \"Buck\" Bunny","id":"aqz","duration":635,"thumbnail":"https://i/x.webp","extractor":"Youtube","is_live":false,"playlist_index":NA,"n_entries":NA,"direct":NA,"ext":"mp4","filename":"/d/Big.mkv","fids":["398", "251"],"sizes":[69635267, 10206682],"approx":[69635210, 10206605],"size":NA,"size_approx":NA}"#;

    fn start(line: &str) -> StartInfo {
        match parse_line(line) {
            Line::Start(s) => *s,
            other => panic!("not a start line: {other:?}"),
        }
    }

    fn start_json(json: serde_json::Value) -> StartInfo {
        start(&format!("{START_MARKER}{json}"))
    }

    mod parse_line {
        use super::*;

        #[test]
        fn start_line_keeps_escaped_quotes_in_title() {
            assert_eq!(start(TWO_STREAMS).title.as_deref(), Some("Big \"Buck\" Bunny"));
        }

        #[test]
        fn start_line_turns_na_into_none() {
            assert_eq!(start(TWO_STREAMS).playlist_index, None);
        }

        #[test]
        fn progress_line_with_null_total_has_no_total() {
            let l = r#"GRAVIX_PROGRESS {"status":"downloading","fmt":"133","downloaded":3072,"total":null,"estimate":433081.7,"speed":1216589.73,"eta":0}"#;

            assert_matches!(
                parse_line(l),
                Line::Progress(RawProgress {
                    total: None,
                    estimate: Some(_),
                    ..
                })
            );
        }

        #[test]
        fn progress_line_tolerates_na_placeholders() {
            let l = r#"GRAVIX_PROGRESS {"status":"downloading","fmt":"133","downloaded":NA,"total":NA,"estimate":NA,"speed":NA,"eta":NA}"#;

            assert_matches!(parse_line(l), Line::Progress(_));
        }

        #[test]
        fn file_line_decodes_json_string() {
            assert_eq!(
                parse_line(r#"GRAVIX_FILE "/d/a \"b\".mp4""#),
                Line::File("/d/a \"b\".mp4".into())
            );
        }

        #[test]
        fn file_line_accepts_plain_path() {
            assert_eq!(
                parse_line("GRAVIX_FILE /d/plain.mp4"),
                Line::File("/d/plain.mp4".into())
            );
        }

        #[test]
        fn malformed_marker_line_is_other() {
            assert_eq!(parse_line("GRAVIX_PROGRESS {not json"), Line::Other);
        }

        #[test]
        fn yt_dlp_chatter_is_other() {
            assert_eq!(parse_line("[download] 10%"), Line::Other);
        }
    }

    mod streams {
        use super::*;

        #[test]
        fn two_stream_start_lists_each_with_exact_size() {
            assert_eq!(
                start(TWO_STREAMS).streams(),
                vec![("398".into(), Some(69_635_267)), ("251".into(), Some(10_206_682))]
            );
        }

        #[test]
        fn single_stream_falls_back_to_approx_size() {
            let s = start_json(
                serde_json::json!({"format_id": "18", "fids": null, "size": null, "size_approx": 1234.5}),
            );

            assert_eq!(s.streams(), vec![("18".into(), Some(1234))]);
        }

        #[test]
        fn empty_fids_means_single_stream() {
            let s = start_json(serde_json::json!({"format_id": "mp4", "fids": [], "size": 10}));

            assert_eq!(s.streams(), vec![("mp4".into(), Some(10))]);
        }

        #[test]
        fn zero_size_counts_as_unknown() {
            let s = start_json(serde_json::json!({"format_id": "18", "size": 0}));

            assert_eq!(s.streams(), vec![("18".into(), None)]);
        }
    }

    mod check {
        use super::*;

        #[test]
        fn accepts_a_normal_video() {
            assert_eq!(start(TWO_STREAMS).check(), Ok(()));
        }

        #[test]
        fn rejects_playlist_with_two_entries() {
            let s = start_json(serde_json::json!({"n_entries": 2}));

            assert_matches!(
                s.check(),
                Err(CoreError {
                    code: ErrorCode::PlaylistNotSupported,
                    ..
                })
            );
        }

        #[test]
        fn accepts_playlist_with_one_entry() {
            let s = start_json(serde_json::json!({"n_entries": 1}));

            assert_eq!(s.check(), Ok(()));
        }

        #[test]
        fn rejects_direct_link_with_unknown_extension() {
            let s = start_json(serde_json::json!({"direct": true, "ext": "unknown_video"}));

            assert_matches!(
                s.check(),
                Err(CoreError {
                    code: ErrorCode::UnsupportedUrl,
                    ..
                })
            );
        }

        #[test]
        fn accepts_direct_mp4_link() {
            let s = start_json(serde_json::json!({"direct": true, "ext": "mp4"}));

            assert_eq!(s.check(), Ok(()));
        }

        #[test]
        fn ignores_extension_when_not_direct() {
            let s = start_json(serde_json::json!({"direct": null, "ext": "unknown_video"}));

            assert_eq!(s.check(), Ok(()));
        }

        #[test]
        fn rejects_live_stream() {
            let s = start_json(serde_json::json!({"is_live": true}));

            assert_matches!(
                s.check(),
                Err(CoreError {
                    code: ErrorCode::LiveStream,
                    ..
                })
            );
        }
    }

    mod is_media_ext {
        use super::*;

        #[rstest]
        fn accepts_every_listed_extension(
            #[values(
                "mp4", "m4v", "mov", "webm", "mkv", "avi", "flv", "wmv", "mpg", "mpeg", "ts", "m2ts", "3gp",
                "ogv", "mp3", "m4a", "aac", "opus", "ogg", "oga", "wav", "flac", "aiff", "aif", "wma", "mka",
                "weba"
            )]
            ext: &str,
        ) {
            assert!(is_media_ext(ext));
        }

        #[test]
        fn ignores_case() {
            assert!(is_media_ext("MP4"));
        }

        #[rstest]
        #[case("unknown_video")]
        #[case("zip")]
        #[case("dmg")]
        #[case("")]
        #[case("mp")]
        fn rejects_non_media(#[case] ext: &str) {
            assert!(!is_media_ext(ext));
        }
    }

    mod parse_media_info {
        use super::*;

        fn fixture() -> MediaInfo {
            let v: Value = serde_json::from_str(include_str!("../../tests/fixtures/video.json")).unwrap();
            parse_media_info(&v).unwrap()
        }

        #[test]
        fn video_fixture_is_a_video() {
            assert_eq!(fixture().kind, MediaKind::Video);
        }

        #[test]
        fn video_fixture_has_title() {
            assert_eq!(fixture().title.as_deref(), Some("Me at the zoo"));
        }

        #[test]
        fn video_fixture_drops_storyboards() {
            assert!(fixture().formats.iter().all(|f| f.ext != "mhtml"));
        }

        #[test]
        fn video_fixture_has_video_only_format() {
            assert!(fixture().formats.iter().any(|f| f.has_video && !f.has_audio));
        }

        #[test]
        fn video_fixture_has_audio_only_format() {
            assert!(fixture().formats.iter().any(|f| f.has_audio && !f.has_video));
        }

        #[test]
        fn video_fixture_lists_highest_height_first() {
            assert_eq!(fixture().heights.first(), Some(&240));
        }

        #[test]
        fn flat_playlist_keeps_entries_with_urls() {
            let v = serde_json::json!({
                "_type": "playlist", "id": "PL1", "title": "My list", "webpage_url": "https://y/p?list=PL1",
                "entries": [
                    {"_type": "url", "id": "a", "title": "A", "url": "https://y/watch?v=a", "duration": 10.0},
                    {"_type": "url", "id": "b", "title": "B", "url": "https://y/watch?v=b"},
                    {"_type": "url", "id": "c"}
                ]
            });

            let m = parse_media_info(&v).unwrap();

            assert_eq!(
                m.entries.iter().map(|e| e.url.as_str()).collect::<Vec<_>>(),
                ["https://y/watch?v=a", "https://y/watch?v=b"]
            );
        }

        #[test]
        fn single_file_without_formats_array_yields_one_format() {
            let v = serde_json::json!({"id": "x", "title": "T", "format_id": "0", "ext": "mp4", "webpage_url": "https://h/page"});

            assert_eq!(parse_media_info(&v).unwrap().formats.len(), 1);
        }

        #[test]
        fn live_status_marks_live() {
            let v = serde_json::json!({"id": "x", "live_status": "is_live"});

            assert!(parse_media_info(&v).unwrap().is_live);
        }

        #[test]
        fn direct_zip_link_is_unsupported() {
            let v = serde_json::json!({"id": "f", "direct": true, "ext": "unknown_video", "format_id": "0"});

            assert_matches!(
                parse_media_info(&v),
                Err(CoreError {
                    code: ErrorCode::UnsupportedUrl,
                    ..
                })
            );
        }

        #[test]
        fn direct_mp4_link_is_accepted() {
            let v = serde_json::json!({"id": "f", "direct": true, "ext": "mp4", "format_id": "0"});

            assert_matches!(parse_media_info(&v), Ok(_));
        }

        #[test]
        fn non_object_is_rejected() {
            assert_matches!(
                parse_media_info(&serde_json::json!([])),
                Err(CoreError {
                    code: ErrorCode::Unknown,
                    ..
                })
            );
        }
    }

    mod classify_error {
        use super::*;

        fn err(lines: &[&str]) -> CoreError {
            classify_error(
                &lines.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
                Some(1),
            )
        }

        #[rstest]
        #[case::unsupported(
            "ERROR: Unsupported URL: https://example.com/file.zip",
            ErrorCode::UnsupportedUrl
        )]
        #[case::private(
            "ERROR: [youtube] abc: Private video. Sign in if you've been granted access to this video",
            ErrorCode::Unavailable
        )]
        #[case::unavailable("ERROR: [youtube] abc: Video unavailable", ErrorCode::Unavailable)]
        #[case::bot_check(
            "ERROR: [youtube] abc: Sign in to confirm you’re not a bot. Use --cookies-from-browser or --cookies",
            ErrorCode::LoginRequired
        )]
        #[case::live(
            "ERROR: [youtube] abc: This live event will begin in 3 hours.",
            ErrorCode::LiveStream
        )]
        #[case::dns(
            "ERROR: [generic] Unable to download webpage: <urlopen error [Errno 8] nodename nor servname provided, or not known>",
            ErrorCode::Network
        )]
        #[case::forbidden(
            "ERROR: unable to download video data: HTTP Error 403: Forbidden",
            ErrorCode::Forbidden
        )]
        #[case::format(
            "ERROR: [youtube] abc: Requested format is not available. Use --list-formats",
            ErrorCode::FormatUnavailable
        )]
        #[case::disk(
            "ERROR: unable to write data: [Errno 28] No space left on device",
            ErrorCode::DiskFull
        )]
        #[case::cert_urllib(
            "ERROR: [generic] Unable to download webpage: <urlopen error [SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed: self-signed certificate (_ssl.c:1006)>",
            ErrorCode::Certificate
        )]
        #[case::cert_class(
            "ERROR: [generic] Unable to download webpage: (caused by CertificateVerifyError('hostname mismatch'))",
            ErrorCode::Certificate
        )]
        #[case::cert_curl(
            "ERROR: [generic] Unable to download webpage: curl: (60) SSL certificate problem: certificate has expired",
            ErrorCode::Certificate
        )]
        #[case::other("ERROR: something odd", ErrorCode::Unknown)]
        fn maps_error_line(#[case] line: &str, #[case] code: ErrorCode) {
            assert_eq!(err(&[line]).code, code);
        }

        /// One case per keyword, so dropping any keyword fails a test.
        #[rstest]
        #[case("unsupported url", ErrorCode::UnsupportedUrl)]
        #[case("no space left", ErrorCode::DiskFull)]
        #[case("errno 28", ErrorCode::DiskFull)]
        #[case("disk full", ErrorCode::DiskFull)]
        #[case("requested format is not available", ErrorCode::FormatUnavailable)]
        #[case("requested format not available", ErrorCode::FormatUnavailable)]
        #[case("sign in to confirm", ErrorCode::LoginRequired)]
        #[case("login required", ErrorCode::LoginRequired)]
        #[case("requires authentication", ErrorCode::LoginRequired)]
        #[case("use --cookies for auth", ErrorCode::LoginRequired)]
        #[case("pass --cookies-from-browser", ErrorCode::LoginRequired)]
        #[case("age-restricted", ErrorCode::LoginRequired)]
        #[case("confirm your age", ErrorCode::LoginRequired)]
        #[case("members-only", ErrorCode::LoginRequired)]
        #[case("join this channel", ErrorCode::LoginRequired)]
        #[case("unable to log in", ErrorCode::LoginRequired)]
        #[case("unable to login: x", ErrorCode::LoginRequired)]
        #[case("login failed", ErrorCode::LoginRequired)]
        #[case("wrong password", ErrorCode::LoginRequired)]
        #[case("incorrect password", ErrorCode::LoginRequired)]
        #[case("incorrect username", ErrorCode::LoginRequired)]
        #[case("invalid username or password", ErrorCode::LoginRequired)]
        #[case("bad username or password", ErrorCode::LoginRequired)]
        #[case("is live", ErrorCode::LiveStream)]
        #[case("premieres in 2 days", ErrorCode::LiveStream)]
        #[case("live stream", ErrorCode::LiveStream)]
        #[case("private video", ErrorCode::Unavailable)]
        #[case("video unavailable", ErrorCode::Unavailable)]
        #[case("this video is unavailable", ErrorCode::Unavailable)]
        #[case("has been removed", ErrorCode::Unavailable)]
        #[case("not available in your country", ErrorCode::Unavailable)]
        #[case("no video formats found", ErrorCode::Unavailable)]
        #[case("does not exist", ErrorCode::Unavailable)]
        #[case("http error 404", ErrorCode::Unavailable)]
        #[case("copyright", ErrorCode::Unavailable)]
        #[case("http error 403", ErrorCode::Forbidden)]
        #[case("forbidden", ErrorCode::Forbidden)]
        #[case("unable to download", ErrorCode::Network)]
        #[case("getaddrinfo failed", ErrorCode::Network)]
        #[case("name or service not known", ErrorCode::Network)]
        #[case("nodename nor servname", ErrorCode::Network)]
        #[case("timed out", ErrorCode::Network)]
        #[case("connection reset", ErrorCode::Network)]
        #[case("network is unreachable", ErrorCode::Network)]
        #[case("http error 503", ErrorCode::Network)]
        #[case("ssl handshake", ErrorCode::Network)]
        #[case("temporary failure in name resolution", ErrorCode::Network)]
        fn maps_keyword(#[case] keyword: &str, #[case] code: ErrorCode) {
            assert_eq!(
                err(&[&format!("ERROR: [x] id1: {}", keyword.to_uppercase())]).code,
                code
            );
        }

        #[test]
        fn disk_full_on_an_earlier_line_wins_over_last_error() {
            let e = err(&["OSError: No space left on device", "ERROR: something odd"]);

            assert_eq!(e.code, ErrorCode::DiskFull);
        }

        #[test]
        fn strips_prefix_extractor_and_id() {
            assert_eq!(
                err(&["ERROR: [youtube] jNQXAC9IVRw: Video unavailable"]).message,
                "Video unavailable"
            );
        }

        #[test]
        fn last_error_line_wins() {
            let e = err(&[
                "WARNING: x",
                "ERROR: [youtube] abc: first",
                "ERROR: [youtube] abc: second",
            ]);

            assert_eq!(e.message, "second");
        }

        #[test]
        fn empty_stderr_mentions_exit_code() {
            assert!(err(&[]).message.contains("exited with code 1"));
        }
    }
}
