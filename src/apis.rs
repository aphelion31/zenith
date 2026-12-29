//! The `/apis` resources the upstream frontend cannot do without: discovery, dashboards (classic
//! and version 2), preferences, user storage and display names. Each answers from the same code
//! and tables as the `/api` route beside it, so the rules on who may do what are those.
//! Dependencies: dashboards, user_storage, session. Main functions: router.

use std::collections::{BTreeMap, HashMap};

use axum::{
    Json, Router,
    extract::{Path, RawQuery, State},
    http::StatusCode,
    routing::{get, post, put},
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

mod alert_rules;
mod alert_search;
mod folders;
mod notifications;
mod playlists;
mod search;
mod shell;
mod status;
pub(crate) use status::refusals;
mod trash;
mod variables;

use crate::{
    AppState,
    dashboards::{preferences, schema_v2, sharing, store},
    error::Error,
    session::Session,
    user_storage,
};

/// A group, its versions with the preferred one first, and its resources as (plural, singular, kind).
type Group = (
    &'static str,
    &'static [&'static str],
    &'static [(&'static str, &'static str, &'static str)],
);

const GROUPS: [Group; 8] = [
    (
        "dashboard.grafana.app",
        &["v1", "v2"],
        &[("dashboards", "dashboard", "Dashboard")],
    ),
    ("folder.grafana.app", &["v1beta1"], &[("folders", "folder", "Folder")]),
    (
        "preferences.grafana.app",
        &["v1"],
        &[("preferences", "preferences", "Preferences")],
    ),
    (
        "userstorage.grafana.app",
        &["v0alpha1"],
        &[("user-storage", "user-storage", "UserStorage")],
    ),
    ("iam.grafana.app", &["v0alpha1"], &[("display", "display", "Display")]),
    (
        "playlist.grafana.app",
        &["v1"],
        &[("playlists", "playlist", "Playlist")],
    ),
    (
        "rules.alerting.grafana.app",
        &["v0alpha1"],
        &[
            ("alertrules", "alertrule", "AlertRule"),
            ("recordingrules", "recordingrule", "RecordingRule"),
        ],
    ),
    (
        "notifications.alerting.grafana.app",
        &["v1beta1"],
        &[
            ("receivers", "receiver", "Receiver"),
            ("routingtrees", "routingtree", "RoutingTree"),
            ("templategroups", "templategroup", "TemplateGroup"),
            ("timeintervals", "timeinterval", "TimeInterval"),
            ("inhibitionrules", "inhibitionrule", "InhibitionRule"),
        ],
    ),
];

const NOT_FOUND: Error = Error::new(StatusCode::NOT_FOUND, "Not found");
const STALE: &str = "The dashboard was changed since it was read";
const BAD: Error = Error::new(StatusCode::BAD_REQUEST, "The request is not one this server answers");

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/apis", get(groups))
        .route(
            "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/{namespace}/searchAlertRules",
            post(alert_search::alerts),
        )
        .route(
            "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/{namespace}/searchRecordingRules",
            post(alert_search::recordings),
        )
        .route(
            "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/{namespace}/{kind}/{uid}",
            get(alert_rules::rule),
        )
        .route(
            "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/{namespace}/{kind}",
            get(alert_rules::list),
        )
        .route("/apis/{group}", get(group))
        .route("/apis/{group}/", get(group))
        .route("/ofrep/v1/evaluate/flags", post(shell::flags))
        .route("/apis/discovery/v1alpha2/manifests", get(shell::manifests))
        .route(
            "/apis/quotas.grafana.app/v0alpha1/namespaces/{namespace}/usage",
            get(shell::usage),
        )
        .route(
            "/apis/collections.grafana.app/v1alpha1/namespaces/{namespace}/stars",
            get(shell::stars),
        )
        .route(
            "/apis/collections.grafana.app/v1alpha1/namespaces/{namespace}/stars/{name}/update/{group}/{kind}/{id}",
            put(shell::star).delete(shell::unstar),
        )
        .route(
            "/apis/dashboard.grafana.app/{version}/namespaces/{namespace}/dashboards",
            get(dashboard_list).post(dashboard_create),
        )
        .route(
            "/apis/dashboard.grafana.app/{version}/namespaces/{namespace}/dashboards/trash",
            post(trash::query),
        )
        .route(
            "/apis/dashboard.grafana.app/{version}/namespaces/{namespace}/dashboards/{name}",
            get(dashboard).put(dashboard_update).delete(dashboard_delete),
        )
        .route(
            "/apis/dashboard.grafana.app/{version}/namespaces/{namespace}/dashboards/{name}/dto",
            get(dashboard_dto),
        )
        .route(
            "/apis/folder.grafana.app/v1beta1/namespaces/{namespace}/folders",
            get(folders::list).post(folders::create),
        )
        .route(
            "/apis/folder.grafana.app/v1beta1/namespaces/{namespace}/folders/{name}",
            get(folders::one)
                .patch(folders::change)
                .put(folders::change)
                .delete(folders::delete),
        )
        .route(
            "/apis/folder.grafana.app/v1beta1/namespaces/{namespace}/folders/{name}/access",
            get(folders::access),
        )
        .route(
            "/apis/folder.grafana.app/v1beta1/namespaces/{namespace}/folders/{name}/children",
            get(folders::children),
        )
        .route(
            "/apis/folder.grafana.app/v1beta1/namespaces/{namespace}/folders/{name}/counts",
            get(folders::counts),
        )
        .route(
            "/apis/folder.grafana.app/v1beta1/namespaces/{namespace}/folders/{name}/parents",
            get(folders::parents),
        )
        .route(
            "/apis/dashboard.grafana.app/v0alpha1/namespaces/{namespace}/search",
            get(search::search),
        )
        .route(
            "/apis/preferences.grafana.app/v1/namespaces/{namespace}/preferences",
            get(preferences_list),
        )
        .route(
            "/apis/preferences.grafana.app/v1/namespaces/{namespace}/preferences/merged",
            get(preferences_merged),
        )
        .route(
            "/apis/preferences.grafana.app/v1/namespaces/{namespace}/preferences/{name}",
            get(preferences_read).patch(preferences_patch),
        )
        .route(
            "/apis/userstorage.grafana.app/v0alpha1/namespaces/{namespace}/user-storage",
            post(storage_create),
        )
        .route(
            "/apis/userstorage.grafana.app/v0alpha1/namespaces/{namespace}/user-storage/",
            post(storage_create),
        )
        .route(
            "/apis/userstorage.grafana.app/v0alpha1/namespaces/{namespace}/user-storage/{name}",
            get(storage_read).put(storage_replace).patch(storage_patch),
        )
        .route(
            "/apis/iam.grafana.app/v0alpha1/namespaces/{namespace}/display",
            get(display),
        )
        .route(
            "/apis/shorturl.grafana.app/v1beta1/namespaces/{namespace}/shorturls",
            post(short_url_create),
        )
        .merge(notifications::router())
        .merge(variables::router())
        .merge(playlists::router())
        .layer(axum::middleware::map_response(status::refusals))
}

/// The namespace of an org, as the boot data names it.
pub fn namespace(org_id: i64) -> String {
    if org_id == 1 {
        "default".into()
    } else {
        format!("org-{org_id}")
    }
}

pub(crate) fn within(me: &Session, asked: &str) -> Result<(), Error> {
    if asked == namespace(me.org_id) {
        return Ok(());
    }
    Err(Error::new(
        StatusCode::FORBIDDEN,
        "This namespace belongs to another org",
    ))
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

// Discovery.

fn group_of(name: &str, versions: &[&str]) -> Value {
    let versions: Vec<Value> = versions
        .iter()
        .map(|version| json!({ "groupVersion": format!("{name}/{version}"), "version": version }))
        .collect();
    json!({ "name": name, "preferredVersion": versions[0], "versions": versions })
}

/// Both discovery shapes in one answer: `groups` of the plain list and `items` of the aggregated one.
async fn groups(_me: Session) -> Json<Value> {
    let groups: Vec<Value> = GROUPS
        .iter()
        .map(|(name, versions, _)| group_of(name, versions))
        .collect();
    let items: Vec<Value> = GROUPS
        .iter()
        .map(|(name, versions, resources)| {
            let versions: Vec<Value> = versions
                .iter()
                .map(|version| {
                    let resources: Vec<Value> = resources
                        .iter()
                        .map(|(plural, singular, kind)| {
                            let verbs = if *name == "rules.alerting.grafana.app" {
                                vec!["get", "list"]
                            } else {
                                vec!["get", "list", "create", "update", "patch", "delete"]
                            };
                            json!({ "resource": plural, "singularResource": singular, "scope": "Namespaced",
                                    "responseKind": { "group": name, "version": version, "kind": kind },
                                    "verbs": verbs })
                        })
                        .collect();
                    json!({ "version": version, "freshness": "Current", "resources": resources })
                })
                .collect();
            json!({ "metadata": { "name": name }, "versions": versions })
        })
        .collect();
    Json(json!({ "kind": "APIGroupList", "apiVersion": "v1", "metadata": {}, "groups": groups, "items": items }))
}

async fn group(_me: Session, Path(name): Path<String>) -> Result<Json<Value>, Error> {
    let (name, versions, _) = GROUPS.iter().find(|(group, ..)| *group == name).ok_or(NOT_FOUND)?;
    let mut found = group_of(name, versions);
    found["kind"] = json!("APIGroup");
    found["apiVersion"] = json!("v1");
    Ok(Json(found))
}

// Dashboards.

/// What the tables know about a dashboard beside its JSON.
#[derive(sqlx::FromRow)]
struct About {
    id: i64,
    folder: Option<String>,
    version: i32,
    created_by: i64,
    updated_by: i64,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    managed: bool,
    locked: bool,
    /// The version 2 document as it was saved.
    v2: Option<Value>,
}

async fn about(pool: &PgPool, org_id: i64, uid: &str) -> Result<About, Error> {
    sqlx::query_as(
        "SELECT d.id, f.uid AS folder, d.version, d.created_by, d.updated_by, d.created_at, d.updated_at,
                p.uid IS NOT NULL AS managed, coalesce((to_jsonb(p) ->> 'locked')::boolean, false) AS locked,
                d.v2
         FROM dashboard d
         LEFT JOIN folder f ON f.id = d.folder_id
         LEFT JOIN provisioned p ON p.org_id = d.org_id AND p.kind = 'dashboards' AND p.uid = d.uid
         WHERE d.org_id = $1 AND d.uid = $2",
    )
    .bind(org_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?
    .ok_or(NOT_FOUND)
}

/// The classic JSON as the spec of a resource of this version.
fn spec(version: &str, mut board: Value) -> Result<Value, Error> {
    match version {
        "v1" => {
            if let Some(map) = board.as_object_mut() {
                // The name and the generation of the resource say these.
                for key in ["id", "uid", "version"] {
                    map.remove(key);
                }
            }
            Ok(board)
        }
        "v2" => Ok(schema_v2::version_two(&board)["spec"].take()),
        _ => Err(NOT_FOUND),
    }
}

/// One dashboard as a resource, with what the session may do with it. Refused as the `/api` route is.
async fn resource(pool: &PgPool, me: &Session, version: &str, uid: &str) -> Result<(Value, Value), Error> {
    let Json(mut found) = store::one(me.clone(), State(pool.clone()), Path(uid.to_owned())).await?;
    let about = about(pool, me.org_id, uid).await?;
    let mut annotations = json!({
        "grafana.app/createdBy": format!("user:{}", about.created_by),
        "grafana.app/updatedBy": format!("user:{}", about.updated_by),
        "grafana.app/updatedTimestamp": stamp(about.updated_at),
        "grafana.app/folder": about.folder.unwrap_or_default(),
    });
    if about.managed {
        annotations["grafana.app/managedBy"] = json!("classic-file-provisioning");
        annotations["grafana.app/managerAllowsEdits"] = json!((!about.locked).to_string());
    }
    // One a repository made is edited through the repository.
    let repository: Option<(String, String)> = sqlx::query_as(
        "SELECT coalesce(s.name, 'repository-' || s.id), m.path FROM git_sync_dashboard m
         JOIN git_sync s ON s.id = m.sync_id WHERE s.org_id = $1 AND m.uid = $2 LIMIT 1",
    )
    .bind(me.org_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?;
    if let Some((name, path)) = repository {
        annotations["grafana.app/managedBy"] = json!("repo");
        annotations["grafana.app/managerId"] = json!(name);
        annotations["grafana.app/sourcePath"] = json!(path);
    }
    let spec = match about.v2 {
        Some(kept) if version == "v2" => kept,
        _ => spec(version, found["dashboard"].take())?,
    };
    let resource = json!({
        "apiVersion": format!("dashboard.grafana.app/{version}"),
        "kind": "Dashboard",
        "metadata": {
            "name": uid,
            "namespace": namespace(me.org_id),
            "uid": uid,
            "generation": about.version,
            "resourceVersion": about.version.to_string(),
            "creationTimestamp": stamp(about.created_at),
            "annotations": annotations,
            "labels": { "grafana.app/deprecatedInternalID": about.id.to_string() },
        },
        "spec": spec,
        "status": {},
    });
    Ok((resource, found["meta"].take()))
}

async fn dashboard(
    me: Session,
    State(pool): State<PgPool>,
    Path((version, namespace, name)): Path<(String, String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    Ok(Json(resource(&pool, &me, &version, &name).await?.0))
}

async fn dashboard_dto(
    me: Session,
    State(pool): State<PgPool>,
    Path((version, namespace, name)): Path<(String, String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let (mut found, meta) = resource(&pool, &me, &version, &name).await?;
    found["kind"] = json!("DashboardWithAccessInfo");
    let mut access = Map::new();
    for key in [
        "canSave",
        "canEdit",
        "canAdmin",
        "canStar",
        "canDelete",
        "slug",
        "url",
        "annotationsPermissions",
    ] {
        access.insert(key.into(), meta[key].clone());
    }
    access.insert("canShare".into(), meta["canSave"].clone());
    access.insert("isPublic".into(), meta["publicDashboardEnabled"].clone());
    found["access"] = Value::Object(access);
    Ok(Json(found))
}

/// Saves what a resource holds and answers with what is stored then.
async fn save(
    pool: &PgPool,
    me: &Session,
    version: &str,
    name: Option<String>,
    body: Value,
) -> Result<Json<Value>, Error> {
    let annotations = &body["metadata"]["annotations"];
    let folder = annotations["grafana.app/folder"].as_str().map(str::to_owned);
    let message = annotations["grafana.app/message"].as_str().map(str::to_owned);
    let mut spec = body["spec"].clone();
    let map = spec.as_object_mut().ok_or(BAD)?;
    // A version 2 spec goes to the store as written, in its envelope, so that it can be kept.
    if version != "v2" {
        map.remove("id");
        map.remove("uid");
    }
    // Without the stored folder a save that names none would move the dashboard to the top.
    let folder = match (folder, &name) {
        (None, Some(name)) => about(pool, me.org_id, name).await.ok().and_then(|found| found.folder),
        (folder, _) => folder,
    };
    // The frontend sends no resource version. A client that does is refused when it is behind.
    let read = body["metadata"]["resourceVersion"]
        .as_str()
        .filter(|read| !read.is_empty());
    if let (Some(read), Some(name)) = (read, &name)
        && let Ok(found) = about(pool, me.org_id, name).await
        && read != found.version.to_string()
    {
        return Err(Error::new(StatusCode::CONFLICT, STALE));
    }
    if version == "v2" {
        spec = json!({ "apiVersion": "dashboard.grafana.app/v2", "metadata": { "name": name }, "spec": spec });
    } else if let Some(name) = name {
        spec["uid"] = json!(name);
    }
    let new = store::Save {
        dashboard: spec,
        folder_uid: folder,
        folder_id: None,
        message,
        // Otherwise the last write wins, and the history keeps what it replaced.
        overwrite: true,
    };
    let Json(saved) = store::save(me.clone(), State(pool.clone()), Json(new)).await?;
    let uid = saved["uid"].as_str().unwrap_or_default();
    Ok(Json(resource(pool, me, version, uid).await?.0))
}

async fn dashboard_create(
    me: Session,
    State(pool): State<PgPool>,
    Path((version, namespace)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), Error> {
    within(&me, &namespace)?;
    let name = body["metadata"]["name"].as_str().filter(|name| !name.is_empty());
    let name = name.map(str::to_owned);
    if let Some(name) = &name
        && trash::restore(&pool, &me, name, &body).await?
    {
        return Ok((StatusCode::CREATED, Json(resource(&pool, &me, &version, name).await?.0)));
    }
    if let Some(name) = &name
        && about(&pool, me.org_id, name).await.is_ok()
    {
        return Err(Error::new(StatusCode::CONFLICT, "A dashboard of this name exists"));
    }
    let made = save(&pool, &me, &version, name, body).await?;
    Ok((StatusCode::CREATED, made))
}

async fn dashboard_update(
    me: Session,
    State(pool): State<PgPool>,
    Path((version, namespace, name)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    save(&pool, &me, &version, Some(name), body).await
}

async fn dashboard_delete(
    me: Session,
    State(pool): State<PgPool>,
    Path((_, namespace, name)): Path<(String, String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let _ = store::remove(me, State(pool), Path(name.clone())).await?;
    Ok(Json(json!({ "kind": "Status", "apiVersion": "v1", "status": "Success",
                    "details": { "name": name }, "message": "Dashboard deleted" })))
}

fn parameters(query: Option<String>) -> HashMap<String, String> {
    let query = query.unwrap_or_default();
    let url = reqwest::Url::parse(&format!("http://list/?{query}"));
    url.map(|url| url.query_pairs().into_owned().collect())
        .unwrap_or_default()
}

/// The history of one dashboard. The other lists the frontend makes go through search.
async fn dashboard_list(
    me: Session,
    State(pool): State<PgPool>,
    Path((version, namespace)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let wanted = parameters(query);
    let selector = |key: &str| wanted.get(key).map(String::as_str).unwrap_or_default();
    let empty = |token: &str, items: Vec<Value>| {
        Json(
            json!({ "apiVersion": format!("dashboard.grafana.app/{version}"), "kind": "DashboardList",
                     "metadata": { "continue": token }, "items": items }),
        )
    };
    if selector("labelSelector") == "grafana.app/get-trash=true" {
        let uid = selector("fieldSelector").strip_prefix("metadata.name=");
        return Ok(empty("", trash::listed(&pool, &me, &version, &namespace, uid).await?));
    }
    if selector("labelSelector") != "grafana.app/get-history=true" {
        return Err(BAD);
    }
    let uid = selector("fieldSelector").strip_prefix("metadata.name=").ok_or(BAD)?;
    let page = json!({ "limit": selector("limit").parse::<u32>().ok(), "continueToken": wanted.get("continue") });
    let page = serde_json::from_value(page).map_err(|_| BAD)?;
    let found = store::list_versions(&pool, &me, uid, page, true).await?;
    let kept: Vec<(i32, Value)> = sqlx::query_as(
        "SELECT v.version, v.v2 FROM dashboard_version v JOIN dashboard d ON d.id = v.dashboard_id
         WHERE d.org_id = $1 AND d.uid = $2 AND v.v2 IS NOT NULL",
    )
    .bind(me.org_id)
    .bind(uid)
    .fetch_all(&pool)
    .await?;
    let mut kept: HashMap<i64, Value> = kept.into_iter().map(|(n, doc)| (i64::from(n), doc)).collect();
    let mut items = Vec::new();
    for one in found["versions"].as_array().into_iter().flatten() {
        let number = &one["version"];
        items.push(json!({
            "apiVersion": format!("dashboard.grafana.app/{version}"),
            "kind": "Dashboard",
            "metadata": {
                "name": uid,
                "namespace": namespace,
                "generation": number,
                "resourceVersion": number.to_string(),
                "creationTimestamp": one["created"],
                "annotations": {
                    "grafana.app/message": one["message"],
                    "grafana.app/updatedBy": one["createdBy"],
                    "grafana.app/updatedTimestamp": one["created"],
                },
            },
            "spec": match number.as_i64().and_then(|n| kept.remove(&n)) {
                Some(kept) if version == "v2" => kept,
                _ => spec(&version, one["data"].clone())?,
            },
        }));
    }
    Ok(empty(found["continueToken"].as_str().unwrap_or_default(), items))
}

// Preferences.

/// Whose preferences a name means.
enum Owner {
    Org,
    Mine,
    Team(i64),
}

fn owner(me: &Session, name: &str) -> Result<Owner, Error> {
    if name == "namespace" {
        return Ok(Owner::Org);
    }
    if let Some(id) = name.strip_prefix("team-") {
        return id.parse().map(Owner::Team).map_err(|_| NOT_FOUND);
    }
    if name.strip_prefix("user-") == Some(me.account_id.to_string().as_str()) {
        return Ok(Owner::Mine);
    }
    Err(NOT_FOUND)
}

fn preferences_of(me: &Session, name: &str, spec: Value) -> Value {
    json!({ "apiVersion": "preferences.grafana.app/v1", "kind": "Preferences",
            "metadata": { "name": name, "namespace": namespace(me.org_id) }, "spec": spec })
}

async fn stored_preferences(pool: &PgPool, me: &Session, name: &str) -> Result<Value, Error> {
    let state = State(pool.clone());
    let Json(found) = match owner(me, name)? {
        Owner::Org => preferences::org(me.clone(), state).await?,
        Owner::Mine => preferences::mine(me.clone(), state).await?,
        Owner::Team(id) => preferences::team(me.clone(), state, Path(id)).await?,
    };
    Ok(preferences_of(me, name, found))
}

async fn preferences_list(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let wanted = parameters(query);
    let named = wanted
        .get("fieldSelector")
        .and_then(|s| s.strip_prefix("metadata.name="));
    let names = match named {
        Some(name) => vec![name.to_owned()],
        None => vec!["namespace".into(), format!("user-{}", me.account_id)],
    };
    let mut items = Vec::new();
    for name in names {
        items.push(stored_preferences(&pool, &me, &name).await?);
    }
    Ok(Json(
        json!({ "apiVersion": "preferences.grafana.app/v1", "kind": "PreferencesList",
                    "metadata": {}, "items": items }),
    ))
}

async fn preferences_read(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    Ok(Json(stored_preferences(&pool, &me, &name).await?))
}

async fn preferences_patch(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let new = serde_json::from_value(body["spec"].clone()).map_err(|_| BAD)?;
    let state = State(pool.clone());
    let _ = match owner(&me, &name)? {
        Owner::Org => preferences::patch_org(me.clone(), state, Json(new)).await?,
        Owner::Mine => preferences::patch_mine(me.clone(), state, Json(new)).await?,
        Owner::Team(id) => preferences::patch_team(me.clone(), state, Path(id), Json(new)).await?,
    };
    Ok(Json(stored_preferences(&pool, &me, &name).await?))
}

/// The org's preferences, then those of the caller's teams, then their own, later ones winning
/// where they say something.
async fn preferences_merged(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let layers: Vec<Value> = sqlx::query_scalar(
        "SELECT p.data FROM preference p
         WHERE p.org_id = $1 AND (p.account_id = 0 OR p.account_id = $2
             OR -p.account_id IN (SELECT team_id FROM team_member WHERE org_id = $1 AND account_id = $2))
         ORDER BY CASE WHEN p.account_id = 0 THEN 0 WHEN p.account_id < 0 THEN 1 ELSE 2 END, p.account_id DESC",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .fetch_all(&pool)
    .await?;
    let mut merged = Map::new();
    for layer in layers {
        let said = layer.as_object().into_iter().flatten();
        merged.extend(
            said.filter(|(_, value)| !value.is_null() && *value != "")
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    Ok(Json(preferences_of(&me, "merged", Value::Object(merged))))
}

// User storage.

/// The service of a resource name `service:user`, which has to be the caller's own.
fn service<'a>(me: &Session, name: &'a str) -> Result<&'a str, Error> {
    let (service, user) = name.rsplit_once(':').ok_or(NOT_FOUND)?;
    if user != me.account_id.to_string() {
        return Err(NOT_FOUND);
    }
    Ok(service)
}

fn storage_of(me: &Session, name: &str, data: &BTreeMap<String, String>, revision: i64) -> Value {
    json!({ "apiVersion": "userstorage.grafana.app/v0alpha1", "kind": "UserStorage",
            "metadata": { "name": name, "namespace": namespace(me.org_id), "resourceVersion": revision.to_string() },
            "spec": { "data": data } })
}

async fn storage_read(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let (data, revision) = user_storage::data(&pool, &me, service(&me, &name)?)
        .await?
        .ok_or(NOT_FOUND)?;
    Ok(Json(storage_of(&me, &name, &data, revision)))
}

async fn storage_create(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), Error> {
    within(&me, &namespace)?;
    let name = body["metadata"]["name"].as_str().ok_or(BAD)?;
    let service = service(&me, name)?;
    let data: BTreeMap<String, String> = serde_json::from_value(body["spec"]["data"].clone()).map_err(|_| BAD)?;
    let revision = user_storage::create(&pool, &me, service, &data).await?;
    Ok((StatusCode::CREATED, Json(storage_of(&me, name, &data, revision))))
}

/// Replaces an existing resource only when its version matches the stored data.
async fn storage_replace(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let service = service(&me, &name)?;
    if body["metadata"]["name"].as_str() != Some(name.as_str()) {
        return Err(BAD);
    }
    let version = body["metadata"]["resourceVersion"].as_str().ok_or(BAD)?;
    let data: BTreeMap<String, String> = serde_json::from_value(body["spec"]["data"].clone()).map_err(|_| BAD)?;
    let (_, before) = user_storage::data(&pool, &me, service).await?.ok_or(NOT_FOUND)?;
    if before.to_string() != version {
        return Err(Error::new(StatusCode::CONFLICT, "It was changed by someone else"));
    }
    let revision = user_storage::compare_and_swap(&pool, &me, service, before, &data)
        .await?
        .ok_or(Error::new(StatusCode::CONFLICT, "It was changed by someone else"))?;
    Ok(Json(storage_of(&me, &name, &data, revision)))
}

async fn short_url_create(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), Error> {
    within(&me, &namespace)?;
    let path = body["spec"]["path"].as_str().ok_or(BAD)?;
    let Json(created) = sharing::shorten(me, State(pool), Json(sharing::NewShortUrl { path: path.to_owned() })).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "apiVersion": "shorturl.grafana.app/v1beta1", "kind": "ShortURL",
            "metadata": {"name": created["uid"], "namespace": namespace}, "spec": {"path": path}
        })),
    ))
}

/// A merge patch: a value of null removes its key. A named `resourceVersion` must still be current.
async fn storage_patch(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let service = service(&me, &name)?;
    for _ in 0..8 {
        let (before, version) = user_storage::data(&pool, &me, service).await?.ok_or(NOT_FOUND)?;
        if let Some(read) = body["metadata"]["resourceVersion"].as_str()
            && read != version.to_string()
        {
            return Err(Error::new(StatusCode::CONFLICT, "It was changed by someone else"));
        }
        let mut data = before.clone();
        for (key, value) in body["spec"]["data"].as_object().into_iter().flatten() {
            match value.as_str() {
                Some(value) => data.insert(key.clone(), value.to_owned()),
                None if value.is_null() => data.remove(key),
                None => return Err(BAD),
            };
        }
        if let Some(revision) = user_storage::compare_and_swap(&pool, &me, service, version, &data).await? {
            return Ok(Json(storage_of(&me, &name, &data, revision)));
        }
    }
    Err(Error::new(StatusCode::CONFLICT, "It was changed by someone else"))
}

// Display names.

/// The names of the members of the org among the `key` parameters, such as `user:5`.
async fn display(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let url = reqwest::Url::parse(&format!("http://list/?{}", query.unwrap_or_default())).map_err(|_| BAD)?;
    let keys: Vec<String> = url
        .query_pairs()
        .filter(|(name, _)| name == "key")
        .map(|(_, value)| value.into_owned())
        .take(1000)
        .collect();
    let ids: Vec<i64> = keys
        .iter()
        .filter_map(|key| key.rsplit(':').next()?.parse().ok())
        .collect();
    let found: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT a.id, a.name, a.email FROM account a JOIN org_member m ON m.account_id = a.id
         WHERE m.org_id = $1 AND a.id = ANY($2)",
    )
    .bind(me.org_id)
    .bind(&ids)
    .fetch_all(&pool)
    .await?;
    let display: Vec<Value> = found
        .into_iter()
        .map(|(id, name, email)| {
            let shown = if name.is_empty() { email } else { name };
            json!({ "identity": { "type": "user", "name": id.to_string() }, "displayName": shown, "internalId": id })
        })
        .collect();
    Ok(Json(
        json!({ "apiVersion": "iam.grafana.app/v0alpha1", "kind": "DisplayList",
                    "metadata": {}, "keys": keys, "display": display }),
    ))
}

#[cfg(test)]
mod tests;
