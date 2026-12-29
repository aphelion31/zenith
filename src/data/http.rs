//! Outbound requests: the address guard, the bounded HTTP client, Prometheus and Loki.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{
    Client, Method, RequestBuilder, Response, StatusCode, Url,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue},
    redirect::Policy,
};
use serde_json::Value;

use super::{
    DataSource, Key, Secrets, cache, caller,
    egress::{self, Outgoing as _},
    lbac, limits,
    query::{Outcome, Range, duration},
    shards, sigv4, socks,
};
use crate::frame::{Field, Frame, Labels, Values};

const MAX_POINTS: i64 = 11_000;

/// Link-local, cloud metadata, unspecified and multicast addresses. Private and loopback addresses
/// stay reachable, that is where data sources usually live.
fn blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_link_local() || v4.is_multicast() || v4.is_broadcast() || v4.octets()[0] == 0
                // Metadata addresses outside the link-local block.
                || v4.octets() == [100, 100, 100, 200]
                || v4.octets() == [192, 0, 0, 192]
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => blocked(v4.into()),
            None => {
                v6.is_unicast_link_local()
                    || v6.is_multicast()
                    || v6.is_unspecified()
                    || v6 == Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
            }
        },
    }
}

/// Parses `http://host/path` or, for database servers, `host:port`.
pub fn parse_url(url: &str) -> Result<Url, &'static str> {
    let full = if url.contains("://") {
        url.to_owned()
    } else {
        format!("tcp://{url}")
    };
    let url = Url::parse(&full).map_err(|_| "Data source URL is not valid")?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Put credentials in the credential fields, not in the URL");
    }
    Ok(url)
}

fn host(url: &Url) -> Result<&str, &'static str> {
    let host = url.host_str().ok_or("Data source URL has no host")?;
    Ok(host.trim_start_matches('[').trim_end_matches(']'))
}

/// Early refusal when saving. Names are checked again when they are resolved.
pub fn check_url(url: &str) -> Result<(), &'static str> {
    let url = parse_url(url)?;
    let host = host(&url)?;
    if egress::denied(host) {
        return Err("This host is blocked");
    }
    match host.parse() {
        Ok(ip) if blocked(ip) => Err("This address is blocked"),
        _ => Ok(()),
    }
}

/// Resolves a host and refuses it if any of its addresses is blocked. Callers connect to the
/// returned addresses, so a second DNS answer cannot slip in.
pub async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if egress::denied(host) {
        return Err(format!("{host} is blocked"));
    }
    let addrs: Vec<SocketAddr> = tokio::time::timeout(limits().dial_timeout, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| format!("Looking up {host} timed out"))?
        .map_err(|error| format!("Cannot resolve {host}: {error}"))?
        .collect();
    if addrs.is_empty() || addrs.iter().any(|addr| blocked(addr.ip())) {
        return Err(format!("The address of {host} is blocked"));
    }
    Ok(addrs)
}

/// The only way to make an outbound HTTP client: the host is checked and pinned to the checked
/// addresses, with no redirects, no proxy and a timeout. Use it for requests to this URL's host.
pub(crate) async fn guarded_client(url: &str) -> Result<Client, String> {
    guarded_client_with(url, &Tls::default()).await
}

/// What a connection may change about TLS, everything else stays guarded.
#[derive(Debug, Default, PartialEq)]
pub struct Tls {
    pub skip_verify: bool,
    /// PEM of one more authority to trust.
    pub ca: Option<String>,
    /// PEM of a client certificate followed by its key.
    pub identity: Option<String>,
    /// The name the certificate was issued for, when the address does not say it.
    pub server_name: Option<String>,
    /// A forward proxy, none unless one is asked for.
    pub proxy: Option<Proxy>,
}

/// The address checks still run on the target, the proxy then resolves it again itself.
#[derive(Debug, Default, PartialEq)]
pub struct Proxy {
    pub url: String,
    /// Hosts that are reached directly, separated by commas.
    pub no_proxy: String,
    /// Use the proxy of the server's environment rather than `url`.
    pub from_environment: bool,
    /// Sent to the proxy when it opens a tunnel.
    pub headers: Vec<(String, String)>,
}

pub(crate) async fn guarded_client_with(url: &str, tls: &Tls) -> Result<Client, String> {
    build(url, tls, false, None, false).await
}

/// Like `guarded_client`, but only for hosts on the public internet. For addresses that people
/// without the right to add a data source may choose.
pub(crate) async fn public_client(url: &str) -> Result<Client, String> {
    build(url, &Tls::default(), true, None, false).await
}

fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private() || v4.is_loopback() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => private(v4.into()),
            None => v6.is_loopback() || v6.is_unique_local(),
        },
    }
}

/// `tunnel` is the SOCKS proxy of a data source. It resolves the names itself, so only an address
/// written in the URL can be checked here.
async fn build(
    url: &str,
    tls: &Tls,
    public: bool,
    tunnel: Option<reqwest::Proxy>,
    grpc: bool,
) -> Result<Client, String> {
    check_url(url)?;
    let url = parse_url(url)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("The URL must start with http:// or https://".into());
    }
    let host = host(&url)?;
    // A redirect or a system proxy would reach addresses that were never checked.
    let mut builder = Client::builder().redirect(Policy::none());
    builder = match tunnel {
        Some(proxy) => builder.proxy(proxy),
        None => {
            let addrs = resolve(host, url.port_or_known_default().unwrap_or(80)).await?;
            if public && addrs.iter().any(|addr| private(addr.ip())) {
                return Err(format!("{host} is not a public address"));
            }
            builder = builder.resolve_to_addrs(host, &addrs);
            // Sent under another name, the request still goes to the checked addresses.
            if let Some(name) = &tls.server_name {
                builder = builder.resolve_to_addrs(name, &addrs);
            }
            match &tls.proxy {
                Some(proxy) if proxy.from_environment => builder,
                Some(proxy) => through(builder, proxy).await?,
                None => builder.no_proxy(),
            }
        }
    };
    if tls.skip_verify {
        builder = builder.danger_accept_invalid_certs(true);
    }
    if let Some(ca) = &tls.ca {
        let ca = reqwest::Certificate::from_pem(ca.as_bytes()).map_err(|_| "The CA certificate is not valid PEM")?;
        builder = builder.add_root_certificate(ca);
    }
    if let Some(identity) = &tls.identity {
        let identity =
            reqwest::Identity::from_pem(identity.as_bytes()).map_err(|_| "The client certificate is not valid PEM")?;
        builder = builder.identity(identity);
    }
    // gRPC is HTTP/2 only, without TLS there is no handshake that could agree on it.
    if grpc && url.scheme() == "http" {
        builder = builder.http2_prior_knowledge();
    }
    let limits = limits();
    builder
        .timeout(limits.timeout)
        .connect_timeout(limits.dial_timeout)
        .tcp_keepalive(limits.keep_alive)
        .user_agent(limits.user_agent)
        .build()
        .map_err(|error| error.to_string())
}

/// Sends through the chosen proxy, whose own address is checked and pinned like a target.
async fn through(builder: reqwest::ClientBuilder, proxy: &Proxy) -> Result<reqwest::ClientBuilder, String> {
    let url = parse_url(&proxy.url)?;
    let name = host(&url)?;
    let addrs = resolve(name, url.port_or_known_default().unwrap_or(80)).await?;
    let mut headers = HeaderMap::new();
    for (header, value) in &proxy.headers {
        let header = reqwest::header::HeaderName::from_bytes(header.as_bytes());
        let (Ok(header), Ok(value)) = (header, HeaderValue::from_str(value)) else {
            return Err("A proxy header is not valid".into());
        };
        headers.append(header, value);
    }
    let through = reqwest::Proxy::all(url.as_str())
        .map_err(|_| "The proxy address is not valid")?
        .headers(headers)
        .no_proxy(reqwest::NoProxy::from_string(&proxy.no_proxy));
    Ok(builder.resolve_to_addrs(name, &addrs).proxy(through))
}

/// The HTTP proxy of a source that signs its requests for AWS: `proxyType` is `env` for the
/// server's own, `url` for `proxyUrl`, and anything else connects directly.
fn aws_proxy(source: &DataSource) -> Result<Option<Proxy>, String> {
    let text = |name: &str| source.json_data[name].as_str().unwrap_or_default();
    if source.kind != "cloudwatch" && source.json_data["sigV4Auth"] != true {
        return Ok(None);
    }
    let from_environment = text("proxyType") == "env";
    if !from_environment && text("proxyType") != "url" {
        return Ok(None);
    }
    let mut headers = Vec::new();
    let user = text("proxyUsername");
    if !from_environment && !user.is_empty() {
        let secrets = Key::from_env()
            .open(&source.owner(), &source.secrets)
            .map_err(|error| error.to_string())?;
        let password = secrets.get("proxyPassword").map_or("", String::as_str);
        let both = STANDARD.encode(format!("{user}:{password}"));
        headers.push(("proxy-authorization".to_owned(), format!("Basic {both}")));
    }
    Ok(Some(Proxy {
        url: text("proxyUrl").to_owned(),
        no_proxy: String::new(),
        from_environment,
        headers,
    }))
}

/// A client for one address of a data source, through the SOCKS proxy if it asks for that.
pub(super) async fn source_client(source: &DataSource, url: &str) -> Result<Client, String> {
    let mut tls = tls_of(source)?;
    match socks::route(source)? {
        None => {
            tls.proxy = aws_proxy(source)?;
            guarded_client_with(url, &tls).await
        }
        Some(route) => build(url, &tls, false, Some(socks::http_proxy(route).await?), false).await,
    }
}

/// `source_client` for a gRPC service.
pub(super) async fn grpc_client(source: &DataSource, url: &str) -> Result<Client, String> {
    let tunnel = match socks::route(source)? {
        Some(route) => Some(socks::http_proxy(route).await?),
        None => None,
    };
    build(url, &tls_of(source)?, false, tunnel, true).await
}

/// The TLS settings of an HTTP data source.
fn tls_of(source: &DataSource) -> Result<Tls, String> {
    let on = |name: &str| source.json_data[name] == true;
    let mut tls = Tls {
        skip_verify: on("tlsSkipVerify"),
        ..Tls::default()
    };
    tls.server_name = source.json_data["serverName"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty() && source.url.starts_with("https://"))
        .map(str::to_owned);
    if !on("tlsAuth") && !on("tlsAuthWithCACert") {
        return Ok(tls);
    }
    let secrets = Key::from_env()
        .open(&source.owner(), &source.secrets)
        .map_err(|_| "Stored credentials cannot be read")?;
    let pem = |name: &str| secrets.get(name).filter(|value| !value.is_empty());
    if on("tlsAuthWithCACert") {
        tls.ca = pem("tlsCACert").cloned();
    }
    if on("tlsAuth") {
        let (Some(certificate), Some(key)) = (pem("tlsClientCert"), pem("tlsClientKey")) else {
            return Err("The data source has no client certificate and key".into());
        };
        tls.identity = Some(format!("{certificate}\n{key}"));
    }
    Ok(tls)
}

pub async fn client(source: &DataSource) -> Result<(Client, String), String> {
    let client = source_client(source, &source.url).await?;
    Ok((client, source.url.trim_end_matches('/').to_owned()))
}

/// The credentials and headers configured on the data source, the only ones ever sent.
fn authorize(source: &DataSource, secrets: &Secrets, mut request: RequestBuilder) -> RequestBuilder {
    let (limits, caller) = (limits(), caller());
    if let (true, Some(login)) = (limits.send_user_header, caller.login.get()) {
        request = request.header("x-grafana-user", login);
    }
    if let (true, Some(agent)) = (limits.forward_user_agent, caller.agent) {
        request = request.header("user-agent", agent);
    }
    if source.basic_auth {
        request = request.basic_auth(&source.basic_auth_user, secrets.get("basicAuthPassword"));
    }
    for (key, name) in source.json_data.as_object().into_iter().flatten() {
        let Some(i) = key.strip_prefix("httpHeaderName") else {
            continue;
        };
        if let (Some(name), Some(value)) = (name.as_str(), secrets.get(&format!("httpHeaderValue{i}"))) {
            request = request.header(name, value);
        }
    }
    request
}

/// The one place a request of a data source leaves from: its credentials, then its signature.
pub(super) async fn dispatch(
    source: &DataSource,
    secrets: &Secrets,
    request: RequestBuilder,
) -> Result<Response, String> {
    let (client, request) = authorize(source, secrets, request).build_split();
    let mut request = request.map_err(failed)?;
    add_parameters(source, &mut request);
    lbac::apply(source, &mut request)?;
    egress::clean(&mut request);
    sigv4::sign(source, secrets, &mut request).await?;
    let azure = source.json_data["azureAuth"] == true || source.json_data["azureCredentials"].is_object();
    if limits().azure_auth && azure {
        let bearer = super::cloud::source_bearer(source, secrets).await?;
        let bearer = format!("Bearer {bearer}")
            .parse()
            .map_err(|_| "The token is not valid")?;
        request.headers_mut().insert(reqwest::header::AUTHORIZATION, bearer);
        // The list also takes off what was just added.
        egress::clean(&mut request);
    }
    // Last, so that everything signed above still names the real host.
    rename_host(source, &mut request)?;
    client.execute(request).await.map_err(failed)
}

/// `customQueryParameters`, such as `max_source_resolution=5m&partial_response=true`.
fn add_parameters(source: &DataSource, request: &mut reqwest::Request) {
    let written = source.json_data["customQueryParameters"].as_str().unwrap_or_default();
    let written = written.trim().trim_start_matches(['?', '&']);
    if written.is_empty() {
        return;
    }
    let Ok(parsed) = Url::parse(&format!("http://host/?{written}")) else {
        return;
    };
    request.url_mut().query_pairs_mut().extend_pairs(parsed.query_pairs());
}

/// With `serverName`, TLS asks for that name while the `Host` header keeps the address.
fn rename_host(source: &DataSource, request: &mut reqwest::Request) -> Result<(), String> {
    let Some(name) = tls_of(source)?.server_name else {
        return Ok(());
    };
    if socks::route(source)?.is_some() {
        return Err("serverName cannot be used through the SOCKS proxy".into());
    }
    let url = request.url_mut();
    let host = url.host_str().unwrap_or_default();
    let host = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    url.set_host(Some(&name)).map_err(|_| "serverName is not a host name")?;
    let host = HeaderValue::from_str(&host).map_err(|_| "The address is not a valid host")?;
    request.headers_mut().insert(reqwest::header::HOST, host);
    Ok(())
}

fn failed(error: reqwest::Error) -> String {
    let cause = std::error::Error::source(&error).map_or_else(String::new, |cause| format!(": {cause}"));
    format!("Request failed: {}{cause}", error.without_url())
}

/// Reads a response body up to the size limit.
pub(crate) async fn read(mut response: Response) -> Result<Vec<u8>, String> {
    let max = limits().response_bytes;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if body.len() + chunk.len() > max {
            return Err("The response is too large, narrow the query".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The operator may name the only `host:port` pairs that requests are passed on to.
pub(crate) fn allowed(url: Url) -> Result<(), String> {
    let list = limits().proxy_whitelist;
    if list.trim().is_empty() {
        return Ok(());
    }
    let host = url.host_str().unwrap_or_default();
    let target = format!("{host}:{}", url.port_or_known_default().unwrap_or(80));
    match list.split_whitespace().any(|entry| entry.eq_ignore_ascii_case(&target)) {
        true => Ok(()),
        false => Err(format!("{target} is not on the data source proxy whitelist")),
    }
}

/// Passes one request on to the data source. The caller's headers stay here, except the two that
/// describe the content.
pub async fn forward(
    source: &DataSource,
    secrets: &Secrets,
    method: Method,
    path: &str,
    headers: &HeaderMap,
    body: Vec<u8>,
) -> Result<(StatusCode, Option<HeaderValue>, Vec<u8>), String> {
    let (client, base) = client(source).await?;
    let mut request = client.request(method, format!("{base}/{path}")).body(body);
    for name in [CONTENT_TYPE, ACCEPT] {
        if let Some(value) = headers.get(&name) {
            request = request.header(name, value);
        }
    }
    allowed(parse_url(&base)?)?;
    let response = dispatch(source, secrets, request).await?;
    let status = response.status();
    let kind = response.headers().get(CONTENT_TYPE).cloned();
    Ok((status, kind, read(response).await?))
}

/// Sends with the data source's credentials and returns the body of a successful answer.
pub async fn fetch(source: &DataSource, secrets: &Secrets, request: RequestBuilder) -> Result<Vec<u8>, String> {
    body_of(source, dispatch(source, secrets, request).await?).await
}

/// `json` for a request that carries its own AWS signature. Signing one may first ask AWS for a
/// role with such a request, so it must not come back through the signing in `dispatch`.
pub(super) async fn presigned_json(
    source: &DataSource,
    secrets: &Secrets,
    request: RequestBuilder,
) -> Result<Value, String> {
    let response = authorize(source, secrets, request)
        .send_cleaned()
        .await
        .map_err(failed)?;
    parsed(&body_of(source, response).await?)
}

/// A presigned request whose answer is not JSON.
pub(super) async fn presigned_text(source: &DataSource, request: RequestBuilder) -> Result<String, String> {
    let response = request.send_cleaned().await.map_err(failed)?;
    Ok(String::from_utf8_lossy(&body_of(source, response).await?).into_owned())
}

/// The body of a successful answer.
async fn body_of(source: &DataSource, response: Response) -> Result<Vec<u8>, String> {
    let status = response.status();
    if limits().log_requests {
        // Without the query string, which may carry what was asked for.
        let url = response.url();
        tracing::info!(source = %source.uid, %status, host = url.host_str(), path = url.path(), "data source request");
    }
    let body = read(response).await?;
    if status.is_success() {
        return Ok(body);
    }
    let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let detail = json["error"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| String::from_utf8_lossy(&body).chars().take(300).collect());
    Err(format!("Data source answered {status}: {detail}"))
}

pub async fn json(source: &DataSource, secrets: &Secrets, request: RequestBuilder) -> Result<Value, String> {
    parsed(&fetch(source, secrets, request).await?)
}

fn parsed(body: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(body).map_err(|_| "The data source did not answer with JSON".to_owned())
}

/// The `data` of the Prometheus and Loki response envelope.
async fn send(source: &DataSource, secrets: &Secrets, request: RequestBuilder) -> Result<Value, String> {
    let mut json = json(source, secrets, request).await?;
    if json["status"] != "success" {
        return Err(format!("Data source answered: {}", json["error"]));
    }
    Ok(json["data"].take())
}

pub async fn health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    let (client, base) = client(source).await?;
    let request = if source.kind == "loki" {
        client.get(format!("{base}/loki/api/v1/labels"))
    } else {
        client.get(format!("{base}/api/v1/query")).query(&[("query", "1+1")])
    };
    send(source, secrets, request).await.map(drop)
}

/// Alertmanager is read through the proxy routes, so checking it is all there is to do here.
/// Mimir and Cortex serve it below `/alertmanager`.
pub async fn alertmanager_health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    let (client, base) = client(source).await?;
    let prefix = match source.json_data["implementation"].as_str() {
        Some("mimir" | "cortex") => "/alertmanager",
        _ => "",
    };
    let request = client.get(format!("{base}{prefix}/api/v2/status"));
    json(source, secrets, request).await.map(drop)
}

/// Seconds between two points of a range query.
pub fn step_secs(query: &Value, range: Range) -> i64 {
    let span = range.to - range.from;
    let points = query["maxDataPoints"].as_i64().unwrap_or(1000).clamp(1, MAX_POINTS);
    let wanted = query["intervalMs"].as_i64().unwrap_or(0);
    (wanted.max(span / points).max(1000) + 999) / 1000
}

/// Fills in the built-in interval and range variables of a query text.
pub(super) fn interpolate(json_data: &Value, text: &str, step: i64, range: Range) -> String {
    let scrape = json_data["timeInterval"]
        .as_str()
        .and_then(duration)
        .map_or(15, |d| d.as_secs() as i64);
    let span = range.to - range.from;
    let rate = (step + scrape).max(4 * scrape);
    [
        // Before `$__rate_interval`, which its name starts with.
        ("$__rate_interval_ms", (rate * 1000).to_string()),
        ("$__rate_interval", format!("{rate}s")),
        ("$__interval_ms", (step * 1000).to_string()),
        ("$__interval", format!("{step}s")),
        // Loki's "choose for me" range: one step of the query.
        ("$__auto", format!("{step}s")),
        ("$__range_ms", span.to_string()),
        ("$__range_s", (span / 1000).to_string()),
        ("$__range", format!("{}s", span / 1000)),
    ]
    .iter()
    .fold(text.to_owned(), |text, (name, value)| text.replace(name, value))
}

fn seconds(ms: i64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// Posted as a form unless the source says `httpMode` is GET.
fn asked(source: &DataSource, client: &Client, url: String, form: &[(&str, String)]) -> RequestBuilder {
    match source.json_data["httpMode"] == "GET" {
        true => client.get(url).query(form),
        false => client.post(url).form(form),
    }
}

/// The step of a Prometheus query in seconds. `interval` is the smallest step of this query,
/// `intervalFactor` stretches it.
pub(super) fn prometheus_step(query: &Value, range: Range) -> i64 {
    let least = query["interval"]
        .as_str()
        .and_then(duration)
        .map_or(0, |d| d.as_secs() as i64);
    let factor = count_of(&query["intervalFactor"]).unwrap_or(1).clamp(1, 100);
    step_secs(query, range).max(least).saturating_mul(factor)
}

/// The step of a Loki query in seconds. `step` is the step of this query, `resolution` asks for
/// every nth point only.
pub(super) fn loki_step(query: &Value, range: Range) -> i64 {
    let written = query["step"].as_str().and_then(duration).map(|d| d.as_secs() as i64);
    let step = step_secs(query, range).max(written.unwrap_or(0));
    step.saturating_mul(count_of(&query["resolution"]).unwrap_or(1).clamp(1, 100))
}

pub async fn prometheus(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let step = prometheus_step(query, range);
    let expr = interpolate(
        &source.json_data,
        query["expr"].as_str().ok_or("Query has no expr")?,
        step,
        range,
    );
    let (client, base) = client(source).await?;
    let legend = query["legendFormat"].as_str().unwrap_or_default();
    let mut frames = if query["instant"] == true && query["range"] != true {
        let form = [("query", expr), ("time", seconds(range.to))];
        let request = asked(source, &client, format!("{base}/api/v1/query"), &form);
        let data = send(source, secrets, request).await?;
        samples(&data, legend)
    } else {
        let window = Window::new(source, &expr, legend, step, range);
        let form = [
            ("query", expr),
            ("start", seconds(window.start)),
            ("end", seconds(range.to)),
            ("step", step.to_string()),
        ];
        let request = asked(source, &client, format!("{base}/api/v1/query_range"), &form);
        window.finish(samples(&send(source, secrets, request).await?, legend))
    };
    if query["exemplar"] == true && (query["instant"] != true || query["range"] == true) {
        let expr = interpolate(
            &source.json_data,
            query["expr"].as_str().unwrap_or_default(),
            step,
            range,
        );
        let form = [
            ("query", expr),
            ("start", seconds(range.from)),
            ("end", seconds(range.to)),
        ];
        let request = asked(source, &client, format!("{base}/api/v1/query_exemplars"), &form);
        // Exemplars are extra: a server without them still answers the query.
        if let Ok(data) = send(source, secrets, request).await {
            frames.extend(exemplars(source, &data, range));
        }
    }
    match query["format"].as_str() {
        Some("table") => Ok(vec![as_table(frames)]),
        Some("heatmap") => Ok(as_buckets(frames)),
        _ => Ok(frames),
    }
}

/// A number a box or a dashboard may have written as text.
fn count_of(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.trim().parse().ok())
}

/// The series as one table: a column for each label, then time and value. Exemplars stay apart.
fn as_table(frames: Vec<Frame>) -> Frame {
    let series: Vec<&Frame> = frames.iter().filter(|f| !f.exemplar).collect();
    let value = |frame: &Frame| frame.fields.get(1).map(|f| (f.labels.clone(), f.values.clone()));
    let names: BTreeSet<String> = series
        .iter()
        .filter_map(|f| value(f))
        .flat_map(|(labels, _)| labels.into_keys())
        .collect();
    let mut columns: Vec<Vec<Option<String>>> = vec![Vec::new(); names.len()];
    let (mut times, mut values) = (Vec::new(), Vec::new());
    for frame in series {
        let (Some(Values::Time(at)), Some((labels, Values::Number(found)))) =
            (frame.fields.first().map(|f| &f.values), value(frame))
        else {
            continue;
        };
        for (column, name) in columns.iter_mut().zip(&names) {
            column.extend(at.iter().map(|_| labels.get(name).cloned()));
        }
        times.extend(at.iter().copied());
        values.extend(found);
    }
    let mut fields = vec![Field::new("Time", Values::Time(times))];
    let labelled = names.iter().zip(columns);
    fields.extend(labelled.map(|(name, cells)| Field::new(name, Values::Text(cells))));
    fields.push(Field::new("Value", Values::Number(values)));
    Frame::new("", fields)
}

/// Histogram series as heatmap rows: ordered by their `le` bound, named after it, and each holding
/// only what its own bucket counted rather than everything below the bound.
fn as_buckets(mut frames: Vec<Frame>) -> Vec<Frame> {
    let bound = |frame: &Frame| {
        let le = frame.fields.get(1).and_then(|f| f.labels.get("le"));
        le.and_then(|le| le.parse::<f64>().ok())
    };
    frames.retain(|frame| !frame.exemplar && bound(frame).is_some());
    frames.sort_by(|a, b| bound(a).partial_cmp(&bound(b)).unwrap_or(std::cmp::Ordering::Equal));
    let mut below: HashMap<(Labels, Option<i64>), f64> = HashMap::new();
    for frame in &mut frames {
        let Some(Values::Time(at)) = frame.fields.first().map(|f| f.values.clone()) else {
            continue;
        };
        let Some(value) = frame.fields.get_mut(1) else {
            continue;
        };
        let mut same = value.labels.clone();
        let le = same.remove("le").unwrap_or_default();
        if let Values::Number(cells) = &mut value.values {
            for (cell, at) in cells.iter_mut().zip(&at) {
                if let Some(counted) = cell {
                    let lower = below.insert((same.clone(), *at), *counted).unwrap_or(0.0);
                    *counted = (*counted - lower).max(0.0);
                }
            }
        }
        frame.name = le;
    }
    frames
}

/// The points of a moving time range that are already here, for a source that asks only for the
/// new ones (`jsonData.incrementalQuerying`).
struct Window {
    slot: Option<cache::Slot>,
    kept: Vec<Frame>,
    covers: Range,
    /// Where the request starts, later than the range when older points were kept.
    start: i64,
}

impl Window {
    fn new(source: &DataSource, expr: &str, legend: &str, step: i64, range: Range) -> Self {
        let whole = Self {
            slot: None,
            kept: Vec::new(),
            covers: range,
            start: range.from,
        };
        // `@ start()` means another moment when only a part is asked for.
        if source.json_data["incrementalQuerying"] != true || expr.contains('@') {
            return whole;
        }
        let Some(slot) = cache::window(source, &format!("{step}\n{legend}\n{expr}")) else {
            return whole;
        };
        // On whole steps, so that a later request gives the same points again.
        let floor = |at: i64| at - at.rem_euclid(step * 1000);
        let covers = Range {
            from: floor(range.from),
            to: range.to,
        };
        let mut out = Self {
            slot: Some(slot),
            covers,
            start: covers.from,
            ..whole
        };
        if let Some(cache::Kept::Window(kept, had)) = out.slot.as_ref().and_then(cache::Slot::get)
            && had.from <= covers.from
            && (covers.from..=covers.to).contains(&had.to)
        {
            let overlap = source.json_data["incrementalQueryOverlapWindow"].as_str();
            let overlap = overlap
                .and_then(duration)
                .map_or(600_000, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
            out.start = floor(had.to.saturating_sub(overlap)).max(covers.from);
            out.kept = kept;
        }
        out
    }

    fn finish(self, new: Vec<Frame>) -> Vec<Frame> {
        let Some(slot) = self.slot else {
            return new;
        };
        let frames = joined(self.kept, new, self.covers.from..self.start);
        let points = frames.iter().map(|f| f.fields.first().map_or(0, |f| f.values.len()));
        let bytes = points.map(|points| 500 + points * 32).sum();
        slot.put(cache::Kept::Window(frames.clone(), self.covers), bytes);
        frames
    }
}

/// Each kept series with its points inside `keep`, going on with its new points.
fn joined(kept: Vec<Frame>, new: Vec<Frame>, keep: std::ops::Range<i64>) -> Vec<Frame> {
    let labels = |frame: &Frame| frame.fields.get(1).map(|f| f.labels.clone()).unwrap_or_default();
    let places: std::collections::BTreeMap<Labels, usize> =
        new.iter().enumerate().map(|(i, f)| (labels(f), i)).collect();
    let mut new: Vec<Option<Frame>> = new.into_iter().map(Some).collect();
    let mut out = Vec::new();
    for mut old in kept {
        let next = places.get(&labels(&old)).and_then(|i| new[*i].take());
        let [time, value] = old.fields.as_mut_slice() else {
            continue;
        };
        let (Values::Time(times), Values::Number(values)) = (&mut time.values, &mut value.values) else {
            continue;
        };
        (*times, *values) = std::mem::take(times)
            .into_iter()
            .zip(std::mem::take(values))
            .filter(|(at, _)| at.is_some_and(|at| keep.contains(&at)))
            .unzip();
        if let Some([time, value]) = next.as_ref().map(|f| f.fields.as_slice())
            && let (Values::Time(later), Values::Number(readings)) = (&time.values, &value.values)
        {
            times.extend(later);
            values.extend(readings);
        }
        if !times.is_empty() {
            out.push(old);
        }
    }
    out.extend(new.into_iter().flatten());
    out
}

/// More than this many points say nothing more on a chart.
const MAX_EXEMPLARS: usize = 500;

/// One frame of single observations: time, value, their labels and the link to their trace.
fn exemplars(source: &DataSource, data: &Value, range: Range) -> Option<Frame> {
    let found: Vec<(Labels, &Value)> = data
        .as_array()?
        .iter()
        .flat_map(|series| {
            let shared = labels(&series["seriesLabels"]);
            let own = series["exemplars"].as_array().into_iter().flatten();
            own.map(move |exemplar| {
                let mut all = shared.clone();
                all.extend(labels(&exemplar["labels"]));
                (all, exemplar)
            })
        })
        .take(MAX_EXEMPLARS)
        .collect();
    if found.is_empty() {
        return None;
    }
    let times = found
        .iter()
        .map(|(_, e)| e["timestamp"].as_f64().map(|secs| (secs * 1000.0).round() as i64));
    let values = found
        .iter()
        .map(|(_, e)| e["value"].as_str().and_then(|v| v.parse::<f64>().ok()));
    let mut fields = vec![
        Field::new("Time", Values::Time(times.collect())),
        Field::new("Value", Values::Number(values.collect())),
    ];
    let names: BTreeSet<&String> = found.iter().flat_map(|(labels, _)| labels.keys()).collect();
    for name in names {
        let column = found.iter().map(|(labels, _)| labels.get(name).cloned());
        fields.push(Field::new(name.clone(), Values::Text(column.collect())));
    }
    let links: Vec<Option<String>> = found
        .iter()
        .map(|(labels, _)| trace_link(source, labels, range))
        .collect();
    if links.iter().any(Option::is_some) {
        fields.push(Field::new("link", Values::Text(links)));
    }
    let mut frame = Frame::new("exemplar", fields);
    frame.exemplar = true;
    Some(frame)
}

/// The first of `jsonData.exemplarTraceIdDestinations` whose label the exemplar has.
fn trace_link(source: &DataSource, labels: &Labels, range: Range) -> Option<String> {
    let destinations = source.json_data["exemplarTraceIdDestinations"].as_array()?;
    destinations.iter().find_map(|to| {
        let id = labels.get(to["name"].as_str()?)?;
        let encoded: String = url_part(id);
        match to["datasourceUid"].as_str().filter(|uid| !uid.is_empty()) {
            Some(uid) => Some(format!(
                "/explore?source={}&q={encoded}&view=trace&from={}&to={}",
                url_part(uid),
                range.from,
                range.to
            )),
            None => {
                let url = to["url"].as_str()?;
                url.starts_with("http").then(|| url.replace("${__value.raw}", &encoded))
            }
        }
    })
}

pub(super) fn url_part(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn labels(value: &Value) -> Labels {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
        .collect()
}

/// `{a="1", b="2"}`
pub fn label_text(labels: &Labels) -> String {
    let pairs: Vec<String> = labels
        .iter()
        .filter(|(name, _)| *name != "__name__")
        .map(|(name, value)| format!("{name}=\"{value}\""))
        .collect();
    format!("{{{}}}", pairs.join(", "))
}

/// An alias pattern of the InfluxDB and OpenTSDB editors: `$measurement`, `$col`, `$tag_x`, `[[x]]`.
pub fn alias(pattern: Option<&str>, measurement: &str, column: &str, labels: &Labels) -> Option<String> {
    let mut name = pattern.filter(|p| !p.is_empty())?.to_owned();
    // Longer names first, so `$tag_hostname` is not read as `$tag_host`.
    for (tag, value) in labels.iter().rev() {
        name = name
            .replace(&format!("$tag_{tag}"), value)
            .replace(&format!("[[tag_{tag}]]"), value);
    }
    for (word, value) in [("measurement", measurement), ("col", column)] {
        name = name
            .replace(&format!("${word}"), value)
            .replace(&format!("[[{word}]]"), value);
    }
    Some(name)
}

/// `{{label}}` in the legend format is replaced by the label value.
pub(super) fn series_name(legend: &str, labels: &Labels) -> String {
    if legend.is_empty() || legend == "__auto" {
        let metric = labels.get("__name__").map_or("", String::as_str);
        return format!("{metric}{}", label_text(labels));
    }
    let mut name = String::new();
    let mut rest = legend;
    while let Some((before, after)) = rest.split_once("{{")
        && let Some((label, after)) = after.split_once("}}")
    {
        name.push_str(before);
        name.push_str(labels.get(label.trim()).map_or("", String::as_str));
        rest = after;
    }
    name + rest
}

/// The `matrix`, `vector` and `scalar` results of the Prometheus and Loki query APIs.
fn samples(data: &Value, legend: &str) -> Vec<Frame> {
    let point = |pair: &Value| {
        let time = pair[0].as_f64().map(|secs| (secs * 1000.0).round() as i64);
        (time, pair[1].as_str().and_then(|v| v.parse::<f64>().ok()))
    };
    let frame = |labels: Labels, pairs: Vec<&Value>| {
        let (times, values) = pairs.into_iter().map(point).unzip();
        let name = series_name(legend, &labels);
        let mut value = Field::new("Value", Values::Number(values));
        value.labels = labels;
        let mut frame = Frame::new(name, vec![Field::new("Time", Values::Time(times)), value]);
        frame.instant_vector = matches!(data["resultType"].as_str(), Some("vector" | "scalar"));
        frame
    };
    let result = &data["result"];
    if matches!(data["resultType"].as_str(), Some("scalar" | "string")) {
        return vec![frame(Labels::new(), vec![result])];
    }
    result
        .as_array()
        .into_iter()
        .flatten()
        .map(|series| {
            let pairs = match series["values"].as_array() {
                Some(values) => values.iter().collect(),
                None => vec![&series["value"]],
            };
            frame(labels(&series["metric"]), pairs)
        })
        .collect()
}

/// Long ranges are asked for piece by piece, so that no single Loki query has to cover them all.
/// Loki includes both ends of a metric query and only the start of a log query.
fn split(range: Range, step_ms: i64, chunk_ms: i64, metric: bool) -> Vec<(i64, i64)> {
    // At most 100 pieces, whole steps long so that the points stay where one query would put them.
    let chunk = chunk_ms.max((range.to - range.from) / 100 + 1).max(step_ms);
    let chunk = chunk / step_ms.max(1) * step_ms.max(1);
    let gap = if metric { step_ms } else { 0 };
    let mut windows = Vec::new();
    let mut start = range.from;
    loop {
        let next = start + chunk.max(1);
        if next > range.to {
            windows.push((start, range.to));
            return windows;
        }
        windows.push((start, next - gap));
        start = next;
    }
}

/// Appends the series of one window to those of the windows before it.
fn join(merged: &mut Value, mut data: Value) {
    let Some(known) = merged["result"].as_array_mut() else {
        *merged = data;
        return;
    };
    for item in data["result"].as_array_mut().into_iter().flat_map(std::mem::take) {
        let same = |other: &&mut Value| other["stream"] == item["stream"] && other["metric"] == item["metric"];
        match known.iter_mut().find(same) {
            Some(other) => {
                if let (Some(values), Some(more)) = (other["values"].as_array_mut(), item["values"].as_array()) {
                    values.extend_from_slice(more);
                }
            }
            None => known.push(item),
        }
    }
}

pub async fn loki(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let step = loki_step(query, range);
    let expr = interpolate(
        &source.json_data,
        query["expr"].as_str().ok_or("Query has no expr")?,
        step,
        range,
    );
    // A live tail is asked for again and again, so it takes the newest lines only, and fewer.
    let tail = query["queryType"] == "stream";
    let limit = query["maxLines"]
        .as_u64()
        .unwrap_or(if tail { 100 } else { 1000 })
        .clamp(1, 5000);
    let direction = match query["direction"].as_str() {
        Some("forward") if !tail => "forward",
        _ => "backward",
    };
    let (client, base) = client(source).await?;
    let nanos = |ms: i64| format!("{ms}000000");
    let mut read = 0;
    let data = if query["queryType"] == "instant" {
        let request = client.get(format!("{base}/loki/api/v1/query")).query(&[
            ("query", expr),
            ("time", nanos(range.to)),
            ("limit", limit.to_string()),
        ]);
        send(source, secrets, request).await?
    } else {
        let chunk = source.json_data["splitDuration"].as_str().and_then(duration);
        let chunk = chunk.map_or(86_400_000, |d| d.as_millis() as i64);
        // Metric queries start with a function, log queries with their selector.
        let metric = !expr.trim_start().starts_with('{');
        let mut windows = split(range, step * 1000, chunk, metric);
        if !metric && direction == "backward" {
            windows.reverse();
        }
        // Opted in per source: large streams are asked for a few shards at a time.
        let mut exprs = vec![expr.clone()];
        if source.json_data["shardSplitting"] == true
            && let Some(selector) = shards::selector(&expr)
        {
            let request = client
                .get(format!("{base}/loki/api/v1/label/__stream_shard__/values"))
                .query(&[
                    ("query", selector.to_owned()),
                    ("start", nanos(range.from)),
                    ("end", nanos(range.to)),
                ]);
            // Without the list of shards the query still runs in one piece.
            if let Ok(found) = send(source, secrets, request).await {
                exprs = shards::queries(&expr, &found);
            }
        }
        let mut merged = Value::Null;
        let mut left = limit;
        // Explore asks which labels the stream holds and which the line brought along.
        let typed = query["labelTypes"] == true;
        for (start, end) in windows {
            let mut data = Value::Null;
            for expr in &exprs {
                let request = || {
                    let mut request = client.get(format!("{base}/loki/api/v1/query_range"));
                    if typed {
                        request = request.header("X-Loki-Response-Encoding-Flags", "categorize-labels");
                    }
                    request.query(&[
                        ("query", expr.clone()),
                        ("start", nanos(start)),
                        ("end", nanos(end)),
                        ("step", step.to_string()),
                        ("limit", left.to_string()),
                        ("direction", direction.to_owned()),
                    ])
                };
                let part = match send(source, secrets, request()).await {
                    // A shard that failed is asked for once more.
                    Err(_) if exprs.len() > 1 => send(source, secrets, request()).await?,
                    answered => answered?,
                };
                read += part["stats"]["summary"]["totalBytesProcessed"].as_u64().unwrap_or(0);
                if part["resultType"] == "streams" {
                    join(&mut data, part);
                } else {
                    shards::add(&mut data, part);
                }
            }
            if exprs.len() > 1 && data["resultType"] == "streams" {
                shards::trim(&mut data, left, direction == "backward");
            }
            let lines = if data["resultType"] == "streams" {
                let results = data["result"].as_array().into_iter().flatten();
                results.map(|r| r["values"].as_array().map_or(0, Vec::len) as u64).sum()
            } else {
                0
            };
            join(&mut merged, data);
            // Enough lines: older or newer windows would be cut off anyway.
            left = left.saturating_sub(lines);
            if left == 0 {
                break;
            }
        }
        merged
    };
    if data["resultType"] != "streams" {
        return Ok(samples(&data, query["legendFormat"].as_str().unwrap_or_default()));
    }
    let streams = data["result"].as_array().into_iter().flatten();
    let typed = query["labelTypes"] == true;
    Ok(streams
        .enumerate()
        .map(|(at, stream)| {
            let exact: Vec<Option<String>> = stream["values"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|pair| pair[0].as_str().map(str::to_owned))
                .collect();
            let (times, lines): (Vec<_>, Vec<_>) = stream["values"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|pair| {
                    let time = pair[0].as_str().and_then(|ns| ns.parse::<i64>().ok());
                    (time.map(|ns| ns / 1_000_000), pair[1].as_str().map(str::to_owned))
                })
                .unzip();
            let labels = labels(&stream["stream"]);
            let name = series_name("", &labels);
            let mut line = Field::new("Line", Values::Text(lines));
            line.labels = labels;
            // The time in full, the column beside it holds milliseconds. It comes after the line,
            // which readers find as the first text column.
            let exact = Field::new("tsNs", Values::Text(exact));
            let mut fields = vec![Field::new("Time", Values::Time(times)), line, exact];
            if typed {
                let pairs = stream["values"].as_array().into_iter().flatten();
                let types = pairs.map(|pair| pair.get(2).map(Value::to_string)).collect();
                let mut types = Field::new("labelTypes", Values::Text(types));
                if at == 0 && read > 0 {
                    types.labels.insert("bytesRead".into(), read.to_string());
                }
                fields.push(types);
            }
            Frame::new(name, fields)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_loki_ranges_are_split_and_joined() {
        let day = 86_400_000;
        let range = Range {
            from: 0,
            to: 2 * day + 5,
        };
        assert_eq!(
            split(range, 1000, day, false),
            [(0, day), (day, 2 * day), (2 * day, range.to)]
        );
        assert_eq!(split(range, 1000, day, true)[0], (0, day - 1000));
        let part = |t: &str| serde_json::json!({ "result": [{ "metric": {}, "values": [[t, "1"]] }] });
        let mut merged = Value::Null;
        join(&mut merged, part("1"));
        join(&mut merged, part("2"));
        assert_eq!(merged["result"][0]["values"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn link_local_and_metadata_addresses_are_blocked() {
        for ip in [
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "fe80::1",
            "fd00:ec2::254",
            "100.100.100.200",
            "0.0.0.0",
            "224.0.0.1",
        ] {
            assert!(blocked(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["127.0.0.1", "10.0.0.5", "172.16.0.1", "192.168.1.1", "::1", "8.8.8.8"] {
            assert!(!blocked(ip.parse().unwrap()), "{ip}");
        }
        assert!(check_url("http://2852039166/").is_err());
        assert!(check_url("169.254.169.254:5432").is_err());
        assert!(check_url("db:5432").is_ok());
    }
}

#[cfg(test)]
mod setting_tests {
    use super::*;

    #[test]
    fn server_name_is_asked_for_and_the_host_header_keeps_the_address() {
        let mut source = DataSource::with_settings("prometheus", serde_json::json!({ "serverName": "prom.internal" }));
        source.url = "https://10.0.0.1:9090".into();
        let url = Url::parse("https://10.0.0.1:9090/api/v1/query").unwrap();
        let mut request = reqwest::Request::new(Method::GET, url);
        rename_host(&source, &mut request).unwrap();
        assert_eq!(request.url().as_str(), "https://prom.internal:9090/api/v1/query");
        assert_eq!(request.headers()[reqwest::header::HOST], "10.0.0.1:9090");
    }

    #[test]
    fn http_mode_get_sends_no_form() {
        let source = DataSource::with_settings("prometheus", serde_json::json!({ "httpMode": "GET" }));
        let client = Client::new();
        let request = asked(&source, &client, "http://a.test/q".into(), &[("query", "up".into())]);
        assert_eq!(request.build().unwrap().method(), Method::GET);
    }
}

#[cfg(test)]
mod interpolate_tests {
    use super::*;

    #[test]
    fn an_automatic_range_is_one_step_of_the_query() {
        let source = DataSource::default();
        let range = Range { from: 0, to: 60_000 };
        let text = "count_over_time({a=\"b\"} [$__auto]) $__range_s $__interval_ms";
        let written = interpolate(&source.json_data, text, 30, range);
        assert_eq!(written, "count_over_time({a=\"b\"} [30s]) 60 30000");
    }
}
