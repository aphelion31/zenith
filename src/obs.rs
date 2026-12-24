//! Watching the server: Prometheus metrics, one log line per request and optional OTLP traces.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;

use crate::{
    AppState,
    error::Error,
    platform::{self, Settings},
    session::Session,
};

/// Upper bounds of the request duration histogram, in seconds.
const BUCKETS: [f64; 9] = [0.005, 0.025, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0, 30.0];
const BATCH: usize = 200;
const FLUSH: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Series {
    count: u64,
    seconds: f64,
    buckets: [u64; BUCKETS.len()],
}

/// Keyed by method, route template and status, so the number of series stays bounded.
static REQUESTS: Mutex<BTreeMap<(String, String, u16), Series>> = Mutex::new(BTreeMap::new());

struct Config {
    log: bool,
    spans: Option<mpsc::Sender<Value>>,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// Starts the trace exporter and the internal metrics listener that the settings ask for.
pub async fn start(settings: &Settings, pool: &PgPool, metrics_bind: Option<String>) -> anyhow::Result<()> {
    let spans = platform::value(settings, "tracing.opentelemetry.otlp.address").map(|address| {
        let (sender, receiver) = mpsc::channel(BATCH * 5);
        tokio::spawn(export(address.to_owned(), receiver));
        sender
    });
    let log = platform::value(settings, "server.router_logging") != Some("false");
    let _ = CONFIG.set(Config { log, spans });
    let enabled = platform::value(settings, "metrics.enabled") != Some("false");
    if let Some(bind) = metrics_bind.filter(|_| enabled) {
        let listener = tokio::net::TcpListener::bind(&bind).await?;
        tracing::info!(%bind, "metrics are listening");
        let internal = internal(pool.clone());
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, internal).await {
                tracing::error!(%error, "metrics listener stopped");
            }
        });
    }
    Ok(())
}

/// `/metrics` without sign-in, for the port that only the private network reaches.
fn internal(pool: PgPool) -> Router {
    Router::new()
        .route(
            "/metrics",
            get(|State(pool): State<PgPool>| async move { render(&pool) }),
        )
        .with_state(pool)
}

/// The public port is the one Orbit proxies, so here `/metrics` is for a superadmin.
pub fn router() -> Router<AppState> {
    Router::new().route("/metrics", get(metrics))
}

async fn metrics(me: Session, State(pool): State<PgPool>) -> Result<Response, Error> {
    me.require_admin()?;
    let off: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM server_setting WHERE key = 'metrics.enabled' AND value = 'false')",
    )
    .fetch_one(&pool)
    .await?;
    if off {
        return Err(Error::new(StatusCode::NOT_FOUND, "Metrics are switched off"));
    }
    Ok(render(&pool).into_response())
}

/// The Prometheus text format.
fn render(pool: &PgPool) -> impl IntoResponse + use<> {
    let mut out = String::new();
    let _ = writeln!(out, "# TYPE zenith_build_info gauge");
    let _ = writeln!(out, "zenith_build_info{{version=\"{}\"}} 1", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "# TYPE zenith_database_connections gauge");
    let _ = writeln!(out, "zenith_database_connections{{state=\"open\"}} {}", pool.size());
    let _ = writeln!(out, "zenith_database_connections{{state=\"idle\"}} {}", pool.num_idle());
    let _ = writeln!(out, "# TYPE zenith_http_request_duration_seconds histogram");
    let requests = REQUESTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for ((method, route, status), series) in requests.iter() {
        let labels = format!("method=\"{method}\",route=\"{route}\",status=\"{status}\"");
        let name = "zenith_http_request_duration_seconds";
        for (bound, count) in BUCKETS.iter().zip(series.buckets) {
            let _ = writeln!(out, "{name}_bucket{{{labels},le=\"{bound}\"}} {count}");
        }
        let _ = writeln!(out, "{name}_bucket{{{labels},le=\"+Inf\"}} {}", series.count);
        let _ = writeln!(out, "{name}_sum{{{labels}}} {}", series.seconds);
        let _ = writeln!(out, "{name}_count{{{labels}}} {}", series.count);
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out)
}

/// Counts, logs and traces one request. Query strings and headers are never recorded.
pub async fn observe(request: Request, next: Next) -> Response {
    let started = Instant::now();
    let start = SystemTime::now();
    let method = match request.method().as_str() {
        known @ ("GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS") => known.to_owned(),
        _ => "OTHER".to_owned(),
    };
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str)
        .to_owned();
    let parent = parent(request.headers());
    let response = next.run(request).await;
    let status = response.status().as_u16();
    let took = started.elapsed();
    record(&method, &route, status, took.as_secs_f64());
    let config = CONFIG.get();
    if config.is_some_and(|config| config.log) && route != "/health" {
        tracing::info!(%method, %route, status, ms = took.as_millis() as u64, "request");
    }
    if let Some(spans) = config.and_then(|config| config.spans.as_ref()) {
        // A full queue drops the span rather than slow the request.
        let _ = spans.try_send(span(&method, &route, status, start, took, parent));
    }
    response
}

fn record(method: &str, route: &str, status: u16, seconds: f64) {
    let mut requests = REQUESTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let series = requests.entry((method.into(), route.into(), status)).or_default();
    series.count += 1;
    series.seconds += seconds;
    for (bound, count) in BUCKETS.iter().zip(series.buckets.iter_mut()) {
        if seconds <= *bound {
            *count += 1;
        }
    }
}

/// The trace and span id of the caller, from a W3C `traceparent` header.
fn parent(headers: &HeaderMap) -> Option<(String, String)> {
    let mut parts = headers.get("traceparent")?.to_str().ok()?.split('-');
    let (_version, trace, span) = (parts.next()?, parts.next()?, parts.next()?);
    let valid = |id: &str, length: usize| {
        id.len() == length && id.bytes().all(|b| b.is_ascii_hexdigit()) && id.bytes().any(|b| b != b'0')
    };
    (valid(trace, 32) && valid(span, 16)).then(|| (trace.to_owned(), span.to_owned()))
}

fn random_hex<const N: usize>() -> String {
    let mut bytes = [0u8; N];
    // Without randomness the ids are zero and the collector drops the span.
    let _ = getrandom::fill(&mut bytes);
    hex::encode(bytes)
}

fn nanos(time: SystemTime) -> String {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_string()
}

/// One server span in the OTLP JSON shape.
fn span(
    method: &str,
    route: &str,
    status: u16,
    start: SystemTime,
    took: Duration,
    parent: Option<(String, String)>,
) -> Value {
    let (trace, parent) = match parent {
        Some((trace, parent)) => (trace, parent),
        None => (random_hex::<16>(), String::new()),
    };
    let text = |key: &str, value: &str| json!({ "key": key, "value": { "stringValue": value } });
    json!({
        "traceId": trace,
        "spanId": random_hex::<8>(),
        "parentSpanId": parent,
        "name": format!("{method} {route}"),
        "kind": 2,
        "startTimeUnixNano": nanos(start),
        "endTimeUnixNano": nanos(start + took),
        "attributes": [
            text("http.request.method", method),
            text("http.route", route),
            { "key": "http.response.status_code", "value": { "intValue": status.to_string() } },
        ],
        "status": { "code": if status >= 500 { 2 } else { 0 } },
    })
}

/// Sends spans to `<address>/v1/traces` in batches.
// ponytail: spans still queued at shutdown are lost, flush them if that ever matters.
async fn export(address: String, mut spans: mpsc::Receiver<Value>) {
    let url = format!("{}/v1/traces", address.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let mut batch = Vec::new();
    let mut tick = tokio::time::interval(FLUSH);
    loop {
        let open = tokio::select! {
            span = spans.recv() => match span {
                Some(span) => {
                    batch.push(span);
                    if batch.len() < BATCH {
                        continue;
                    }
                    true
                }
                None => false,
            },
            _ = tick.tick() => true,
        };
        if !batch.is_empty() {
            let body = json!({ "resourceSpans": [{
                "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "zenith" } }] },
                "scopeSpans": [{ "scope": { "name": "zenith" }, "spans": std::mem::take(&mut batch) }],
            }] });
            let sent = client
                .post(&url)
                .timeout(FLUSH)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.to_string())
                .send()
                .await;
            if let Err(error) = sent.and_then(reqwest::Response::error_for_status) {
                tracing::warn!(%error, "traces were not accepted");
            }
        }
        if !open {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::testing::*;
    use axum::{body::Body, routing::post};
    use tower::ServiceExt as _;

    async fn text(router: Router, path: &str) -> (u16, String) {
        let request = axum::http::Request::get(path).body(Body::empty()).unwrap();
        let response = router.oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), 1 << 22).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[sqlx::test]
    async fn requests_are_counted_by_route_template(pool: PgPool) {
        viewer(&pool).await;
        assert_eq!(status(&pool, "GET", "/api/users/77", ROOT, Value::Null).await, 404);
        let (code, body) = text(internal(pool.clone()), "/metrics").await;
        assert_eq!(code, 200);
        assert!(body.contains("zenith_build_info"), "{body}");
        let series =
            "zenith_http_request_duration_seconds_count{method=\"GET\",route=\"/api/users/{id}\",status=\"404\"}";
        assert!(body.contains(series), "{body}");
        assert!(!body.contains("/api/users/77"), "raw paths would make unbounded series");
    }

    #[sqlx::test]
    async fn the_public_port_shows_metrics_to_a_superadmin_only(pool: PgPool) {
        assert_eq!(status(&pool, "GET", "/metrics", None, Value::Null).await, 401);
        assert_eq!(status(&pool, "GET", "/metrics", USER, Value::Null).await, 403);
        assert_eq!(status(&pool, "GET", "/metrics", ROOT, Value::Null).await, 200);
        let settings = platform::read(|name| (name == "ZENITH_METRICS_ENABLED").then(|| "false".into())).unwrap();
        platform::store(&pool, &settings).await.unwrap();
        assert_eq!(status(&pool, "GET", "/metrics", ROOT, Value::Null).await, 404);
    }

    #[test]
    fn a_valid_traceparent_continues_the_trace() {
        let mut headers = HeaderMap::new();
        let trace = "0af7651916cd43dd8448eb211c80319c";
        headers.insert(
            "traceparent",
            format!("00-{trace}-b7ad6b7169203331-01").parse().unwrap(),
        );
        let found = span("GET", "/x", 500, UNIX_EPOCH, Duration::from_secs(1), parent(&headers));
        assert_eq!(found["traceId"], trace);
        assert_eq!(found["parentSpanId"], "b7ad6b7169203331");
        assert_eq!(found["endTimeUnixNano"], "1000000000");
        assert_eq!(found["status"]["code"], 2);
        for bad in [
            "",
            "00-zz-11-01",
            "00-00000000000000000000000000000000-b7ad6b7169203331-01",
        ] {
            headers.insert("traceparent", bad.parse().unwrap());
            assert!(parent(&headers).is_none(), "{bad}");
        }
    }

    #[tokio::test]
    async fn spans_reach_the_collector() {
        let (seen, mut received) = mpsc::channel::<String>(1);
        let collector = Router::new().route(
            "/v1/traces",
            post(move |body: String| async move {
                let _ = seen.send(body).await;
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, collector).await });
        let (spans, queue) = mpsc::channel(1);
        tokio::spawn(export(address, queue));
        let one = span("GET", "/x", 200, UNIX_EPOCH, Duration::ZERO, None);
        spans.send(one).await.unwrap();
        drop(spans);
        let body: Value = serde_json::from_str(&received.recv().await.unwrap()).unwrap();
        assert_eq!(body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["name"], "GET /x");
    }
}
