//! `notifications.alerting.grafana.app`: contact points, policy trees, templates, time intervals
//! and inhibition rules as resources, over the tables and checks of `src/alerting`. Inhibition
//! rules are only read, the frontend has no editor for them.
//! Dependencies: alerting, session. Main functions: router.

use std::collections::{BTreeMap, HashMap};

use axum::{
    Json, Router,
    extract::{Path, Query, RawQuery, State},
    http::StatusCode,
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use super::{NOT_FOUND, namespace, parameters, within};
use crate::{
    AppState,
    alerting::{contact_points, frontend, mute_timings, policies, provenance as origin, templates},
    error::Error,
    session::Session,
};

const API: &str = "notifications.alerting.grafana.app/v1beta1";
const PATH: &str = "/apis/notifications.alerting.grafana.app/v1beta1/namespaces/{namespace}";
/// The name the frontend gives the default tree. `default` is its older name.
const DEFAULT_TREE: &str = "user-defined";

pub fn router() -> Router<AppState> {
    Router::new()
        .route(&format!("{PATH}/{{resource}}"), get(list).post(create))
        .route(
            &format!("{PATH}/{{resource}}/{{name}}"),
            get(one).put(replace).delete(delete),
        )
        .route(&format!("{PATH}/{{resource}}/{{name}}/test"), post(trial))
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
    let mut routes: HashMap<String, i64> = routes.into_iter().collect();
    // The tree nobody saved uses its contact point too.
    let saved: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM notification_policy WHERE org_id = $1)")
        .bind(org_id)
        .fetch_one(pool)
        .await?;
    if !saved {
        *routes.entry(policies::load(pool, org_id).await?.receiver).or_default() += 1;
    }
    Ok((routes, rules.into_iter().collect()))
}

async fn receivers(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    let marks = provenance(pool, me.org_id, "contact").await?;
    let (routes, rules) = uses(pool, me.org_id).await?;
    let found = contact_points::receivers(pool, me.org_id).await?;
    let mut levels = std::collections::HashMap::new();
    for title in found.keys() {
        levels.insert(title.clone(), contact_points::level(me, pool, title).await?);
    }
    Ok(found
        .into_iter()
        .map(|(title, integrations)| {
            let from = integrations.iter().find_map(|one| marks.get(one["uid"].as_str()?));
            let spec = json!({ "title": title, "integrations": integrations });
            let mut made = resource(me, "Receiver", &URL_SAFE_NO_PAD.encode(&title), from, spec);
            let notes = &mut made["metadata"]["annotations"];
            let may = levels.get(&title).copied().unwrap_or(0);
            // `resource` goes by the org role, which may have lost this.
            for mark in ["grafana.com/access/canWrite", "grafana.com/access/canDelete"] {
                match may >= 2 {
                    true => notes[mark] = json!("true"),
                    false => _ = notes.as_object_mut().and_then(|notes| notes.remove(mark)),
                }
            }
            if may >= 4 {
                notes["grafana.com/access/canAdmin"] = json!("true");
            }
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
    Ok(Json(find(&pool, &me, &plural, &name).await?))
}

async fn find(pool: &PgPool, me: &Session, plural: &str, name: &str) -> Result<Value, Error> {
    let name = match name {
        "default" if plural == "routingtrees" => DEFAULT_TREE,
        name => name,
    };
    let (_, items) = all(pool, me, plural).await?;
    let found = items.into_iter().find(|one| one["metadata"]["name"] == name);
    found.ok_or(NOT_FOUND)
}

const BROKEN: Error = Error::new(StatusCode::BAD_REQUEST, "The resource cannot be read");
const TAKEN: Error = Error::new(StatusCode::CONFLICT, "A resource of this name exists");

/// The resource a change is about. Refused for what provisioning made, and for a writer who read an
/// older version.
async fn changeable(pool: &PgPool, me: &Session, plural: &str, name: &str, read: &str) -> Result<Value, Error> {
    // A contact point has permissions of its own, which the change itself asks for.
    if plural != "receivers" {
        me.require_editor()?;
    }
    let found = find(pool, me, plural, name).await?;
    if plural == "inhibitionrules" || found["metadata"]["annotations"]["grafana.com/provenance"] != "none" {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "This was made by provisioning, change it where it came from",
        ));
    }
    if !read.is_empty() && found["metadata"]["resourceVersion"] != read {
        return Err(Error::new(StatusCode::CONFLICT, "It was changed by someone else"));
    }
    Ok(found)
}

fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Value::as_str).unwrap_or_default()
}

fn parsed<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| BROKEN)
}

/// A route of a resource in the form the policy code stores.
fn policy_of(route: &Value) -> Value {
    let mut made = route.as_object().cloned().unwrap_or_default();
    let matchers = made.remove("matchers").unwrap_or_default();
    let matchers: Vec<Value> = matchers
        .as_array()
        .into_iter()
        .flatten()
        .map(|one| json!([one["label"], one["type"], one["value"]]))
        .collect();
    made.insert("object_matchers".into(), json!(matchers));
    let routes = made.remove("routes").unwrap_or_default();
    let routes: Vec<Value> = routes.as_array().into_iter().flatten().map(policy_of).collect();
    made.insert("routes".into(), json!(routes));
    Value::Object(made)
}

async fn save_tree(pool: &PgPool, me: &Session, name: &str, spec: &Value) -> Result<(), Error> {
    let mut tree = spec["defaults"].as_object().cloned().ok_or(BROKEN)?;
    let routes: Vec<Value> = spec["routes"].as_array().into_iter().flatten().map(policy_of).collect();
    tree.insert("routes".into(), json!(routes));
    let policy: policies::Policy = parsed(Value::Object(tree))?;
    let state = State(pool.clone());
    if name == DEFAULT_TREE {
        let old = policies::load(pool, me.org_id).await?;
        let (old, new) = (json!(old), json!(policy));
        origin::imported_unchanged(pool, me.org_id, &old, &new).await?;
        let _ = policies::save(me.clone(), state, Json(policy)).await?;
    } else {
        let _ = policies::save_named(me.clone(), state, Path(name.to_owned()), Json(policy)).await?;
    }
    Ok(())
}

/// Writes a resource, new or in place of `old`, and says what it is called then.
async fn save(pool: &PgPool, me: &Session, plural: &str, old: Option<&Value>, body: &Value) -> Result<String, Error> {
    let spec = &body["spec"];
    let state = State(pool.clone());
    Ok(match plural {
        "receivers" => {
            let title = text(spec, "/title");
            let integrations = parsed(spec["integrations"].clone())?;
            let old = old.map(|old| text(old, "/spec/title"));
            contact_points::save_receiver(me, pool, old, title, integrations).await?;
            URL_SAFE_NO_PAD.encode(title)
        }
        "routingtrees" => {
            let name = match old {
                Some(old) => text(old, "/metadata/name"),
                None => text(body, "/metadata/name"),
            };
            if old.is_none() && find(pool, me, plural, name).await.is_ok() {
                return Err(TAKEN);
            }
            save_tree(pool, me, name, spec).await?;
            name.to_owned()
        }
        "templategroups" => {
            let title = text(spec, "/title");
            let was = old.map(|old| text(old, "/spec/title"));
            let name = URL_SAFE_NO_PAD.encode(title);
            if was != Some(title) && find(pool, me, plural, &name).await.is_ok() {
                return Err(TAKEN);
            }
            let content = parsed(json!({ "template": spec["content"] }))?;
            let _ = templates::save(me.clone(), state.clone(), Path(title.to_owned()), Json(content)).await?;
            if let Some(was) = was.filter(|was| *was != title) {
                let _ = templates::remove(me.clone(), state, Path(was.to_owned()), Query(Default::default())).await?;
            }
            name
        }
        "timeintervals" => {
            let title = text(spec, "/name").to_owned();
            let timing = parsed(spec.clone())?;
            match old.map(|old| text(old, "/spec/name")) {
                None => {
                    let _ = mute_timings::create(me.clone(), state, Json(timing)).await?;
                }
                Some(was) => {
                    if was != title {
                        mute_timings::rename(pool, me.org_id, was, &title).await?;
                    }
                    let _ = mute_timings::update(me.clone(), state, Path(title.clone()), Json(timing)).await?;
                }
            }
            URL_SAFE_NO_PAD.encode(title)
        }
        _ => return Err(NOT_FOUND),
    })
}

async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, plural)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), Error> {
    within(&me, &namespace)?;
    me.require_editor()?;
    let name = save(&pool, &me, &plural, None, &body).await?;
    Ok((StatusCode::CREATED, Json(find(&pool, &me, &plural, &name).await?)))
}

async fn replace(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, plural, name)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let read = text(&body, "/metadata/resourceVersion");
    let old = changeable(&pool, &me, &plural, &name, read).await?;
    let name = save(&pool, &me, &plural, Some(&old), &body).await?;
    Ok(Json(find(&pool, &me, &plural, &name).await?))
}

/// Deleting the default tree resets it.
async fn delete(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, plural, name)): Path<(String, String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let old = changeable(&pool, &me, &plural, &name, "").await?;
    let state = State(pool.clone());
    let title = text(&old, "/spec/title").to_owned();
    match plural.as_str() {
        "receivers" => contact_points::remove_receiver(&me, &pool, &title).await?,
        "templategroups" => {
            let _ = templates::remove(me, state, Path(title), Query(Default::default())).await?;
        }
        "timeintervals" => {
            let title = text(&old, "/spec/name").to_owned();
            let _ = mute_timings::remove(me, state, Path(title)).await?;
        }
        "routingtrees" if old["metadata"]["name"] == DEFAULT_TREE => {
            let _ = policies::reset(me, state).await?;
        }
        "routingtrees" => {
            let _ = policies::remove_named(me, state, Path(name)).await?;
        }
        _ => return Err(NOT_FOUND),
    }
    Ok(Json(
        json!({ "kind": "Status", "apiVersion": "v1", "status": "Success" }),
    ))
}

#[derive(serde::Deserialize)]
struct Attempt {
    integration: contact_points::Integration,
    #[serde(default)]
    alert: frontend::Sample,
}

/// Sends a test alert. The receiver `-` is one that is not saved yet.
async fn trial(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, plural, name)): Path<(String, String, String)>,
    Json(attempt): Json<Attempt>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    if plural != "receivers" {
        return Err(NOT_FOUND);
    }
    let title = URL_SAFE_NO_PAD
        .decode(&name)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let title = title.unwrap_or_else(|| "test".into());
    let note = frontend::sample(&title, vec![attempt.alert]);
    let started = std::time::Instant::now();
    let sent = contact_points::try_out(&me, &pool, &title, attempt.integration, &note).await?;
    let mut answer = json!({
        "apiVersion": API, "kind": "CreateReceiverIntegrationTest",
        "status": if sent.is_ok() { "success" } else { "failure" },
        "duration": format!("{}ms", started.elapsed().as_millis()),
    });
    if let Err(problem) = sent {
        answer["error"] = json!(problem);
    }
    Ok(Json(answer))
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

    async fn send(pool: &PgPool, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let (status, body) = call(pool, method, &format!("{BASE}/{path}"), ADMIN, body).await;
        (status, body)
    }

    #[sqlx::test]
    async fn a_receiver_is_written_renamed_and_keeps_its_secret(pool: PgPool) {
        let hook = |title: &str, secure: Value, settings: Value| {
            json!({ "metadata": {}, "spec": { "title": title, "integrations": [
                { "type": "webhook", "version": "v1", "settings": settings, "secureFields": secure }] } })
        };
        let first = json!({ "url": "http://127.0.0.1:9/x", "password": "hunter2", "username": "u" });
        let (status, made) = send(&pool, "POST", "receivers", Some(hook("ops", json!({}), first))).await;
        assert_eq!(status, 201, "{made}");
        assert!(!made.to_string().contains("hunter2"), "{made}");
        let tree = json!({ "metadata": {}, "spec": { "defaults": { "receiver": "ops" }, "routes": [
            { "receiver": "ops", "continue": false, "matchers": [{ "label": "team", "type": "=", "value": "db" }] }] } });
        let (status, reply) = send(&pool, "PUT", "routingtrees/user-defined", Some(tree)).await;
        assert_eq!(status, 200, "{reply}");

        let mut again = hook(
            "dba",
            json!({ "password": true }),
            json!({ "url": "http://127.0.0.1:9/x" }),
        );
        again["spec"]["integrations"][0]["uid"] = made["spec"]["integrations"][0]["uid"].clone();
        let (status, renamed) = send(&pool, "PUT", "receivers/b3Bz", Some(again)).await;
        assert_eq!(status, 200, "{renamed}");
        assert_eq!(
            renamed["spec"]["integrations"][0]["secureFields"],
            json!({ "password": true })
        );
        let found = send(&pool, "GET", "routingtrees/user-defined", None).await.1;
        assert_eq!(found["spec"]["defaults"]["receiver"], "dba");
        assert_eq!(found["spec"]["routes"][0]["receiver"], "dba");

        let name = renamed["metadata"]["name"].as_str().unwrap();
        let path = format!("receivers/{name}");
        assert_eq!(send(&pool, "DELETE", &path, None).await.0, 409);
        assert_eq!(send(&pool, "DELETE", "routingtrees/user-defined", None).await.0, 200);
        let user = call(&pool, "DELETE", &format!("{BASE}/{path}"), Some("user"), None).await;
        assert_eq!(user.0, 403);
        assert_eq!(send(&pool, "DELETE", &path, None).await.0, 200);
        assert_eq!(send(&pool, "GET", &path, None).await.0, 404);
    }

    async fn password(pool: &PgPool) -> Value {
        let (org, uid): (i64, String) = sqlx::query_as("SELECT org_id, uid FROM contact_point")
            .fetch_one(pool)
            .await
            .unwrap();
        let sql = "SELECT uid, name, kind, settings, secrets, disable_resolve FROM contact_point WHERE uid = $1";
        let row: contact_points::Row = sqlx::query_as(sql).bind(uid).fetch_one(pool).await.unwrap();
        row.all_settings(&crate::data::Key::from_env(), org).unwrap()["password"].clone()
    }

    #[sqlx::test]
    async fn a_secret_sent_back_is_kept_and_does_not_follow_a_new_address(pool: PgPool) {
        let hook = |url: &str, uid: &Value, secure: Value, settings: Value| {
            let mut settings = settings;
            settings["url"] = json!(url);
            json!({ "uid": uid, "type": "webhook", "settings": settings, "secureFields": secure })
        };
        let receiver = |one: Value| json!({ "spec": { "title": "ops", "integrations": [one] } });
        let old = "http://127.0.0.1:9/x";
        let new = "http://127.0.0.2:9/x";
        let first = hook(
            old,
            &json!(""),
            json!({}),
            json!({ "username": "u", "password": "hunter2" }),
        );
        let (status, made) = send(&pool, "POST", "receivers", Some(receiver(first))).await;
        assert_eq!(status, 201, "{made}");
        let uid = made["spec"]["integrations"][0]["uid"].clone();
        let kept = json!({ "password": true });

        let same = hook(old, &uid, kept.clone(), json!({ "username": "v" }));
        let (status, reply) = send(&pool, "PUT", "receivers/b3Bz", Some(receiver(same))).await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(password(&pool).await, "hunter2");

        let moved = hook(new, &uid, kept, json!({ "username": "v" }));
        let (status, reply) = send(&pool, "PUT", "receivers/b3Bz", Some(receiver(moved.clone()))).await;
        assert_eq!(status, 400, "{reply}");
        let trial = json!({ "integration": moved, "alert": { "labels": {}, "annotations": {} } });
        let (status, reply) = send(&pool, "POST", "receivers/b3Bz/test", Some(trial)).await;
        assert_eq!(status, 400, "{reply}");
        let stored: String = sqlx::query_scalar("SELECT settings::text FROM contact_point")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(stored.contains(old) && !stored.contains("hunter2"), "{stored}");
        assert_eq!(password(&pool).await, "hunter2");
    }

    #[sqlx::test]
    async fn a_viewer_writes_nothing(pool: PgPool) {
        let receiver = json!({ "spec": { "title": "ops", "integrations": [
            { "type": "webhook", "settings": { "url": "http://127.0.0.1:9/x" } }] } });
        let tree =
            json!({ "metadata": { "name": "other" }, "spec": { "defaults": { "receiver": "ops" }, "routes": [] } });
        let template = json!({ "spec": { "title": "a", "content": "x", "kind": "grafana" } });
        let timing = json!({ "spec": { "name": "a", "time_intervals": [{ "weekdays": ["sunday"] }] } });
        let mut paths = Vec::new();
        for (plural, body) in [
            ("receivers", &receiver),
            ("routingtrees", &tree),
            ("templategroups", &template),
            ("timeintervals", &timing),
        ] {
            let (status, made) = send(&pool, "POST", plural, Some(body.clone())).await;
            assert_eq!(status, 201, "{made}");
            let path = format!("{plural}/{}", made["metadata"]["name"].as_str().unwrap());
            paths.push((path, plural, body.clone()));
        }
        let integration = receiver["spec"]["integrations"][0].clone();
        let trial = json!({ "integration": integration, "alert": {} });
        let silences = "/api/alertmanager/grafana/api/v2/silences";
        let silence = json!({ "matchers": [{ "name": "team", "value": "db" }], "comment": "x",
            "startsAt": "2030-01-01T00:00:00Z", "endsAt": "2031-01-01T00:00:00Z" });
        let (status, made) = call(&pool, "POST", silences, ADMIN, Some(silence.clone())).await;
        assert_eq!(status, 200, "{made}");
        let one = silences.replace("silences", "silence");
        let one = format!("{one}/{}", made["silenceID"].as_str().unwrap());

        let mut writes = vec![
            ("POST", format!("{BASE}/receivers/-/test"), Some(trial)),
            ("POST", silences.to_owned(), Some(silence)),
            ("DELETE", one, None),
        ];
        for (path, plural, body) in paths {
            writes.push(("POST", format!("{BASE}/{plural}"), Some(body.clone())));
            writes.push(("PUT", format!("{BASE}/{path}"), Some(body)));
            writes.push(("DELETE", format!("{BASE}/{path}"), None));
        }
        for (method, path, body) in writes {
            let (status, reply) = call(&pool, method, &path, Some("user"), body).await;
            assert_eq!(status, 403, "{method} {path}: {reply}");
        }
    }

    #[sqlx::test]
    async fn templates_and_time_intervals_are_written(pool: PgPool) {
        for (plural, spec, changed) in [
            (
                "templategroups",
                json!({ "title": "a", "content": "x", "kind": "grafana" }),
                json!({ "title": "b", "content": "y", "kind": "grafana" }),
            ),
            (
                "timeintervals",
                json!({ "name": "a", "time_intervals": [{ "weekdays": ["sunday"] }] }),
                json!({ "name": "b", "time_intervals": [{ "weekdays": ["monday"] }] }),
            ),
        ] {
            let (status, made) = send(&pool, "POST", plural, Some(json!({ "spec": spec }))).await;
            assert_eq!(status, 201, "{made}");
            assert_eq!(send(&pool, "POST", plural, Some(json!({ "spec": spec }))).await.0, 409);
            let path = format!("{plural}/{}", made["metadata"]["name"].as_str().unwrap());
            let stale = json!({ "metadata": { "resourceVersion": "old" }, "spec": changed });
            assert_eq!(send(&pool, "PUT", &path, Some(stale)).await.0, 409);
            let (status, now) = send(&pool, "PUT", &path, Some(json!({ "spec": changed }))).await;
            assert_eq!(status, 200, "{now}");
            let items = send(&pool, "GET", plural, None).await.1["items"].clone();
            assert_eq!(items.as_array().unwrap().len(), 1, "{items}");
            let path = format!("{plural}/{}", now["metadata"]["name"].as_str().unwrap());
            assert_eq!(send(&pool, "DELETE", &path, None).await.0, 200);
        }
    }

    #[sqlx::test]
    async fn a_test_says_why_it_did_not_arrive(pool: PgPool) {
        let body = json!({ "integration": { "type": "webhook", "settings": { "url": "http://127.0.0.1:9/x" } },
            "alert": { "labels": {}, "annotations": {} } });
        let (status, found) = send(&pool, "POST", "receivers/-/test", Some(body)).await;
        assert_eq!(status, 200, "{found}");
        assert_eq!(found["status"], "failure");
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
