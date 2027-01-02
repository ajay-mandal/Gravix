//! Building yt-dlp argument vectors. Always an argv array (never a shell
//! string), always `--ignore-config`, and the URL always after `--`.

use std::path::Path;

use reqwest::Url;

use crate::credentials::Credentials;
use crate::model::{AudioFormat, FormatChoice};
use crate::tools::ToolPaths;

/// Prefix of the line printed once just before bytes flow.
pub(crate) const START_MARKER: &str = "GRAVIX_START ";
/// Prefix of each progress line.
pub(crate) const PROGRESS_MARKER: &str = "GRAVIX_PROGRESS ";
/// Prefix of the line carrying the finished file's path.
pub(crate) const FILE_MARKER: &str = "GRAVIX_FILE ";

/// Sub-folder of a download's work folder that yt-dlp moves the finished file into.
pub(crate) const FINAL_SUBDIR: &str = "final";

/// Printed once per download, just before bytes flow. `%(...)j` = JSON-encoded.
const START_TEMPLATE: &str = concat!(
    "before_dl:GRAVIX_START {",
    r#""format_id":%(format_id)j,"title":%(title)j,"id":%(id)j,"duration":%(duration)j,"#,
    r#""thumbnail":%(thumbnail)j,"extractor":%(extractor_key)j,"is_live":%(is_live)j,"#,
    r#""playlist_index":%(playlist_index)j,"n_entries":%(n_entries)j,"direct":%(direct)j,"#,
    r#""ext":%(ext)j,"filename":%(filename)j,"#,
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

/// Options shared by metadata and download runs. `proxy` is `--proxy`'s value:
/// absent for the system's proxy, empty for a direct connection. One with a
/// login goes in [`stdin_config`] instead, off the command line, which any
/// process on the machine can read.
/// yt-dlp's `--socket-timeout` for the `networkTimeout` setting. yt-dlp
/// has no "never" (0 gives its 20 s default), so 0 gets a day.
fn socket_timeout(network_timeout: u32) -> String {
    const NEVER: u32 = 86_400;
    if network_timeout == 0 {
        NEVER.to_string()
    } else {
        network_timeout.to_string()
    }
}

fn common(
    tools: &ToolPaths,
    cookies_from_browser: Option<&str>,
    proxy: Option<&str>,
    login: Option<&Credentials>,
    ignore_certificate_errors: bool,
    network_timeout: u32,
) -> Vec<String> {
    let mut a: Vec<String> = [
        "--ignore-config",
        "--no-update",
        "--color",
        "never",
        "--retries",
        "10",
        "--fragment-retries",
        "10",
    ]
    .map(String::from)
    .to_vec();
    a.extend(["--socket-timeout".to_string(), socket_timeout(network_timeout)]);
    if let Some(ffmpeg) = &tools.ffmpeg {
        a.push("--ffmpeg-location".into());
        a.push(ffmpeg.to_string_lossy().into_owned());
    }
    if let Some(deno) = &tools.deno {
        a.push("--js-runtimes".into());
        a.push(format!("deno:{}", deno.to_string_lossy()));
    }
    if let Some(browser) = cookies_from_browser.map(str::trim).filter(|b| !b.is_empty()) {
        a.push("--cookies-from-browser".into());
        a.push(browser.to_string());
    }
    if stdin_config(proxy, login).is_some() {
        a.extend(["--config-locations", "-"].map(String::from));
    }
    if let Some(proxy) = proxy.filter(|p| !has_login(p)) {
        a.extend(["--proxy".to_string(), proxy.to_string()]);
    }
    if ignore_certificate_errors {
        a.push("--no-check-certificates".into());
    }
    a
}

/// The config yt-dlp reads from stdin (`--config-locations -`), for what
/// must stay off argv: the proxy when it carries a login, and the page's
/// account (a password always goes with the user name, or yt-dlp would ask
/// for one on the terminal).
pub(crate) fn stdin_config(proxy: Option<&str>, login: Option<&Credentials>) -> Option<String> {
    let mut config = String::new();
    if let Some(proxy) = proxy.filter(|p| has_login(p)) {
        config.push_str(&format!("--proxy {}\n", quoted(proxy)));
    }
    if let Some(login) = login {
        config.push_str(&format!(
            "--username {}\n--password {}\n",
            quoted(&login.username),
            quoted(&login.password)
        ));
    }
    (!config.is_empty()).then_some(config)
}

/// One word for yt-dlp's config parser, Python's `shlex.split` (POSIX):
/// `shlex.quote`'s rule, in single quotes with each `'` as `'"'"'`.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn has_login(proxy: &str) -> bool {
    Url::parse(proxy).is_ok_and(|u| !u.username().is_empty() || u.password().is_some())
}

/// `yt-dlp -J`: metadata only. Playlists are listed flat (no per-entry extraction);
/// a watch URL that also carries a playlist id returns just the video.
pub(crate) fn metadata_args(
    url: &str,
    tools: &ToolPaths,
    cookies_from_browser: Option<&str>,
    proxy: Option<&str>,
    login: Option<&Credentials>,
    ignore_certificate_errors: bool,
    network_timeout: u32,
) -> Vec<String> {
    let mut a = common(
        tools,
        cookies_from_browser,
        proxy,
        login,
        ignore_certificate_errors,
        network_timeout,
    );
    a.extend(["-J", "--flat-playlist", "--no-playlist", "--", url].map(String::from));
    a
}

/// Everything needed to (re)start one download.
pub(crate) struct DownloadSpec<'a> {
    pub url: &'a str,
    pub format: &'a FormatChoice,
    /// Concrete format from a previous run; used instead of the selector so a
    /// resume continues the same streams.
    pub resolved_format: Option<&'a str>,
    /// The download's own folder: partial files live here and the finished file
    /// lands in `<work_dir>/final`, never directly in the destination.
    pub work_dir: &'a Path,
    pub cookies_from_browser: Option<&'a str>,
    /// `--proxy`'s value: absent for the system's proxy, empty for none.
    pub proxy: Option<&'a str>,
    /// The page's account (read from stdin, never argv).
    pub login: Option<&'a Credentials>,
    /// `--no-check-certificates`.
    pub ignore_certificate_errors: bool,
    /// The `networkTimeout` setting, for `--socket-timeout`.
    pub network_timeout: u32,
}

/// Arguments for one download run.
pub(crate) fn download_args(spec: &DownloadSpec<'_>, tools: &ToolPaths) -> Vec<String> {
    let mut a = common(
        tools,
        spec.cookies_from_browser,
        spec.proxy,
        spec.login,
        spec.ignore_certificate_errors,
        spec.network_timeout,
    );
    let sel = selector(spec.format);
    let format = spec.resolved_format.map_or(sel.format, str::to_string);
    a.extend(["-f".to_string(), format]);
    a.extend(sel.extra);
    a.extend(
        [
            "--no-playlist",
            // Two items, not one: `n_entries` counts the requested items, so
            // entry 1 of a real playlist reports 2 and `StartInfo::check`
            // rejects it before entry 2 starts (verified on yt-dlp 2026.08.19).
            "--playlist-items",
            "1-2",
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
    a.push(format!(
        "home:{}",
        spec.work_dir.join(FINAL_SUBDIR).to_string_lossy()
    ));
    a.push("-P".into());
    a.push(format!("temp:{}", spec.work_dir.to_string_lossy()));
    a.push("-o".into());
    a.push(OUTPUT_TEMPLATE.into());
    a.push("--".into());
    a.push(spec.url.to_string());
    a
}

/// yt-dlp output template, the same on every run so a resume finds its
/// partial files whatever the user names the download meanwhile. Title
/// capped at 150 bytes; the id avoids collisions between same-titled videos.
const OUTPUT_TEMPLATE: &str = "%(title).150B [%(id)s].%(ext)s";

/// The finished file's name: the user's `filename`, sanitized, with the
/// extension of the file yt-dlp `produced`, or that file's own name.
pub(crate) fn final_name(filename: Option<&str>, produced: &str) -> String {
    match filename.map(sanitize_filename).filter(|n| !n.is_empty()) {
        Some(name) => match Path::new(produced).extension() {
            Some(ext) => format!("{name}.{}", ext.to_string_lossy()),
            None => name,
        },
        None => produced.to_string(),
    }
}

/// Replace path separators and characters macOS Finder or Windows reject,
/// drop leading dots (hidden files), and cap the length on a char boundary.
pub(crate) fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    // Keep well under the 255-byte file-name limit.
    let mut end = trimmed.len().min(200);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_string()
}

/// A `-f` selector plus the post-processing options that go with it.
pub(crate) struct Selector {
    pub format: String,
    pub extra: Vec<String>,
}

/// Map a `FormatChoice` to a yt-dlp `-f` selector plus post-processing options.
pub(crate) fn selector(choice: &FormatChoice) -> Selector {
    let merge = |fmt: &str| vec!["--merge-output-format".to_string(), fmt.to_string()];
    match choice {
        FormatChoice::Default => Selector {
            // H.264 + AAC first (plays in QuickTime), then any MP4, then anything.
            format: "bv*[ext=mp4][vcodec^=avc1]+ba[ext=m4a]/b[ext=mp4]/bv*+ba/b".into(),
            extra: merge("mp4"),
        },
        FormatChoice::Best => Selector {
            format: "bv*+ba/b".into(),
            extra: merge("mp4/mkv"),
        },
        FormatChoice::MaxHeight { height } => Selector {
            format: format!(
                "bv*[height<={height}][ext=mp4][vcodec^=avc1]+ba[ext=m4a]/b[height<={height}][ext=mp4]/\
                 bv*[height<={height}]+ba/b[height<={height}]/w"
            ),
            extra: merge("mp4/mkv"),
        },
        FormatChoice::AudioOnly { format } => match format {
            AudioFormat::Best => Selector {
                format: "ba/b".into(),
                extra: vec![],
            },
            AudioFormat::M4a => Selector {
                format: "ba[ext=m4a]/ba/b".into(),
                extra: ["-x", "--audio-format", "m4a"].map(String::from).to_vec(),
            },
            AudioFormat::Mp3 => Selector {
                format: "ba/b".into(),
                extra: ["-x", "--audio-format", "mp3", "--audio-quality", "0"]
                    .map(String::from)
                    .to_vec(),
            },
        },
        FormatChoice::FormatId { id } => Selector {
            format: format_id_selector(id),
            extra: merge("mp4/mkv"),
        },
    }
}

/// A single format id is used as-is when it carries audio, and merged with the
/// best audio otherwise, so a video-only pick never yields a silent file.
/// Anything with selector operators (`+`, `/`, `[`, `,`) is passed through.
fn format_id_selector(id: &str) -> String {
    if id.contains(['+', '/', '[', ',']) {
        id.to_string()
    } else {
        format!("{id}[acodec!=?none]/{id}+ba/{id}")
    }
}

/// Whether a choice needs ffmpeg (merging separate streams or converting audio).
/// An exact format id may turn out to be video-only and get merged, so it does.
pub(crate) fn needs_ffmpeg(choice: &FormatChoice) -> bool {
    !matches!(
        choice,
        FormatChoice::AudioOnly {
            format: AudioFormat::Best
        }
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rstest::rstest;

    use super::*;

    fn tools() -> ToolPaths {
        ToolPaths {
            yt_dlp: Some("/x/yt-dlp".into()),
            ffmpeg: Some("/opt/homebrew/bin/ffmpeg".into()),
            deno: Some("/opt/homebrew/bin/deno".into()),
        }
    }

    fn value_after<'a>(a: &'a [String], flag: &str) -> Option<&'a str> {
        a.iter()
            .position(|x| x == flag)
            .and_then(|i| a.get(i + 1))
            .map(String::as_str)
    }

    fn has(a: &[String], s: &str) -> bool {
        a.iter().any(|x| x == s)
    }

    mod metadata_args {
        use super::*;

        #[test]
        fn puts_url_last() {
            let a = metadata_args("https://e.com/-v", &tools(), None, None, None, false, 60);

            assert_eq!(a.last().map(String::as_str), Some("https://e.com/-v"));
        }

        #[test]
        fn puts_double_dash_before_url() {
            let a = metadata_args("https://e.com/-v", &tools(), None, None, None, false, 60);

            assert_eq!(a[a.len() - 2], "--");
        }

        #[test]
        fn ignores_user_config() {
            let a = metadata_args("https://e.com", &tools(), None, None, None, false, 60);

            assert!(has(&a, "--ignore-config"));
        }

        /// yt-dlp reads 0 as its 20 s default, so "never" gets a day.
        #[rstest::rstest]
        #[case::default(60, "60")]
        #[case::shortest(1, "1")]
        #[case::longest(3600, "3600")]
        #[case::never(0, "86400")]
        fn socket_timeout_follows_the_network_timeout(#[case] setting: u32, #[case] expected: &str) {
            let a = metadata_args("https://e.com", &tools(), None, None, None, false, setting);

            assert_eq!(value_after(&a, "--socket-timeout"), Some(expected));
        }

        #[test]
        fn passes_deno_as_js_runtime() {
            let a = metadata_args("https://e.com", &tools(), None, None, None, false, 60);

            assert_eq!(
                value_after(&a, "--js-runtimes"),
                Some("deno:/opt/homebrew/bin/deno")
            );
        }

        #[test]
        fn passes_ffmpeg_location() {
            let a = metadata_args("https://e.com", &tools(), None, None, None, false, 60);

            assert_eq!(
                value_after(&a, "--ffmpeg-location"),
                Some("/opt/homebrew/bin/ffmpeg")
            );
        }

        #[rstest]
        #[case("--js-runtimes")]
        #[case("--ffmpeg-location")]
        fn omits_missing_optional_tool(#[case] flag: &str) {
            let t = ToolPaths {
                yt_dlp: Some("/x/yt-dlp".into()),
                ..Default::default()
            };

            let a = metadata_args("https://e.com", &t, None, None, None, false, 60);

            assert!(!has(&a, flag));
        }

        #[test]
        fn passes_cookies_from_browser_trimmed() {
            let a = metadata_args("https://e.com", &tools(), Some(" chrome "), None, None, false, 60);

            assert_eq!(value_after(&a, "--cookies-from-browser"), Some("chrome"));
        }

        #[rstest]
        #[case(None)]
        #[case(Some("  "))]
        fn omits_cookies_when_unset_or_blank(#[case] browser: Option<&str>) {
            let a = metadata_args("https://e.com", &tools(), browser, None, None, false, 60);

            assert!(!has(&a, "--cookies-from-browser"));
        }

        /// An empty value is yt-dlp's "connect directly".
        #[rstest]
        #[case("socks5h://127.0.0.1:1080")]
        #[case("")]
        fn passes_proxy_as_given(#[case] proxy: &str) {
            let a = metadata_args("https://e.com", &tools(), None, Some(proxy), None, false, 60);

            assert_eq!(value_after(&a, "--proxy"), Some(proxy));
        }

        #[test]
        fn omits_proxy_when_unset() {
            let a = metadata_args("https://e.com", &tools(), None, None, None, false, 60);

            assert!(!has(&a, "--proxy"));
        }

        /// A proxy with a login goes on stdin: the command line, which any
        /// process can read, has neither it nor `--proxy`.
        #[rstest]
        #[case::user_and_password("http://me:s3cret@127.0.0.1:8080/")]
        #[case::password_only("socks5h://:s3cret@127.0.0.1:1080")]
        #[case::user_only("socks5://s3cret@127.0.0.1:1080")]
        fn proxy_with_a_login_is_read_from_stdin(#[case] proxy: &str) {
            let a = metadata_args("https://e.com", &tools(), None, Some(proxy), None, false, 60);

            assert_eq!(
                (
                    value_after(&a, "--config-locations"),
                    has(&a, "--proxy"),
                    a.iter().any(|x| x.contains("s3cret")),
                    stdin_config(Some(proxy), None),
                ),
                (Some("-"), false, false, Some(format!("--proxy '{proxy}'\n")))
            );
        }

        #[rstest]
        #[case::unset(None)]
        #[case::direct(Some(""))]
        #[case::no_login(Some("socks5h://127.0.0.1:1080"))]
        fn proxy_without_a_login_needs_no_stdin(#[case] proxy: Option<&str>) {
            let a = metadata_args("https://e.com", &tools(), None, proxy, None, false, 60);

            assert_eq!(
                (stdin_config(proxy, None), has(&a, "--config-locations")),
                (None, false)
            );
        }

        fn login() -> Credentials {
            Credentials {
                username: "me".into(),
                password: "s3cret".into(),
            }
        }

        /// A page's account goes on stdin, user name and password both.
        #[test]
        fn login_is_read_from_stdin() {
            let a = metadata_args("https://e.com", &tools(), None, None, Some(&login()), false, 60);

            assert_eq!(
                (
                    value_after(&a, "--config-locations"),
                    a.iter()
                        .any(|x| x.contains("s3cret") || x == "--username" || x == "--password"),
                    stdin_config(None, Some(&login())),
                ),
                (
                    Some("-"),
                    false,
                    Some("--username 'me'\n--password 's3cret'\n".to_string())
                )
            );
        }

        #[test]
        fn proxy_login_and_page_login_share_the_stdin_config() {
            let proxy = "http://p:w@127.0.0.1:8080/";
            let a = metadata_args(
                "https://e.com",
                &tools(),
                None,
                Some(proxy),
                Some(&login()),
                false,
                60,
            );

            assert_eq!(
                (
                    a.iter().filter(|x| *x == "--config-locations").count(),
                    stdin_config(Some(proxy), Some(&login())),
                ),
                (
                    1,
                    Some(format!(
                        "--proxy '{proxy}'\n--username 'me'\n--password 's3cret'\n"
                    ))
                )
            );
        }

        #[test]
        fn empty_password_is_still_sent() {
            let blank = Credentials {
                username: "me".into(),
                password: String::new(),
            };

            assert_eq!(
                stdin_config(None, Some(&blank)),
                Some("--username 'me'\n--password ''\n".to_string())
            );
        }

        #[rstest]
        #[case(true, true)]
        #[case(false, false)]
        fn skips_certificate_checks_only_when_asked(#[case] ignore: bool, #[case] expected: bool) {
            let a = metadata_args("https://e.com", &tools(), None, None, None, ignore, 60);

            assert_eq!(has(&a, "--no-check-certificates"), expected);
        }
    }

    mod download_args {
        use super::*;

        fn args(resolved: Option<&str>) -> Vec<String> {
            let work = PathBuf::from("/data/tmp/abc");
            let spec = DownloadSpec {
                url: "https://e.com/v",
                format: &FormatChoice::Default,
                resolved_format: resolved,
                work_dir: &work,
                cookies_from_browser: None,
                proxy: None,
                login: None,
                ignore_certificate_errors: false,
                network_timeout: 60,
            };
            download_args(&spec, &tools())
        }

        #[test]
        fn socket_timeout_follows_the_network_timeout() {
            assert_eq!(value_after(&args(None), "--socket-timeout"), Some("60"));
        }

        /// The user's name is applied when the file is moved, so the
        /// partial files keep their names across runs.
        #[test]
        fn output_template_is_title_and_id() {
            assert_eq!(value_after(&args(None), "-o"), Some(OUTPUT_TEMPLATE));
        }

        #[test]
        fn uses_resolved_format_instead_of_selector() {
            assert_eq!(value_after(&args(Some("137+140")), "-f"), Some("137+140"));
        }

        #[test]
        fn uses_selector_without_resolved_format() {
            let expected = selector(&FormatChoice::Default).format;

            assert_eq!(value_after(&args(None), "-f"), Some(expected.as_str()));
        }

        #[test]
        fn keeps_merge_format_on_resume() {
            assert_eq!(
                value_after(&args(Some("137+140")), "--merge-output-format"),
                Some("mp4")
            );
        }

        #[test]
        fn writes_finished_file_into_final_subfolder() {
            assert!(has(&args(None), "home:/data/tmp/abc/final"));
        }

        #[test]
        fn writes_partial_files_into_work_folder() {
            assert!(has(&args(None), "temp:/data/tmp/abc"));
        }

        #[test]
        fn requests_two_playlist_items_so_a_playlist_is_detected() {
            assert_eq!(value_after(&args(None), "--playlist-items"), Some("1-2"));
        }

        #[test]
        fn puts_url_last_after_double_dash() {
            let a = args(None);

            assert_eq!(&a[a.len() - 2..], ["--", "https://e.com/v"]);
        }
    }

    mod selector {
        use super::*;

        #[test]
        fn default_prefers_h264_mp4() {
            let s = selector(&FormatChoice::Default);

            assert!(s.format.starts_with("bv*[ext=mp4][vcodec^=avc1]+ba[ext=m4a]"));
        }

        #[test]
        fn max_height_limits_every_alternative_but_worst() {
            let s = selector(&FormatChoice::MaxHeight { height: 720 });

            assert_eq!(s.format.matches("height<=720").count(), 4);
        }

        #[test]
        fn mp3_converts_with_ffmpeg() {
            let s = selector(&FormatChoice::AudioOnly {
                format: AudioFormat::Mp3,
            });

            assert!(s.extra.windows(2).any(|w| w == ["--audio-format", "mp3"]));
        }

        #[test]
        fn best_audio_does_not_convert() {
            let s = selector(&FormatChoice::AudioOnly {
                format: AudioFormat::Best,
            });

            assert!(s.extra.is_empty());
        }

        #[rstest]
        #[case::plain_id("22", "22[acodec!=?none]/22+ba/22")]
        #[case::id_with_dash("hls-1080p", "hls-1080p[acodec!=?none]/hls-1080p+ba/hls-1080p")]
        #[case::id_with_equals(
            "dash-video=1500",
            "dash-video=1500[acodec!=?none]/dash-video=1500+ba/dash-video=1500"
        )]
        #[case::merged("137+140", "137+140")]
        #[case::fallback("22/18", "22/18")]
        #[case::filtered("137[height<=720]", "137[height<=720]")]
        #[case::multiple("137,140", "137,140")]
        fn format_id(#[case] id: &str, #[case] expected: &str) {
            let s = selector(&FormatChoice::FormatId { id: id.into() });

            assert_eq!(s.format, expected);
        }
    }

    mod needs_ffmpeg {
        use super::*;

        #[rstest]
        #[case::default(FormatChoice::Default, true)]
        #[case::best(FormatChoice::Best, true)]
        #[case::max_height(FormatChoice::MaxHeight { height: 480 }, true)]
        #[case::m4a(FormatChoice::AudioOnly { format: AudioFormat::M4a }, true)]
        #[case::mp3(FormatChoice::AudioOnly { format: AudioFormat::Mp3 }, true)]
        #[case::best_audio(FormatChoice::AudioOnly { format: AudioFormat::Best }, false)]
        #[case::single_id(FormatChoice::FormatId { id: "22".into() }, true)]
        #[case::merged_id(FormatChoice::FormatId { id: "137+140".into() }, true)]
        fn per_choice(#[case] choice: FormatChoice, #[case] expected: bool) {
            assert_eq!(needs_ffmpeg(&choice), expected);
        }
    }

    /// Words for yt-dlp's config parser come back unchanged when split the
    /// POSIX way; bash's single quotes are Python `shlex`'s.
    mod quoted {
        use super::*;

        #[rstest]
        #[case::single_quote("it's")]
        #[case::double_quote("say \"hi\"")]
        #[case::both("'\"'\"")]
        #[case::backslash("a\\b\\")]
        #[case::dollar("$HOME $(id)")]
        #[case::backtick("`id`")]
        #[case::hash("# not a comment")]
        #[case::space("two  words")]
        #[case::leading_dash("-p")]
        #[case::empty("")]
        #[case::non_ascii("pässwörd é")]
        #[case::newline("line\nbreak")]
        fn round_trips(#[case] value: &str) {
            let out = std::process::Command::new("bash")
                .args(["-c", r#"eval "set -- $1"; printf %s "$1""#, "_", &quoted(value)])
                .output()
                .unwrap();

            assert_eq!(String::from_utf8(out.stdout).unwrap(), value);
        }
    }

    mod final_name {
        use super::*;

        const PRODUCED: &str = "Fake Video [ok].mp4";

        #[rstest]
        #[case::none(None, PRODUCED)]
        #[case::percent_kept(Some("my 100% video"), "my 100% video.mp4")]
        #[case::separators_replaced(Some("a/b:c\\d"), "a_b_c_d.mp4")]
        #[case::only_dots_falls_back(Some("  ..  "), PRODUCED)]
        #[case::leading_dot_dropped(Some(".hidden"), "hidden.mp4")]
        fn for_name(#[case] name: Option<&str>, #[case] expected: &str) {
            assert_eq!(final_name(name, PRODUCED), expected);
        }

        #[test]
        fn produced_file_without_extension_gives_the_bare_name() {
            assert_eq!(final_name(Some("clip"), "noext"), "clip");
        }

        #[test]
        fn caps_long_names_on_char_boundary() {
            let long = "é".repeat(300);

            let name = sanitize_filename(&long);

            assert_eq!(name.len(), 200);
        }
    }
}
