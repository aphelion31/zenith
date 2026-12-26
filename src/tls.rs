//! Serving HTTPS without a proxy in front: `server.protocol=https` with a certificate and its key.
//! Dependencies: tokio-rustls, the settings. Main functions: acceptor, listen. Side effects:
//! reads the certificate files once, at start.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Context as _;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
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

/// What answers handshakes, or nothing while the server speaks plain HTTP.
pub fn acceptor(settings: &Settings) -> anyhow::Result<Option<TlsAcceptor>> {
    let get = |key| platform::value(settings, key);
    if get("server.protocol") != Some("https") {
        return Ok(None);
    }
    let cert = get("server.cert_file").context("server.protocol is https, set server.cert_file")?;
    let key = get("server.cert_key").context("server.protocol is https, set server.cert_key")?;
    let chain: Vec<CertificateDer> = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect)
        .with_context(|| format!("reading {cert}"))?;
    let key = PrivateKeyDer::from_pem_file(key).with_context(|| format!("reading {key}"))?;
    let versions: &[_] = match get("server.min_tls_version") {
        Some("TLS1.3") => &[&TLS13],
        _ => &[&TLS13, &TLS12],
    };
    // Named explicitly, the process has no default provider to rely on.
    let mut config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_protocol_versions(versions)?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("the certificate and the key do not fit each other")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Some(TlsAcceptor::from(Arc::new(config))))
}

/// Connections that have finished their handshake.
pub struct Listener {
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

/// Takes connections from `tcp`. Each handshake has a task of its own, so that a slow client
/// does not hold up the others.
pub fn listen(tcp: TcpListener, acceptor: TlsAcceptor) -> std::io::Result<Listener> {
    let local = tcp.local_addr()?;
    let (done, ready) = mpsc::channel(64);
    tokio::spawn(async move {
        while !done.is_closed() {
            let Ok((stream, peer)) = tcp.accept().await else {
                // Out of file descriptors, most likely.
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let (acceptor, done) = (acceptor.clone(), done.clone());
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

    #[tokio::test]
    async fn https_is_served_with_the_given_certificate() {
        let own = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let dir = std::env::temp_dir().join(format!("zenith-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert, own.cert.pem()).unwrap();
        std::fs::write(&key, own.signing_key.serialize_pem()).unwrap();
        let settings = platform::read(|name| match name {
            "ZENITH_SERVER_PROTOCOL" => Some("https".into()),
            "ZENITH_SERVER_CERT_FILE" => Some(cert.display().to_string()),
            "ZENITH_SERVER_CERT_KEY" => Some(key.display().to_string()),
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
        let trusted = reqwest::Certificate::from_pem(own.cert.pem().as_bytes()).unwrap();
        let client = reqwest::Client::builder()
            .add_root_certificate(trusted)
            .no_proxy()
            .build()
            .unwrap();
        let answer = client.get(format!("https://localhost:{port}/")).send().await.unwrap();
        assert_eq!(answer.text().await.unwrap(), "127.0.0.1");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
