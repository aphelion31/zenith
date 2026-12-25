//! Where an alerting resource came from. Resources made over the provisioning API say
//! `provenance: "api"` unless `X-Disable-Provenance` is sent, those of files say `file`, and those
//! of an import that was not promoted `converted_prometheus`. The pages do not change any of them.
//! The middleware sits in front of the routes only, so pages that call the handlers mark nothing.

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{FromRequestParts as _, Path, RawPathParams, Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse as _, Response},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use super::mute_timings;
use crate::{AppState, error::Error, session::Session};

const PREFIX: &str = "/api/v1/provisioning/";
const CHANGED: Error = Error::new(StatusCode::CONFLICT, "The mute timing was changed by someone else");

const LOCKED: Error = Error::new(
    StatusCode::FORBIDDEN,
    "This was made by provisioning, change it where it came from",
);

/// Marks resources as made by something else than the pages.
pub async fn mark(
    pool: &PgPool,
    org_id: i64,
    kind: &str,
    keys: &[String],
    provenance: &str,
    source: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO alert_provenance (org_id, kind, key, provenance, source)
         SELECT $1, $2, unnest($3::text[]), $4, $5
         ON CONFLICT (org_id, kind, key) DO UPDATE SET provenance = excluded.provenance, source = excluded.source",
    )
    .bind(org_id)
    .bind(kind)
    .bind(keys)
    .bind(provenance)
    .bind(source)
    .execute(pool)
    .await?;
    Ok(())
}

/// Refuses to change a marked resource from a page.
pub async fn unlocked(pool: &PgPool, org_id: i64, kind: &str, key: &str) -> Result<(), Error> {
    let marked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_provenance WHERE org_id = $1 AND kind = $2 AND key = $3)",
    )
    .bind(org_id)
    .bind(kind)
    .bind(key)
    .fetch_one(pool)
    .await?;
    if marked { Err(LOCKED) } else { Ok(()) }
}

/// Refuses a new default tree that changes or drops a route an import brought. Such a route is
/// named by the `label=value` pair that picks it.
pub async fn imported_unchanged(pool: &PgPool, org_id: i64, old: &Value, new: &Value) -> Result<(), Error> {
    let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM alert_provenance WHERE org_id = $1 AND kind = 'route'")
        .bind(org_id)
        .fetch_all(pool)
        .await?;
    for (label, value) in keys.iter().filter_map(|key| key.split_once('=')) {
        let picks = json!([label, "=", value]);
        let find = |tree: &Value| {
            let routes = tree["routes"].as_array().into_iter().flatten();
            routes
                .into_iter()
                .find(|route| route["object_matchers"].as_array().is_some_and(|m| m.contains(&picks)))
                .cloned()
        };
        if find(old) != find(new) {
            return Err(LOCKED);
        }
    }
    Ok(())
}

/// Like `unlocked`, for a change of a whole rule group.
pub async fn unlocked_group(pool: &PgPool, org_id: i64, folder_uid: &str, group: &str) -> Result<(), Error> {
    let marked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_rule r JOIN alert_provenance p
             ON p.org_id = r.org_id AND p.kind = 'rule' AND p.key = r.uid
         WHERE r.org_id = $1 AND r.folder_uid = $2 AND r.rule_group = $3)",
    )
    .bind(org_id)
    .bind(folder_uid)
    .bind(group)
    .fetch_one(pool)
    .await?;
    if marked { Err(LOCKED) } else { Ok(()) }
}

/// The kind of the resources a path is about and the field that names one.
fn kind(path: &str) -> Option<(&'static str, &'static str)> {
    let rest = path.strip_prefix(PREFIX)?;
    if rest.ends_with("/export") {
        return None;
    }
    match rest.split('/').next()? {
        "alert-rules" | "folder" => Some(("rule", "uid")),
        "contact-points" => Some(("contact", "uid")),
        "mute-timings" => Some(("mute", "name")),
        "templates" => Some(("template", "name")),
        "policies" => Some(("policy", "")),
        _ => None,
    }
}

/// The resources in a reply: one, a list of them, or the rules of a group.
fn items(body: &mut Value) -> Vec<&mut Value> {
    if body.get("rules").is_some() {
        body["rules"].as_array_mut().into_iter().flatten().collect()
    } else if body.is_array() {
        body.as_array_mut().into_iter().flatten().collect()
    } else {
        vec![body]
    }
}

fn version(timing: &Value) -> String {
    hex::encode(&Sha256::digest(timing["time_intervals"].to_string())[..8])
}

/// Refuses a change that names another version than the stored one. No version skips the check.
async fn unchanged(me: Session, pool: &PgPool, name: &str, sent: &str) -> Result<(), Error> {
    if sent.is_empty() {
        return Ok(());
    }
    let Json(found) = mute_timings::read(me, State(pool.clone()), Path(name.to_owned())).await?;
    if version(&serde_json::to_value(found).unwrap_or_default()) == sent {
        Ok(())
    } else {
        Err(CHANGED)
    }
}

pub async fn track(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let Some((kind, field)) = kind(request.uri().path()) else {
        return next.run(request).await;
    };
    let (mut parts, mut body) = request.into_parts();
    // A caller who may not come in is answered by the handler.
    let Ok(me) = Session::from_request_parts(&mut parts, &state).await else {
        return next.run(Request::from_parts(parts, body)).await;
    };
    let named = RawPathParams::from_request_parts(&mut parts, &state)
        .await
        .ok()
        .and_then(|params| {
            let found = params.iter().find(|(key, _)| *key == "name" || *key == "uid");
            found.map(|(_, value)| value.to_owned())
        });
    let method = parts.method.clone();
    let marked = !parts.headers.contains_key("x-disable-provenance");
    if kind == "mute"
        && let Some(name) = &named
    {
        let sent = if method == Method::DELETE {
            let query = parts.uri.query().unwrap_or_default();
            let found = query.split('&').find_map(|pair| pair.strip_prefix("version="));
            found.unwrap_or_default().to_owned()
        } else if method == Method::PUT {
            let Ok(bytes) = to_bytes(body, 1 << 20).await else {
                return StatusCode::PAYLOAD_TOO_LARGE.into_response();
            };
            let sent = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
            body = Body::from(bytes);
            sent["version"].as_str().unwrap_or_default().to_owned()
        } else {
            String::new()
        };
        if let Err(error) = unchanged(me.clone(), &state.pool, name, &sent).await {
            return error.into_response();
        }
    }

    let response = next.run(Request::from_parts(parts, body)).await;
    if !response.status().is_success() {
        return response;
    }
    let (mut head, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut reply) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(head, Body::from(bytes));
    };
    let done = describe(
        &state.pool,
        me.org_id,
        (kind, field),
        &method,
        marked,
        named,
        &mut reply,
    )
    .await;
    if let Err(error) = done {
        return Error::from(error).into_response();
    }
    head.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(head, Body::from(reply.to_string()))
}

/// Keeps the marks of what was written and adds them to the reply.
async fn describe(
    pool: &PgPool,
    org_id: i64,
    (kind, field): (&str, &str),
    method: &Method,
    marked: bool,
    named: Option<String>,
    reply: &mut Value,
) -> Result<(), sqlx::Error> {
    let key = |item: &Value| item[field].as_str().unwrap_or_default().to_owned();
    if *method == Method::DELETE {
        // Removed resources lose their mark by a trigger, the policy tree is only reset.
        if kind == "policy" {
            sqlx::query("DELETE FROM alert_provenance WHERE org_id = $1 AND kind = 'policy'")
                .bind(org_id)
                .execute(pool)
                .await?;
        }
        return Ok(());
    }
    if *method != Method::GET {
        // A reply that is only a message is about the resource in the path.
        let mut keys: Vec<String> = items(reply).iter().map(|item| key(item)).collect();
        if kind == "policy" {
            keys = vec![String::new()];
        } else if keys.iter().all(String::is_empty) {
            keys = named.into_iter().collect();
        }
        if marked {
            mark(pool, org_id, kind, &keys, "api", "").await?;
        } else {
            sqlx::query("DELETE FROM alert_provenance WHERE org_id = $1 AND kind = $2 AND key = ANY($3)")
                .bind(org_id)
                .bind(kind)
                .bind(keys)
                .execute(pool)
                .await?;
        }
    }
    let marks: Vec<(String, String)> =
        sqlx::query_as("SELECT key, provenance FROM alert_provenance WHERE org_id = $1 AND kind = $2")
            .bind(org_id)
            .bind(kind)
            .fetch_all(pool)
            .await?;
    // The rule itself is stored without these.
    let rules: Vec<(String, i64, DateTime<Utc>)> = if kind == "rule" {
        let keys: Vec<String> = items(reply).iter().map(|item| key(item)).collect();
        sqlx::query_as("SELECT uid, id, updated_at FROM alert_rule WHERE org_id = $1 AND uid = ANY($2)")
            .bind(org_id)
            .bind(keys)
            .fetch_all(pool)
            .await?
    } else {
        Vec::new()
    };
    for item in items(reply) {
        let name = key(item);
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        // A plain message is not a resource.
        if !object.contains_key(if kind == "policy" { "receiver" } else { field }) {
            continue;
        }
        let found = marks.iter().find(|(key, _)| *key == name);
        let provenance = found.map_or("", |(_, provenance)| provenance.as_str());
        object.insert("provenance".into(), json!(provenance));
        if let Some((_, id, updated)) = rules.iter().find(|(uid, ..)| *uid == name) {
            object.insert("id".into(), json!(id));
            object.insert("updated".into(), json!(updated));
        }
        if kind == "mute" {
            let version = version(item);
            item["version"] = version.into();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt as _;

    use super::*;
    use crate::{access::testing::root, sso};

    async fn send(pool: &PgPool, method: &str, path: &str, header: &str, body: Value) -> u16 {
        request(pool, method, path, &[header], body).await
    }

    async fn send_both(pool: &PgPool, path: &str, headers: &[&str], body: Value) -> u16 {
        request(pool, "POST", path, headers, body).await
    }

    async fn request(pool: &PgPool, method: &str, path: &str, headers: &[&str], body: Value) -> u16 {
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut claims = sso::tests::claims("superadmin", now + 60);
        claims["email"] = json!("superadmin@example.com");
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims))
            .header("content-type", "application/json");
        for header in headers.iter().filter(|header| !header.is_empty()) {
            request = request.header(*header, "true");
        }
        let state = AppState {
            pool: pool.clone(),
            secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
        };
        let request = request.body(Body::from(body.to_string())).unwrap();
        crate::app(state).oneshot(request).await.unwrap().status().as_u16()
    }

    #[sqlx::test]
    async fn provisioned_mute_timings_carry_provenance_and_a_version(pool: PgPool) {
        let all = "/api/v1/provisioning/mute-timings";
        let one = "/api/v1/provisioning/mute-timings/nights";
        let timing = json!({ "name": "nights", "time_intervals": [{ "weekdays": ["monday"] }] });
        root(&pool, "GET", "/api/user", Value::Null).await;
        assert!(send(&pool, "POST", all, "", timing.clone()).await < 300);
        let found = root(&pool, "GET", one, Value::Null).await;
        assert_eq!(found["provenance"], "api");
        assert_eq!(root(&pool, "GET", all, Value::Null).await[0], found);

        assert!(send(&pool, "PUT", one, "x-disable-provenance", timing.clone()).await < 300);
        assert_eq!(root(&pool, "GET", one, Value::Null).await["provenance"], "");

        let mut stale = timing.clone();
        stale["version"] = json!("old");
        assert_eq!(send(&pool, "PUT", one, "", stale).await, 409);
        let version = found["version"].as_str().unwrap();
        let wrong = format!("{one}?version=old");
        assert_eq!(send(&pool, "DELETE", &wrong, "", Value::Null).await, 409);
        let right = format!("{one}?version={version}");
        assert!(send(&pool, "DELETE", &right, "", Value::Null).await < 300);
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM alert_provenance")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[sqlx::test]
    async fn a_dry_run_of_an_alertmanager_import_changes_nothing(pool: PgPool) {
        root(&pool, "GET", "/api/user", Value::Null).await;
        let config = "route:\n  receiver: ops\nreceivers:\n  - name: ops\n    webhook_configs:\n      - url: http://example.com/hook\n";
        let body = json!({ "alertmanager_config": config });
        let path = "/api/convert/api/v1/alerts";
        let count = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM contact_point").fetch_one(&pool);
        // The same header helper sends `true`, which also names the identifier.
        let (dry, id) = ("x-grafana-alerting-dry-run", "x-grafana-alerting-config-identifier");
        assert_eq!(send_both(&pool, path, &[dry, id], body.clone()).await, 202);
        assert_eq!(count().await.unwrap(), 0);
        assert_eq!(send_both(&pool, path, &[id], body).await, 202);
        assert_eq!(count().await.unwrap(), 1);
    }
}
