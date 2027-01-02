// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from Xtreme Download Manager (XDM), Copyright (C) Subhra Das Gupta,
// GNU GPL with no version limit (used here under version 3, GPL-2.0 §9): XDMApp.java, MonitoringSession.java.
// Changed for Gravix: rewritten in Rust, 2027.

//! Launch arguments, as XDM's: `-u <url>` downloads a link, `-o <file>`
//! (`--output`) names it, `-q` (`--quiet`) starts it without asking, `-m`
//! keeps the window hidden. They apply to the app's own launch and to a
//! second launch, which hands them to the running app.
//!
//! Fixed rather than ported: XDM read `-u` only when handed to a running
//! instance, not on its own launch, and saved `-q` in its settings for good;
//! here `-q` is for that launch only. XDM's `-i` (Windows installer) and `-s`
//! (screen density) have no use here.

use std::path::Path;

use crate::http::naming::extension;
use crate::model::DownloadOptions;

/// What a launch asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchRequest {
    /// `-u`: a link to download.
    pub url: Option<String>,
    /// `-o` / `--output`: its file name, or a path (see
    /// [`LaunchRequest::download_options`]).
    pub output: Option<String>,
    /// `-q` / `--quiet`: download without asking.
    pub quiet: bool,
    /// `-m`: keep the window hidden.
    pub background: bool,
}

impl LaunchRequest {
    /// Read launch arguments (without the program's name), as XDM does: a
    /// flag that takes a value takes the next argument whatever it is, a
    /// flag missing its value is ignored, a later value wins, and anything
    /// else is skipped.
    pub fn parse<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut request = Self::default();
        let mut args = args.into_iter().map(Into::into);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-u" => request.url = args.next().or(request.url),
                "-o" | "--output" => request.output = args.next().or(request.output),
                "-q" | "--quiet" => request.quiet = true,
                "-m" => request.background = true,
                _ => {}
            }
        }
        request
    }

    /// Whether the launch shows the app's window: not with `-m`, nor when a
    /// quiet download is handed to the running app, which needs no window.
    pub fn shows_window(&self, first_launch: bool) -> bool {
        !self.background && (first_launch || !self.quiet)
    }

    /// The download's options for `-o`, as XDM reads it: the last part is
    /// the file name, and a folder before it is used as given when absolute,
    /// or inside `download_dir` when relative. Without a folder the download
    /// goes where any other would (so sorting by category still applies).
    /// The name's extension is dropped: the one the download resolves to
    /// (the server's, or yt-dlp's) is kept, as for any name the user gives.
    pub fn download_options(&self, download_dir: &str) -> DownloadOptions {
        let Some(output) = self.output.as_deref().map(str::trim).filter(|o| !o.is_empty()) else {
            return DownloadOptions::default();
        };
        let path = Path::new(output);
        let filename = path.file_name().map(|name| {
            let name = name.to_string_lossy();
            match extension(&name) {
                Some(ext) => name[..name.len() - ext.len() - 1].to_owned(),
                None => name.into_owned(),
            }
        });
        let output_dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| {
                Path::new(download_dir)
                    .join(parent)
                    .to_string_lossy()
                    .into_owned()
            });
        DownloadOptions {
            output_dir,
            filename,
            ..DownloadOptions::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(url: Option<&str>, output: Option<&str>, quiet: bool, background: bool) -> LaunchRequest {
        LaunchRequest {
            url: url.map(str::to_owned),
            output: output.map(str::to_owned),
            quiet,
            background,
        }
    }

    #[rstest::rstest]
    #[case::nothing(&[], request(None, None, false, false))]
    #[case::url(&["-u", "https://e.test/a.zip"], request(Some("https://e.test/a.zip"), None, false, false))]
    #[case::output(&["-o", "a.zip"], request(None, Some("a.zip"), false, false))]
    #[case::output_long(&["--output", "a.zip"], request(None, Some("a.zip"), false, false))]
    #[case::quiet(&["-q"], request(None, None, true, false))]
    #[case::quiet_long(&["--quiet"], request(None, None, true, false))]
    #[case::background(&["-m"], request(None, None, false, true))]
    #[case::all(
        &["-m", "-u", "https://e.test/a", "-q", "--output", "b.bin"],
        request(Some("https://e.test/a"), Some("b.bin"), true, true)
    )]
    #[case::url_missing_its_value(&["-u"], request(None, None, false, false))]
    #[case::output_missing_its_value(&["-o"], request(None, None, false, false))]
    #[case::missing_value_keeps_the_earlier(
        &["-u", "https://e.test/1", "-u"],
        request(Some("https://e.test/1"), None, false, false)
    )]
    #[case::flag_taken_as_a_value(&["-u", "-q"], request(Some("-q"), None, false, false))]
    #[case::later_value_wins(
        &["-u", "https://e.test/1", "-u", "https://e.test/2"],
        request(Some("https://e.test/2"), None, false, false)
    )]
    #[case::unknown_skipped(&["-x", "-s", "xhdpi", "-i", "-q"], request(None, None, true, false))]
    #[case::case_matters(&["-U", "https://e.test", "-Q", "-M"], request(None, None, false, false))]
    fn launch_arguments_are_read_as_xdm_reads_them(#[case] args: &[&str], #[case] expected: LaunchRequest) {
        assert_eq!(LaunchRequest::parse(args.iter().copied()), expected);
    }

    #[rstest::rstest]
    #[case::first_launch(false, false, true, true)]
    #[case::first_launch_quiet(true, false, true, true)]
    #[case::first_launch_background(false, true, true, false)]
    #[case::hand_off(false, false, false, true)]
    #[case::hand_off_quiet(true, false, false, false)]
    #[case::hand_off_background(false, true, false, false)]
    fn window_is_shown_unless_asked_not_to(
        #[case] quiet: bool,
        #[case] background: bool,
        #[case] first_launch: bool,
        #[case] shown: bool,
    ) {
        assert_eq!(
            request(None, None, quiet, background).shows_window(first_launch),
            shown
        );
    }

    #[rstest::rstest]
    #[case::none(None, None, None)]
    #[case::blank(Some("  "), None, None)]
    #[case::name(Some("clip.mp4"), None, Some("clip"))]
    #[case::name_without_extension(Some("clip"), None, Some("clip"))]
    #[case::compound_extension(Some("a.tar.gz"), None, Some("a.tar"))]
    #[case::version_in_name(Some("tool-v1.2"), None, Some("tool-v1"))]
    #[case::dot_file(Some(".hidden"), None, Some(".hidden"))]
    #[case::relative_folder(Some("sub/x.zip"), Some("/dl/sub"), Some("x"))]
    #[case::relative_folders(Some("a/b/x.zip"), Some("/dl/a/b"), Some("x"))]
    #[case::absolute_folder(Some("/tmp/out/x.zip"), Some("/tmp/out"), Some("x"))]
    #[case::folder_only(Some("/"), None, None)]
    #[case::trailing_slash(Some("sub/"), None, Some("sub"))]
    fn output_names_the_file_and_its_folder(
        #[case] output: Option<&str>,
        #[case] output_dir: Option<&str>,
        #[case] filename: Option<&str>,
    ) {
        let options = request(None, output, false, false).download_options("/dl");

        assert_eq!(
            (options.output_dir.as_deref(), options.filename.as_deref()),
            (output_dir, filename)
        );
    }
}
