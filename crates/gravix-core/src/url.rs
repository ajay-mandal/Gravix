//! Checking a pasted link before it reaches yt-dlp.

use reqwest::Url;

use crate::credentials::{Credentials, origin_of};
use crate::error::{CoreError, ErrorCode, Result};
use crate::http::naming::percent_decode;

/// A site's login taken out of a pasted link: its origin and the login.
pub(crate) type PastedLogin = (String, Credentials);

/// Trim a pasted link and accept only `http` / `https` with a host.
/// A link pasted without a scheme (`youtube.com/watch?v=…`) gets `https://`.
///
/// # Errors
/// `InvalidUrl` for anything else: other schemes, no host, spaces inside.
/// The message leaves the link out: it may hold a password.
pub(crate) fn normalize_url(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let invalid = || CoreError::new(ErrorCode::InvalidUrl, "not a web link");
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
    let authority = authority(rest);
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default();
    if host.is_empty() {
        return Err(invalid());
    }
    Ok(url)
}

/// [`normalize_url`], then take out a user name and password
/// (`https://me:pw@host/f`, percent-decoded): the link is kept without them,
/// and they become the site's login for this session.
///
/// # Errors
/// `InvalidUrl` as [`normalize_url`], or for a link with a login that can't
/// be parsed.
pub(crate) fn normalize_link(input: &str) -> Result<(String, Option<PastedLogin>)> {
    let url = normalize_url(input)?;
    if !authority(url.split_once("://").map_or("", |(_, rest)| rest)).contains('@') {
        return Ok((url, None));
    }
    let mut parsed = Url::parse(&url).map_err(|_| CoreError::new(ErrorCode::InvalidUrl, "not a web link"))?;
    let decode = |s: &str| String::from_utf8_lossy(&percent_decode(s)).into_owned();
    let login = Credentials {
        username: decode(parsed.username()),
        password: decode(parsed.password().unwrap_or_default()),
    };
    // Can't fail: the URL has a host, which `normalize_url` checked.
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let origin = origin_of(&parsed);
    Ok((parsed.into(), Some((origin, login))))
}

/// What comes before a link's path, query or fragment: `me@host:port`.
fn authority(rest: &str) -> &str {
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

/// `example.com/...` but not `mailto:x` or `foo`.
fn looks_like_host(s: &str) -> bool {
    let host = authority(s);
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

    #[test]
    fn refusal_leaves_out_the_password() {
        let e = normalize_url("https://me:secret@/").unwrap_err();

        assert!(!e.message.contains("secret"), "{}", e.message);
    }

    fn login(user: &str, pass: &str) -> Option<PastedLogin> {
        Some((
            "https://e.com".into(),
            Credentials {
                username: user.into(),
                password: pass.into(),
            },
        ))
    }

    #[rstest]
    #[case::user_and_password("https://me:pw@e.com/f.zip", "https://e.com/f.zip", login("me", "pw"))]
    #[case::user_only("https://me@e.com/f", "https://e.com/f", login("me", ""))]
    #[case::password_only("https://:pw@e.com/f", "https://e.com/f", login("", "pw"))]
    #[case::percent_encoded(
        "https://me%40home.net:p%3Aw%40rd@e.com/f",
        "https://e.com/f",
        login("me@home.net", "p:w@rd")
    )]
    #[case::at_in_path("https://e.com/@me/f", "https://e.com/@me/f", None)]
    #[case::at_in_query("https://e.com?u=me@x", "https://e.com?u=me@x", None)]
    #[case::at_in_fragment("https://e.com#me@x", "https://e.com#me@x", None)]
    #[case::none("https://e.com/f", "https://e.com/f", None)]
    fn login_is_taken_out_of_the_link(
        #[case] input: &str,
        #[case] expected_url: &str,
        #[case] expected_login: Option<PastedLogin>,
    ) {
        assert_eq!(
            normalize_link(input),
            Ok((expected_url.to_owned(), expected_login))
        );
    }

    #[test]
    fn link_with_a_login_that_is_not_a_url_is_refused() {
        let e = normalize_link("https://me:pw@e.com:99999/f").unwrap_err();

        assert_eq!((e.code, e.message.contains("pw")), (ErrorCode::InvalidUrl, false));
    }
}
