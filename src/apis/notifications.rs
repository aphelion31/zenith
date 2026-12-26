//! `notifications.alerting.grafana.app`: contact points, policy trees, templates, time intervals
//! and inhibition rules as resources. Reading only so far, over the tables of `src/alerting`.
//! Dependencies: alerting, session. Main functions: router.

use std::collections::{BTreeMap, HashMap};

use axum::{
    Json, Router,
    extract::{Path, RawQuery, State},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use super::{NOT_FOUND, namespace, parameters, within};
use crate::{
    AppState,
    alerting::{contact_points, mute_timings, policies, templates},
    error::Error,
    session::Session,
};

const API: &str = "notifications.alerting.grafana.app/v1beta1";
const PATH: &str = "/apis/notifications.alerting.grafana.app/v1beta1/namespaces/{namespace}";
/// The name the frontend gives the default tree. `default` is its older name.
const DEFAULT_TREE: &str = "user-defined";

pub fn router() -> Router<AppState> {
    Router::new()
        .route(&format!("{PATH}/{{resource}}"), get(list))
        .route(&format!("{PATH}/{{resource}}/{{name}}"), get(one))
}

/// The marks of provisioning by the key of the resource.
async fn provenance(pool: &PgPool, org_id: i64, kind: &str) -> Result<HashMap<String, String>, Error> {
    let found: Vec<(String, String)> =
        sqlx::query_as("SELECT key, provenance FROM alert_provenance WHERE org_id = $1 AND kind = $2")
            .bind(org_id)
            .bind(kind)
            .fetch_all(pool)
            .await?;
    Ok(found.into_iter().collect())
}

fn resource(me: &Session, kind: &str, name: &str, from: Option<&String>, spec: Value) -> Value {
    let version = hex::encode(&Sha256::digest(spec.to_string())[..8]);
    let mut annotations = Map::new();
    annotations.insert(
        "grafana.com/provenance".into(),
        json!(from.map_or("none", String::as_str)),
    );
    if me.require_editor().is_ok() {
        annotations.insert("grafana.com/access/canWrite".into(), json!("true"));
        annotations.insert("grafana.com/access/canDelete".into(), json!("true"));
    }
    json!({
        "apiVersion": API, "kind": kind,
        "metadata": { "name": name, "uid": name, "namespace": namespace(me.org_id),
                      "resourceVersion": version, "annotations": annotations },
        "spec": spec,
    })
}

/// How many policies and rules name each contact point.
async fn uses(pool: &PgPool, org_id: i64) -> Result<(HashMap<String, i64>, HashMap<String, i64>), Error> {
    let routes: Vec<(String, i64)> = sqlx::query_as(
        "SELECT r #>> '{}', count(*) FROM (
             SELECT tree FROM notification_policy WHERE org_id = $1
             UNION ALL SELECT tree FROM policy_tree WHERE org_id = $1) t,
             jsonb_path_query(t.tree, 'strict $.**.receiver') r
         GROUP BY 1",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    let rules: Vec<(String, i64)> = sqlx::query_as(
        "SELECT spec -> 'notification_settings' ->> 'receiver', count(*) FROM alert_rule
         WHERE org_id = $1 AND spec -> 'notification_settings' ->> 'receiver' IS NOT NULL GROUP BY 1",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    Ok((routes.into_iter().collect(), rules.into_iter().collect()))
}

async fn receivers(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    let marks = provenance(pool, me.org_id, "contact").await?;
    let (routes, rules) = uses(pool, me.org_id).await?;
    let found = contact_points::receivers(pool, me.org_id).await?;
    Ok(found
        .into_iter()
        .map(|(title, integrations)| {
            let from = integrations.iter().find_map(|one| marks.get(one["uid"].as_str()?));
            let spec = json!({ "title": title, "integrations": integrations });
            let mut made = resource(me, "Receiver", &URL_SAFE_NO_PAD.encode(&title), from, spec);
            let notes = &mut made["metadata"]["annotations"];
            notes["grafana.com/inUse/routes"] = json!(routes.get(&title).unwrap_or(&0).to_string());
            notes["grafana.com/inUse/rules"] = json!(rules.get(&title).unwrap_or(&0).to_string());
            notes["grafana.com/canUse"] = json!("true");
            made
        })
        .collect())
}

fn matchers(of: &[(String, String, String)]) -> Vec<Value> {
    of.iter()
        .map(|(label, operator, value)| json!({ "label": label, "type": operator, "value": value }))
        .collect()
}

/// What a route and the defaults of a tree have in common.
fn grouping(policy: &policies::Policy) -> Map<String, Value> {
    let mut made = Map::new();
    if !policy.receiver.is_empty() {
        made.insert("receiver".into(), json!(policy.receiver));
    }
    if !policy.group_by.is_empty() {
        made.insert("group_by".into(), json!(policy.group_by));
    }
    for (key, value) in [
        ("group_wait", &policy.group_wait),
        ("group_interval", &policy.group_interval),
        ("repeat_interval", &policy.repeat_interval),
    ] {
        if !value.is_empty() {
            made.insert(key.into(), json!(value));
        }
    }
    made
}

fn route(policy: &policies::Policy) -> Value {
    let mut made = grouping(policy);
    made.insert("matchers".into(), json!(matchers(&policy.object_matchers)));
    made.insert("continue".into(), json!(policy.proceed));
    made.insert("mute_time_intervals".into(), json!(policy.mute_time_intervals));
    made.insert("active_time_intervals".into(), json!(policy.active_time_intervals));
    made.insert("routes".into(), policy.routes.iter().map(route).collect());
    Value::Object(made)
}

async fn trees(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    let marks = provenance(pool, me.org_id, "policy").await?;
    let tree = |name: &str, policy: &policies::Policy, from| {
        let routes: Vec<Value> = policy.routes.iter().map(route).collect();
        let spec = json!({ "defaults": grouping(policy), "routes": routes });
        resource(me, "RoutingTree", name, from, spec)
    };
    let default = policies::load(pool, me.org_id).await?;
    let mut found = vec![tree(DEFAULT_TREE, &default, marks.values().next())];
    for (name, policy) in policies::named(pool, me.org_id).await? {
        found.push(tree(&name, &policy, None));
    }
    Ok(found)
}

async fn template_groups(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    let marks = provenance(pool, me.org_id, "template").await?;
    let found = templates::library(pool, me.org_id).await?;
    Ok(found
        .into_iter()
        .map(|(title, content)| {
            let spec = json!({ "title": title, "content": content, "kind": "grafana" });
            resource(
                me,
                "TemplateGroup",
                &URL_SAFE_NO_PAD.encode(&title),
                marks.get(&title),
                spec,
            )
        })
        .collect())
}

async fn time_intervals(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    let marks = provenance(pool, me.org_id, "mute").await?;
    let Json(found) = mute_timings::list(me.clone(), State(pool.clone())).await?;
    let found = serde_json::to_value(found).unwrap_or_default();
    Ok(found
        .as_array()
        .into_iter()
        .flatten()
        .map(|timing| {
            let title = timing["name"].as_str().unwrap_or_default();
            let mut made = resource(
                me,
                "TimeInterval",
                &URL_SAFE_NO_PAD.encode(title),
                marks.get(title),
                timing.clone(),
            );
            made["metadata"]["annotations"]["grafana.com/canUse"] = json!("true");
            made
        })
        .collect())
}

/// Inhibition rules come from provisioning files only, so nobody may change them here.
async fn inhibition_rules(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    let found: Vec<(String, Value)> =
        sqlx::query_as("SELECT name, spec FROM inhibition_rule WHERE org_id = $1 ORDER BY name")
            .bind(me.org_id)
            .fetch_all(pool)
            .await?;
    let from = "file".to_owned();
    Ok(found
        .into_iter()
        .map(|(name, spec)| resource(me, "InhibitionRule", &name, Some(&from), spec))
        .collect())
}

/// The resources of one plural, and the kind of their list.
async fn all(pool: &PgPool, me: &Session, plural: &str) -> Result<(&'static str, Vec<Value>), Error> {
    Ok(match plural {
        "receivers" => ("ReceiverList", receivers(pool, me).await?),
        "routingtrees" => ("RoutingTreeList", trees(pool, me).await?),
        "templategroups" => ("TemplateGroupList", template_groups(pool, me).await?),
        "timeintervals" => ("TimeIntervalList", time_intervals(pool, me).await?),
        "inhibitionrules" => ("InhibitionRuleList", inhibition_rules(pool, me).await?),
        _ => return Err(NOT_FOUND),
    })
}

/// Whether a resource passes a selector such as `spec.title=ops,metadata.name=b3Bz`.
fn selected(resource: &Value, selector: &str) -> bool {
    selector.split(',').filter(|part| !part.is_empty()).all(|part| {
        let Some((field, value)) = part.split_once('=') else {
            return false;
        };
        let pointer = format!("/{}", field.replace('.', "/"));
        resource.pointer(&pointer).and_then(Value::as_str) == Some(value)
    })
}

async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, plural)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let (kind, mut items) = all(&pool, &me, &plural).await?;
    let wanted: BTreeMap<String, String> = parameters(query).into_iter().collect();
    if let Some(selector) = wanted.get("fieldSelector") {
        items.retain(|one| selected(one, selector));
    }
    Ok(Json(
        json!({ "apiVersion": API, "kind": kind, "metadata": {}, "items": items }),
    ))
}

async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, plural, name)): Path<(String, String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let name = match name.as_str() {
        "default" if plural == "routingtrees" => DEFAULT_TREE,
        name => name,
    };
    let (_, items) = all(&pool, &me, &plural).await?;
    let found = items.into_iter().find(|one| one["metadata"]["name"] == name);
    found.map(Json).ok_or(NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    const ADMIN: Option<&str> = Some("superadmin");
    const BASE: &str = "/apis/notifications.alerting.grafana.app/v1beta1/namespaces/default";

    async fn get(pool: &PgPool, path: &str) -> Value {
        let (status, body) = call(pool, "GET", &format!("{BASE}/{path}"), Some("user"), None).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    #[sqlx::test]
    async fn contact_points_and_policies_are_resources(pool: PgPool) {
        for (method, path, body) in [
            (
                "POST",
                "/api/v1/provisioning/contact-points",
                json!({ "uid": "a", "name": "ops", "type": "webhook",
                    "settings": { "url": "http://127.0.0.1:9/x", "password": "hunter2", "username": "u" } }),
            ),
            (
                "PUT",
                "/api/v1/provisioning/policies",
                json!({ "receiver": "ops", "routes": [{ "object_matchers": [["team", "=", "db"]] }] }),
            ),
            (
                "POST",
                "/api/v1/provisioning/mute-timings",
                json!({ "name": "night", "time_intervals": [{ "weekdays": ["sunday"] }] }),
            ),
            (
                "PUT",
                "/api/v1/provisioning/templates/mine",
                json!({ "template": "{{ define \"mine\" }}x{{ end }}" }),
            ),
        ] {
            let (status, reply) = call(&pool, method, path, ADMIN, Some(body)).await;
            assert!(status < 300, "{path}: {status} {reply}");
        }

        let found = get(&pool, "receivers").await;
        assert!(!found.to_string().contains("hunter2"), "{found}");
        let ops = &found["items"][0];
        assert_eq!(
            (&ops["spec"]["title"], &ops["metadata"]["name"]),
            (&json!("ops"), &json!("b3Bz"))
        );
        assert_eq!(
            ops["spec"]["integrations"][0]["secureFields"],
            json!({ "password": true })
        );
        assert_eq!(ops["metadata"]["annotations"]["grafana.com/inUse/routes"], "1");
        assert_eq!(ops["metadata"]["annotations"].get("grafana.com/access/canWrite"), None);
        assert_eq!(get(&pool, "receivers/b3Bz").await["spec"]["title"], "ops");
        let none = get(&pool, "receivers?fieldSelector=spec.title%3Dother").await;
        assert_eq!(none["items"], json!([]));

        for name in ["user-defined", "default"] {
            let tree = get(&pool, &format!("routingtrees/{name}")).await;
            assert_eq!(tree["spec"]["defaults"]["receiver"], "ops");
            assert_eq!(
                tree["spec"]["routes"][0]["matchers"],
                json!([{ "label": "team", "type": "=", "value": "db" }])
            );
        }
        assert_eq!(get(&pool, "timeintervals").await["items"][0]["spec"]["name"], "night");
        assert_eq!(get(&pool, "templategroups").await["items"][0]["spec"]["title"], "mine");
        assert_eq!(get(&pool, "inhibitionrules").await["items"], json!([]));

        let missing = format!("{BASE}/receivers/nobody");
        assert_eq!(call(&pool, "GET", &missing, ADMIN, None).await.0, 404);
        let elsewhere = BASE.replace("default", "org-9") + "/receivers";
        assert_eq!(call(&pool, "GET", &elsewhere, ADMIN, None).await.0, 403);
        assert_eq!(
            call(&pool, "GET", &format!("{BASE}/receivers"), None, None).await.0,
            401
        );
    }
}
