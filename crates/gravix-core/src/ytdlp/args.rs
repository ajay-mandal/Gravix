//! Building yt-dlp argument vectors. Always an argv array (never a shell
//! string), always `--ignore-config`, and the URL always after `--`.

use std::path::Path;

use crate::model::{AudioFormat, FormatChoice};
use crate::tools::ToolPaths;

pub const START_MARKER: &str = "GRAVIX_START ";
pub const PROGRESS_MARKER: &str = "GRAVIX_PROGRESS ";
pub const FILE_MARKER: &str = "GRAVIX_FILE ";

/// Printed once per download, just before bytes flow. `%(...)j` = JSON-encoded.
const START_TEMPLATE: &str = concat!(
    "before_dl:GRAVIX_START {",
    r#""format_id":%(format_id)j,"title":%(title)j,"id":%(id)j,"duration":%(duration)j,"#,
    r#""thumbnail":%(thumbnail)j,"extractor":%(extractor_key)j,"is_live":%(is_live)j,"#,
    r#""playlist_index":%(playlist_index)j,"filename":%(filename)j,"#,
    r#""fids":%(requested_formats.:.format_id)j,"sizes":%(requested_formats.:.filesize)j,"#,
    r#""approx":%(requested_formats.:.filesize_approx)j,"size":%(filesize)j,"size_approx":%(filesize_approx)j}"#
);

/// One JSON line per progress tick.
const PROGRESS_TEMPLATE: &str = concat!(
    "download:GRAVIX_PROGRESS {",
    r#""status":%(progress.status)j,"fmt":%(info.format_id)j,"#,
    r#""downloaded":%(progress.downloaded_bytes|null)s,"total":%(progress.total_bytes|null)s,"#,
    r#""estimate":%(progress.total_bytes_estimate|null)s,"speed":%(progress.speed|null)s,"#,
    r#""eta":%(progress.eta|null)s}"#
);

const FILE_TEMPLATE: &str = "after_move:GRAVIX_FILE %(filepath)j";

/// Options shared by metadata and download runs.
fn common(tools: &ToolPaths, cookies_from_browser: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = [
        "--ignore-config",
        "--no-update",
        "--color",
        "never",
        "--socket-timeout",
        "30",
        "--retries",
        "10",
        "--fragment-retries",
        "10",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(ffmpeg) = &tools.ffmpeg {
        a.push("--ffmpeg-location".into());
        a.push(ffmpeg.to_string_lossy().into_owned());
    }
    if let Some(deno) = &tools.deno {
        a.push("--js-runtimes".into());
        a.push(format!("deno:{}", deno.to_string_lossy()));
    }
    if let Some(browser) = cookies_from_browser.filter(|b| !b.trim().is_empty()) {
        a.push("--cookies-from-browser".into());
        a.push(browser.trim().to_string());
    }
    a
}

/// `yt-dlp -J`: metadata only. Playlists are listed flat (no per-entry extraction);
/// a watch URL that also carries a playlist id returns just the video.
pub fn metadata_args(url: &str, tools: &ToolPaths, cookies_from_browser: Option<&str>) -> Vec<String> {
    let mut a = common(tools, cookies_from_browser);
    a.extend(["-J", "--flat-playlist", "--no-playlist", "--", url].map(String::from));
    a
}

/// Everything needed to (re)start one download.
pub struct DownloadSpec<'a> {
    pub url: &'a str,
    pub format: &'a FormatChoice,
    /// Concrete format from a previous run; used instead of the selector so a
    /// resume continues the same streams.
    pub resolved_format: Option<&'a str>,
    pub output_dir: &'a Path,
    pub temp_dir: &'a Path,
    pub filename: Option<&'a str>,
    pub cookies_from_browser: Option<&'a str>,
}

pub fn download_args(spec: &DownloadSpec<'_>, tools: &ToolPaths) -> Vec<String> {
    let mut a = common(tools, spec.cookies_from_browser);
    let sel = selector(spec.format);
    let format = spec.resolved_format.map(str::to_string).unwrap_or(sel.format);
    a.extend(["-f".to_string(), format]);
    a.extend(sel.extra);
    a.extend(
        [
            "--no-playlist",
            "--playlist-items",
            "1",
            "--no-mtime",
            "--newline",
            "--progress",
            "--progress-template",
            PROGRESS_TEMPLATE,
            "--print",
            START_TEMPLATE,
            "--print",
            FILE_TEMPLATE,
        ]
        .map(String::from),
    );
    a.push("-P".into());
    a.push(format!("home:{}", spec.output_dir.to_string_lossy()));
    a.push("-P".into());
    a.push(format!("temp:{}", spec.temp_dir.to_string_lossy()));
    a.push("-o".into());
    a.push(output_template(spec.filename));
    a.push("--".into());
    a.push(spec.url.to_string());
    a
}

/// yt-dlp output template. User-supplied names are sanitized and `%` escaped.
pub fn output_template(filename: Option<&str>) -> String {
    match filename.map(sanitize_filename).filter(|n| !n.is_empty()) {
        Some(name) => format!("{}.%(ext)s", name.replace('%', "%%")),
        // Title capped at 150 bytes; the id avoids collisions between same-titled videos.
        None => "%(title).150B [%(id)s].%(ext)s".to_string(),
    }
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    // Keep well under the 255-byte file-name limit, on a char boundary.
    let mut end = trimmed.len().min(200);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_string()
}

pub struct Selector {
    pub format: String,
    pub extra: Vec<String>,
}

/// Map a `FormatChoice` to a yt-dlp `-f` selector plus post-processing options.
pub fn selector(choice: &FormatChoice) -> Selector {
    let merge = |fmt: &str| vec!["--merge-output-format".to_string(), fmt.to_string()];
    match choice {
        FormatChoice::Default => Selector {
            // H.264 + AAC first (plays in QuickTime), then any MP4, then anything.
            format: "bv*[ext=mp4][vcodec^=avc1]+ba[ext=m4a]/b[ext=mp4]/bv*+ba/b".into(),
            extra: merge("mp4"),
        },
        FormatChoice::Best => Selector { format: "bv*+ba/b".into(), extra: merge("mp4/mkv") },
        FormatChoice::MaxHeight { height } => Selector {
            format: format!(
                "bv*[height<={h}][ext=mp4][vcodec^=avc1]+ba[ext=m4a]/b[height<={h}][ext=mp4]/bv*[height<={h}]+ba/b[height<={h}]/w",
                h = height
            ),
            extra: merge("mp4/mkv"),
        },
        FormatChoice::AudioOnly { format } => match format {
            AudioFormat::Best => Selector { format: "ba/b".into(), extra: vec![] },
            AudioFormat::M4a => Selector {
                format: "ba[ext=m4a]/ba/b".into(),
                extra: ["-x", "--audio-format", "m4a"].map(String::from).to_vec(),
            },
            AudioFormat::Mp3 => Selector {
                format: "ba/b".into(),
                extra: ["-x", "--audio-format", "mp3", "--audio-quality", "0"].map(String::from).to_vec(),
            },
        },
        FormatChoice::FormatId { id } => Selector { format: id.clone(), extra: merge("mp4/mkv") },
    }
}

/// Whether a choice needs ffmpeg (merging separate streams or converting audio).
pub fn needs_ffmpeg(choice: &FormatChoice) -> bool {
    match choice {
        FormatChoice::AudioOnly { format: AudioFormat::Best } => false,
        FormatChoice::FormatId { id } => id.contains('+'),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tools() -> ToolPaths {
        ToolPaths {
            yt_dlp: Some("/x/yt-dlp".into()),
            ffmpeg: Some("/opt/homebrew/bin/ffmpeg".into()),
            deno: Some("/opt/homebrew/bin/deno".into()),
        }
    }

    fn after<'a>(a: &'a [String], flag: &str) -> Option<&'a str> {
        a.iter().position(|x| x == flag).map(|i| a[i + 1].as_str())
    }

    #[test]
    fn url_is_last_and_after_double_dash() {
        let a = metadata_args("https://e.com/-v", &tools(), None);
        assert_eq!(a[a.len() - 2], "--");
        assert_eq!(a.last().unwrap(), "https://e.com/-v");
        assert!(a.contains(&"--ignore-config".to_string()));
        assert_eq!(after(&a, "--js-runtimes"), Some("deno:/opt/homebrew/bin/deno"));
        assert_eq!(after(&a, "--ffmpeg-location"), Some("/opt/homebrew/bin/ffmpeg"));
    }

    #[test]
    fn optional_tools_are_omitted() {
        let t = ToolPaths { yt_dlp: Some("/x/yt-dlp".into()), ..Default::default() };
        let a = metadata_args("https://e.com", &t, None);
        assert!(!a.contains(&"--js-runtimes".to_string()));
        assert!(!a.contains(&"--ffmpeg-location".to_string()));
    }

    #[test]
    fn cookies_from_browser_is_passed() {
        let a = metadata_args("https://e.com", &tools(), Some("chrome"));
        assert_eq!(after(&a, "--cookies-from-browser"), Some("chrome"));
        let a = metadata_args("https://e.com", &tools(), Some("  "));
        assert!(!a.contains(&"--cookies-from-browser".to_string()));
    }

    #[test]
    fn download_uses_resolved_format_on_resume() {
        let (out, tmp) = (PathBuf::from("/out"), PathBuf::from("/tmp/x"));
        let spec = DownloadSpec {
            url: "https://e.com/v",
            format: &FormatChoice::Default,
            resolved_format: Some("137+140"),
            output_dir: &out,
            temp_dir: &tmp,
            filename: None,
            cookies_from_browser: None,
        };
        let a = download_args(&spec, &tools());
        assert_eq!(after(&a, "-f"), Some("137+140"));
        assert_eq!(after(&a, "--merge-output-format"), Some("mp4"));
        assert!(a.contains(&"home:/out".to_string()));
        assert!(a.contains(&"temp:/tmp/x".to_string()));
        assert_eq!(a.last().unwrap(), "https://e.com/v");
    }

    #[test]
    fn selectors() {
        assert!(selector(&FormatChoice::Default).format.starts_with("bv*[ext=mp4][vcodec^=avc1]"));
        assert!(selector(&FormatChoice::MaxHeight { height: 720 }).format.contains("height<=720"));
        let mp3 = selector(&FormatChoice::AudioOnly { format: AudioFormat::Mp3 });
        assert!(mp3.extra.windows(2).any(|w| w == ["--audio-format", "mp3"]));
        assert_eq!(selector(&FormatChoice::FormatId { id: "22".into() }).format, "22");
    }

    #[test]
    fn ffmpeg_need() {
        assert!(needs_ffmpeg(&FormatChoice::Default));
        assert!(!needs_ffmpeg(&FormatChoice::AudioOnly { format: AudioFormat::Best }));
        assert!(!needs_ffmpeg(&FormatChoice::FormatId { id: "22".into() }));
        assert!(needs_ffmpeg(&FormatChoice::FormatId { id: "137+140".into() }));
    }

    #[test]
    fn output_templates() {
        assert_eq!(output_template(None), "%(title).150B [%(id)s].%(ext)s");
        assert_eq!(output_template(Some("my 100% video")), "my 100%% video.%(ext)s");
        assert_eq!(output_template(Some("a/b:c")), "a_b_c.%(ext)s");
        assert_eq!(output_template(Some("  ..  ")), "%(title).150B [%(id)s].%(ext)s");
        let long = "é".repeat(300);
        let t = output_template(Some(&long));
        assert!(t.len() <= 200 + ".%(ext)s".len());
    }
}
