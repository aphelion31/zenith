//! Earlier versions of a rule and the rules that were deleted, each with a button to bring it back.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use serde_json::Value;
use sqlx::PgPool;

use super::{Base, Moment, Shell, encode, items, may_edit, moment, open, page, problem, text};
use crate::{
    alerting::{
        rules::{self, Rule},
        versions,
    },
    error::Error,
    session::Session,
};

struct Row {
    id: String,
    uid: String,
    /// With `uid`, names the version in the restore form.
    at: String,
    when: Option<Moment>,
    title: String,
    /// What differs from the version before, or where a deleted rule was.
    about: String,
    restore: bool,
}

#[derive(Template)]
#[template(path = "alerting_versions.html")]
struct Versions {
    shell: Shell,
    deleted: bool,
    title: String,
    back: String,
    action: String,
    rows: Vec<Row>,
    error: String,
    comparison: String,
    from: String,
    to: String,
}

/// The fields of a rule that differ, by the names the API gives them.
fn changed(new: &Value, old: &Value) -> String {
    let mut names: Vec<&str> = [new, old]
        .iter()
        .filter_map(|rule| rule.as_object())
        .flat_map(|rule| rule.keys().map(String::as_str))
        .filter(|name| !["id", "updated"].contains(name) && new[*name] != old[*name])
        .collect();
    names.sort_unstable();
    names.dedup();
    if names.is_empty() {
        "No change of the rule itself".into()
    } else {
        format!("Changed: {}", names.join(", "))
    }
}

/// The page of one rule's versions, or with `uid` None of the deleted rules.
async fn listing(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    uid: Option<String>,
    error: Option<Error>,
    selection: HashMap<String, String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let found = match &uid {
        Some(uid) => versions::of_rule(me.clone(), State(pool.clone()), Path(uid.clone())).await,
        None => versions::deleted(me.clone(), State(pool.clone())).await,
    };
    let Json(found) = match found {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let found: Vec<&Value> = items(&found).collect();
    let from = selection.get("from").cloned().unwrap_or_default();
    let to = selection.get("to").cloned().unwrap_or_default();
    let chosen = |id: &str| {
        id.parse::<i64>()
            .ok()
            .and_then(|id| found.iter().find(|version| version["id"].as_i64() == Some(id)))
    };
    let comparison = match (chosen(&from), chosen(&to)) {
        (Some(from), Some(to)) => changed(&to["rule"], &from["rule"]),
        _ if !from.is_empty() || !to.is_empty() => "Select two available versions".into(),
        _ => String::new(),
    };
    let mut rows = Vec::new();
    for (i, version) in found.iter().enumerate() {
        let rule = &version["rule"];
        let folder = text(&rule["folderUID"]);
        let (about, restore) = match uid {
            // The newest version is the rule as it is now.
            Some(_) => {
                let about = found
                    .get(i + 1)
                    .map_or_else(|| "First version".into(), |old| changed(rule, &old["rule"]));
                (about, i > 0)
            }
            None => (format!("Was in group {}", text(&rule["ruleGroup"])), true),
        };
        rows.push(Row {
            id: version["id"].to_string(),
            uid: text(&rule["uid"]),
            at: text(&version["at"]),
            when: moment(&version["at"]),
            title: text(&rule["title"]),
            about,
            restore: restore && may_edit(&pool, &me, &folder).await,
        });
    }
    let (title, back, action) = match &uid {
        Some(uid) => {
            let back = base.url(&format!("/alerting/rules/{}", encode(uid)));
            let title = rows.first().map(|row| row.title.clone()).unwrap_or_default();
            (title, back.clone(), format!("{back}/versions"))
        }
        None => (String::new(), base.url("/alerting"), base.url("/alerting/deleted")),
    };
    let status = error.as_ref().map_or(StatusCode::OK, Error::status);
    page(
        status,
        &Versions {
            shell,
            deleted: uid.is_none(),
            title,
            back,
            action,
            rows,
            error: error.map(|error| error.to_string()).unwrap_or_default(),
            comparison,
            from,
            to,
        },
    )
}

/// The rule of the version the form names.
fn picked(found: &Value, form: &HashMap<String, String>) -> Option<Rule> {
    let wanted = (form.get("uid"), form.get("at")?);
    let version = items(found).find(|version| {
        let uid = wanted.0.is_none_or(|uid| version["rule"]["uid"] == uid.as_str());
        uid && version["at"] == wanted.1.as_str()
    })?;
    serde_json::from_value(version["rule"].clone()).ok()
}

pub(super) async fn of_rule(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(selection): Query<HashMap<String, String>>,
) -> Response {
    listing(base, pool, me, Some(uid), None, selection).await
}

pub(super) async fn deleted(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    listing(base, pool, me, None, None, HashMap::new()).await
}

/// Writes an earlier version over the rule.
pub(super) async fn restore_version(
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
    let found = versions::of_rule(me.clone(), State(pool.clone()), Path(uid.clone())).await;
    if let Err(error) = crate::alerting::provenance::unlocked(&pool, me.org_id, "rule", &uid).await {
        return listing(base, pool, Ok(me), Some(uid), Some(error), HashMap::new()).await;
    }
    let done = match found.map(|Json(found)| picked(&found, &form)) {
        Ok(Some(rule)) => rules::update(me.clone(), State(pool.clone()), Path(uid.clone()), Json(rule))
            .await
            .map(drop),
        Ok(None) => return problem(base, StatusCode::NOT_FOUND),
        Err(error) => return problem(base, error.status()),
    };
    match done {
        Ok(()) => Redirect::to(&base.url(&format!("/alerting/rules/{}", encode(&uid)))).into_response(),
        Err(error) => listing(base, pool, Ok(me), Some(uid), Some(error), HashMap::new()).await,
    }
}

/// Creates a deleted rule again, under its old uid.
pub(super) async fn restore_deleted(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let found = versions::deleted(me.clone(), State(pool.clone())).await;
    let done = match found.map(|Json(found)| picked(&found, &form)) {
        Ok(Some(rule)) => rules::create(me.clone(), State(pool.clone()), Json(rule)).await,
        Ok(None) => return problem(base, StatusCode::NOT_FOUND),
        Err(error) => return problem(base, error.status()),
    };
    match done {
        Ok((_, Json(rule))) => {
            Redirect::to(&base.url(&format!("/alerting/rules/{}", encode(&rule.uid)))).into_response()
        }
        Err(error) => listing(base, pool, Ok(me), None, Some(error), HashMap::new()).await,
    }
}
