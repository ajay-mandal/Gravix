//! Checking a pasted link before it reaches yt-dlp.

use crate::error::{CoreError, ErrorCode, Result};

/// Trim a pasted link and accept only `http` / `https` with a host.
/// A link pasted without a scheme (`youtube.com/watch?v=…`) gets `https://`.
///
/// # Errors
/// `InvalidUrl` for anything else: other schemes, no host, spaces inside.
pub(crate) fn normalize_url(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let invalid = || CoreError::new(ErrorCode::InvalidUrl, format!("not a web link: {trimmed}"));
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid());
    }
    let lower = trimmed.to_ascii_lowercase();
    let (url, rest) = if lower.starts_with("https://") || lower.starts_with("http://") {
        let after = trimmed.find("://").map_or("", |i| &trimmed[i + 3..]);
        (trimmed.to_string(), after)
    } else if trimmed.contains("://") || !looks_like_host(trimmed) {
        return Err(invalid());
    } else {
        (format!("https://{trimmed}"), trimmed)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default();
    if host.is_empty() {
        return Err(invalid());
    }
    Ok(url)
}

/// `example.com/...` but not `mailto:x` or `foo`.
fn looks_like_host(s: &str) -> bool {
    let host = s.split(['/', '?', '#']).next().unwrap_or_default();
    host.contains('.') && !host.contains(':') && !host.starts_with('.') && !host.ends_with('.')
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::https("https://www.youtube.com/watch?v=a", "https://www.youtube.com/watch?v=a")]
    #[case::http("http://example.com/v.mp4", "http://example.com/v.mp4")]
    #[case::uppercase_scheme("HTTPS://example.com/v", "HTTPS://example.com/v")]
    #[case::surrounding_whitespace("  https://e.com/v\n", "https://e.com/v")]
    #[case::no_scheme("youtube.com/watch?v=a", "https://youtube.com/watch?v=a")]
    #[case::no_scheme_bare_host("vimeo.com", "https://vimeo.com")]
    #[case::port("https://e.com:8443/v", "https://e.com:8443/v")]
    fn accepts(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(normalize_url(input), Ok(expected.to_string()));
    }

    #[rstest]
    #[case::empty("")]
    #[case::blank("   ")]
    #[case::ftp("ftp://e.com/file")]
    #[case::file("file:///etc/passwd")]
    #[case::javascript("javascript:alert(1)")]
    #[case::no_host("https://")]
    #[case::credentials_only("https://user:pass@/")]
    #[case::inner_space("https://e.com/a b")]
    #[case::word("hello")]
    #[case::mailto("mailto:a@b.com")]
    #[case::leading_dot(".com/x")]
    fn rejects(#[case] input: &str) {
        assert_eq!(
            normalize_url(input).map_err(|e| e.code),
            Err(ErrorCode::InvalidUrl)
        );
    }
}
