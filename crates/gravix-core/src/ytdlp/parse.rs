//! Parsing yt-dlp output: our marker lines, `-J` metadata, and error text.

use serde::Deserialize;
use serde_json::Value;

use super::args::{FILE_MARKER, PROGRESS_MARKER, START_MARKER};
use crate::error::{CoreError, ErrorCode};
use crate::model::{MediaFormat, MediaInfo, MediaKind, PlaylistEntry};

/// Printed once just before a download starts (see `START_TEMPLATE`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct StartInfo {
    pub format_id: Option<String>,
    pub title: Option<String>,
    pub id: Option<String>,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    pub extractor: Option<String>,
    pub is_live: Option<bool>,
    pub playlist_index: Option<u64>,
    pub filename: Option<String>,
    /// Format ids of the separately downloaded streams (video+audio); empty for single-file formats.
    pub fids: Option<Vec<String>>,
    pub sizes: Option<Vec<Option<f64>>>,
    pub approx: Option<Vec<Option<f64>>>,
    pub size: Option<f64>,
    pub size_approx: Option<f64>,
}

impl StartInfo {
    /// (format id, expected size) for each stream, in download order.
    pub fn streams(&self) -> Vec<(String, Option<u64>)> {
        let pick = |exact: Option<f64>, approx: Option<f64>| exact.or(approx).filter(|v| *v > 0.0).map(|v| v as u64);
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
            _ => vec![(self.format_id.clone().unwrap_or_default(), pick(self.size, self.size_approx))],
        }
    }
}

/// One progress tick (see `PROGRESS_TEMPLATE`). Numbers may be floats or null.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct RawProgress {
    pub status: Option<String>,
    pub fmt: Option<String>,
    pub downloaded: Option<f64>,
    pub total: Option<f64>,
    pub estimate: Option<f64>,
    pub speed: Option<f64>,
    pub eta: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Line {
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

pub fn parse_line(line: &str) -> Line {
    let line = line.trim_end_matches(['\r', '\n']);
    if let Some(rest) = line.strip_prefix(START_MARKER) {
        return serde_json::from_str(&fix_na(rest)).map(|s| Line::Start(Box::new(s))).unwrap_or(Line::Other);
    }
    if let Some(rest) = line.strip_prefix(PROGRESS_MARKER) {
        return serde_json::from_str(&fix_na(rest)).map(Line::Progress).unwrap_or(Line::Other);
    }
    if let Some(rest) = line.strip_prefix(FILE_MARKER) {
        let path = serde_json::from_str::<String>(rest).unwrap_or_else(|_| rest.to_string());
        return Line::File(path);
    }
    Line::Other
}

fn s(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).filter(|x| !x.is_empty()).map(str::to_string)
}

fn f(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

fn u32_of(v: &Value, key: &str) -> Option<u32> {
    v.get(key).and_then(Value::as_u64).map(|x| x as u32)
}

fn codec(v: &Value, key: &str) -> Option<String> {
    s(v, key).filter(|c| c != "none")
}

/// Parse `yt-dlp -J` output.
pub fn parse_media_info(v: &Value) -> Result<MediaInfo, CoreError> {
    if !v.is_object() {
        return Err(CoreError::new(ErrorCode::Unknown, "yt-dlp returned unexpected JSON"));
    }
    let is_playlist = matches!(v.get("_type").and_then(Value::as_str), Some("playlist" | "multi_video"));
    let webpage_url = s(v, "webpage_url").or_else(|| s(v, "original_url")).unwrap_or_default();

    let mut formats: Vec<MediaFormat> = v
        .get("formats")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_format).collect())
        .unwrap_or_default();
    // A single-file video may come without a formats array.
    if formats.is_empty() && !is_playlist && v.get("format_id").is_some() {
        formats.extend(parse_format(v));
    }

    let mut heights: Vec<u32> = formats.iter().filter(|f| f.has_video).filter_map(|f| f.height).collect();
    heights.sort_unstable_by(|a, b| b.cmp(a));
    heights.dedup();

    let entries = if is_playlist {
        v.get("entries")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| {
                        let url = s(e, "webpage_url").or_else(|| s(e, "url"))?;
                        Some(PlaylistEntry { id: s(e, "id"), title: s(e, "title"), url, duration: f(e, "duration") })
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
        kind: if is_playlist { MediaKind::Playlist } else { MediaKind::Video },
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
    let has_video = vcodec.is_some() || (v.get("vcodec").is_none_or(Value::is_null) && u32_of(v, "height").is_some());
    let has_audio = acodec.is_some() || (v.get("acodec").is_none_or(Value::is_null) && !has_video);
    let filesize = f(v, "filesize").or_else(|| f(v, "filesize_approx")).filter(|x| *x > 0.0).map(|x| x as u64);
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
pub fn classify_error(stderr: &[String], exit_code: Option<i32>) -> CoreError {
    let error_line = stderr.iter().rev().find(|l| l.starts_with("ERROR:")).cloned();
    let raw = error_line
        .clone()
        .or_else(|| stderr.iter().rev().find(|l| !l.trim().is_empty()).cloned())
        .unwrap_or_else(|| format!("yt-dlp exited with code {}", exit_code.map_or("?".into(), |c| c.to_string())));
    let message = clean_message(&raw);
    let all = stderr.join("\n").to_lowercase();
    let lower = raw.to_lowercase();

    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    let code = if has(&["unsupported url"]) {
        ErrorCode::UnsupportedUrl
    } else if has(&["no space left", "errno 28", "disk full"]) || all.contains("no space left on device") {
        ErrorCode::DiskFull
    } else if has(&["requested format is not available", "requested format not available"]) {
        ErrorCode::FormatUnavailable
    } else if has(&["sign in to confirm", "login required", "requires authentication", "use --cookies", "--cookies-from-browser", "age-restricted", "confirm your age", "members-only", "join this channel"]) {
        ErrorCode::LoginRequired
    } else if has(&["this live event", "is live", "premieres in", "live stream"]) {
        ErrorCode::LiveStream
    } else if has(&["private video", "video unavailable", "this video is unavailable", "has been removed", "not available in your country", "no video formats found", "does not exist", "http error 404", "copyright"]) {
        ErrorCode::Unavailable
    } else if has(&["http error 403", "forbidden"]) {
        ErrorCode::Forbidden
    } else if has(&["unable to download", "getaddrinfo", "name or service not known", "nodename nor servname", "timed out", "connection", "network is unreachable", "http error 5", "ssl", "temporary failure in name resolution"]) {
        ErrorCode::Network
    } else {
        ErrorCode::Unknown
    };
    CoreError::new(code, message)
}

/// "ERROR: [youtube] abc123: Video unavailable" → "Video unavailable".
fn clean_message(line: &str) -> String {
    let mut m = line.trim().strip_prefix("ERROR:").unwrap_or(line).trim();
    if m.starts_with('[') {
        if let Some(end) = m.find(']') {
            m = m[end + 1..].trim();
            // drop "<id>: " that follows the extractor tag
            if let Some(colon) = m.find(": ") {
                if !m[..colon].contains(' ') {
                    m = m[colon + 2..].trim();
                }
            }
        }
    }
    m.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_start_line_with_two_streams() {
        let l = r#"GRAVIX_START {"format_id":"398+251","title":"Big \"Buck\" Bunny","id":"aqz","duration":635,"thumbnail":"https://i/x.webp","extractor":"Youtube","is_live":false,"playlist_index":NA,"filename":"/d/Big.mkv","fids":["398", "251"],"sizes":[69635267, 10206682],"approx":[69635210, 10206605],"size":NA,"size_approx":NA}"#;
        let Line::Start(s) = parse_line(l) else { panic!("not a start line") };
        assert_eq!(s.title.as_deref(), Some("Big \"Buck\" Bunny"));
        assert_eq!(s.playlist_index, None);
        assert_eq!(s.streams(), vec![("398".into(), Some(69635267)), ("251".into(), Some(10206682))]);
    }

    #[test]
    fn start_line_single_stream_uses_approx_size() {
        let l = r#"GRAVIX_START {"format_id":"18","title":"t","id":"x","duration":null,"thumbnail":null,"extractor":"Vimeo","is_live":null,"playlist_index":null,"filename":"/d/t.mp4","fids":null,"sizes":null,"approx":null,"size":null,"size_approx":1234.5}"#;
        let Line::Start(s) = parse_line(l) else { panic!() };
        assert_eq!(s.streams(), vec![("18".into(), Some(1234))]);
    }

    #[test]
    fn parses_progress_with_nulls_and_floats() {
        let l = r#"GRAVIX_PROGRESS {"status":"downloading","fmt":"133","downloaded":3072,"total":null,"estimate":433081.7,"speed":1216589.73,"eta":0}"#;
        let Line::Progress(p) = parse_line(l) else { panic!() };
        assert_eq!(p.fmt.as_deref(), Some("133"));
        assert_eq!(p.total, None);
        assert_eq!(p.estimate, Some(433081.7));
        // NA placeholders (older yt-dlp) are tolerated
        let l = r#"GRAVIX_PROGRESS {"status":"downloading","fmt":"133","downloaded":NA,"total":NA,"estimate":NA,"speed":NA,"eta":NA}"#;
        assert!(matches!(parse_line(l), Line::Progress(_)));
    }

    #[test]
    fn parses_file_line_json_and_plain() {
        assert_eq!(parse_line(r#"GRAVIX_FILE "/d/a \"b\".mp4""#), Line::File("/d/a \"b\".mp4".into()));
        assert_eq!(parse_line("GRAVIX_FILE /d/plain.mp4"), Line::File("/d/plain.mp4".into()));
        assert_eq!(parse_line("[download] 10%"), Line::Other);
    }

    #[test]
    fn parses_video_metadata_fixture() {
        let v: Value = serde_json::from_str(include_str!("../../tests/fixtures/video.json")).unwrap();
        let m = parse_media_info(&v).unwrap();
        assert_eq!(m.kind, MediaKind::Video);
        assert_eq!(m.title.as_deref(), Some("Me at the zoo"));
        assert_eq!(m.id.as_deref(), Some("jNQXAC9IVRw"));
        assert!(!m.is_live);
        assert!(!m.formats.is_empty());
        assert!(m.formats.iter().all(|f| f.ext != "mhtml"), "storyboards filtered");
        assert!(m.formats.iter().any(|f| f.has_video && !f.has_audio));
        assert!(m.formats.iter().any(|f| f.has_audio && !f.has_video));
        assert_eq!(m.heights.first(), Some(&240));
        assert!(m.entries.is_empty());
    }

    #[test]
    fn parses_flat_playlist() {
        let v = serde_json::json!({
            "_type": "playlist", "id": "PL1", "title": "My list", "webpage_url": "https://y/p?list=PL1",
            "entries": [
                {"_type": "url", "id": "a", "title": "A", "url": "https://y/watch?v=a", "duration": 10.0},
                {"_type": "url", "id": "b", "title": "B", "url": "https://y/watch?v=b"},
                {"_type": "url", "id": "c"}
            ]
        });
        let m = parse_media_info(&v).unwrap();
        assert_eq!(m.kind, MediaKind::Playlist);
        assert_eq!(m.entries.len(), 2);
        assert_eq!(m.entries[0].url, "https://y/watch?v=a");
        assert!(m.formats.is_empty());
    }

    #[test]
    fn single_file_without_formats_array() {
        let v = serde_json::json!({"id": "x", "title": "T", "format_id": "0", "ext": "mp4", "url": "https://h/x.mp4", "webpage_url": "https://h/page"});
        let m = parse_media_info(&v).unwrap();
        assert_eq!(m.formats.len(), 1);
        assert!(m.formats[0].has_audio || m.formats[0].has_video);
    }

    fn err(lines: &[&str]) -> CoreError {
        classify_error(&lines.iter().map(|s| s.to_string()).collect::<Vec<_>>(), Some(1))
    }

    #[test]
    fn classifies_errors() {
        use ErrorCode::*;
        let cases: &[(&str, ErrorCode)] = &[
            ("ERROR: Unsupported URL: https://example.com/file.zip", UnsupportedUrl),
            ("ERROR: [youtube] abc: Private video. Sign in if you've been granted access to this video", Unavailable),
            ("ERROR: [youtube] abc: Video unavailable", Unavailable),
            ("ERROR: [youtube] abc: Sign in to confirm you’re not a bot. Use --cookies-from-browser or --cookies", LoginRequired),
            ("ERROR: [youtube] abc: This live event will begin in 3 hours.", LiveStream),
            ("ERROR: [generic] Unable to download webpage: <urlopen error [Errno 8] nodename nor servname provided, or not known>", Network),
            ("ERROR: unable to download video data: HTTP Error 403: Forbidden", Forbidden),
            ("ERROR: [youtube] abc: Requested format is not available. Use --list-formats", FormatUnavailable),
            ("ERROR: unable to write data: [Errno 28] No space left on device", DiskFull),
            ("ERROR: something odd", Unknown),
        ];
        for (line, code) in cases {
            assert_eq!(err(&[line]).code, *code, "{line}");
        }
    }

    #[test]
    fn error_message_is_cleaned_and_last_error_wins() {
        let e = err(&["WARNING: x", "ERROR: [youtube] abc: first", "ERROR: [youtube] jNQXAC9IVRw: Video unavailable"]);
        assert_eq!(e.message, "Video unavailable");
        let e = err(&[]);
        assert_eq!(e.code, ErrorCode::Unknown);
        assert!(e.message.contains("exited with code 1"));
    }
}
