// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from Xtreme Download Manager (XDM), Copyright (C) Subhra Das Gupta,
// GNU GPL with no version limit (used here under version 3, GPL-2.0 §9): HttpDownloader.java, MimeUtil.java.
// Changed for Gravix: rewritten in Rust, 2027.

//! File names for direct downloads, in XDM's order (`HttpDownloader.chunkConfirmed`):
//! the Content-Disposition name, else the last segment of the final URL, else
//! `download`; a name without an extension gets one from the MIME type.

use reqwest::Url;

const FALLBACK: &str = "download";
const MAX_NAME_BYTES: usize = 255;

/// Pick the file name for a download.
///
/// `stem` is the user's chosen name without extension; it replaces the
/// resolved stem and keeps the resolved extension.
pub(crate) fn resolve(
    disposition: Option<&str>,
    content_type: Option<&str>,
    final_url: &Url,
    stem: Option<&str>,
) -> String {
    let mut name = disposition
        .and_then(disposition_name)
        .or_else(|| url_name(final_url))
        .map(|n| sanitize(&n))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| FALLBACK.into());
    if extension(&name).is_none()
        && let Some(ext) = content_type.and_then(mime_extension)
    {
        name = format!("{name}.{ext}");
    }
    if let Some(stem) = stem.map(sanitize).filter(|s| !s.is_empty()) {
        name = match extension(&name) {
            Some(ext) => format!("{stem}.{ext}"),
            None => stem,
        };
    }
    truncate(&name)
}

/// The file name in a Content-Disposition header: RFC 5987 `filename*` first,
/// then `filename`.
pub(crate) fn disposition_name(header: &str) -> Option<String> {
    let params = split_params(header);
    let extended = params
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("filename*"))
        .and_then(|(_, v)| decode_ext_value(v));
    extended
        .or_else(|| {
            params
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("filename"))
                .map(|(_, v)| v.clone())
        })
        .filter(|n| !n.trim().is_empty())
}

/// Whether a Content-Disposition header asks for a download: `attachment`, or
/// any file name.
pub(crate) fn disposition_is_download(header: &str) -> bool {
    let kind = header.split(';').next().unwrap_or_default().trim();
    kind.eq_ignore_ascii_case("attachment") || disposition_name(header).is_some()
}

/// `key=value` pairs after the disposition type. Values may be quoted, with
/// backslash escapes.
fn split_params(header: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    // Skip the disposition type, unless a broken server left it out.
    let first = header.find(';').unwrap_or(header.len());
    let mut rest = if header[..first].contains('=') {
        header
    } else {
        &header[first..]
    };
    loop {
        rest = rest.trim_start_matches([' ', '\t', ';']);
        if rest.is_empty() {
            break;
        }
        let key_end = rest.find(['=', ';']).unwrap_or(rest.len());
        let key = rest[..key_end].trim().to_string();
        rest = &rest[key_end..];
        let Some(after_eq) = rest.strip_prefix('=') else {
            continue;
        };
        let after_eq = after_eq.trim_start();
        let (value, tail) = if let Some(quoted) = after_eq.strip_prefix('"') {
            let mut value = String::new();
            let mut chars = quoted.char_indices();
            let mut end = quoted.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, escaped)) = chars.next() {
                            value.push(escaped);
                        }
                    }
                    '"' => {
                        end = i + 1;
                        break;
                    }
                    c => value.push(c),
                }
            }
            (value, &quoted[end.min(quoted.len())..])
        } else {
            let end = after_eq.find(';').unwrap_or(after_eq.len());
            (after_eq[..end].trim().to_string(), &after_eq[end..])
        };
        out.push((key, value));
        rest = tail;
    }
    out
}

/// RFC 5987 `charset'lang'percent-encoded`. UTF-8 and ISO-8859-1 are decoded;
/// other charsets are ignored.
fn decode_ext_value(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?.trim();
    let _lang = parts.next()?;
    let bytes = percent_decode(parts.next()?);
    if charset.eq_ignore_ascii_case("utf-8") {
        Some(String::from_utf8_lossy(&bytes).into_owned())
    } else if charset.eq_ignore_ascii_case("iso-8859-1") {
        Some(bytes.iter().map(|&b| char::from(b)).collect())
    } else {
        None
    }
}

pub(crate) fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = bytes.get(i + 1..i + 3)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// The last path segment of a URL, percent-decoded (XDM's `getFileName`).
pub(crate) fn url_name(url: &Url) -> Option<String> {
    let last = url.path_segments()?.next_back()?;
    let name = String::from_utf8_lossy(&percent_decode(last)).into_owned();
    (!name.trim().is_empty()).then_some(name)
}

/// The extension of a name, if it has a plausible one (1–10 ASCII letters or
/// digits after a dot that isn't the first character).
pub(crate) fn extension(name: &str) -> Option<&str> {
    let dot = name.rfind('.').filter(|&i| i > 0)?;
    let ext = &name[dot + 1..];
    (!ext.is_empty() && ext.len() <= 10 && ext.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(ext)
}

/// Extension for a MIME type (XDM's `MimeUtil` table plus common modern types).
/// Parameters such as `; charset=utf-8` are ignored.
pub(crate) fn mime_extension(content_type: &str) -> Option<&'static str> {
    let mime = content_type.split(';').next()?.trim().to_ascii_lowercase();
    Some(match mime.as_str() {
        "audio/x-aiff" => "aiff",
        "audio/basic" => "au",
        "video/x-msvideo" => "avi",
        "image/bmp" => "bmp",
        "text/css" => "css",
        "application/msword" => "doc",
        "image/gif" => "gif",
        "application/x-gzip" | "application/gzip" => "gz",
        "text/html" => "html",
        "image/x-icon" => "ico",
        "image/jpeg" => "jpg",
        "application/x-javascript" | "text/javascript" | "application/javascript" => "js",
        "audio/mid" => "mid",
        "video/quicktime" => "mov",
        "audio/mpeg" => "mp3",
        "video/mpeg" => "mpeg",
        "application/pdf" => "pdf",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/postscript" => "ps",
        "application/rtf" => "rtf",
        "application/x-stuffit" => "sit",
        "image/svg+xml" => "svg",
        "application/x-tar" => "tar",
        "application/x-compressed" => "tgz",
        "image/tiff" => "tiff",
        "text/plain" => "txt",
        "audio/x-wav" | "audio/wav" => "wav",
        "application/vnd.ms-excel" => "xls",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "video/x-flv" | "video/flv" => "flv",
        "video/webm" => "webm",
        "video/3gpp" => "3gp",
        "video/mp4" => "mp4",
        "video/x-ms-wmv" => "wmv",
        "video/x-matroska" => "mkv",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        "image/png" => "png",
        "image/webp" => "webp",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "text/csv" => "csv",
        "application/x-apple-diskimage" => "dmg",
        "application/x-iso9660-image" => "iso",
        "application/x-7z-compressed" => "7z",
        "application/vnd.rar" | "application/x-rar-compressed" => "rar",
        "application/x-bzip2" => "bz2",
        "application/x-xz" => "xz",
        "application/epub+zip" => "epub",
        "application/vnd.android.package-archive" => "apk",
        "application/x-msdownload" => "exe",
        "application/x-msi" => "msi",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        _ => return None,
    })
}

/// A name that is safe on macOS and Windows: path separators, control
/// characters and `: * ? " < > |` become `_`; dots and spaces at the ends
/// are trimmed; Windows device names get a leading `_`.
pub(crate) fn sanitize(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = replaced.trim_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or_default();
    if is_windows_device(stem) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn is_windows_device(stem: &str) -> bool {
    let upper = stem.trim_end().to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.len() == 4
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0')
}

/// The `n`th candidate for a free name: `name`, then `stem (1).ext`, `stem (2).ext`, ...
pub(crate) fn numbered(name: &str, n: u32) -> String {
    match (n, extension(name)) {
        (0, _) => name.to_string(),
        (n, Some(ext)) => format!("{} ({n}).{ext}", &name[..name.len() - ext.len() - 1]),
        (n, None) => format!("{name} ({n})"),
    }
}

/// Cap a name at 255 bytes (what APFS and NTFS allow), keeping the extension
/// and never splitting a character. Room is left for the ".part" suffix.
fn truncate(name: &str) -> String {
    let limit = MAX_NAME_BYTES - ".part".len();
    if name.len() <= limit {
        return name.to_string();
    }
    let ext = extension(name).map(|e| format!(".{e}")).unwrap_or_default();
    let stem = &name[..name.len() - ext.len()];
    let mut cut = limit - ext.len();
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{ext}", &stem[..cut])
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[rstest]
    #[case::quoted(r#"attachment; filename="report.pdf""#, "report.pdf")]
    #[case::bare("attachment; filename=report.pdf", "report.pdf")]
    #[case::inline(r#"inline; filename="a.txt""#, "a.txt")]
    #[case::extended_utf8("attachment; filename*=UTF-8''%E2%82%AC%20rates.pdf", "€ rates.pdf")]
    #[case::extended_lowercase("attachment; filename*=utf-8''na%C3%AFve.txt", "naïve.txt")]
    #[case::extended_latin1("attachment; filename*=iso-8859-1'en'%A3%20rates.txt", "£ rates.txt")]
    #[case::extended_wins(
        r#"attachment; filename="plain.pdf"; filename*=UTF-8''fancy.pdf"#,
        "fancy.pdf"
    )]
    #[case::extended_first("attachment; filename*=UTF-8''fancy.pdf; filename=plain.pdf", "fancy.pdf")]
    #[case::escaped_quote(r#"attachment; filename="say \"hi\".txt""#, r#"say "hi".txt"#)]
    #[case::semicolon_in_quotes(r#"attachment; filename="a;b.zip"; size=3"#, "a;b.zip")]
    #[case::key_case("attachment; FILENAME=up.zip", "up.zip")]
    #[case::spaces_around("attachment ;  filename = x.bin ", "x.bin")]
    #[case::no_type(r#"filename="x.iso""#, "x.iso")]
    fn disposition_name_reads(#[case] header: &str, #[case] expected: &str) {
        assert_eq!(disposition_name(header).as_deref(), Some(expected));
    }

    #[rstest]
    #[case::no_name("attachment")]
    #[case::empty_name(r#"attachment; filename="""#)]
    #[case::unknown_charset("attachment; filename*=koi8-r''abc")]
    #[case::other_param("attachment; size=10")]
    fn disposition_name_is_none(#[case] header: &str) {
        assert_eq!(disposition_name(header), None);
    }

    #[test]
    fn unknown_extended_charset_falls_back_to_filename() {
        let h = "attachment; filename*=koi8-r''abc; filename=plain.txt";
        assert_eq!(disposition_name(h).as_deref(), Some("plain.txt"));
    }

    #[rstest]
    #[case::attachment("attachment", true)]
    #[case::attachment_case("Attachment; size=1", true)]
    #[case::inline_named(r#"inline; filename="a.pdf""#, true)]
    #[case::inline_bare("inline", false)]
    fn disposition_is_download_when(#[case] header: &str, #[case] expected: bool) {
        assert_eq!(disposition_is_download(header), expected);
    }

    #[rstest]
    #[case::simple("https://e.com/files/app.dmg", Some("app.dmg"))]
    #[case::query("https://e.com/app.dmg?token=1", Some("app.dmg"))]
    #[case::encoded("https://e.com/my%20file%281%29.zip", Some("my file(1).zip"))]
    #[case::utf8("https://e.com/%C3%A9t%C3%A9.txt", Some("été.txt"))]
    #[case::trailing_slash("https://e.com/dir/", None)]
    #[case::root("https://e.com/", None)]
    fn url_name_reads(#[case] u: &str, #[case] expected: Option<&str>) {
        assert_eq!(url_name(&url(u)).as_deref(), expected);
    }

    #[rstest]
    #[case("a.zip", Some("zip"))]
    #[case("archive.tar.gz", Some("gz"))]
    #[case("noext", None)]
    #[case(".hidden", None)]
    #[case("v1.2 release", None)]
    #[case("trailing.", None)]
    #[case("long.abcdefghijk", None)]
    fn extension_of(#[case] name: &str, #[case] expected: Option<&str>) {
        assert_eq!(extension(name), expected);
    }

    #[rstest]
    #[case("application/pdf", Some("pdf"))]
    #[case("Application/PDF; charset=binary", Some("pdf"))]
    #[case("text/plain;charset=utf-8", Some("txt"))]
    #[case("application/x-apple-diskimage", Some("dmg"))]
    #[case("application/octet-stream", None)]
    fn mime_extension_of(#[case] mime: &str, #[case] expected: Option<&str>) {
        assert_eq!(mime_extension(mime), expected);
    }

    /// Every row of the table, so dropping one fails a test.
    #[test]
    fn mime_table_maps_every_type() {
        let table = [
            ("audio/x-aiff", "aiff"),
            ("audio/basic", "au"),
            ("video/x-msvideo", "avi"),
            ("image/bmp", "bmp"),
            ("text/css", "css"),
            ("application/msword", "doc"),
            ("image/gif", "gif"),
            ("application/x-gzip", "gz"),
            ("application/gzip", "gz"),
            ("text/html", "html"),
            ("image/x-icon", "ico"),
            ("image/jpeg", "jpg"),
            ("application/x-javascript", "js"),
            ("text/javascript", "js"),
            ("application/javascript", "js"),
            ("audio/mid", "mid"),
            ("video/quicktime", "mov"),
            ("audio/mpeg", "mp3"),
            ("video/mpeg", "mpeg"),
            ("application/pdf", "pdf"),
            ("application/vnd.ms-powerpoint", "ppt"),
            ("application/postscript", "ps"),
            ("application/rtf", "rtf"),
            ("application/x-stuffit", "sit"),
            ("image/svg+xml", "svg"),
            ("application/x-tar", "tar"),
            ("application/x-compressed", "tgz"),
            ("image/tiff", "tiff"),
            ("text/plain", "txt"),
            ("audio/x-wav", "wav"),
            ("audio/wav", "wav"),
            ("application/vnd.ms-excel", "xls"),
            ("application/zip", "zip"),
            ("application/x-zip-compressed", "zip"),
            ("video/x-flv", "flv"),
            ("video/flv", "flv"),
            ("video/webm", "webm"),
            ("video/3gpp", "3gp"),
            ("video/mp4", "mp4"),
            ("video/x-ms-wmv", "wmv"),
            ("video/x-matroska", "mkv"),
            ("audio/mp4", "m4a"),
            ("audio/ogg", "ogg"),
            ("audio/flac", "flac"),
            ("image/png", "png"),
            ("image/webp", "webp"),
            ("application/json", "json"),
            ("application/xml", "xml"),
            ("text/xml", "xml"),
            ("text/csv", "csv"),
            ("application/x-apple-diskimage", "dmg"),
            ("application/x-iso9660-image", "iso"),
            ("application/x-7z-compressed", "7z"),
            ("application/vnd.rar", "rar"),
            ("application/x-rar-compressed", "rar"),
            ("application/x-bzip2", "bz2"),
            ("application/x-xz", "xz"),
            ("application/epub+zip", "epub"),
            ("application/vnd.android.package-archive", "apk"),
            ("application/x-msdownload", "exe"),
            ("application/x-msi", "msi"),
            (
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "docx",
            ),
            (
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "xlsx",
            ),
            (
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                "pptx",
            ),
        ];
        let wrong: Vec<_> = table
            .iter()
            .filter(|(mime, ext)| mime_extension(mime) != Some(ext))
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[rstest]
    #[case::separators("a/b\\c.txt", "a_b_c.txt")]
    #[case::reserved_chars(r#"a:b*c?d"e<f>g|h.txt"#, "a_b_c_d_e_f_g_h.txt")]
    #[case::control("a\u{0}b\nc.txt", "a_b_c.txt")]
    #[case::trim_dots_spaces(" .name.txt. ", "name.txt")]
    #[case::device("CON.txt", "_CON.txt")]
    #[case::device_prn("PRN", "_PRN")]
    #[case::device_aux("aux.c", "_aux.c")]
    #[case::device_nul("NUL.txt", "_NUL.txt")]
    #[case::device_lpt1("lpt1", "_lpt1")]
    #[case::device_lower("com1.log", "_com1.log")]
    #[case::device_lpt9("LPT9", "_LPT9")]
    #[case::not_device_com0("COM0.txt", "COM0.txt")]
    #[case::not_device_console("CONSOLE.txt", "CONSOLE.txt")]
    #[case::not_device_com10("COM10", "COM10")]
    #[case::unicode_kept("déjà vu.mp3", "déjà vu.mp3")]
    fn sanitize_makes(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(sanitize(input), expected);
    }

    #[rstest]
    #[case("a.zip", 0, "a.zip")]
    #[case("a.zip", 1, "a (1).zip")]
    #[case("archive.tar.gz", 2, "archive.tar (2).gz")]
    #[case("noext", 3, "noext (3)")]
    fn numbered_names(#[case] name: &str, #[case] n: u32, #[case] expected: &str) {
        assert_eq!(numbered(name, n), expected);
    }

    #[test]
    fn resolve_prefers_the_disposition_name() {
        let n = resolve(
            Some("attachment; filename=real.zip"),
            None,
            &url("https://e.com/dl?id=3"),
            None,
        );
        assert_eq!(n, "real.zip");
    }

    #[test]
    fn resolve_uses_the_url_without_a_disposition_name() {
        let n = resolve(Some("attachment"), None, &url("https://e.com/x/app.dmg"), None);
        assert_eq!(n, "app.dmg");
    }

    #[test]
    fn resolve_falls_back_to_download() {
        assert_eq!(resolve(None, None, &url("https://e.com/"), None), "download");
    }

    #[test]
    fn resolve_adds_the_mime_extension_when_missing() {
        let n = resolve(None, Some("application/pdf"), &url("https://e.com/get"), None);
        assert_eq!(n, "get.pdf");
    }

    #[test]
    fn resolve_keeps_an_existing_extension() {
        let n = resolve(None, Some("application/pdf"), &url("https://e.com/a.zip"), None);
        assert_eq!(n, "a.zip");
    }

    #[test]
    fn resolve_sanitizes_the_disposition_name() {
        let n = resolve(
            Some(r#"attachment; filename="../../etc/passwd""#),
            None,
            &url("https://e.com/"),
            None,
        );
        assert_eq!(n, "_.._etc_passwd");
    }

    #[test]
    fn resolve_replaces_the_stem_with_the_users_name() {
        let n = resolve(None, None, &url("https://e.com/a.zip"), Some("mine"));
        assert_eq!(n, "mine.zip");
    }

    #[test]
    fn resolve_uses_the_users_name_alone_without_an_extension() {
        let n = resolve(None, None, &url("https://e.com/get"), Some("mine"));
        assert_eq!(n, "mine");
    }

    #[test]
    fn resolve_ignores_a_blank_user_name() {
        let n = resolve(None, None, &url("https://e.com/a.zip"), Some(" . "));
        assert_eq!(n, "a.zip");
    }

    #[test]
    fn resolve_caps_long_names_and_keeps_the_extension() {
        let long = format!("https://e.com/{}.zip", "é".repeat(200));
        let n = resolve(None, None, &url(&long), None);
        assert!(n.len() <= 250 && n.ends_with(".zip"), "{n}");
    }

    // 250 bytes: the 255-byte name limit less the ".part" suffix.
    #[rstest::rstest]
    #[case::long_with_extension("a".repeat(300) + ".zip", "a".repeat(246) + ".zip")]
    #[case::long_without_extension("a".repeat(300), "a".repeat(250))]
    #[case::at_the_limit("a".repeat(246) + ".zip", "a".repeat(246) + ".zip")]
    #[case::one_byte_over("a".repeat(247) + ".zip", "a".repeat(246) + ".zip")]
    #[case::cut_inside_a_character("a".to_string() + &"é".repeat(200) + ".zip", "a".to_string() + &"é".repeat(122) + ".zip")]
    fn truncate_keeps_the_most_that_fits(#[case] name: String, #[case] expected: String) {
        assert_eq!(truncate(&name), expected);
    }
}
