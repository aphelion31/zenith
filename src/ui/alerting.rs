//! Alert pages: every rule with its state next to what fires now.
//! Dependencies: alerting (API handlers), dashboards (folders), ui.
//! Main functions: router. Side effects: Pauses and deletes rules through the rule API.

mod config_history;
mod contacts;
mod external;
mod external_config;
pub(super) mod firing;
mod groups;
mod history;
mod import;
mod messages;
mod policies;
mod requirements;
mod rule;
mod sent;
mod silences;
mod source_rules;
#[cfg(test)]
mod tests;
mod timings;
mod versions;

use std::collections::{BTreeSet, HashMap};

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::{get, post},
};
use chrono::DateTime;
use serde_json::Value;
use sqlx::PgPool;

use super::{Base, Shell, chart::clock, dashboards::encode, open, page, problem};
use crate::{
    AppState,
    alerting::{rules, status},
    dashboards::permissions::EDIT,
    error::Error,
    session::Session,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/alerting", get(list))
        .route(
            "/alerting/requirements",
            get(requirements::page_of).post(requirements::save),
        )
        .route(
            "/alerting/config-history",
            get(config_history::page_of).post(config_history::restore),
        )
        .route("/alerting/admin", get(external::page_of).post(external::choose))
        .route("/alerting/admin/sync", post(external::keep))
        .route(
            "/alerting/admin/config/{uid}",
            get(external_config::page_of).post(external_config::save),
        )
        .route(
            "/alerting/admin/alertmanager",
            get(external::page_of).post(external::switch),
        )
        .route("/alerting/sources", get(source_rules::list).post(source_rules::keep))
        .route(
            "/alerting/{uid}/groups/new",
            get(source_rules::new_form).post(source_rules::create),
        )
        .route(
            "/alerting/{uid}/namespaces/{namespace}/groups/{group}/view",
            get(source_rules::view),
        )
        .route(
            "/alerting/{uid}/namespaces/{namespace}/groups/{group}/edit",
            get(source_rules::edit_form).post(source_rules::edit),
        )
        .route(
            "/alerting/{uid}/namespaces/{namespace}/groups/{group}/edit/delete",
            post(source_rules::delete),
        )
        .route("/alerting/contacts", get(contacts::list))
        .route("/alerting/contacts/new", get(contacts::new_form).post(contacts::create))
        .route(
            "/alerting/contacts/{uid}",
            get(contacts::edit_form).post(contacts::edit),
        )
        .route("/alerting/contacts/{uid}/test", post(contacts::test))
        .route("/alerting/contacts/{uid}/delete", post(contacts::delete))
        .route("/alerting/templates", get(messages::list))
        .route("/alerting/templates/edit", get(messages::form).post(messages::save))
        .route("/alerting/templates/delete", post(messages::delete))
        .route("/alerting/groups", get(groups::list).post(groups::change))
        .route(
            "/alerting/deleted",
            get(versions::deleted).post(versions::restore_deleted),
        )
        .route(
            "/alerting/rules/{uid}/versions",
            get(versions::of_rule).post(versions::restore_version),
        )
        .route("/alerting/import", get(import::form).post(import::import))
        .route("/alerting/import/alertmanager", post(import::alertmanager))
        .route("/alerting/history", get(history::page_of))
        .route("/alerting/notifications", get(sent::page_of))
        .route("/alerting/export", get(export))
        .route("/alerting/policies", get(policies::list))
        .route("/alerting/policies/edit", get(policies::form).post(policies::save))
        .route("/alerting/policies/change", post(policies::change))
        .route("/alerting/mute-timings", get(timings::list))
        .route("/alerting/mute-timings/edit", get(timings::form).post(timings::save))
        .route("/alerting/mute-timings/delete", post(timings::delete))
        .route("/alerting/firing", get(firing::page_of))
        .route("/alerting/silences", get(silences::list))
        .route("/alerting/silences/new", get(silences::new_form).post(silences::create))
        .route("/alerting/silences/{id}", get(silences::edit_form).post(silences::edit))
        .route("/alerting/silences/{id}/end", post(silences::end))
        .route("/alerting/new", get(rule::new_form).post(rule::create))
        .route("/alerting/rules/{uid}", get(rule::view))
        .route("/alerting/rules/{uid}/edit", get(rule::edit_form).post(rule::edit))
        .route("/alerting/rules/{uid}/pause", post(pause))
        .route("/alerting/rules/{uid}/delete", post(delete))
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn pairs(value: &Value) -> Vec<(String, String)> {
    let map = value.as_object().into_iter().flatten();
    map.map(|(name, value)| (name.clone(), text(value))).collect()
}

/// A moment the browser rewrites into the reader's zone.
struct Moment {
    t: i64,
    text: String,
}

fn moment(value: &Value) -> Option<Moment> {
    let t = DateTime::parse_from_rfc3339(value.as_str()?).ok()?.timestamp();
    Some(Moment {
        t,
        text: format!("{} UTC", clock(t, true)),
    })
}

/// What a rule is up to, in words.
struct Status {
    state: &'static str,
    label: &'static str,
    trouble: String,
}

/// `rule` is one rule of the state API.
fn status_of(rule: &Value) -> Status {
    let (state, label) = match rule["state"].as_str() {
        _ if rule["isPaused"] == true => ("paused", "Paused"),
        Some("firing") => ("firing", "Firing"),
        Some("pending") => ("pending", "Pending"),
        _ => ("inactive", "Normal"),
    };
    let trouble = match rule["health"].as_str() {
        _ if state == "paused" => String::new(),
        Some("unknown") => "Not checked yet".into(),
        Some("nodata") => "No data".into(),
        Some("error") => format!("Error: {}", text(&rule["lastError"])),
        _ => String::new(),
    };
    // A rule that was never evaluated is not known to be calm.
    let (state, label) = match state {
        "inactive" if !trouble.is_empty() => ("unknown", "Unknown"),
        _ => (state, label),
    };
    Status { state, label, trouble }
}

/// The rule groups of the state API, narrowed to one rule when `uid` is given.
async fn groups(pool: &PgPool, me: &Session, uid: Option<&str>) -> Result<Vec<Value>, Error> {
    let params = uid.map(|uid| ("rule_uid".to_owned(), uid.to_owned()));
    let Json(mut found) = status::rules(me.clone(), State(pool.clone()), Query(params.into_iter().collect())).await?;
    Ok(found["data"]["groups"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default())
}

async fn may_edit(pool: &PgPool, me: &Session, folder: &str) -> bool {
    rules::require_folder(pool, me, folder, EDIT).await.is_ok()
}

// ---- list

struct Line {
    uid: String,
    title: String,
    status: Status,
    paused: bool,
    recording: bool,
}

struct Group {
    folder: String,
    name: String,
    every: String,
    can_edit: bool,
    rules: Vec<Line>,
}

struct Alert {
    name: String,
    summary: String,
    since: Option<Moment>,
    silenced: bool,
}

#[derive(Template)]
#[template(path = "alerting_list.html")]
struct List {
    shell: Shell,
    query: String,
    state: String,
    folder: String,
    kind: String,
    states: [(&'static str, &'static str); 6],
    folders: Vec<(String, String)>,
    groups: Vec<Group>,
    firing: Vec<Alert>,
    /// Whether there is any rule before filtering.
    any: bool,
    can_add: bool,
    /// The filters as a query string, so a change comes back to the same view.
    keep: String,
    error: String,
}

fn every(seconds: i64) -> String {
    match seconds {
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    listing(base, pool, me, params, None).await
}

/// The list, with the reason a change to a rule was refused when there is one.
async fn listing(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    params: HashMap<String, String>,
    refused: Option<Error>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let found = async {
        let groups = groups(&pool, &me, None).await?;
        let Json(firing) = status::notified(me.clone(), State(pool.clone()), Query(Vec::new())).await?;
        let Json(folders) = rule::found_folders(&pool, &me).await?;
        Ok::<_, Error>((groups, firing, folders))
    };
    let (found, firing, all_folders) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let param = |name: &str| params.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
    let (query, state, folder) = (param("q"), param("state"), param("folder"));
    let needle = query.to_lowercase();
    let kind = param("kind");

    let mut folders = BTreeSet::new();
    let mut groups = Vec::new();
    let mut editable = HashMap::new();
    for group in &found {
        let uid = text(&group["folderUid"]);
        folders.insert((text(&group["file"]), uid.clone()));
        if !folder.is_empty() && folder != uid {
            continue;
        }
        let lines: Vec<Line> = items(&group["rules"])
            .filter(|rule| {
                let labels = pairs(&rule["labels"]);
                needle.is_empty()
                    || text(&rule["name"]).to_lowercase().contains(&needle)
                    || labels
                        .iter()
                        .any(|(k, v)| format!("{k}={v}").to_lowercase().contains(&needle))
            })
            .map(|rule| Line {
                uid: text(&rule["uid"]),
                title: text(&rule["name"]),
                status: status_of(rule),
                paused: rule["isPaused"] == true,
                recording: rule["type"] == "recording",
            })
            .filter(|line| state.is_empty() || line.status.state == state)
            .filter(|line| kind.is_empty() || line.recording == (kind == "recording"))
            .collect();
        if lines.is_empty() {
            continue;
        }
        if !editable.contains_key(&uid) {
            editable.insert(uid.clone(), may_edit(&pool, &me, &uid).await);
        }
        groups.push(Group {
            folder: text(&group["file"]),
            name: text(&group["name"]),
            every: every(group["interval"].as_i64().unwrap_or(60)),
            can_edit: editable[&uid],
            rules: lines,
        });
    }
    let firing = firing
        .iter()
        .map(|alert| Alert {
            name: text(&alert["labels"]["alertname"]),
            summary: text(&alert["annotations"]["summary"]),
            since: moment(&alert["startsAt"]),
            silenced: alert["status"]["state"] == "suppressed",
        })
        .collect();
    let mut can_add = false;
    for found in items(&all_folders) {
        if may_edit(&pool, &me, &text(&found["uid"])).await {
            can_add = true;
            break;
        }
    }
    let keep = [("q", &query), ("state", &state), ("folder", &folder), ("kind", &kind)]
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name}={}", encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    page(
        status,
        &List {
            shell,
            query,
            state,
            folder,
            kind,
            states: [
                ("", "Any state"),
                ("firing", "Firing"),
                ("pending", "Pending"),
                ("inactive", "Normal"),
                ("unknown", "Unknown"),
                ("paused", "Paused"),
            ],
            folders: folders.into_iter().map(|(title, uid)| (uid, title)).collect(),
            any: !found.is_empty(),
            groups,
            firing,
            can_add,
            keep,
            error: refused.map(|e| e.to_string()).unwrap_or_default(),
        },
    )
}

// ---- pause and delete

fn back(base: &Base, keep: &HashMap<String, String>) -> Response {
    let query: Vec<String> = ["q", "state", "folder"]
        .iter()
        .filter_map(|name| Some(format!("{name}={}", encode(keep.get(*name)?))))
        .collect();
    Redirect::to(&base.url(&format!("/alerting?{}", query.join("&")))).into_response()
}

async fn set_paused(pool: PgPool, me: Session, uid: String, paused: bool) -> Result<(), Error> {
    crate::alerting::provenance::unlocked(&pool, me.org_id, "rule", &uid).await?;
    let Json(mut rule) = rules::read(me.clone(), State(pool.clone()), Path(uid.clone())).await?;
    rule.is_paused = paused;
    let _ = rules::update(me, State(pool), Path(uid), Json(rule)).await?;
    Ok(())
}

async fn pause(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(keep): Query<HashMap<String, String>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let paused = form.get("paused").is_some_and(|v| v == "true");
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    match set_paused(pool.clone(), me.clone(), uid, paused).await {
        Ok(()) => back(&base, &keep),
        Err(error) => listing(base, pool, Ok(me), keep, Some(error)).await,
    }
}

async fn delete(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(keep): Query<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    if let Err(error) = crate::alerting::provenance::unlocked(&pool, me.org_id, "rule", &uid).await {
        return listing(base, pool, Ok(me), keep, Some(error)).await;
    }
    match rules::remove(me.clone(), State(pool.clone()), Path(uid)).await {
        Ok(_) => back(&base, &keep),
        Err(error) => listing(base, pool, Ok(me), keep, Some(error)).await,
    }
}

// ---- export

#[derive(Template)]
#[template(path = "alerting_export.html")]
struct Export {
    shell: Shell,
    /// (what, address of the file without a format)
    files: [(&'static str, &'static str); 4],
}

/// Downloads of the provisioning API, which checks what each caller may read.
async fn export(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    let shell = match open(&base, &pool, me, "alerts").await {
        Ok((shell, _)) => shell,
        Err(status) => return problem(base, status),
    };
    let files = [
        ("Rules", "/api/v1/provisioning/alert-rules/export"),
        ("Contact points", "/api/v1/provisioning/contact-points/export"),
        ("Notification policies", "/api/v1/provisioning/policies/export"),
        ("Mute timings", "/api/v1/provisioning/mute-timings/export"),
    ];
    page(StatusCode::OK, &Export { shell, files })
}
