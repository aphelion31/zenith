//! Reaching data sources through the operator's SOCKS5 proxy, which is spoken to over TLS with a
//! client certificate unless that is switched off.
//!
//! The clients of the data sources only connect to plain sockets, so each one is given a loopback
//! port that carries its bytes to the proxy.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncWrite, copy_bidirectional},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        ClientConfig, RootCertStore,
        crypto::ring,
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject as _},
    },
};
use tokio_socks::tcp::Socks5Stream;

use super::{DataSource, Key, limits};

/// Where the proxy is. The certificates and the key are paths of PEM files.
#[derive(Clone, Default)]
pub(crate) struct Server {
    pub address: String,
    pub insecure: bool,
    pub root_ca: Option<String>,
    pub certificate: Option<String>,
    pub key: Option<String>,
    pub server_name: Option<String>,
}

/// The proxy for one data source, with the name and password it gives there.
pub(super) struct Route {
    server: Server,
    user: String,
    password: String,
}

/// `None` for a data source that connects directly. One that asks for a proxy the server does not
/// have is refused, never connected directly.
pub(super) fn route(source: &DataSource) -> Result<Option<Route>, String> {
    if source.json_data["enableSecureSocksProxy"] != true {
        return Ok(None);
    }
    let server = limits()
        .socks
        .filter(|server| !server.address.is_empty())
        .ok_or("This data source needs the SOCKS proxy, which is not set up on this server")?;
    let secrets = Key::from_env()
        .open(&source.owner(), &source.secrets)
        .map_err(|_| "Stored credentials cannot be read")?;
    let user = source.json_data["secureSocksProxyUsername"]
        .as_str()
        .filter(|user| !user.is_empty())
        .unwrap_or(&source.uid);
    Ok(Some(Route {
        server,
        user: user.to_owned(),
        password: secrets.get("secureSocksProxyPassword").cloned().unwrap_or_default(),
    }))
}

trait Wire: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Wire for T {}

fn tls(server: &Server) -> Result<ClientConfig, String> {
    let certificates = |path: &str| {
        let found: Result<Vec<_>, _> = CertificateDer::pem_file_iter(path).and_then(Iterator::collect);
        found
            .ok()
            .filter(|found| !found.is_empty())
            .ok_or("A certificate of the SOCKS proxy cannot be read")
    };
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    if let Some(path) = &server.root_ca {
        for certificate in certificates(path)? {
            roots.add(certificate).map_err(|error| error.to_string())?;
        }
    }
    // Named explicitly, the process has no default provider to rely on.
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots);
    let (Some(certificate), Some(key)) = (&server.certificate, &server.key) else {
        return Ok(builder.with_no_client_auth());
    };
    let key = PrivateKeyDer::from_pem_file(key).map_err(|_| "The client key of the SOCKS proxy cannot be read")?;
    builder
        .with_client_auth_cert(certificates(certificate)?, key)
        .map_err(|error| error.to_string())
}

async fn dial(server: &Server, wait: Duration) -> Result<Box<dyn Wire>, String> {
    let failed = |error: std::io::Error| format!("Cannot reach the SOCKS proxy: {error}");
    let late = |_| "The SOCKS proxy did not answer in time".to_owned();
    let stream = timeout(wait, TcpStream::connect(&server.address))
        .await
        .map_err(late)?
        .map_err(failed)?;
    if server.insecure {
        return Ok(Box::new(stream));
    }
    let host = server
        .address
        .rsplit_once(':')
        .map_or(&*server.address, |(host, _)| host);
    let name = server
        .server_name
        .clone()
        .unwrap_or_else(|| host.trim_start_matches('[').trim_end_matches(']').to_owned());
    let name = ServerName::try_from(name).map_err(|_| "The server name of the SOCKS proxy is not valid")?;
    let connect = TlsConnector::from(Arc::new(tls(server)?)).connect(name, stream);
    let stream = timeout(wait, connect).await.map_err(late)?.map_err(failed)?;
    Ok(Box::new(stream))
}

async fn loopback() -> Result<(TcpListener, SocketAddr), String> {
    let failed = |error: std::io::Error| format!("Cannot open a port for the SOCKS proxy: {error}");
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(failed)?;
    let address = listener.local_addr().map_err(failed)?;
    Ok((listener, address))
}

/// The proxy for an HTTP client. The port closes once no connection arrives for a query timeout,
/// connections already open stay.
pub(super) async fn http_proxy(route: Route) -> Result<reqwest::Proxy, String> {
    let (listener, address) = loopback().await?;
    let limits = limits();
    let (idle, wait) = (limits.timeout, limits.dial_timeout);
    let server = route.server;
    tokio::spawn(async move {
        while let Ok(Ok((mut near, _))) = timeout(idle, listener.accept()).await {
            let server = server.clone();
            tokio::spawn(async move {
                match dial(&server, wait).await {
                    Ok(mut far) => drop(copy_bidirectional(&mut near, &mut far).await),
                    Err(error) => tracing::warn!(%error, "SOCKS proxy"),
                }
            });
        }
    });
    // `socks5h`: the proxy resolves the names, they may only mean something on its side.
    let mut url =
        reqwest::Url::parse(&format!("socks5h://{address}")).map_err(|_| "The SOCKS proxy address is not valid")?;
    if !route.password.is_empty() {
        url.set_username(&route.user)
            .and_then(|()| url.set_password(Some(&route.password)))
            .map_err(|()| "The SOCKS proxy credentials cannot be used")?;
    }
    reqwest::Proxy::all(url).map_err(|error| error.to_string())
}

/// A loopback port that leads to `host:port` behind the proxy, for one connection.
pub(super) async fn tunnel(route: &Route, host: &str, port: u16) -> Result<SocketAddr, String> {
    let limits = limits();
    let wire = dial(&route.server, limits.dial_timeout).await?;
    let target = (host, port);
    let connect = async {
        if route.password.is_empty() {
            Socks5Stream::connect_with_socket(wire, target).await
        } else {
            Socks5Stream::connect_with_password_and_socket(wire, target, &route.user, &route.password).await
        }
    };
    let mut far = timeout(limits.dial_timeout, connect)
        .await
        .map_err(|_| "The SOCKS proxy did not answer in time")?
        .map_err(|error| format!("The SOCKS proxy refused the connection: {error}"))?;
    let (listener, address) = loopback().await?;
    tokio::spawn(async move {
        if let Ok(Ok((mut near, _))) = timeout(limits.dial_timeout, listener.accept()).await {
            drop(copy_bidirectional(&mut near, &mut far).await);
        }
    });
    Ok(address)
}
