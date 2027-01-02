//! A fault-injecting HTTP/1.1 test server for the download engine
//! (MIGRATION_PLAN §8). Hand-rolled on tokio so a test can cut a body at any
//! byte, ignore Range, change validators mid-download, cap connections, or
//! redirect between mirrors. It is also an HTTP, CONNECT and SOCKS5 proxy,
//! with a login if asked. Every request is logged.
//!
//! Shared by the core's unit tests, its integration tests and the app's IPC
//! tests (each includes this file with `#[path]`), so each uses a subset.
#![allow(dead_code, reason = "shared by several test crates; each uses a subset")]
#![allow(
    clippy::expect_used,
    reason = "test support: a server that cannot bind should abort the test"
)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Deterministic file content: `len` bytes from a fixed pseudo-random stream.
pub fn body(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect()
}

/// A file the server serves, and how it misbehaves.
#[derive(Debug, Clone)]
pub struct Resource {
    pub body: Arc<Vec<u8>>,
    /// Honour `Range` (206). Off: always 200 with the whole body.
    pub ranges: bool,
    /// Send `Content-Length`. Off: close-delimited body (or chunked).
    pub length: bool,
    /// `Transfer-Encoding: chunked` (only when `length` is off).
    pub chunked: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: String,
    pub disposition: Option<String>,
    /// Close the connection after this many body bytes, for the next `n` responses.
    pub drop_after: Option<(u64, usize)>,
    /// Pause between 16 KiB chunks.
    pub delay: Duration,
    /// Answer these statuses (in order) before serving normally.
    pub fail_first: VecDeque<u16>,
    /// Answer these statuses (in order) to requests that resume from a byte
    /// offset; probes (`bytes=0-`) are served normally.
    pub fail_resumes: VecDeque<u16>,
    /// At most this many bodies in flight; extra requests get the status.
    pub max_conns: Option<(usize, u16)>,
    /// Only serve requests whose query is exactly this; others get
    /// `expired_status` (an expired signed URL).
    pub require_query: Option<String>,
    pub expired_status: u16,
    /// Lie in the `Content-Range` of 206 answers that don't start at 0.
    pub bad_range: Option<BadRange>,
    /// Serve ranges even when `If-Range` doesn't match (a broken cache).
    pub ignore_if_range: bool,
    /// Sent as `Content-Encoding`; the body is served as is.
    pub content_encoding: Option<String>,
    /// Ask for a Basic login: requests without it get a 401.
    pub auth: Option<Auth>,
}

/// The Basic login a resource asks for.
#[derive(Debug, Clone)]
pub struct Auth {
    /// The `Authorization` value that gets in, e.g. `Basic bWU6cHc=` (me:pw).
    pub expected: String,
    /// The 401's `WWW-Authenticate` headers, one per entry.
    pub challenges: Vec<String>,
}

impl Auth {
    /// `expected`, challenged with `Basic realm="files"`.
    pub fn basic(expected: &str) -> Self {
        Self {
            expected: expected.into(),
            challenges: vec![r#"Basic realm="files""#.into()],
        }
    }
}

/// How a broken server misreports a range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadRange {
    /// Claims the range starts one byte earlier than asked.
    WrongStart,
    /// Claims a total one byte larger than the file.
    WrongTotal,
}

impl Resource {
    pub fn new(len: usize) -> Self {
        Self {
            body: Arc::new(body(len)),
            ranges: true,
            length: true,
            chunked: false,
            etag: Some("\"v1\"".into()),
            last_modified: Some("Wed, 01 Jan 2025 00:00:00 GMT".into()),
            content_type: "application/octet-stream".into(),
            disposition: None,
            drop_after: None,
            delay: Duration::ZERO,
            fail_first: VecDeque::new(),
            fail_resumes: VecDeque::new(),
            max_conns: None,
            require_query: None,
            expired_status: 403,
            bad_range: None,
            ignore_if_range: false,
            content_encoding: None,
            auth: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Route {
    File(Box<Resource>),
    /// 302 to each target in turn (paths on this server, with query).
    Redirect(Vec<String>),
    /// 302 to the target for the right login; otherwise 401 with its
    /// challenges.
    LockedRedirect(Auth, String),
    Html,
    Status(u16),
    /// Close the connection without answering (as when the network drops).
    HangUp,
}

/// One request the server received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logged {
    pub path: String,
    pub query: Option<String>,
    pub range: Option<String>,
    pub if_range: Option<String>,
    pub accept_encoding: Option<String>,
    /// Reached as a proxy: `http://<host>` for an HTTP proxy request,
    /// `socks5://<host>:<port>` for a SOCKS5 connection.
    pub via: Option<String>,
    pub authorization: Option<String>,
    /// The proxy login it came with, `user:password` (an HTTP proxy's Basic
    /// header decoded, or SOCKS5's user name and password).
    pub proxy_login: Option<String>,
}

#[derive(Default)]
struct State {
    routes: HashMap<String, Route>,
    redirect_turn: HashMap<String, usize>,
    log: Vec<Logged>,
    /// The login, `user:password`, a proxied request needs.
    proxy_login: Option<String>,
}

pub struct TestServer {
    pub base: String,
    state: Arc<Mutex<State>>,
    in_flight: Arc<AtomicUsize>,
}

impl TestServer {
    /// Start on a free local port. Unknown paths answer a small HTML page.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind test server");
        let addr = listener.local_addr().expect("test server address");
        let state = Arc::new(Mutex::new(State::default()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let (s, f) = (Arc::clone(&state), Arc::clone(&in_flight));
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(serve(sock, Arc::clone(&s), Arc::clone(&f)));
            }
        });
        Self {
            base: format!("http://{addr}"),
            state,
            in_flight,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub fn route(&self, path: &str, route: Route) {
        self.lock().routes.insert(path.into(), route);
    }

    /// Serve `resource` at `path` and return its URL.
    pub fn file(&self, path: &str, resource: Resource) -> String {
        self.route(path, Route::File(Box::new(resource)));
        self.url(path)
    }

    /// Change a file while it is being downloaded.
    pub fn update(&self, path: &str, f: impl FnOnce(&mut Resource)) {
        if let Some(Route::File(r)) = self.lock().routes.get_mut(path) {
            f(r);
        }
    }

    pub fn log(&self) -> Vec<Logged> {
        self.lock().log.clone()
    }

    /// Logged requests for one path.
    pub fn requests(&self, path: &str) -> Vec<Logged> {
        self.log().into_iter().filter(|l| l.path == path).collect()
    }

    pub fn clear_log(&self) {
        self.lock().log.clear();
    }

    /// As a proxy, let through only requests with this login: an HTTP proxy
    /// request or CONNECT gets 407 without it, a SOCKS5 handshake fails.
    pub fn require_proxy_login(&self, user: &str, password: &str) {
        self.lock().proxy_login = Some(format!("{user}:{password}"));
    }
}

struct Request {
    /// `host:port` of a CONNECT.
    connect: Option<String>,
    path: String,
    query: Option<String>,
    headers: HashMap<String, String>,
    via: Option<String>,
    proxy_login: Option<String>,
}

/// A SOCKS5 greeting, user name and password if the client offers them
/// (refused unless they are `required`, when set), and CONNECT: answer as if
/// connected, then serve the tunnelled HTTP request ourselves. Returns
/// `socks5://host:port` and the login.
async fn socks5_handshake(sock: &mut TcpStream, required: Option<&str>) -> Option<(String, Option<String>)> {
    let mut head = [0u8; 2];
    sock.read_exact(&mut head).await.ok()?;
    let mut methods = vec![0u8; usize::from(head[1])];
    sock.read_exact(&mut methods).await.ok()?;
    let mut login = None;
    if methods.contains(&2) {
        sock.write_all(&[5, 2]).await.ok()?;
        // RFC 1929: version, then the user name and password, each with its length.
        let _version = field_byte(sock).await?;
        let user = socks_field(sock).await?;
        let password = socks_field(sock).await?;
        let given = format!("{user}:{password}");
        let accepted = required.is_none_or(|r| r == given);
        sock.write_all(&[1, u8::from(!accepted)]).await.ok()?;
        if !accepted {
            return None;
        }
        login = Some(given);
    } else if required.is_some() {
        // No acceptable method.
        sock.write_all(&[5, 0xFF]).await.ok()?;
        return None;
    } else {
        sock.write_all(&[5, 0]).await.ok()?;
    }
    let mut req = [0u8; 4];
    sock.read_exact(&mut req).await.ok()?;
    let host = match req[3] {
        1 => {
            let mut ip = [0u8; 4];
            sock.read_exact(&mut ip).await.ok()?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            sock.read_exact(&mut len).await.ok()?;
            let mut name = vec![0u8; usize::from(len[0])];
            sock.read_exact(&mut name).await.ok()?;
            String::from_utf8(name).ok()?
        }
        _ => return None,
    };
    let mut port = [0u8; 2];
    sock.read_exact(&mut port).await.ok()?;
    sock.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
    Some((format!("socks5://{host}:{}", u16::from_be_bytes(port)), login))
}

async fn field_byte(sock: &mut TcpStream) -> Option<u8> {
    let mut b = [0u8; 1];
    sock.read_exact(&mut b).await.ok()?;
    Some(b[0])
}

/// A length byte, then that many bytes of text.
async fn socks_field(sock: &mut TcpStream) -> Option<String> {
    let len = field_byte(sock).await?;
    let mut value = vec![0u8; usize::from(len)];
    sock.read_exact(&mut value).await.ok()?;
    String::from_utf8(value).ok()
}

/// `Basic <base64>` decoded to `user:password`.
fn basic_login(header: &str) -> Option<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let encoded = header.strip_prefix("Basic ")?.trim_end_matches('=');
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::new();
    for c in encoded.bytes() {
        let value = ALPHABET.iter().position(|&a| a == c)?;
        bits = (bits << 6) | u32::try_from(value).ok()?;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push(u8::try_from((bits >> count) & 0xFF).ok()?);
        }
    }
    String::from_utf8(out).ok()
}

async fn read_request(sock: &mut TcpStream, required: Option<&str>) -> Option<Request> {
    let mut first = [0u8; 1];
    let mut via = None;
    let mut proxy_login = None;
    if sock.peek(&mut first).await.ok()? == 1 && first[0] == 5 {
        let (socks, login) = socks5_handshake(sock, required).await?;
        via = Some(socks);
        proxy_login = login;
    }
    let mut buf = Vec::new();
    let mut byte = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = sock.read(&mut byte).await.ok()?;
        if n == 0 || buf.len() > 64 * 1024 {
            return None;
        }
        buf.extend_from_slice(&byte[..n]);
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_string();
    let mut target = request_line.next()?.to_string();
    let mut connect = None;
    // An HTTP proxy request names the whole URL: serve its path.
    if let Some(rest) = target.strip_prefix("http://") {
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        via = Some(format!("http://{host}"));
        target = if path.is_empty() { "/".into() } else { path.into() };
    } else if method == "CONNECT" {
        via = Some(format!("connect://{target}"));
        connect = Some(target);
        target = "CONNECT".into();
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (target, None),
    };
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    if let Some(header) = headers.get("proxy-authorization") {
        proxy_login = basic_login(header);
    }
    Some(Request {
        connect,
        path,
        query,
        headers,
        via,
        proxy_login,
    })
}

/// A CONNECT with the right login (if one is required): 200, then pass
/// bytes both ways to the target. Otherwise 407.
async fn tunnel(sock: &mut TcpStream, target: &str, allowed: bool) -> std::io::Result<()> {
    if !allowed {
        return proxy_challenge(sock).await;
    }
    let mut upstream = TcpStream::connect(target).await?;
    sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .await?;
    tokio::io::copy_bidirectional(sock, &mut upstream)
        .await
        .map(|_| ())
}

async fn proxy_challenge(sock: &mut TcpStream) -> std::io::Result<()> {
    let head = [
        ("Proxy-Authenticate", r#"Basic realm="proxy""#.to_string()),
        ("Content-Length", "0".into()),
    ];
    write_head(sock, 407, &head).await
}

async fn serve(mut sock: TcpStream, state: Arc<Mutex<State>>, in_flight: Arc<AtomicUsize>) {
    let required = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .proxy_login
        .clone();
    let Some(req) = read_request(&mut sock, required.as_deref()).await else {
        return;
    };
    // A SOCKS5 login was checked in the handshake; an HTTP proxy's here.
    let allowed = required.is_none()
        || req.proxy_login == required
        || req.via.as_deref().is_some_and(|v| v.starts_with("socks5://"));
    let route = {
        let mut st = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.log.push(Logged {
            path: req.path.clone(),
            query: req.query.clone(),
            range: req.headers.get("range").cloned(),
            if_range: req.headers.get("if-range").cloned(),
            accept_encoding: req.headers.get("accept-encoding").cloned(),
            via: req.via.clone(),
            authorization: req.headers.get("authorization").cloned(),
            proxy_login: req.proxy_login.clone(),
        });
        if let Some(target) = &req.connect {
            Step::Tunnel(target.clone(), allowed)
        } else if req.via.is_some() && !allowed {
            Step::ProxyChallenge
        } else {
            let route = st.routes.get(&req.path).cloned().unwrap_or(Route::Html);
            match route {
                Route::Redirect(targets) => {
                    let turn = st.redirect_turn.entry(req.path.clone()).or_default();
                    let target = targets
                        .get(*turn % targets.len().max(1))
                        .cloned()
                        .unwrap_or_default();
                    *turn += 1;
                    Step::Redirect(target)
                }
                Route::LockedRedirect(auth, target) => {
                    if req.headers.get("authorization") == Some(&auth.expected) {
                        Step::Redirect(target)
                    } else {
                        Step::Challenge(auth)
                    }
                }
                Route::File(mut r) => {
                    let resumes = req
                        .headers
                        .get("range")
                        .is_some_and(|h| !h.starts_with("bytes=0-"));
                    let status = r
                        .fail_first
                        .pop_front()
                        .or_else(|| if resumes { r.fail_resumes.pop_front() } else { None });
                    let drop = match r.drop_after {
                        Some((at, n)) if n > 0 => {
                            r.drop_after = Some((at, n - 1));
                            Some(at)
                        }
                        _ => None,
                    };
                    let snapshot = r.clone();
                    st.routes.insert(req.path.clone(), Route::File(r));
                    match status {
                        Some(code) => Step::Status(code),
                        None => Step::File(snapshot, drop),
                    }
                }
                Route::Html => Step::Html,
                Route::Status(code) => Step::Status(code),
                Route::HangUp => Step::HangUp,
            }
        }
    };
    let _ = match route {
        Step::Tunnel(target, allowed) => tunnel(&mut sock, &target, allowed).await,
        Step::ProxyChallenge => proxy_challenge(&mut sock).await,
        Step::Redirect(to) => {
            write_head(
                &mut sock,
                302,
                &[("Location", to), ("Content-Length", "0".into())],
            )
            .await
        }
        Step::Challenge(auth) => challenge(&mut sock, &auth).await,
        Step::Status(code) => write_head(&mut sock, code, &[("Content-Length", "0".into())]).await,
        Step::Html => {
            let page = b"<!doctype html><html><body>page</body></html>";
            let head = [
                ("Content-Type", "text/html; charset=utf-8".to_string()),
                ("Content-Length", page.len().to_string()),
            ];
            match write_head(&mut sock, 200, &head).await {
                Ok(()) => sock.write_all(page).await,
                Err(e) => Err(e),
            }
        }
        Step::File(r, drop) => serve_file(&mut sock, &req, &r, drop, &in_flight).await,
        Step::HangUp => Ok(()),
    };
    let _ = sock.shutdown().await;
}

enum Step {
    Tunnel(String, bool),
    ProxyChallenge,
    Redirect(String),
    Challenge(Auth),
    Status(u16),
    Html,
    File(Box<Resource>, Option<u64>),
    HangUp,
}

/// 401 with the login's challenges.
async fn challenge(sock: &mut TcpStream, auth: &Auth) -> std::io::Result<()> {
    let mut head: Vec<(&str, String)> = auth
        .challenges
        .iter()
        .map(|c| ("WWW-Authenticate", c.clone()))
        .collect();
    head.push(("Content-Length", "0".into()));
    write_head(sock, 401, &head).await
}

/// Parse `bytes=a-b` / `bytes=a-` against a length.
fn parse_range(h: &str, len: u64) -> Option<(u64, u64)> {
    let spec = h.strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let start: u64 = a.trim().parse().ok()?;
    let end = match b.trim() {
        "" => len.checked_sub(1)?,
        b => b.parse::<u64>().ok()?.min(len.checked_sub(1)?),
    };
    Some((start, end))
}

async fn serve_file(
    sock: &mut TcpStream,
    req: &Request,
    r: &Resource,
    drop: Option<u64>,
    in_flight: &AtomicUsize,
) -> std::io::Result<()> {
    if let Some(auth) = &r.auth
        && req.headers.get("authorization") != Some(&auth.expected)
    {
        return challenge(sock, auth).await;
    }
    if let Some(q) = &r.require_query
        && req.query.as_ref() != Some(q)
    {
        return write_head(sock, r.expired_status, &[("Content-Length", "0".into())]).await;
    }
    let slot = Slot::take(in_flight);
    if let Some((max, code)) = r.max_conns
        && slot.count > max
    {
        return write_head(sock, code, &[("Content-Length", "0".into())]).await;
    }
    let len = r.body.len() as u64;
    let if_range_ok = match req.headers.get("if-range") {
        None => true,
        Some(_) if r.ignore_if_range => true,
        // A weak ETag never matches (RFC 9110 §13.1.5).
        Some(v) if v.starts_with("\"") => r.etag.as_deref() == Some(v.as_str()),
        Some(v) if v.starts_with("W/") => false,
        Some(v) => r.last_modified.as_deref() == Some(v.as_str()),
    };
    let range = req
        .headers
        .get("range")
        .filter(|_| r.ranges && if_range_ok)
        .map(|h| parse_range(h, len));
    let mut head: Vec<(&str, String)> = vec![("Content-Type", r.content_type.clone())];
    if let Some(e) = &r.etag {
        head.push(("ETag", e.clone()));
    }
    if let Some(l) = &r.last_modified {
        head.push(("Last-Modified", l.clone()));
    }
    if let Some(d) = &r.disposition {
        head.push(("Content-Disposition", d.clone()));
    }
    if r.ranges {
        head.push(("Accept-Ranges", "bytes".into()));
    }
    if let Some(e) = &r.content_encoding {
        head.push(("Content-Encoding", e.clone()));
    }
    let (status, start, end) = match range {
        Some(Some((a, b))) if a <= b && a < len => {
            let range = match r.bad_range.filter(|_| a > 0) {
                Some(BadRange::WrongStart) => format!("bytes {}-{b}/{len}", a - 1),
                Some(BadRange::WrongTotal) => format!("bytes {a}-{b}/{}", len + 1),
                None => format!("bytes {a}-{b}/{len}"),
            };
            head.push(("Content-Range", range));
            (206, a, b + 1)
        }
        Some(_) => {
            head.push(("Content-Range", format!("bytes */{len}")));
            head.push(("Content-Length", "0".into()));
            return write_head(sock, 416, &head).await;
        }
        None => (200, 0, len),
    };
    if r.length {
        head.push(("Content-Length", (end - start).to_string()));
    } else if r.chunked {
        head.push(("Transfer-Encoding", "chunked".into()));
    }
    write_head(sock, status, &head).await?;
    let data = &r.body[usize::try_from(start).unwrap_or(0)..usize::try_from(end).unwrap_or(0)];
    let limit = drop.map_or(data.len(), |d| {
        data.len().min(usize::try_from(d).unwrap_or(usize::MAX))
    });
    for chunk in data[..limit].chunks(16 * 1024) {
        if !r.delay.is_zero() {
            tokio::time::sleep(r.delay).await;
        }
        if r.chunked && !r.length {
            sock.write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                .await?;
            sock.write_all(chunk).await?;
            sock.write_all(b"\r\n").await?;
        } else {
            sock.write_all(chunk).await?;
        }
    }
    if drop.is_none() && r.chunked && !r.length {
        sock.write_all(b"0\r\n\r\n").await?;
    }
    sock.flush().await
}

/// Counts bodies in flight for `max_conns`.
struct Slot<'a> {
    counter: &'a AtomicUsize,
    count: usize,
}

impl<'a> Slot<'a> {
    fn take(counter: &'a AtomicUsize) -> Self {
        let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
        Self { counter, count }
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn write_head(sock: &mut TcpStream, status: u16, headers: &[(&str, String)]) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} X\r\nConnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    sock.write_all(head.as_bytes()).await
}
