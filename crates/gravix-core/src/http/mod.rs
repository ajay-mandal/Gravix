// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from Xtreme Download Manager (XDM), Copyright (C) Subhra Das Gupta,
// GNU GPL with no version limit (used here under version 3, GPL-2.0 §9): HttpChannel.java.
// Changed for Gravix: rewritten in Rust, 2027.

//! Gravix's own segmented HTTP download engine, ported from XDM: several
//! connections per file, one preallocated part file, a resume journal.
//!
//! Every request is HTTP/1.1 (reqwest is built without HTTP/2, so segments get
//! their own TCP connections) with `Accept-Encoding: identity` (no transparent
//! decompression, so byte offsets match the file).

pub(crate) mod engine;
mod limiter;
pub(crate) mod naming;
mod probe;
pub(crate) mod segments;

use std::time::Duration;

use reqwest::header::{ACCEPT_ENCODING, HeaderMap, HeaderValue};
use reqwest::{StatusCode, Url};

pub(crate) use limiter::Limiter;
pub(crate) use probe::{Probe, Target, probe};

use crate::error::{CoreError, ErrorCode, Result};
use crate::model::ProxySetting;

const USER_AGENT: &str = concat!("Gravix/", env!("CARGO_PKG_VERSION"));
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// XDM's `networkTimeout`: a connection silent this long is dropped and retried.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 10;

/// An HTTP client through `proxy`: the one shared by every download of a
/// manager, or, with `ignore_certificate_errors`, one for a single download
/// run, so that no verified download reuses its connections.
///
/// # Errors
/// `InvalidSettings` for a proxy [`check_proxy`] refuses; `Unknown` when the
/// TLS backend can't start.
pub(crate) fn client(proxy: &ProxySetting, ignore_certificate_errors: bool) -> Result<reqwest::Client> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(headers)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
        .tls_danger_accept_invalid_certs(ignore_certificate_errors);
    builder = match proxy {
        ProxySetting::System => builder,
        ProxySetting::None => builder.no_proxy(),
        ProxySetting::Manual { url } => {
            let url = check_proxy(url)?;
            // reqwest's message may quote the URL.
            let proxy = reqwest::Proxy::all(url.as_str())
                .map_err(|_| CoreError::new(ErrorCode::InvalidSettings, "the proxy is unusable"))?;
            builder.proxy(proxy)
        }
    };
    builder.build().map_err(|e| {
        CoreError::new(
            ErrorCode::Unknown,
            format!("could not start the HTTP client: {e}"),
        )
    })
}

/// A manual proxy's URL: http, https, socks5 or socks5h, with a host and a
/// port, and without a user name or password (they would be stored in the
/// database and passed to yt-dlp on its command line).
///
/// # Errors
/// `InvalidSettings`, saying what is wrong. The message leaves out the URL,
/// which may hold a password.
pub(crate) fn check_proxy(url: &str) -> Result<Url> {
    let invalid = |why: &str| CoreError::new(ErrorCode::InvalidSettings, format!("the proxy {why}"));
    // The parser trims spaces and refuses an empty host.
    let parsed = Url::parse(url).map_err(|_| invalid("is not a URL"))?;
    if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
        return Err(invalid(
            "must start with http://, https://, socks5:// or socks5h://",
        ));
    }
    // Without a host there is no port either.
    if parsed.port_or_known_default().is_none() {
        return Err(invalid("needs a host and a port"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid("can't include a user name or password yet"));
    }
    Ok(parsed)
}

/// A failure below HTTP: DNS, connect, TLS, reset, timeout.
pub(crate) fn transport_error(e: &reqwest::Error) -> CoreError {
    let code = if e.is_timeout() {
        ErrorCode::Timeout
    } else if refused_certificate(e) {
        return CoreError::new(
            ErrorCode::Certificate,
            format!("the site's certificate was refused: {}", error_chain(e)),
        );
    } else {
        ErrorCode::Network
    };
    CoreError::new(code, format!("network error: {}", error_chain(e)))
}

/// Whether rustls refused the server's certificate somewhere in `e`'s causes.
/// An `io::Error`'s `source()` skips the error it wraps, so look inside it.
fn refused_certificate(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(e);
    while let Some(err) = next {
        if matches!(err.downcast_ref(), Some(rustls::Error::InvalidCertificate(_))) {
            return true;
        }
        next = match err.downcast_ref::<std::io::Error>() {
            Some(io) => io
                .get_ref()
                .map(|inner| inner as &(dyn std::error::Error + 'static)),
            None => err.source(),
        };
    }
    false
}

/// reqwest's top-level message is generic ("error sending request"); the
/// cause says what happened.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        source = s.source();
    }
    msg
}

/// An HTTP status that means the server won't serve the file.
pub(crate) fn status_error(status: StatusCode) -> CoreError {
    let code = match status.as_u16() {
        401 | 407 => ErrorCode::LoginRequired,
        403 => ErrorCode::Forbidden,
        500..=599 | 408 | 429 => ErrorCode::Network,
        _ => ErrorCode::Unavailable,
    };
    CoreError::new(code, format!("the server answered {status}"))
}

/// A status worth retrying after a pause.
pub(crate) fn retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
}

/// `Content-Range: bytes <start>-<end>/<total|*>` → `(start, end exclusive, total)`.
pub(crate) fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let spec = value.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = spec.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let start: u64 = a.trim().parse().ok()?;
    let end: u64 = b.trim().parse::<u64>().ok()?.checked_add(1)?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };
    (start < end && total.is_none_or(|t| end <= t)).then_some((start, end, total))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("bytes 0-99/1000", Some((0, 100, Some(1000))))]
    #[case("bytes 100-999/1000", Some((100, 1000, Some(1000))))]
    #[case("bytes 0-99/*", Some((0, 100, None)))]
    #[case("bytes  5-5/6", Some((5, 6, Some(6))))]
    #[case("bytes */1000", None)]
    #[case("bytes 10-5/1000", None)]
    #[case("bytes 6-5/1000", None)]
    #[case("bytes 0-1000/1000", None)]
    #[case("items 0-1/2", None)]
    #[case("bytes 0-x/2", None)]
    fn content_range_parses(#[case] value: &str, #[case] expected: Option<(u64, u64, Option<u64>)>) {
        assert_eq!(parse_content_range(value), expected);
    }

    #[tokio::test]
    async fn stalled_server_is_a_timeout() {
        let server = crate::test_server::TestServer::start().await;
        let mut r = crate::test_server::Resource::new(64 * 1024);
        r.delay = Duration::from_secs(5);
        let url = server.file("/stall", r);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();

        let e = client.get(url).send().await.unwrap().bytes().await.unwrap_err();

        assert_eq!(transport_error(&e).code, ErrorCode::Timeout);
    }

    #[tokio::test]
    async fn self_signed_site_is_a_certificate_error() {
        let server = crate::test_server::TestServer::start().await;
        let tls = crate::test_tls::TlsFront::start(&server.base).await;
        let e = client(&ProxySetting::System, false)
            .unwrap()
            .get(tls.url("/"))
            .send()
            .await
            .unwrap_err();

        assert_eq!(transport_error(&e).code, ErrorCode::Certificate);
    }

    #[tokio::test]
    async fn ignoring_certificate_errors_reaches_a_self_signed_site() {
        let server = crate::test_server::TestServer::start().await;
        let tls = crate::test_tls::TlsFront::start(&server.base).await;
        server.file("/f", crate::test_server::Resource::new(10));

        let r = client(&ProxySetting::System, true)
            .unwrap()
            .get(tls.url("/f"))
            .send()
            .await
            .unwrap();

        assert_eq!(r.status(), StatusCode::OK);
    }

    /// An error that reports `inner` as its cause, as reqwest and hyper do.
    #[derive(Debug)]
    struct Wrapped(Box<dyn std::error::Error + Send + Sync>);

    impl std::fmt::Display for Wrapped {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("wrapped")
        }
    }

    impl std::error::Error for Wrapped {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self.0.as_ref())
        }
    }

    fn bad_cert() -> rustls::Error {
        rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer)
    }

    #[rstest]
    #[case::bare(Box::new(bad_cert()), true)]
    #[case::in_io(Box::new(std::io::Error::other(bad_cert())), true)]
    #[case::in_io_in_io(Box::new(std::io::Error::other(std::io::Error::other(bad_cert()))), true)]
    #[case::cause_of_io(Box::new(Wrapped(Box::new(std::io::Error::other(bad_cert())))), true)]
    #[case::other_tls_error(Box::new(std::io::Error::other(rustls::Error::HandshakeNotComplete)), false)]
    #[case::plain_io(Box::new(std::io::Error::from(std::io::ErrorKind::ConnectionReset)), false)]
    #[case::cause_is_not_tls(Box::new(Wrapped(Box::new(std::io::Error::other("reset")))), false)]
    fn refused_certificate_is_found_among_the_causes(
        #[case] e: Box<dyn std::error::Error + Send + Sync>,
        #[case] expected: bool,
    ) {
        assert_eq!(refused_certificate(e.as_ref()), expected);
    }

    #[tokio::test]
    async fn refused_connection_is_a_network_error() {
        let e = client(&ProxySetting::System, false)
            .unwrap()
            .get("http://127.0.0.1:9/")
            .send()
            .await
            .unwrap_err();

        assert_eq!(transport_error(&e).code, ErrorCode::Network);
    }

    #[rstest]
    #[case(401, ErrorCode::LoginRequired)]
    #[case(407, ErrorCode::LoginRequired)]
    #[case(403, ErrorCode::Forbidden)]
    #[case(404, ErrorCode::Unavailable)]
    #[case(410, ErrorCode::Unavailable)]
    #[case(400, ErrorCode::Unavailable)]
    #[case(503, ErrorCode::Network)]
    #[case(429, ErrorCode::Network)]
    #[case(408, ErrorCode::Network)]
    fn status_maps_to(#[case] status: u16, #[case] code: ErrorCode) {
        assert_eq!(status_error(StatusCode::from_u16(status).unwrap()).code, code);
    }

    #[rstest]
    #[case(408, true)]
    #[case(429, true)]
    #[case(500, true)]
    #[case(502, true)]
    #[case(503, true)]
    #[case(504, true)]
    #[case(501, false)]
    #[case(404, false)]
    #[case(403, false)]
    fn retryable_statuses(#[case] status: u16, #[case] expected: bool) {
        assert_eq!(retryable_status(StatusCode::from_u16(status).unwrap()), expected);
    }

    /// A test error with an optional cause.
    #[derive(Debug)]
    struct Chain(&'static str, Option<Box<Chain>>);

    impl std::fmt::Display for Chain {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Chain {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|c| c as &(dyn std::error::Error + 'static))
        }
    }

    #[rstest]
    #[case::alone(Chain("timed out", None), "timed out")]
    #[case::with_causes(
        Chain(
            "error sending request",
            Some(Box::new(Chain("connect failed", Some(Box::new(Chain("refused", None))))))
        ),
        "error sending request: connect failed: refused"
    )]
    fn error_chain_joins_the_causes(#[case] error: Chain, #[case] expected: &str) {
        assert_eq!(error_chain(&error), expected);
    }
}
