//! Alertmanager data sources that also take the alerts of this server, and the addresses the
//! alerting pages use to look into one.
//! Dependencies: data sources and their sealed credentials.
//! Side effects: posts alerts, rewrites Mimir configurations, switches `jsonData.handleGrafanaManagedAlerts`.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use reqwest::header::CONTENT_TYPE;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{DataSource, Key, find_uid, http};
use crate::{AppState, access, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/alertmanager/{uid}/api/v2/silences", get(pass).post(pass))
        .route("/api/alertmanager/{uid}/api/v2/silence/{id}", get(pass).delete(pass))
        .route("/api/alertmanager/{uid}/api/v2/alerts", get(pass))
        .route("/api/alertmanager/{uid}/api/v2/alerts/groups", get(pass))
        .route("/api/alertmanager/{uid}/api/v2/status", get(pass))
        .route(
            "/api/alertmanager/{uid}/config/api/v1/alerts",
            get(read_config).post(write_config).delete(remove_config),
        )
}

/// The Alertmanager data source `uid`, when the caller may use it.
async fn usable(pool: &PgPool, me: &Session, uid: &str) -> Result<DataSource, Error> {
    let source = find_uid(pool, me.org_id, uid).await?;
    if source.kind != "alertmanager" {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "The data source is not an Alertmanager",
        ));
    }
    let asked = [json!({ "datasource": uid })];
    access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &asked).await?;
    Ok(source)
}

/// The v2 API of the Alertmanager, where Mimir and Cortex keep it below `/alertmanager`.
async fn pass(
    me: Session,
    State(pool): State<PgPool>,
    Path(named): Path<std::collections::HashMap<String, String>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Error> {
    if method != Method::GET {
        me.require_editor()?;
    }
    let uid = named.get("uid").map(String::as_str).unwrap_or_default();
    let source = usable(&pool, &me, uid).await?;
    // The id is the only part a client chooses.
    if named
        .get("id")
        .is_some_and(|id| !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
    {
        return Err(Error::new(StatusCode::BAD_REQUEST, "This is not a silence id"));
    }
    let below = uri.path().split_once("/api/v2/").map_or("", |(_, rest)| rest);
    let prefix = match source.json_data["implementation"].as_str() {
        Some("mimir" | "cortex") => "alertmanager/",
        _ => "",
    };
    let query = uri.query().map(|query| format!("?{query}")).unwrap_or_default();
    let target = format!("{prefix}api/v2/{below}{query}");
    let secrets = Key::from_env().open(&source.owner(), &source.secrets)?;
    let answer = http::forward(&source, &secrets, method, &target, &headers, body.into()).await;
    let (status, _, body) = match answer {
        Ok(found) => found,
        Err(message) => return Ok((StatusCode::BAD_GATEWAY, Json(json!({ "message": message }))).into_response()),
    };
    let status = match status {
        // Would read as "your session ended".
        StatusCode::UNAUTHORIZED => StatusCode::BAD_REQUEST,
        status if status.is_redirection() => StatusCode::BAD_GATEWAY,
        status => status,
    };
    // Another server's answer on our origin: only ever read as JSON.
    let kept = [
        (header::CONTENT_TYPE, "application/json"),
        (header::CONTENT_SECURITY_POLICY, "sandbox"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((status, kept, body).into_response())
}

fn refused(problem: String) -> Response {
    (StatusCode::BAD_GATEWAY, Json(json!({ "message": problem }))).into_response()
}

/// Mimir holds the Alertmanager configuration as YAML text inside YAML. The pages read it as an
/// object. It carries the credentials as written, so only editors get it.
async fn read_config(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Response, Error> {
    me.require_editor()?;
    usable(&pool, &me, &uid).await?;
    let stored = match configuration(&pool, me.org_id, &uid, None).await {
        Ok(stored) => stored.unwrap_or_default(),
        Err(problem) => return Ok(refused(problem)),
    };
    let broken = || Error::new(StatusCode::BAD_GATEWAY, "The configuration cannot be read");
    let mut found: Value = serde_yaml_ng::from_str(&stored).map_err(|_| broken())?;
    if !found.is_object() {
        found = json!({});
    }
    let inner = found["alertmanager_config"].as_str().unwrap_or_default();
    let mut inner: Value = serde_yaml_ng::from_str(inner).map_err(|_| broken())?;
    if !inner.is_object() {
        inner = json!({});
    }
    found["alertmanager_config"] = inner;
    if !found["template_files"].is_object() {
        found["template_files"] = json!({});
    }
    Ok(Json(found).into_response())
}

async fn write_config(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(mut new): Json<Value>,
) -> Result<Response, Error> {
    me.require_editor()?;
    usable(&pool, &me, &uid).await?;
    let broken = || Error::new(StatusCode::BAD_REQUEST, "The configuration cannot be written");
    let map = new.as_object_mut().ok_or_else(broken)?;
    let inner = map.get("alertmanager_config").cloned().unwrap_or_default();
    let inner = serde_yaml_ng::to_string(&inner).map_err(|_| broken())?;
    map.insert("alertmanager_config".into(), Value::String(inner));
    let new = serde_yaml_ng::to_string(&new).map_err(|_| broken())?;
    Ok(match configuration(&pool, me.org_id, &uid, Some(new)).await {
        Ok(_) => (StatusCode::CREATED, Json(json!({ "message": "configuration created" }))).into_response(),
        Err(problem) => refused(problem),
    })
}

async fn remove_config(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Response, Error> {
    me.require_editor()?;
    let source = usable(&pool, &me, &uid).await?;
    if !matches!(source.json_data["implementation"].as_str(), Some("mimir" | "cortex")) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "Only a Mimir or Cortex Alertmanager lets its configuration be changed",
        ));
    }
    let secrets = Key::from_env().open(&source.owner(), &source.secrets)?;
    let done = match http::client(&source).await {
        Ok((client, base)) => {
            let request = client.delete(format!("{base}/api/v1/alerts"));
            http::fetch(&source, &secrets, request).await
        }
        Err(problem) => Err(problem),
    };
    Ok(match done {
        Ok(_) => Json(json!({ "message": "configuration deleted" })).into_response(),
        Err(problem) => refused(problem),
    })
}

#[derive(sqlx::FromRow)]
pub struct Alertmanager {
    pub uid: String,
    pub name: String,
    pub url: String,
    /// Whether the alerts of this server are handed to it.
    pub receives: bool,
}

/// Every Alertmanager data source of an org, by name.
pub async fn list(pool: &PgPool, org_id: i64) -> Result<Vec<Alertmanager>, sqlx::Error> {
    sqlx::query_as(
        "SELECT uid, name, url,
             COALESCE(json_data -> 'handleGrafanaManagedAlerts' = 'true'::jsonb, false) AS receives
         FROM data_source WHERE org_id = $1 AND kind = 'alertmanager' ORDER BY name",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
}

/// False when the org has no such Alertmanager.
pub async fn set_receives(pool: &PgPool, org_id: i64, uid: &str, receives: bool) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE data_source SET version = version + 1,
             json_data = jsonb_set(json_data, '{handleGrafanaManagedAlerts}', to_jsonb($3))
         WHERE org_id = $1 AND uid = $2 AND kind = 'alertmanager'",
    )
    .bind(org_id)
    .bind(uid)
    .bind(receives)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Reads the stored configuration of a Mimir or Cortex Alertmanager, or replaces it with `new`.
/// Reading gives nothing when the tenant has none yet.
pub async fn configuration(
    pool: &PgPool,
    org_id: i64,
    uid: &str,
    new: Option<String>,
) -> Result<Option<String>, String> {
    let source = find_uid(pool, org_id, uid)
        .await
        .map_err(|_| "The Alertmanager data source does not exist".to_owned())?;
    if source.kind != "alertmanager" || !matches!(source.json_data["implementation"].as_str(), Some("mimir" | "cortex"))
    {
        return Err("Only a Mimir or Cortex Alertmanager lets its configuration be changed".into());
    }
    let secrets = Key::from_env()
        .open(&source.owner(), &source.secrets)
        .map_err(|error| error.to_string())?;
    let (client, base) = http::client(&source).await?;
    let url = format!("{base}/api/v1/alerts");
    let request = match new {
        Some(new) => client.post(url).header(CONTENT_TYPE, "application/yaml").body(new),
        None => client.get(url),
    };
    match http::fetch(&source, &secrets, request).await {
        Ok(body) => Ok(Some(String::from_utf8_lossy(&body).into_owned())),
        Err(error) if error.starts_with("Data source answered 404") => Ok(None),
        Err(error) => Err(error),
    }
}

/// Posts alerts in the shape of the v2 API.
pub async fn post_alerts(pool: &PgPool, org_id: i64, uid: &str, alerts: &[Value]) -> Result<(), String> {
    let source = find_uid(pool, org_id, uid)
        .await
        .map_err(|_| "The Alertmanager data source does not exist".to_owned())?;
    let secrets = Key::from_env()
        .open(&source.owner(), &source.secrets)
        .map_err(|error| error.to_string())?;
    let (client, base) = http::client(&source).await?;
    let prefix = match source.json_data["implementation"].as_str() {
        Some("mimir" | "cortex") => "/alertmanager",
        _ => "",
    };
    let request = client
        .post(format!("{base}{prefix}/api/v2/alerts"))
        .header(CONTENT_TYPE, "application/json")
        .body(Value::from(alerts.to_vec()).to_string());
    http::fetch(&source, &secrets, request).await.map(drop)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::tests::call;

    const ADMIN: Option<&str> = Some("superadmin");
    const USER: Option<&str> = Some("user");

    #[sqlx::test]
    async fn the_pages_reach_an_external_alertmanager(pool: PgPool) {
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = got.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            log.lock().unwrap().push(format!("{method} {uri}"));
            async move {
                match uri.path() {
                    "/api/v1/alerts" => "template_files: {}\nalertmanager_config: |\n  route:\n    receiver: ops\n",
                    _ => "[]",
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let am = json!({ "name": "AM", "uid": "am", "type": "alertmanager", "access": "proxy", "url": url,
            "jsonData": { "implementation": "mimir" } });
        call(&pool, "POST", "/api/datasources", ADMIN, Some(am)).await;

        let base = "/api/alertmanager/am";
        let (status, found) = call(&pool, "GET", &format!("{base}/api/v2/silences?filter=a"), USER, None).await;
        assert_eq!((status, found), (200, json!([])));
        let (status, found) = call(&pool, "GET", &format!("{base}/config/api/v1/alerts"), ADMIN, None).await;
        assert_eq!(status, 200, "{found}");
        assert_eq!(found["alertmanager_config"]["route"]["receiver"], "ops");
        assert_eq!(
            *got.lock().unwrap(),
            ["GET /alertmanager/api/v2/silences?filter=a", "GET /api/v1/alerts"]
        );

        let config = format!("{base}/config/api/v1/alerts");
        for (method, path) in [
            ("POST", format!("{base}/api/v2/silences")),
            ("DELETE", format!("{base}/api/v2/silence/x")),
            ("GET", config.clone()),
            ("POST", config.clone()),
            ("DELETE", config),
        ] {
            let body = (method == "POST").then(|| json!({}));
            assert_eq!(call(&pool, method, &path, USER, body).await.0, 403, "{method} {path}");
        }
        let saved = json!({ "template_files": {}, "alertmanager_config": { "route": { "receiver": "dba" } } });
        let (status, reply) = call(
            &pool,
            "POST",
            &format!("{base}/config/api/v1/alerts"),
            ADMIN,
            Some(saved),
        )
        .await;
        assert!(status < 300, "{status} {reply}");
        assert_eq!(
            got.lock().unwrap().last().map(String::as_str),
            Some("POST /api/v1/alerts")
        );
        let missing = "/api/alertmanager/nothing/api/v2/status";
        assert_eq!(call(&pool, "GET", missing, ADMIN, None).await.0, 404);
    }
}
