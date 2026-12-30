//! Two pages of one data source: who may use it, and how long its answers are kept.
//! Dependencies: access::resources and data::cache (both through their API), folders::access.
//! Main functions: router. Side effects: Changes go through the API, which checks permissions.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, folders, open, page, problem};
use crate::{AppState, access, data, error::Error, session::Session};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/sources/edit/{uid}/permissions",
            get(permissions).post(set_permissions),
        )
        .route("/sources/edit/{uid}/cache", get(cache).post(set_cache))
}

const LEVELS: [(i64, &str); 3] = [(1, "Query"), (2, "Edit"), (4, "Admin")];

#[derive(Template)]
#[template(path = "source_permissions.html")]
struct Permissions {
    shell: Shell,
    uid: String,
    access: folders::Access,
    action: String,
    levels: [(i64, &'static str); 3],
}

fn address(base: &Base, uid: &str, page: &str) -> String {
    base.url(&format!("/sources/edit/{}/{page}", super::dashboards::encode(uid)))
}

async fn permissions(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "sources").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let found = access::resources::list(
        me.clone(),
        State(pool.clone()),
        Path(("datasources".into(), uid.clone())),
    )
    .await;
    let items = match found {
        Ok(Json(found)) => found,
        Err(error) => return problem(base, error.status()),
    };
    // The same rows as the pages of folders and dashboards read.
    let items: Vec<Value> = items
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            let level = LEVELS.iter().find(|(_, name)| item["permission"] == *name);
            json!({
                "role": item["builtInRole"], "teamId": item["teamId"], "team": item["team"],
                "userId": item["userId"], "userEmail": item["userLogin"],
                "permission": level.map_or(1, |level| level.0), "inherited": item["isInherited"],
            })
        })
        .collect();
    let access = match folders::access(&pool, &me, Ok(Json(items.into()))).await {
        Ok(Some(access)) => access,
        Ok(None) => return problem(base, StatusCode::FORBIDDEN),
        Err(error) => return problem(base, error.status()),
    };
    let action = address(&base, &uid, "permissions");
    page(
        StatusCode::OK,
        &Permissions {
            shell,
            uid,
            access,
            action,
            levels: LEVELS,
        },
    )
}

/// The change a row of the form asks for. An access of 0 removes the holder.
fn change(who: &str, level: &str) -> Option<Value> {
    let (kind, id) = who.split_once(':')?;
    let level: i64 = level.parse().ok()?;
    let name = LEVELS.iter().find(|(n, _)| *n == level).map_or("", |found| found.1);
    Some(match kind {
        "role" => json!({ "builtInRole": id, "permission": name }),
        "team" => json!({ "teamId": id.parse::<i64>().ok()?, "permission": name }),
        "user" => json!({ "userId": id.parse::<i64>().ok()?, "permission": name }),
        _ => return None,
    })
}

async fn set_permissions(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let changes: Vec<Value> = form
        .iter()
        .filter_map(|(name, who)| change(who, form.get(&format!("level{}", name.strip_prefix("who")?))?))
        .collect();
    let changes = match serde_json::from_value(json!({ "permissions": changes })) {
        Ok(changes) => changes,
        Err(_) => return problem(base, StatusCode::BAD_REQUEST),
    };
    let path = Path(("datasources".into(), uid.clone()));
    match access::resources::set_many(me, State(pool), path, Json(changes)).await {
        Ok(_) => Redirect::to(&address(&base, &uid, "permissions")).into_response(),
        Err(error) => problem(base, error.status()),
    }
}

#[derive(Template)]
#[template(path = "source_cache.html")]
struct Cache {
    shell: Shell,
    uid: String,
    action: String,
    enabled: bool,
    default_ttl: bool,
    /// Seconds.
    queries: i64,
    resources: i64,
}

async fn cache(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "sources").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let found = match data::cache::read(me, State(pool), Path(uid.clone())).await {
        Ok(Json(found)) => found,
        Err(error) => return problem(base, error.status()),
    };
    let seconds = |key: &str| found[key].as_i64().unwrap_or_default() / 1000;
    page(
        StatusCode::OK,
        &Cache {
            shell,
            action: address(&base, &uid, "cache"),
            uid,
            enabled: found["enabled"] == true,
            default_ttl: found["useDefaultTTL"] == true,
            queries: seconds("ttlQueriesMs"),
            resources: seconds("ttlResourcesMs"),
        },
    )
}

async fn set_cache(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let millis = |key: &str| {
        let seconds = form.get(key)?.trim().parse::<i64>().ok()?;
        Some(seconds.saturating_mul(1000))
    };
    let done = if form.get("action").is_some_and(|action| action == "clean") {
        data::cache::clean(me, State(pool), Path(uid.clone())).await
    } else {
        let change = json!({
            "enabled": form.contains_key("enabled"), "useDefaultTTL": form.contains_key("default"),
            "ttlQueriesMs": millis("queries"), "ttlResourcesMs": millis("resources"),
        });
        match serde_json::from_value(change) {
            Ok(change) => data::cache::write(me, State(pool), Path(uid.clone()), Json(change)).await,
            Err(_) => return problem(base, StatusCode::BAD_REQUEST),
        }
    };
    match done {
        Ok(_) => Redirect::to(&address(&base, &uid, "cache")).into_response(),
        Err(error) => problem(base, error.status()),
    }
}
