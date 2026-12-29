//! The audit trail: one record for each request that changes something, saying who asked, what for
//! and how it ended. Bodies, query strings and headers are never recorded, and parts of a path that
//! work as a credential are masked.
//! Dependencies: data (who asks, the guarded client). Main functions: start, record. Side effects:
//! appends to `auditing.file.path` and pushes to the Loki at `auditing.loki.url`.

use crate::data::egress::Outgoing as _;
use std::{
    path::PathBuf,
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{MatchedPath, Request},
    http::{Method, StatusCode},
    middleware::Next,
    response::Response,
};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt as _, sync::mpsc};

use crate::{
    data,
    platform::{self, Settings},
};

/// Records waiting to be written. More than this and the newest are dropped, with a warning.
const WAITING: usize = 10_000;
const BATCH: usize = 200;

static TRAIL: OnceLock<mpsc::Sender<Value>> = OnceLock::new();

/// Where the records go.
pub struct Sinks {
    file: Option<PathBuf>,
    /// Address and tenant.
    loki: Option<(String, Option<String>)>,
}

/// Starts writing the trail, unless `auditing.enabled` is off or no place is set for it.
pub fn start(settings: &Settings) {
    let get = |name| platform::value(settings, name);
    let sinks = Sinks {
        file: get("auditing.file.path").map(PathBuf::from),
        loki: get("auditing.loki.url").map(|url| {
            let tenant = get("auditing.loki.tenant_id").map(str::to_owned);
            (url.trim_end_matches('/').to_owned(), tenant)
        }),
    };
    if get("auditing.enabled") == Some("false") || (sinks.file.is_none() && sinks.loki.is_none()) {
        return;
    }
    let (send, records) = mpsc::channel(WAITING);
    if TRAIL.set(send).is_ok() {
        tokio::spawn(write(sinks, records));
    }
}

async fn write(sinks: Sinks, mut records: mpsc::Receiver<Value>) {
    let mut batch = Vec::new();
    while records.recv_many(&mut batch, BATCH).await > 0 {
        let lines: Vec<String> = batch.iter().map(Value::to_string).collect();
        if let Some(path) = &sinks.file
            && let Err(error) = append(path, &lines).await
        {
            tracing::warn!(%error, "audit records were not written to the file");
        }
        if let Some((url, tenant)) = &sinks.loki
            && let Err(error) = push(url, tenant.as_deref(), &batch, lines).await
        {
            tracing::warn!(error, "audit records were not sent to Loki");
        }
        batch.clear();
    }
}

async fn append(path: &PathBuf, lines: &[String]) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    // Who did what is not for every account of the host to read.
    options.create(true).append(true).mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(format!("{}\n", lines.join("\n")).as_bytes()).await?;
    file.flush().await
}

async fn push(url: &str, tenant: Option<&str>, records: &[Value], lines: Vec<String>) -> Result<(), String> {
    let values: Vec<Value> = records
        .iter()
        .zip(lines)
        .map(|(record, line)| json!([record["timeNanos"], line]))
        .collect();
    let url = format!("{url}/loki/api/v1/push");
    let mut request = data::http::guarded_client(&url)
        .await?
        .post(&url)
        .json(&json!({ "streams": [{ "stream": { "job": "zenith", "kind": "audit" }, "values": values }] }));
    if let Some(tenant) = tenant {
        request = request.header("x-scope-orgid", tenant);
    }
    let answer = request
        .send_cleaned()
        .await
        .map_err(|error| error.without_url().to_string())?;
    match answer.status().is_success() {
        true => Ok(()),
        false => Err(format!("Loki answered {}", answer.status())),
    }
}

/// Reading is not recorded, nor are the two posts that only read.
fn changes(method: &Method, route: &str) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && !matches!(
            route,
            "/api/ds/query" | "/api/v1/eval" | "/api/datasources/uid/{uid}/resources/{*path}"
        )
}

/// The path with every part that works as a credential masked, going by its name in the route.
fn masked(route: &str, path: &str) -> String {
    let mut names = route.split('/');
    let parts: Vec<&str> = path
        .split('/')
        .map(|part| {
            let name = names.next().unwrap_or_default().to_ascii_lowercase();
            let secret = name.starts_with('{')
                && ["token", "key", "code", "secret", "password"]
                    .iter()
                    .any(|word| name.contains(word));
            if secret { "***" } else { part }
        })
        .collect();
    parts.join("/")
}

pub async fn record(request: Request, next: Next) -> Response {
    match TRAIL.get() {
        Some(trail) => audit(trail, request, next).await,
        None => next.run(request).await,
    }
}

/// The record of a change under way. It is written when it goes, so that a request the client gave
/// up on, whose work may already be stored, is recorded too.
struct Pending {
    trail: mpsc::Sender<Value>,
    /// Shared with the request, the session fills it in later.
    caller: data::Caller,
    method: Method,
    route: String,
    resource: String,
    /// `None` while the request has no answer.
    status: Option<StatusCode>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        let outcome = match self.status {
            None => "cancelled",
            Some(status) if status.is_client_error() || status.is_server_error() => "failure",
            Some(_) => "success",
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let found = json!({
            "time": chrono::Utc::now().to_rfc3339(),
            "timeNanos": now.as_nanos().to_string(),
            "actor": { "login": self.caller.login.get(), "id": self.caller.account.get() },
            "method": self.method.as_str(),
            "route": self.route,
            "resource": self.resource,
            "status": self.status.map(|status| status.as_u16()),
            "outcome": outcome,
        });
        if self.trail.try_send(found).is_err() {
            tracing::warn!("an audit record was dropped, the trail cannot keep up");
        }
    }
}

pub(crate) async fn audit(trail: &mpsc::Sender<Value>, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = request.extensions().get::<MatchedPath>().cloned();
    let route = route.as_ref().map_or("unmatched", MatchedPath::as_str);
    if !changes(&method, route) {
        return next.run(request).await;
    }
    let mut pending = Pending {
        trail: trail.clone(),
        caller: data::caller(),
        method,
        route: route.to_owned(),
        // The path of no route could hold anything.
        resource: match route {
            "unmatched" => String::new(),
            _ => masked(route, request.uri().path()),
        },
        status: None,
    };
    let response = next.run(request).await;
    pending.status = Some(response.status());
    response
}

#[cfg(test)]
mod tests {
    use axum::{Router, body::Body, routing::post};
    use tower::ServiceExt as _;

    use super::*;

    async fn ask(app: &Router, method: &str, path: &str) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer very-secret-header")
            .body(Body::from("very-secret-body"))
            .unwrap();
        app.clone().oneshot(request).await.unwrap();
    }

    #[tokio::test]
    async fn changes_are_recorded_with_actor_and_outcome_and_without_secrets() {
        let (send, mut records) = mpsc::channel(10);
        let signed = || async {
            data::signed_in("ana", 7);
            StatusCode::OK
        };
        let app = Router::new()
            .route("/api/links/{accessToken}", post(signed).get(signed))
            .route("/api/refused", post(|| async { StatusCode::FORBIDDEN }))
            .layer(axum::middleware::from_fn(move |request: Request, next: Next| {
                let send = send.clone();
                async move { audit(&send, request, next).await }
            }))
            .layer(axum::middleware::from_fn(data::calling));
        ask(&app, "GET", "/api/links/very-secret-token").await;
        ask(&app, "POST", "/api/links/very-secret-token?key=very-secret-query").await;
        ask(&app, "POST", "/api/refused").await;
        let first = records.try_recv().unwrap();
        assert_eq!(first["actor"], json!({ "login": "ana", "id": 7 }));
        assert_eq!(first["resource"], "/api/links/***");
        assert_eq!(first["outcome"], "success");
        assert!(!first.to_string().contains("very-secret"), "{first}");
        let second = records.try_recv().unwrap();
        assert_eq!(second["actor"]["login"], Value::Null);
        assert_eq!(
            (second["status"].clone(), second["outcome"].clone()),
            (json!(403), json!("failure"))
        );
        assert!(records.try_recv().is_err(), "a read was recorded");
    }

    #[tokio::test]
    async fn a_change_the_client_gave_up_on_is_recorded() {
        let (send, mut records) = mpsc::channel(10);
        let slow = || async {
            data::signed_in("ana", 7);
            std::future::pending::<StatusCode>().await
        };
        let app = Router::new()
            .route("/api/slow", post(slow))
            .layer(axum::middleware::from_fn(move |request: Request, next: Next| {
                let send = send.clone();
                async move { audit(&send, request, next).await }
            }))
            .layer(axum::middleware::from_fn(data::calling));
        let gave_up = tokio::time::timeout(std::time::Duration::from_millis(100), ask(&app, "POST", "/api/slow"));
        assert!(gave_up.await.is_err());
        let found = records.try_recv().unwrap();
        assert_eq!(
            (&found["outcome"], &found["status"]),
            (&json!("cancelled"), &Value::Null)
        );
        assert_eq!(found["actor"]["login"], "ana");
    }

    #[tokio::test]
    async fn records_reach_the_file_and_loki() {
        let (got, mut pushed) = mpsc::channel(1);
        let loki = Router::new().route(
            "/loki/api/v1/push",
            post(move |headers: axum::http::HeaderMap, body: String| {
                let got = got.clone();
                async move {
                    let tenant = headers["x-scope-orgid"].to_str().unwrap().to_owned();
                    got.send((tenant, body)).await.unwrap();
                    StatusCode::NO_CONTENT
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, loki).await });
        let path = std::env::temp_dir().join(format!("zenith-audit-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (send, records) = mpsc::channel(1);
        let sinks = Sinks {
            file: Some(path.clone()),
            loki: Some((url, Some("ops".into()))),
        };
        let writer = tokio::spawn(write(sinks, records));
        send.send(json!({ "timeNanos": "5", "resource": "/api/x" }))
            .await
            .unwrap();
        drop(send);
        writer.await.unwrap();
        let (tenant, body) = pushed.recv().await.unwrap();
        assert_eq!(tenant, "ops");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["streams"][0]["values"][0][0], "5");
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.ends_with('\n') && written.contains("/api/x"), "{written}");
        let _ = std::fs::remove_file(&path);
    }
}
