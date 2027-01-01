//! An HTTPS front for the test server: TLS with a self-signed certificate
//! (`tests/fixtures/test-only-self-signed.*.der`, for 127.0.0.1 and localhost,
//! generated with openssl and used nowhere else), passed through to a plain
//! [`super::server::TestServer`] address, so its files, faults and request log
//! work over HTTPS too. Kept out of `server.rs`, which the app's IPC tests
//! include without this crate's TLS dev-dependency.
#![allow(dead_code, reason = "shared by several test crates; each uses a subset")]
#![allow(
    clippy::expect_used,
    reason = "test support: a front that cannot start should abort the test"
)]

use std::sync::Arc;

use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const CERT: &[u8] = include_bytes!("../fixtures/test-only-self-signed.cert.der");
const KEY: &[u8] = include_bytes!("../fixtures/test-only-self-signed.key.der");

pub struct TlsFront {
    /// `https://127.0.0.1:<port>`
    pub base: String,
}

impl TlsFront {
    /// Serve HTTPS on a free local port, passing each connection to `backend`
    /// (`http://host:port`, as `TestServer::base`).
    pub async fn start(backend: &str) -> Self {
        let backend = backend.trim_start_matches("http://").to_owned();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY));
        let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(CERT)], key)
            .expect("test certificate");
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind TLS front");
        let addr = listener.local_addr().expect("TLS front address");
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let (acceptor, backend) = (acceptor.clone(), backend.clone());
                tokio::spawn(async move {
                    // A client that refuses the certificate ends the handshake.
                    let Ok(mut tls) = acceptor.accept(sock).await else {
                        return;
                    };
                    let Ok(mut plain) = TcpStream::connect(&backend).await else {
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut tls, &mut plain).await;
                });
            }
        });
        Self {
            base: format!("https://{addr}"),
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
}
