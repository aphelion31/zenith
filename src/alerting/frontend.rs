//! What the alerting pages of the upstream frontend read beside the public API: the catalogue of
//! contact point types, the Alertmanager configuration and how the last deliveries went.
//! Dependencies: contact_points, policies, templates, mute_timings. Main functions: router.

use std::collections::{BTreeMap, HashMap};

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::get};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{contact_points, mute_timings, policies, templates};
use crate::{AppState, error::Error, session::Session};

/// The fields of each contact point type this server can send. A `secure` one is a credential.
const NOTIFIERS: &str = include_str!("alert_notifiers.json");

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/alert-notifiers", get(notifiers))
        .route("/api/alertmanager/grafana/config/api/v1/alerts", get(configuration))
        .route("/api/alertmanager/grafana/config/api/v1/receivers", get(deliveries))
}

async fn notifiers(_me: Session) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "application/json")], NOTIFIERS)
}

async fn configuration(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let receivers: Vec<Value> = contact_points::receivers(&pool, me.org_id)
        .await?
        .into_iter()
        .map(|(name, mut integrations)| {
            for one in &mut integrations {
                one["name"] = json!(name);
            }
            json!({ "name": name, "grafana_managed_receiver_configs": integrations })
        })
        .collect();
    let files: Map<String, Value> = templates::library(&pool, me.org_id)
        .await?
        .into_iter()
        .map(|(name, body)| (name, Value::String(body)))
        .collect();
    let route = policies::load(&pool, me.org_id).await?;
    let Json(timings) = mute_timings::list(me, State(pool)).await?;
    let names: Vec<&String> = files.keys().collect();
    Ok(Json(json!({
        "template_files": files,
        "alertmanager_config": {
            "route": route, "receivers": receivers, "templates": names,
            "mute_time_intervals": timings, "time_intervals": [],
        },
    })))
}

async fn deliveries(me: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Value>>, Error> {
    let latest: Vec<(String, DateTime<Utc>, String)> = sqlx::query_as(
        "SELECT DISTINCT ON (integration) integration, at, error FROM notification_history
         WHERE org_id = $1 ORDER BY integration, at DESC",
    )
    .bind(me.org_id)
    .fetch_all(&pool)
    .await?;
    let latest: HashMap<String, (DateTime<Utc>, String)> =
        latest.into_iter().map(|(uid, at, error)| (uid, (at, error))).collect();
    let receivers: BTreeMap<String, Vec<Value>> = contact_points::receivers(&pool, me.org_id).await?;
    let found = receivers.into_iter().map(|(name, integrations)| {
        let integrations: Vec<Value> = integrations
            .iter()
            .map(|one| {
                let sent = one["uid"].as_str().and_then(|uid| latest.get(uid));
                // The year 1 is how the frontend reads "never".
                let at = sent.map_or_else(
                    || "0001-01-01T00:00:00Z".to_owned(),
                    |(at, _)| at.to_rfc3339_opts(SecondsFormat::Millis, true),
                );
                json!({
                    "name": one["type"], "sendResolved": one["disableResolveMessage"] != json!(true),
                    "lastNotifyAttempt": at, "lastNotifyAttemptDuration": "0s",
                    "lastNotifyAttemptError": sent.map_or("", |(_, error)| error.as_str()),
                })
            })
            .collect();
        json!({ "name": name, "active": true, "integrations": integrations })
    });
    Ok(Json(found.collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{alerting::send, tests::call};

    const ADMIN: Option<&str> = Some("superadmin");
    const CONFIG: &str = "/api/alertmanager/grafana/config/api/v1/alerts";

    /// The names of the `secure` fields, dotted as they are inside objects.
    fn secure(fields: &Value, path: &str, found: &mut Vec<String>) {
        for field in fields.as_array().into_iter().flatten() {
            let name = format!("{path}{}", field["propertyName"].as_str().unwrap());
            secure(&field["subformOptions"], &format!("{name}."), found);
            if field["secure"] == json!(true) {
                found.push(name);
            }
        }
    }

    #[test]
    fn every_secure_field_of_the_catalogue_is_sealed() {
        let catalogue: Vec<Value> = serde_json::from_str(NOTIFIERS).unwrap();
        for one in &catalogue {
            let kind = one["type"].as_str().unwrap();
            let mut found = Vec::new();
            secure(&one["options"], "", &mut found);
            for name in found {
                let kept = name.strip_prefix("http_config.").unwrap_or(&name);
                assert!(send::secret_settings(kind).contains(&kept), "{kind} {name}");
            }
        }
    }

    #[sqlx::test]
    async fn the_pages_read_contact_points_without_their_secrets(pool: PgPool) {
        let point = json!({ "uid": "a", "name": "ops", "type": "webhook",
            "settings": { "url": "http://127.0.0.1:9/x", "username": "u", "password": "hunter2" } });
        let (status, body) = call(&pool, "POST", "/api/v1/provisioning/contact-points", ADMIN, Some(point)).await;
        assert_eq!(status, 202, "{body}");
        let (status, found) = call(&pool, "GET", CONFIG, Some("user"), None).await;
        assert_eq!(status, 200, "{found}");
        assert!(!found.to_string().contains("hunter2"), "{found}");
        let receiver = &found["alertmanager_config"]["receivers"][0];
        let one = &receiver["grafana_managed_receiver_configs"][0];
        assert_eq!(
            (&receiver["name"], &one["secureFields"]["password"]),
            (&json!("ops"), &json!(true))
        );
        assert_eq!(one["settings"].get("password"), None);
        assert_eq!(found["alertmanager_config"]["route"]["receiver"], "default");

        let status_path = "/api/alertmanager/grafana/config/api/v1/receivers";
        let (status, found) = call(&pool, "GET", status_path, Some("user"), None).await;
        assert_eq!(status, 200, "{found}");
        assert_eq!(found[0]["integrations"][0]["name"], "webhook");
        assert_eq!(found[0]["integrations"][0]["lastNotifyAttempt"], "0001-01-01T00:00:00Z");
        let (status, found) = call(&pool, "GET", "/api/alert-notifiers?version=2", ADMIN, None).await;
        assert_eq!(status, 200);
        assert!(found.as_array().unwrap().iter().any(|one| one["type"] == "webhook"));
        assert_eq!(call(&pool, "GET", CONFIG, None, None).await.0, 401);
    }
}
