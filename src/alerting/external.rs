//! External Alertmanagers: whether an org hands its alerts to them, and doing so.
//! Dependencies: data (Alertmanager sources), notification, session.
//! Side effects: stores ngalert_configuration, posts alerts.

use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{notification::Notification, remote, send};
use crate::{AppState, data::alertmanager, error::Error, session::Session};

/// Marks a notification group that goes to a data source rather than to a contact point.
pub const PREFIX: &str = "am:";
/// Firing alerts are repeated this often, or an Alertmanager takes them for resolved.
pub const RESEND_SECONDS: i64 = 60;

const PATH: &str = "/api/v1/ngalert/admin_config";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/ngalert", get(status))
        .route("/api/v1/ngalert/alertmanagers", get(discovered))
        .route(PATH, get(read).post(save).delete(remove))
}

/// What the org picked, nothing when it never did.
pub async fn choice(pool: &PgPool, org_id: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT send_alerts_to FROM ngalert_configuration WHERE org_id = $1")
        .bind(org_id)
        .fetch_optional(pool)
        .await
}

/// Whether the own policies still notify, and the Alertmanagers that get every alert. Without an
/// Alertmanager to take them, the policies keep notifying whatever was picked.
pub async fn targets(pool: &PgPool, org_id: i64) -> Result<(bool, Vec<alertmanager::Alertmanager>), sqlx::Error> {
    let choice = choice(pool, org_id).await?.unwrap_or_else(|| "internal".into());
    let mut external = Vec::new();
    if choice != "internal" {
        external = alertmanager::list(pool, org_id).await?;
        external.retain(|one| one.receives);
    }
    let mut internal = choice != "external" || external.is_empty();
    // It takes the place of the own policies, whatever the org picked.
    if let Some(remote) = remote::target(pool).await? {
        external.push(remote);
        internal = false;
    }
    Ok((internal, external))
}

pub async fn deliver(pool: &PgPool, org_id: i64, uid: &str, note: &Notification) -> Result<(), String> {
    if uid == remote::UID {
        return remote::post(pool, &send::postable(note)).await;
    }
    alertmanager::post_alerts(pool, org_id, uid, &send::postable(note)).await
}

async fn status(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let choice = choice(&pool, me.org_id).await?.unwrap_or_else(|| "internal".into());
    let (_, external) = targets(&pool, me.org_id).await?;
    Ok(Json(
        json!({ "alertmanagersChoice": choice, "numExternalAlertmanagers": external.len() }),
    ))
}

async fn discovered(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let (_, external) = targets(&pool, me.org_id).await?;
    let active: Vec<Value> = external.iter().map(|one| json!({ "url": one.url })).collect();
    Ok(Json(json!({
        "status": "success",
        "data": { "activeAlertManagers": active, "droppedAlertManagers": [] }
    })))
}

async fn read(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let choice = choice(&pool, me.org_id).await?;
    let choice = choice.ok_or(Error::new(StatusCode::NOT_FOUND, "No alerting configuration is set"))?;
    Ok(Json(json!({ "alertmanagersChoice": choice })))
}

#[derive(Deserialize)]
pub struct Configuration {
    #[serde(rename = "alertmanagersChoice")]
    pub choice: Option<String>,
}

pub async fn save(
    me: Session,
    State(pool): State<PgPool>,
    Json(configuration): Json<Configuration>,
) -> Result<(StatusCode, Json<Value>), Error> {
    me.require_org_admin()?;
    let choice = configuration.choice.unwrap_or_else(|| "all".into());
    if !["internal", "external", "all"].contains(&choice.as_str()) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "alertmanagersChoice is internal, external or all",
        ));
    }
    sqlx::query(
        "INSERT INTO ngalert_configuration (org_id, send_alerts_to) VALUES ($1, $2)
         ON CONFLICT (org_id) DO UPDATE SET send_alerts_to = excluded.send_alerts_to",
    )
    .bind(me.org_id)
    .bind(choice)
    .execute(&pool)
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "message": "admin configuration updated" })),
    ))
}

async fn remove(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    sqlx::query("DELETE FROM ngalert_configuration WHERE org_id = $1")
        .bind(me.org_id)
        .execute(&pool)
        .await?;
    Ok(Json(json!({ "message": "admin configuration deleted" })))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use chrono::{DateTime, TimeDelta, Utc};

    use super::*;
    use crate::{
        alerting::{evaluator, notifier},
        tests::call,
    };

    const ADMIN: Option<&str> = Some("superadmin");

    #[sqlx::test]
    async fn state_and_notification_history_reach_their_servers(pool: PgPool) {
        let got = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let log = got.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
            let body = String::from_utf8_lossy(&body).into_owned();
            log.lock().unwrap().push((uri.path().to_owned(), body));
            async {}
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let test = json!({ "name": "Test", "uid": "test", "type": "testdata" });
        call(&pool, "POST", "/api/datasources", ADMIN, Some(test)).await;
        let prom = json!({ "name": "Prom", "uid": "prom", "type": "prometheus", "access": "proxy", "url": url });
        call(&pool, "POST", "/api/datasources", ADMIN, Some(prom)).await;
        for (key, value) in [
            ("state_history.backend", "prometheus"),
            ("state_history.prometheus_target_datasource_uid", "prom"),
            ("notification_history.loki_remote_url", url.as_str()),
        ] {
            sqlx::query("INSERT INTO server_setting (key, value) VALUES ($1, $2)")
                .bind(format!("unified_alerting.{key}"))
                .bind(value)
                .execute(&pool)
                .await
                .unwrap();
        }
        let rule = json!({ "title": "Load", "folderUID": "infra", "ruleGroup": "g", "condition": "B",
            "for": "0", "noDataState": "OK", "execErrState": "Error", "data": [{ "refId": "A",
                "datasourceUid": "test", "relativeTimeRange": { "from": 60, "to": 0 },
                "model": { "scenarioId": "csv_metric_values", "stringInput": "5" } },
                { "refId": "B", "datasourceUid": "__expr__", "model": { "type": "reduce", "expression": "A", "reducer": "last" } }] });
        let rules = "/api/v1/provisioning/alert-rules";
        assert_eq!(call(&pool, "POST", rules, ADMIN, Some(rule)).await.0, 201);
        let contact = json!({ "name": "hook", "type": "webhook", "settings": { "url": format!("{url}/hook") } });
        let contacts = "/api/v1/provisioning/contact-points";
        assert_eq!(call(&pool, "POST", contacts, ADMIN, Some(contact)).await.0, 202);
        let tree = json!({ "receiver": "hook", "group_wait": "0s" });
        let policies = "/api/v1/provisioning/policies";
        assert_eq!(call(&pool, "PUT", policies, ADMIN, Some(tree)).await.0, 202);

        let start: DateTime<Utc> = "2026-12-24T07:00:00Z".parse().unwrap();
        evaluator::tick(&pool, start).await.unwrap();
        notifier::tick(&pool, start, &|_: i64, _: String, _: Notification| async { Ok(()) })
            .await
            .unwrap();
        let got = got.lock().unwrap();
        assert!(got.iter().any(|(path, _)| path == "/api/v1/write"), "{got:?}");
        let pushed = got.iter().find(|(path, _)| path == "/loki/api/v1/push").unwrap();
        assert!(
            pushed.1.contains("notify-history") && pushed.1.contains("hook"),
            "{pushed:?}"
        );
    }

    #[sqlx::test]
    async fn alerts_are_handed_to_the_chosen_alertmanager_and_resolved_there(pool: PgPool) {
        let got = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let log = got.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
            let body = serde_json::from_slice(&body).unwrap_or_default();
            log.lock().unwrap().push((uri.path().to_owned(), body));
            async {}
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        assert_eq!(call(&pool, "GET", PATH, ADMIN, None).await.0, 404);
        assert_eq!(call(&pool, "GET", PATH, Some("user"), None).await.0, 403);
        let folder = json!({ "uid": "infra", "title": "Infra" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let test = json!({ "name": "Test", "uid": "test", "type": "testdata" });
        call(&pool, "POST", "/api/datasources", ADMIN, Some(test)).await;
        let am = json!({ "name": "AM", "uid": "am", "type": "alertmanager", "access": "proxy", "url": url,
            "jsonData": { "implementation": "mimir", "handleGrafanaManagedAlerts": true } });
        call(&pool, "POST", "/api/datasources", ADMIN, Some(am)).await;
        let rule = |value: &str| {
            json!({ "uid": "load", "title": "Load", "folderUID": "infra", "ruleGroup": "g", "condition": "B",
                "for": "0", "noDataState": "OK", "execErrState": "Error", "data": [{ "refId": "A",
                    "datasourceUid": "test", "relativeTimeRange": { "from": 60, "to": 0 },
                    "model": { "scenarioId": "csv_metric_values", "stringInput": value } },
                    { "refId": "B", "datasourceUid": "__expr__", "model": { "type": "reduce", "expression": "A", "reducer": "last" } }] })
        };
        let rules = "/api/v1/provisioning/alert-rules";
        assert_eq!(call(&pool, "POST", rules, ADMIN, Some(rule("5"))).await.0, 201);
        let chosen = json!({ "alertmanagersChoice": "external" });
        assert_eq!(call(&pool, "POST", PATH, ADMIN, Some(chosen)).await.0, 201);
        let found = call(&pool, "GET", "/api/v1/ngalert", ADMIN, None).await.1;
        assert_eq!(found["numExternalAlertmanagers"], 1);

        let start: DateTime<Utc> = "2026-12-24T07:00:00Z".parse().unwrap();
        let after = |seconds| start + TimeDelta::seconds(seconds);
        let send = async |seconds| {
            let pool_of = pool.clone();
            notifier::tick(
                &pool,
                after(seconds),
                &move |org_id: i64, uid: String, note: Notification| {
                    let pool = pool_of.clone();
                    async move { deliver(&pool, org_id, uid.strip_prefix(PREFIX).unwrap(), &note).await }
                },
            )
            .await
            .unwrap();
            std::mem::take(&mut *got.lock().unwrap())
        };
        evaluator::tick(&pool, start).await.unwrap();
        let sent = send(0).await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].0, "/alertmanager/api/v2/alerts");
        assert_eq!(sent[0].1[0]["labels"]["alertname"], "Load");
        assert_eq!(sent[0].1[0]["endsAt"], Value::Null);
        assert_eq!(send(10).await, [], "not repeated before the resend delay");
        assert_eq!(send(60).await.len(), 1);

        let calm = call(&pool, "PUT", &format!("{rules}/load"), ADMIN, Some(rule("0"))).await;
        assert_eq!(calm.0, 200);
        evaluator::tick(&pool, after(120)).await.unwrap();
        let sent = send(120).await;
        assert!(sent[0].1[0]["endsAt"].is_string(), "{sent:?}");
        let again = send(180).await;
        assert!(
            again[0].1[0]["endsAt"].is_string(),
            "the end is repeated for a while: {again:?}"
        );
    }

    #[sqlx::test]
    async fn a_remote_alertmanager_replaces_the_own_policies(pool: PgPool) {
        sqlx::query("INSERT INTO server_setting (key, value) VALUES ('remote.alertmanager.url', 'http://am:9')")
            .execute(&pool)
            .await
            .unwrap();
        let (internal, external) = targets(&pool, 1).await.unwrap();
        let uids: Vec<&str> = external.iter().map(|one| one.uid.as_str()).collect();
        assert_eq!((internal, uids), (false, vec![remote::UID]));
    }
}
