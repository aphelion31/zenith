//! Watching the server: Prometheus metrics, one log line per request and optional OTLP traces.

use crate::data::egress::Outgoing as _;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fmt::Write as _,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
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
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tokio::{io::AsyncWriteExt as _, sync::mpsc};
use tracing::field::{Field, Visit};
use tracing_subscriber::{
    filter::Targets,
    layer::{Context, Layer},
};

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
    sampler: Sampler,
    /// Leaves health checks and scrapes out of the traces.
    filter_operational: bool,
    /// Reads Jaeger's header as well as the W3C one.
    jaeger: bool,
    /// Added to every span.
    attributes: Vec<(String, String)>,
    mail: bool,
}

/// Which requests are traced.
enum Sampler {
    /// This share of them, as the bits of an `f64` so that a sampling server can change it.
    Ratio(Arc<AtomicU64>),
    /// So many a second, with what is left to spend and when that was counted.
    Rate(f64, Mutex<(f64, Instant)>),
}

impl Sampler {
    fn read(settings: &Settings) -> Self {
        let get = |name| platform::value(settings, name);
        let param: Option<f64> = get("tracing.opentelemetry.sampler_param").and_then(|v| v.parse().ok());
        match get("tracing.opentelemetry.sampler_type") {
            Some("rateLimiting") => {
                let per_second = param.unwrap_or(1.0);
                Self::Rate(per_second, Mutex::new((per_second.min(1.0).ceil(), Instant::now())))
            }
            _ => Self::Ratio(Arc::new(AtomicU64::new(param.unwrap_or(1.0).to_bits()))),
        }
    }

    fn sample(&self) -> bool {
        match self {
            Self::Ratio(share) => {
                let share = f64::from_bits(share.load(Ordering::Relaxed));
                let mut bytes = [0u8; 4];
                let _ = getrandom::fill(&mut bytes);
                share >= 1.0 || f64::from(u32::from_le_bytes(bytes)) / f64::from(u32::MAX) < share
            }
            Self::Rate(per_second, budget) => {
                let mut budget = budget.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (left, at) = *budget;
                let left = (left + at.elapsed().as_secs_f64() * per_second).min(per_second.max(1.0));
                let spend = left >= 1.0;
                *budget = (if spend { left - 1.0 } else { left }, Instant::now());
                spend
            }
        }
    }
}

impl Config {
    fn read(settings: &Settings, spans: Option<mpsc::Sender<Value>>) -> Self {
        let get = |key| platform::value(settings, key);
        let attributes = get("tracing.opentelemetry.custom_attributes").unwrap_or_default();
        Self {
            log: get("server.router_logging") != Some("false"),
            spans,
            sampler: Sampler::read(settings),
            filter_operational: get("tracing.opentelemetry.filter_operational_endpoints") == Some("true"),
            jaeger: get("tracing.opentelemetry.otlp.propagation").is_some_and(|v| v.contains("jaeger")),
            attributes: attributes
                .split(',')
                .filter_map(|pair| pair.split_once(':'))
                .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
                .collect(),
            mail: get("smtp.enable_tracing") == Some("true"),
        }
    }

    /// Queues the span of one piece of work, when it is one that is traced.
    fn trace(
        &self,
        name: (&str, &str),
        status: u16,
        start: SystemTime,
        took: Duration,
        headers: &HeaderMap,
    ) -> Option<(Value, Value)> {
        let spans = self.spans.as_ref()?;
        let operational = matches!(name.1, "/health" | "/api/health" | "/metrics");
        if (self.filter_operational && operational) || !self.sampler.sample() {
            return None;
        }
        let parent = parent(headers).or_else(|| self.jaeger.then(|| jaeger_parent(headers)).flatten());
        let mut span = span(name.0, name.1, status, start, took, parent);
        if let Some(list) = span["attributes"].as_array_mut() {
            for (key, value) in &self.attributes {
                list.push(json!({ "key": key, "value": { "stringValue": value } }));
            }
        }
        let ids = (span["traceId"].clone(), span["spanId"].clone());
        // A full queue drops the span rather than slow the work.
        let _ = spans.try_send(span);
        Some(ids)
    }

    /// The statements of one request, as children of its span.
    fn trace_statements(&self, parent: (Value, Value), statements: Vec<Statement>) {
        let Some(spans) = self.spans.as_ref() else {
            return;
        };
        for statement in statements {
            let _ = spans.try_send(statement.span(&parent));
        }
    }
}

/// Where finished spans go.
enum Sink {
    Collector(String),
    /// One line of OTLP JSON a batch, until the file is full or the time is up.
    File {
        path: PathBuf,
        most: u64,
        until: Instant,
    },
}

impl Sink {
    fn read(settings: &Settings) -> Option<Self> {
        let get = |key| platform::value(settings, key);
        if let Some(address) = get("tracing.opentelemetry.otlp.address") {
            return Some(Self::Collector(format!("{}/v1/traces", address.trim_end_matches('/'))));
        }
        let path = get("tracing.opentelemetry.file.path")?.into();
        let most = get("tracing.opentelemetry.file.max_file_size_bytes").and_then(|v| v.parse().ok());
        let seconds = get("tracing.opentelemetry.file.capture_duration").and_then(crate::alerting::duration);
        let seconds = seconds.and_then(|s| u64::try_from(s).ok()).unwrap_or(600);
        Some(Self::File {
            path,
            most: most.unwrap_or(100 << 20),
            until: Instant::now() + Duration::from_secs(seconds),
        })
    }
}

/// The span of one mail, when `smtp.enable_tracing` asks for it.
pub fn mail(start: SystemTime, sent: bool) {
    if let Some(config) = CONFIG.get().filter(|config| config.mail) {
        let took = start.elapsed().unwrap_or_default();
        let status = if sent { 200 } else { 500 };
        config.trace(("SEND", "mail"), status, start, took, &HeaderMap::new());
    }
}

/// Follows the share that a sampling server names.
async fn follow_sampling(url: String, share: Arc<AtomicU64>) {
    let client = no_redirects();
    let mut every = tokio::time::interval(Duration::from_secs(60));
    loop {
        every.tick().await;
        let answer = client
            .get(&url)
            .query(&[("service", "zenith")])
            .timeout(FLUSH)
            .send_cleaned()
            .await;
        let answer = match answer.and_then(reqwest::Response::error_for_status) {
            Ok(answer) => answer.json::<Value>().await,
            Err(error) => Err(error),
        };
        match answer {
            Ok(answer) => {
                if let Some(rate) = answer["probabilisticSampling"]["samplingRate"].as_f64() {
                    share.store(rate.to_bits(), Ordering::Relaxed);
                }
            }
            Err(error) => tracing::warn!(%error, "the sampling server did not answer"),
        }
    }
}

/// A redirect would lead to a host the deny list was never asked about.
fn no_redirects() -> reqwest::Client {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build();
    client.expect("a client without redirects builds")
}

/// What the server holds, counted now and then for the metrics.
static TOTALS: Mutex<Vec<(String, i64)>> = Mutex::new(Vec::new());

async fn count_totals(pool: &PgPool) -> sqlx::Result<()> {
    let totals: Vec<(String, i64)> = sqlx::query_as(
        "SELECT 'users', count(*) FROM account WHERE NOT is_service
         UNION ALL SELECT 'orgs', count(*) FROM org
         UNION ALL SELECT 'dashboards', count(*) FROM dashboard
         UNION ALL SELECT 'datasources', count(*) FROM data_source
         UNION ALL SELECT 'alert_rules', count(*) FROM alert_rule",
    )
    .fetch_all(pool)
    .await?;
    *TOTALS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = totals;
    Ok(())
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// Starts the trace exporter and the internal metrics listener that the settings ask for.
pub async fn start(settings: &Settings, pool: &PgPool, metrics_bind: Option<String>) -> anyhow::Result<()> {
    let spans = Sink::read(settings).map(|sink| {
        let (sender, receiver) = mpsc::channel(BATCH * 5);
        tokio::spawn(export(sink, receiver));
        sender
    });
    let config = Config::read(settings, spans);
    let get = |key| platform::value(settings, key);
    if let (Some("remote"), Some(url), Sampler::Ratio(share)) = (
        get("tracing.opentelemetry.sampler_type"),
        get("tracing.opentelemetry.sampling_server_url"),
        &config.sampler,
    ) {
        tokio::spawn(follow_sampling(url.to_owned(), share.clone()));
    }
    let _ = CONFIG.set(config);
    if get("metrics.enabled") != Some("false") && get("metrics.disable_total_stats") != Some("true") {
        let seconds = get("metrics.total_stats_collector_interval_seconds")
            .and_then(|n| n.parse().ok())
            .unwrap_or(1800);
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(seconds));
            loop {
                every.tick().await;
                if let Err(error) = count_totals(&pool).await {
                    tracing::warn!(%error, "the totals were not counted");
                }
            }
        });
    }
    if let Some(message) = get("log.user_facing_default_error") {
        let _ = crate::error::UNEXPECTED.set(message.to_owned());
    }
    if let Some(address) = get("metrics.graphite.address") {
        let prefix = get("metrics.graphite.prefix").unwrap_or("zenith.");
        let seconds = get("metrics.interval_seconds")
            .and_then(|n| n.parse().ok())
            .unwrap_or(10);
        tokio::spawn(graphite(address.to_owned(), prefix.to_owned(), seconds, pool.clone()));
    }
    if let Some(name) = get("instance_name") {
        let _ = INSTANCE.set(name.to_owned());
    }
    if get("metrics.classic_http_histogram_enabled") == Some("false") {
        let _ = NO_BUCKETS.set(());
    }
    let enabled = get("metrics.enabled") != Some("false");
    if let Some(bind) = metrics_bind.filter(|_| enabled) {
        let listener = tokio::net::TcpListener::bind(&bind).await?;
        tracing::info!(%bind, "metrics are listening");
        let user = get("metrics.basic_auth_username");
        // Not one of the settings, because those are stored and shown to superadmins.
        let password = std::env::var("ZENITH_METRICS_BASIC_AUTH_PASSWORD").ok();
        let password = password.as_deref().filter(|password| !password.is_empty());
        anyhow::ensure!(
            user.is_some() == password.is_some(),
            "set both ZENITH_METRICS_BASIC_AUTH_USERNAME and _PASSWORD, or neither"
        );
        let internal = locked(internal(pool.clone()), user.zip(password));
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

/// Asks for the user and password on every request, when both are set.
fn locked(router: Router, login: Option<(&str, &str)>) -> Router {
    let Some((user, password)) = login else {
        return router;
    };
    // Digests are compared, so the time taken says nothing about the password.
    let wanted = Sha256::digest(format!("Basic {}", STANDARD.encode(format!("{user}:{password}"))));
    router.layer(axum::middleware::from_fn(
        move |request: Request, next: Next| async move {
            let given = request.headers().get(header::AUTHORIZATION);
            if given.is_some_and(|given| Sha256::digest(given.as_bytes()) == wanted) {
                next.run(request).await
            } else {
                (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Basic")]).into_response()
            }
        },
    ))
}

/// The same numbers as `/metrics`, as lines of Graphite's plain text protocol.
fn plain(text: &str, prefix: &str, time: u64) -> String {
    let mut out = String::new();
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let Some((series, value)) = line.rsplit_once(' ') else {
            continue;
        };
        // Graphite splits a name at dots and a line at spaces, so labels become one safe part each.
        // Only the first brace opens the labels, a later one belongs to a route.
        let mut labels = false;
        let name: String = series
            .chars()
            .filter(|c| !matches!(c, '"' | '}'))
            .map(|c| match c {
                '{' if !std::mem::replace(&mut labels, true) => '.',
                ',' => '.',
                c if c.is_ascii_alphanumeric() || c == '_' => c,
                _ => '_',
            })
            .collect();
        let _ = writeln!(out, "{prefix}{name} {value} {time}");
    }
    out
}

async fn graphite(address: String, prefix: String, seconds: u64, pool: PgPool) {
    let mut every = tokio::time::interval(Duration::from_secs(seconds));
    loop {
        every.tick().await;
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let lines = plain(&exposition(&pool), &prefix, time);
        let sent = async {
            let mut stream = tokio::net::TcpStream::connect(&address).await?;
            stream.write_all(lines.as_bytes()).await?;
            stream.shutdown().await
        };
        match tokio::time::timeout(Duration::from_secs(10), sent).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "metrics were not sent to Graphite"),
            Err(_) => tracing::warn!("Graphite did not take the metrics in time"),
        }
    }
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
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], exposition(pool))
}

/// How many statements ran and how long they took, in microseconds.
static QUERIES: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));

/// Spans of one request beyond this say nothing more.
const MAX_STATEMENTS: usize = 200;

/// A statement one request ran. The text carries placeholders, never values.
struct Statement {
    summary: String,
    end: SystemTime,
    took: Duration,
}

impl Statement {
    fn span(&self, (trace, parent): &(Value, Value)) -> Value {
        json!({
            "traceId": trace,
            "spanId": random_hex::<8>(),
            "parentSpanId": parent,
            "name": self.summary,
            "kind": 3,
            "startTimeUnixNano": nanos(self.end - self.took),
            "endTimeUnixNano": nanos(self.end),
            "attributes": [{ "key": "db.system", "value": { "stringValue": "postgresql" } }],
        })
    }
}

tokio::task_local! {
    static STATEMENTS: RefCell<Vec<Statement>>;
}

/// Counts the statements sqlx reports, for `database.instrument_queries`.
pub struct Queries;

/// The one event target sqlx reports statements on.
pub fn statements() -> Targets {
    Targets::new().with_target("sqlx::query", tracing::Level::DEBUG)
}

impl<S: tracing::Subscriber> Layer<S> for Queries {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        struct Elapsed(f64, String);
        impl Visit for Elapsed {
            fn record_f64(&mut self, field: &Field, value: f64) {
                if field.name() == "elapsed_secs" {
                    self.0 = value;
                }
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                if field.name() == "summary" {
                    self.1 = value.to_owned();
                }
            }
            fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
        }
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut elapsed = Elapsed(0.0, String::new());
        event.record(&mut elapsed);
        QUERIES.0.fetch_add(1, Ordering::Relaxed);
        QUERIES.1.fetch_add((elapsed.0 * 1e6) as u64, Ordering::Relaxed);
        // Outside a request there is no span to hang it on.
        let _ = STATEMENTS.try_with(|statements| {
            let mut statements = statements.borrow_mut();
            if statements.len() < MAX_STATEMENTS {
                statements.push(Statement {
                    summary: elapsed.1,
                    end: SystemTime::now(),
                    took: Duration::from_secs_f64(elapsed.0.max(0.0)),
                });
            }
        });
    }
}

/// Set once from `instance_name`.
static INSTANCE: OnceLock<String> = OnceLock::new();

/// Set once from `metrics.classic_http_histogram_enabled`, off leaves only sum and count.
static NO_BUCKETS: OnceLock<()> = OnceLock::new();

fn exposition(pool: &PgPool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# TYPE zenith_build_info gauge");
    let instance = INSTANCE.get().map(|name| format!(",instance_name=\"{name}\""));
    let _ = writeln!(
        out,
        "zenith_build_info{{version=\"{}\"{}}} 1",
        env!("CARGO_PKG_VERSION"),
        instance.unwrap_or_default()
    );
    let (count, micros) = (QUERIES.0.load(Ordering::Relaxed), QUERIES.1.load(Ordering::Relaxed));
    if count > 0 {
        let _ = writeln!(out, "# TYPE zenith_database_query_duration_seconds summary");
        let _ = writeln!(
            out,
            "zenith_database_query_duration_seconds_sum {}",
            micros as f64 / 1e6
        );
        let _ = writeln!(out, "zenith_database_query_duration_seconds_count {count}");
    }
    crate::advisor::metrics(&mut out);
    let _ = writeln!(out, "# TYPE zenith_database_connections gauge");
    let _ = writeln!(out, "zenith_database_connections{{state=\"open\"}} {}", pool.size());
    let _ = writeln!(out, "zenith_database_connections{{state=\"idle\"}} {}", pool.num_idle());
    for (name, total) in TOTALS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).iter() {
        let _ = writeln!(out, "# TYPE zenith_stat_totals_{name} gauge");
        let _ = writeln!(out, "zenith_stat_totals_{name} {total}");
    }
    let _ = writeln!(out, "# TYPE zenith_http_request_duration_seconds histogram");
    let requests = REQUESTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for ((method, route, status), series) in requests.iter() {
        let labels = format!("method=\"{method}\",route=\"{route}\",status=\"{status}\"");
        let name = "zenith_http_request_duration_seconds";
        let buckets = if NO_BUCKETS.get().is_some() { 0 } else { BUCKETS.len() };
        for (bound, count) in BUCKETS.iter().zip(series.buckets).take(buckets) {
            let _ = writeln!(out, "{name}_bucket{{{labels},le=\"{bound}\"}} {count}");
        }
        if buckets > 0 {
            let _ = writeln!(out, "{name}_bucket{{{labels},le=\"+Inf\"}} {}", series.count);
        }
        let _ = writeln!(out, "{name}_sum{{{labels}}} {}", series.seconds);
        let _ = writeln!(out, "{name}_count{{{labels}}} {}", series.count);
    }
    out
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
    let headers = request.headers().clone();
    let (response, statements) = STATEMENTS
        .scope(RefCell::default(), async {
            let response = next.run(request).await;
            (response, STATEMENTS.with(RefCell::take))
        })
        .await;
    let status = response.status().as_u16();
    let took = started.elapsed();
    record(&method, &route, status, took.as_secs_f64());
    let config = CONFIG.get();
    if config.is_some_and(|config| config.log) && route != "/health" {
        tracing::info!(%method, %route, status, ms = took.as_millis() as u64, "request");
    }
    if let Some(config) = config
        && let Some(ids) = config.trace((method.as_str(), route.as_str()), status, start, took, &headers)
    {
        config.trace_statements(ids, statements);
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

/// The same from Jaeger's `uber-trace-id`, whose ids may leave leading zeros out.
fn jaeger_parent(headers: &HeaderMap) -> Option<(String, String)> {
    let mut parts = headers.get("uber-trace-id")?.to_str().ok()?.split(':');
    let (trace, span) = (parts.next()?, parts.next()?);
    let valid =
        |id: &str, length: usize| !id.is_empty() && id.len() <= length && id.bytes().all(|b| b.is_ascii_hexdigit());
    (valid(trace, 32) && valid(span, 16)).then(|| (format!("{trace:0>32}"), format!("{span:0>16}")))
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

/// Hands spans to the collector or the file in batches.
// ponytail: spans still queued at shutdown are lost, flush them if that ever matters.
async fn export(sink: Sink, mut spans: mpsc::Receiver<Value>) {
    let client = no_redirects();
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
            match &sink {
                Sink::Collector(url) => {
                    let sent = client
                        .post(url)
                        .timeout(FLUSH)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body.to_string())
                        .send_cleaned()
                        .await;
                    if let Err(error) = sent.and_then(reqwest::Response::error_for_status) {
                        tracing::warn!(%error, "traces were not accepted");
                    }
                }
                Sink::File { path, most, until } => {
                    let written = tokio::fs::metadata(path).await.map_or(0, |file| file.len());
                    if written >= *most || Instant::now() >= *until {
                        return;
                    }
                    let line = format!("{body}\n");
                    let done = async {
                        let mut file = tokio::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(path)
                            .await?;
                        file.write_all(line.as_bytes()).await?;
                        file.flush().await
                    };
                    if let Err(error) = done.await {
                        tracing::warn!(%error, "traces were not written");
                    }
                }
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

    #[tokio::test]
    async fn the_metrics_port_can_ask_for_a_password() {
        let router = locked(Router::new().route("/", get(|| async { "ok" })), Some(("m", "secret")));
        let status = |login: Option<&'static str>| {
            let mut request = axum::http::Request::get("/");
            if let Some(login) = login {
                request = request.header(header::AUTHORIZATION, login);
            }
            let router = router.clone();
            async move {
                router
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status()
                    .as_u16()
            }
        };
        assert_eq!(status(None).await, 401);
        assert_eq!(status(Some("Basic bTp3cm9uZw==")).await, 401);
        assert_eq!(status(Some("Basic bTpzZWNyZXQ=")).await, 200);
    }

    #[test]
    fn graphite_gets_one_safe_name_per_series() {
        let text = "# TYPE a gauge\nzenith_database_connections{state=\"open\"} 2\nx{route=\"/a/{id}\"} 1\n";
        assert_eq!(
            plain(text, "z.", 7),
            "z.zenith_database_connections.state_open 2 7\nz.x.route__a__id 1 7\n"
        );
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

    fn settings(pairs: &[(&str, &str)]) -> Settings {
        platform::read(|name| pairs.iter().find(|p| p.0 == name).map(|p| p.1.to_owned())).unwrap()
    }

    // `start` sets process-wide values once, so no other test may rely on their defaults.
    #[sqlx::test]
    async fn the_default_error_text_and_histogram_can_be_changed(pool: PgPool) {
        let settings = settings(&[
            ("ZENITH_LOG_USER_FACING_DEFAULT_ERROR", "Ask the operator"),
            ("ZENITH_METRICS_CLASSIC_HTTP_HISTOGRAM_ENABLED", "false"),
            ("ZENITH_INSTANCE_NAME", "eu-1"),
        ]);
        start(&settings, &pool, None).await.unwrap();
        let broken = Error::from(sqlx::Error::PoolClosed).into_response();
        let body = axum::body::to_bytes(broken.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], br#"{"message":"Ask the operator"}"#);
        record("GET", "/histogram", 200, 0.1);
        let text = exposition(&pool);
        assert!(text.contains("_count{method=\"GET\",route=\"/histogram\""), "{text}");
        assert!(!text.contains("_bucket{"), "{text}");
        assert!(text.contains(",instance_name=\"eu-1\"}"), "{text}");
    }

    #[sqlx::test]
    async fn graphite_gets_the_metrics_under_the_prefix_at_every_interval(pool: PgPool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let settings = settings(&[
            ("ZENITH_METRICS_GRAPHITE_ADDRESS", &address),
            ("ZENITH_METRICS_GRAPHITE_PREFIX", "ops."),
            ("ZENITH_METRICS_INTERVAL_SECONDS", "1"),
        ]);
        start(&settings, &pool, None).await.unwrap();
        // The second push would take 10 seconds without the interval.
        for _ in 0..2 {
            let lines = tokio::time::timeout(Duration::from_secs(5), async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut lines = String::new();
                tokio::io::AsyncReadExt::read_to_string(&mut stream, &mut lines)
                    .await
                    .unwrap();
                lines
            })
            .await
            .expect("metrics arrive");
            assert!(lines.starts_with("ops.zenith_build_info"), "{lines}");
        }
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

    /// What one request becomes under these settings.
    fn traced(set: &[(&str, &str)], route: &str, header: (&'static str, &str)) -> Option<Value> {
        let (sender, mut queue) = mpsc::channel(1);
        let mut headers = HeaderMap::new();
        headers.insert(header.0, header.1.parse().unwrap());
        let config = Config::read(&settings(set), Some(sender));
        config.trace(("GET", route), 200, UNIX_EPOCH, Duration::ZERO, &headers);
        queue.try_recv().ok()
    }

    #[test]
    fn tracing_settings_choose_and_shape_the_spans() {
        let none = ("x-none", "1");
        assert!(traced(&[], "/health", none).is_some());
        let filtered = [("ZENITH_TRACING_OPENTELEMETRY_FILTER_OPERATIONAL_ENDPOINTS", "true")];
        assert!(traced(&filtered, "/health", none).is_none());
        assert!(traced(&filtered, "/x", none).is_some());
        for (kind, share, kept) in [
            ("const", "0", false),
            ("const", "1", true),
            ("probabilistic", "0", false),
        ] {
            let set = [
                ("ZENITH_TRACING_OPENTELEMETRY_SAMPLER_TYPE", kind),
                ("ZENITH_TRACING_OPENTELEMETRY_SAMPLER_PARAM", share),
            ];
            assert_eq!(traced(&set, "/x", none).is_some(), kept, "{kind} {share}");
        }
        let limited = Sampler::read(&settings(&[
            ("ZENITH_TRACING_OPENTELEMETRY_SAMPLER_TYPE", "rateLimiting"),
            ("ZENITH_TRACING_OPENTELEMETRY_SAMPLER_PARAM", "2"),
        ]));
        assert!(limited.sample());
        assert!(!limited.sample());

        let set = [("ZENITH_TRACING_OPENTELEMETRY_CUSTOM_ATTRIBUTES", "env:prod, team:ops")];
        let span = traced(&set, "/x", none).unwrap().to_string();
        assert!(
            span.contains(r#"{"key":"team","value":{"stringValue":"ops"}}"#),
            "{span}"
        );

        let jaeger = ("uber-trace-id", "abc:12:0:1");
        assert_eq!(traced(&[], "/x", jaeger).unwrap()["parentSpanId"], "");
        let set = [("ZENITH_TRACING_OPENTELEMETRY_OTLP_PROPAGATION", "jaeger")];
        let span = traced(&set, "/x", jaeger).unwrap();
        assert_eq!(span["traceId"], format!("{:0>32}", "abc"));
        assert_eq!(span["parentSpanId"], format!("{:0>16}", "12"));
    }

    #[tokio::test]
    async fn spans_can_be_captured_in_a_file_up_to_its_size() {
        let path = std::env::temp_dir().join(format!("zenith-spans-{}.json", std::process::id()));
        let set = settings(&[
            ("ZENITH_TRACING_OPENTELEMETRY_FILE_PATH", path.to_str().unwrap()),
            ("ZENITH_TRACING_OPENTELEMETRY_FILE_MAX_FILE_SIZE_BYTES", "1"),
        ]);
        // The first batch fills the file, so a second capture adds nothing.
        for name in ["/first", "/second"] {
            let (spans, queue) = mpsc::channel(1);
            spans
                .send(span("GET", name, 200, UNIX_EPOCH, Duration::ZERO, None))
                .await
                .unwrap();
            drop(spans);
            export(Sink::read(&set).unwrap(), queue).await;
        }
        let written = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(written.contains("/first") && !written.contains("/second"), "{written}");
    }

    #[sqlx::test]
    async fn the_metrics_carry_the_totals(pool: PgPool) {
        viewer(&pool).await;
        count_totals(&pool).await.unwrap();
        let text = exposition(&pool);
        assert!(text.contains("\nzenith_stat_totals_orgs 1\n"), "{text}");
        assert!(text.contains("\nzenith_stat_totals_users 1\n"), "{text}");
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
        let set = vec![("tracing.opentelemetry.otlp.address", address)];
        tokio::spawn(export(Sink::read(&set).unwrap(), queue));
        let one = span("GET", "/x", 200, UNIX_EPOCH, Duration::ZERO, None);
        spans.send(one).await.unwrap();
        drop(spans);
        let body: Value = serde_json::from_str(&received.recv().await.unwrap()).unwrap();
        assert_eq!(body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["name"], "GET /x");
    }
}

#[cfg(test)]
mod query_tests {
    use tracing_subscriber::layer::{Layer as _, SubscriberExt as _};

    use std::cell::RefCell;

    use super::{Ordering, QUERIES, Queries, STATEMENTS, statements};

    /// Both tests add to the same process-wide counter.
    static COUNTER: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn statements_are_counted_with_their_time() {
        let _alone = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        let subscriber = tracing_subscriber::registry().with(Queries.with_filter(statements()));
        let before = QUERIES.0.load(Ordering::Relaxed);
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "sqlx::query", elapsed_secs = 0.5);
            tracing::debug!(target: "elsewhere", elapsed_secs = 0.5);
        });
        assert_eq!(QUERIES.0.load(Ordering::Relaxed) - before, 1);
        assert!(QUERIES.1.load(Ordering::Relaxed) >= 500_000);
    }

    #[test]
    fn a_statement_of_a_request_becomes_a_child_span() {
        let _alone = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        let subscriber = tracing_subscriber::registry().with(Queries.with_filter(statements()));
        let run = STATEMENTS.sync_scope(RefCell::default(), || {
            tracing::subscriber::with_default(subscriber, || {
                tracing::debug!(target: "sqlx::query", summary = "SELECT 1", elapsed_secs = 0.5);
            });
            STATEMENTS.with(RefCell::take)
        });
        let span = run[0].span(&("t".into(), "p".into()));
        assert_eq!(
            (&span["name"], &span["parentSpanId"]),
            (&"SELECT 1".into(), &"p".into())
        );
    }
}
