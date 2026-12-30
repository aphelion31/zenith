//! Serving HTTPS without a proxy in front: `server.protocol=https` with a certificate and its key.
//! Dependencies: tokio-rustls, the settings. Main functions: acceptor, listen. Side effects:
//! reads the certificate files at start, and again every `server.certs_watch_interval`.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Context as _;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        crypto::ring,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _},
        version::{TLS12, TLS13},
    },
    server::TlsStream,
};

use crate::platform::{self, Settings};

/// A client that does not finish its handshake in this time is dropped.
const HANDSHAKE: Duration = Duration::from_secs(10);

/// What answers handshakes, or nothing while the server speaks plain HTTP. With a watch
/// interval it follows the certificate files, keeping the last good pair while they are wrong.
pub fn acceptor(settings: &Settings) -> anyhow::Result<Option<watch::Receiver<TlsAcceptor>>> {
    let get = |key| platform::value(settings, key);
    if get("server.protocol") != Some("https") {
        return Ok(None);
    }
    let cert = get("server.cert_file").context("server.protocol is https, set server.cert_file")?;
    let key = get("server.cert_key").context("server.protocol is https, set server.cert_key")?;
    let tls13 = get("server.min_tls_version") == Some("TLS1.3");
    let (cert, key) = (cert.to_owned(), key.to_owned());
    let (current, watched) = watch::channel(load(&cert, &key, tls13)?);
    let every = get("server.certs_watch_interval").and_then(crate::data::query::duration);
    if let Some(every) = every.filter(|every| !every.is_zero()) {
        tokio::spawn(async move {
            while !current.is_closed() {
                tokio::time::sleep(every).await;
                match load(&cert, &key, tls13) {
                    Ok(next) => {
                        current.send_replace(next);
                    }
                    Err(error) => tracing::warn!(error = %format!("{error:#}"), "the certificate was not reloaded"),
                }
            }
        });
    }
    Ok(Some(watched))
}

fn load(cert: &str, key: &str, tls13: bool) -> anyhow::Result<TlsAcceptor> {
    let chain: Vec<CertificateDer> = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect)
        .with_context(|| format!("reading {cert}"))?;
    let key = PrivateKeyDer::from_pem_file(key).with_context(|| format!("reading {key}"))?;
    let versions: &[_] = if tls13 { &[&TLS13] } else { &[&TLS13, &TLS12] };
    // Named explicitly, the process has no default provider to rely on.
    #[allow(deprecated)]
    let mut config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_protocol_versions(versions)?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("the certificate and the key do not fit each other")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Connections that have finished their handshake.
pub struct Listener {
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

/// Takes connections from `tcp`. Each handshake has a task of its own, so that a slow client
/// does not hold up the others.
pub fn listen(tcp: TcpListener, acceptor: watch::Receiver<TlsAcceptor>) -> std::io::Result<Listener> {
    let local = tcp.local_addr()?;
    let (done, ready) = mpsc::channel(64);
    tokio::spawn(async move {
        while !done.is_closed() {
            let Ok((stream, peer)) = tcp.accept().await else {
                // Out of file descriptors, most likely.
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let (acceptor, done) = (acceptor.borrow().clone(), done.clone());
            tokio::spawn(async move {
                if let Ok(Ok(stream)) = tokio::time::timeout(HANDSHAKE, acceptor.accept(stream)).await {
                    let _ = done.send((stream, peer)).await;
                }
            });
        }
    });
    Ok(Listener { ready, local })
}

impl axum::serve::Listener for Listener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(connection) => connection,
            // The accepting task only ends with this listener.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local)
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, extract::ConnectInfo, routing::get, serve::ListenerExt as _};

    use super::*;

    fn write(dir: &std::path::Path) -> String {
        let own = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        std::fs::write(dir.join("cert.pem"), own.cert.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), own.signing_key.serialize_pem()).unwrap();
        own.cert.pem()
    }

    /// What a new connection that trusts only this certificate is answered.
    async fn ask(port: u16, trusted: &str) -> reqwest::Result<String> {
        let trusted = reqwest::Certificate::from_pem(trusted.as_bytes())?;
        let client = reqwest::Client::builder()
            .tls_built_in_root_certs(false)
            .add_root_certificate(trusted)
            .no_proxy()
            .build()?;
        client
            .get(format!("https://localhost:{port}/"))
            .send()
            .await?
            .text()
            .await
    }

    #[tokio::test]
    async fn https_follows_a_replaced_certificate() {
        let dir = std::env::temp_dir().join(format!("zenith-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = write(&dir);
        let settings = platform::read(|name| match name {
            "ZENITH_SERVER_PROTOCOL" => Some("https".into()),
            "ZENITH_SERVER_CERT_FILE" => Some(dir.join("cert.pem").display().to_string()),
            "ZENITH_SERVER_CERT_KEY" => Some(dir.join("key.pem").display().to_string()),
            "ZENITH_SERVER_CERTS_WATCH_INTERVAL" => Some("100ms".into()),
            _ => None,
        })
        .unwrap();
        let acceptor = acceptor(&settings).unwrap().unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listener = listen(tcp, acceptor).unwrap();
        let port = axum::serve::Listener::local_addr(&listener).unwrap().port();
        let app = Router::new().route(
            "/",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.ip().to_string() }),
        );
        let service = app.into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener.tap_io(|_| {}), service).await });

        // A client that connects and says nothing holds up nobody.
        let _silent = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        assert_eq!(ask(port, &first).await.unwrap(), "127.0.0.1");

        let second = write(&dir);
        let mut answered = false;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            answered = ask(port, &second).await.is_ok();
            if answered {
                break;
            }
        }
        assert!(answered, "the new certificate is not served");
        assert!(ask(port, &first).await.is_err());

        // A broken file leaves the last good pair in use.
        std::fs::write(dir.join("cert.pem"), "not a certificate").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(ask(port, &second).await.is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
