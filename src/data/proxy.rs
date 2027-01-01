//! The proxy and resource routes: a request passed on to the data source's HTTP API with the data
//! source's credentials.
//!
//! The answer comes from another server but is shown on our origin, so it is sandboxed and only its
//! status, content type and body are kept.

use std::{collections::HashMap, time::Duration};

use axum::{
    Extension, Router,
    body::Bytes,
    extract::{
        Path, RawQuery, State,
        ws::{Message, WebSocketUpgrade},
    },
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::Value;
use sqlx::PgPool;

use super::{
    Key, bad,
    cache::{self, Kept},
    find_uid, http, parca,
};
use crate::{AppState, access, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/datasources/proxy/uid/{uid}/{*path}",
            get(handle).post(handle).delete(handle),
        )
        .route(
            "/api/datasources/proxy/{id}/{*path}",
            get(handle).post(handle).delete(handle),
        )
        .route("/api/datasources/uid/{uid}/resources/{*path}", get(handle).post(handle))
        // The live tail of the Loki frontend is a WebSocket on the proxy.
        .route("/api/datasources/proxy/uid/{uid}/loki/api/v1/tail", get(tail))
        .route("/api/datasources/proxy/{id}/loki/api/v1/tail", get(tail))
}

/// The older addresses name a data source by its number.
async fn named_uid(pool: &PgPool, org_id: i64, named: &HashMap<String, String>) -> Result<String, Error> {
    if let Some(uid) = named.get("uid") {
        return Ok(uid.clone());
    }
    let id = named.get("id").and_then(|id| id.parse::<i64>().ok());
    sqlx::query_scalar("SELECT uid FROM data_source WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Data source not found"))
}

/// Loki's tail: the new lines of a query as they arrive.
// ponytail: Loki is asked again every second instead of over a second socket, so its credentials,
// TLS and egress rules stay those of any request.
async fn tail(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
    Path(named): Path<HashMap<String, String>>,
    RawQuery(query): RawQuery,
    upgrade: WebSocketUpgrade,
) -> Result<Response, Error> {
    let uid = named_uid(&pool, me.org_id, &named).await?;
    let source = find_uid(&pool, me.org_id, &uid).await?;
    let asked = [serde_json::json!({ "datasource": uid })];
    access::require_sources(&pool, me.org_id, me.account_id, &me.org_role, &asked).await?;
    if source.kind != "loki" {
        return Err(Error::new(StatusCode::NOT_FOUND, "This data source has no live tail"));
    }
    let secrets = key.open(&source.owner(), &source.secrets)?;
    let query = query.unwrap_or_default();
    Ok(upgrade.on_upgrade(move |mut socket| async move {
        let mut start = (chrono::Utc::now().timestamp_millis() - 3_600_000) * 1_000_000;
        let mut pace = tokio::time::interval(Duration::from_secs(1));
        pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                message = socket.recv() => match message {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                    Some(Ok(_)) => continue,
                },
                _ = pace.tick() => {}
            }
            // Access may have been taken away since the socket opened.
            if access::require_sources(&pool, me.org_id, me.account_id, &me.org_role, &asked)
                .await
                .is_err()
            {
                return;
            }
            let path = format!("loki/api/v1/query_range?{query}&start={start}&direction=backward&limit=100");
            let sent = http::forward(&source, &secrets, Method::GET, &path, &HeaderMap::new(), Vec::new()).await;
            let Ok((status, _, body)) = sent else { continue };
            let Some((streams, newest)) = status.is_success().then(|| tailed(&body)).flatten() else {
                continue;
            };
            start = newest + 1;
            if socket.send(Message::Text(streams.into())).await.is_err() {
                return;
            }
        }
    }))
}

/// A query answer as a message of the tail, oldest lines first, and the time of the newest line.
fn tailed(body: &[u8]) -> Option<(String, i64)> {
    let mut answer: Value = serde_json::from_slice(body).ok()?;
    let mut newest = None;
    for stream in answer["data"]["result"].as_array_mut()? {
        let values = stream["values"].as_array_mut()?;
        values.reverse();
        newest = newest.max(values.last().and_then(|line| line[0].as_str()?.parse::<i64>().ok()));
    }
    let streams = serde_json::json!({ "streams": answer["data"]["result"].take() });
    Some((streams.to_string(), newest?))
}

/// A path that climbs out of the configured base URL, however it is spelled.
pub(crate) fn escapes(path: &str) -> bool {
    let decoded = path
        .to_ascii_lowercase()
        .replace("%2e", ".")
        .replace("%2f", "/")
        .replace("%5c", "/")
        .replace('\\', "/");
    decoded.split('/').any(|part| part == "." || part == "..")
}

/// The resources upstream's Prometheus plugin passes on. Anything else is refused there, and the
/// home page reads that refusal: it counts metric names instead of the head series.
fn offered(path: &str) -> bool {
    reads(path) || matches!(path, "api/v1/rules" | "api/v1/status/buildinfo") || path.starts_with("api/v1/search/")
}

/// The Prometheus resources that only read, whatever the method.
fn reads(path: &str) -> bool {
    let label = path
        .strip_prefix("api/v1/label/")
        .and_then(|rest| rest.strip_suffix("/values"))
        .is_some_and(|name| !name.contains('/'));
    label
        || matches!(
            path,
            "api/v1/query"
                | "api/v1/query_range"
                | "api/v1/query_exemplars"
                | "api/v1/series"
                | "api/v1/labels"
                | "api/v1/metadata"
        )
}

#[allow(clippy::too_many_arguments)] // one extractor per part of the request
async fn handle(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
    Path(named): Path<HashMap<String, String>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Error> {
    let uid = named_uid(&pool, me.org_id, &named).await?;
    let source = find_uid(&pool, me.org_id, &uid).await?;
    access::require_sources(
        &pool,
        me.org_id,
        me.account_id,
        &me.org_role,
        &[serde_json::json!({ "datasource": uid })],
    )
    .await?;
    // Anything but reading can change or delete data on the other side. Prometheus takes its
    // long queries as a POST, those below read.
    let asks = method == Method::POST
        && source.kind == "prometheus"
        && uri
            .path()
            .split_once("/resources/")
            .is_some_and(|(before, rest)| !before.starts_with("/api/datasources/proxy/") && reads(rest));
    if method != Method::GET && !asks {
        me.require_editor()?;
    }
    // The path as it was sent, so that its encoding reaches the data source unchanged.
    let proxied = uri.path().starts_with("/api/datasources/proxy/");
    let raw = match proxied {
        // `uid/<uid>/<path>` or `<id>/<path>`.
        true => uri.path()["/api/datasources/proxy/".len()..]
            .splitn(if named.contains_key("uid") { 3 } else { 2 }, '/')
            .last()
            .unwrap_or_default(),
        false => uri.path().split_once("/resources/").map_or("", |(_, rest)| rest),
    };
    if escapes(raw) {
        return Err(bad("The path must stay below the data source URL"));
    }
    if source.kind == "prometheus" && !proxied && !offered(raw) {
        let message = "the requested resource path is not supported by this datasource";
        let body = serde_json::json!({ "message": message });
        return Ok((StatusCode::FORBIDDEN, axum::Json(body)).into_response());
    }
    // Loki resources are named below its API, as its plugin asks for them.
    let below = match source.kind.as_str() {
        "loki" if !proxied => "loki/api/v1/",
        _ => "",
    };
    let target = match uri.query() {
        Some(query) => format!("{below}{raw}?{query}"),
        None => format!("{below}{raw}"),
    };
    // The test source has no server behind it.
    if matches!(source.kind.as_str(), "testdata" | "grafana-testdata-datasource")
        && method == Method::GET
        && !proxied
        && raw == "scenarios"
    {
        return Ok(axum::Json(super::testdata::scenarios()).into_response());
    }
    let secrets = key.open(&source.owner(), &source.secrets)?;
    // Parca speaks gRPC, so its resources are asked here and not passed on.
    if source.kind == "parca" && method == Method::GET && !proxied {
        let label = uri
            .query()
            .unwrap_or_default()
            .split('&')
            .find_map(|pair| pair.strip_prefix("label="));
        return Ok(
            match parca::resource(&source, &secrets, raw, label.unwrap_or_default()).await {
                Ok(found) => axum::Json(found).into_response(),
                Err(message) => {
                    let body = serde_json::json!({ "message": message });
                    (StatusCode::BAD_GATEWAY, axum::Json(body)).into_response()
                }
            },
        );
    }
    // An installed plugin may say where some paths go, and with which secrets.
    if proxied
        && let Some(routes) = crate::plugins::proxy::routes_of(&pool, &crate::plugins::policy(), &source.kind).await?
        && let Some((route, rest)) = crate::plugins::proxy::matching(&routes, &method, raw)?
    {
        let held = crate::boot::actions(&pool, &me).await?;
        crate::plugins::proxy::permit(route, &me.org_role, &|action| held.contains_key(action))?;
        let data = source.json_data.clone();
        let values = crate::plugins::proxy::values(source.url.clone(), data, secrets);
        return crate::plugins::proxy::through(route, rest, uri.query(), &values, method, &headers, body).await;
    }
    // Only resources are kept: the proxy passes on whatever a client asks for.
    let resource = method == Method::GET && !proxied;
    let cached = match resource {
        true => cache::slot(&pool, &source, true, None, |_| target.clone()).await?,
        false => None,
    };
    let (status, kind, body) = match cached.as_ref().and_then(cache::Slot::get) {
        Some(Kept::Resource(status, kind, body)) => (status, kind, body),
        _ => match http::forward(&source, &secrets, method, &target, &headers, body.into()).await {
            Ok((status, kind, body)) => {
                if let Some(slot) = cached.filter(|_| status.is_success()) {
                    slot.put(Kept::Resource(status, kind.clone(), body.clone()), body.len());
                }
                (status, kind, body)
            }
            Err(message) => {
                let body = serde_json::json!({ "message": message });
                return Ok((StatusCode::BAD_GATEWAY, axum::Json(body)).into_response());
            }
        },
    };
    let status = match status {
        // Would read as "your session ended".
        StatusCode::UNAUTHORIZED => StatusCode::BAD_REQUEST,
        // Redirects are not followed and their target is not passed on.
        status if status.is_redirection() => StatusCode::BAD_GATEWAY,
        status => status,
    };
    let mut response = (status, body).into_response();
    let out = response.headers_mut();
    match kind {
        Some(kind) => out.insert(header::CONTENT_TYPE, kind),
        None => out.remove(header::CONTENT_TYPE),
    };
    out.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static("sandbox"),
    );
    out.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}
