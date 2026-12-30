//! `?accesscontrol=true` adds `accessControl` to each folder, data source, team or person in an
//! answer: the actions the caller may take on it. Only reads are answered this way.

use std::collections::BTreeMap;

use axum::{
    body::{Body, to_bytes},
    extract::{FromRequestParts as _, Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse as _, Response},
};
use serde_json::{Value, json};

use crate::{AppState, error::Error, session::Session};

/// The kind of thing a path answers with, and the field that lists several of them.
fn kind(path: &str) -> Option<(&'static str, &'static str)> {
    let parts: Vec<&str> = path.strip_prefix("/api/")?.trim_end_matches('/').split('/').collect();
    Some(match parts[..] {
        ["folders"] | ["folders", _] => ("folders", ""),
        ["datasources"] | ["datasources", "uid" | "name", _] => ("datasources", ""),
        ["teams", "search"] => ("teams", "teams"),
        ["teams", _] | ["user", "teams"] | ["users", _, "teams"] => ("teams", ""),
        ["serviceaccounts", "search"] => ("serviceaccounts", "serviceAccounts"),
        ["serviceaccounts", _] => ("serviceaccounts", ""),
        ["org", "users"] | ["orgs", _, "users"] => ("org.users", ""),
        ["org", "users", "search"] | ["orgs", _, "users", "search"] => ("org.users", "orgUsers"),
        ["users", "search"] => ("users", "users"),
        ["user"] | ["users"] | ["users", _] => ("users", ""),
        _ => return None,
    })
}

/// What a level of 1 (view), 2 (edit) or 4 (admin) allows, each with all that is below it.
fn actions(kind: &str) -> [(i32, &'static [&'static str]); 3] {
    let (view, edit, admin): (&[_], &[_], &[_]) = match kind {
        "folders" => (
            &["folders:read", "dashboards:read", "alert.rules:read"],
            &[
                "folders:write",
                "folders:create",
                "folders:delete",
                "dashboards:create",
                "dashboards:write",
                "dashboards:delete",
                "alert.rules:create",
                "alert.rules:write",
                "alert.rules:delete",
            ],
            &["folders.permissions:read", "folders.permissions:write"],
        ),
        "datasources" => (
            &["datasources:read", "datasources:query"],
            &["datasources:write", "datasources:delete"],
            &["datasources.permissions:read", "datasources.permissions:write"],
        ),
        "teams" => (
            &["teams:read"],
            &[],
            &[
                "teams:write",
                "teams:delete",
                "teams.permissions:read",
                "teams.permissions:write",
                "teams.roles:read",
            ],
        ),
        "serviceaccounts" => (
            &["serviceaccounts:read"],
            &["serviceaccounts:write", "serviceaccounts:delete"],
            &["serviceaccounts.permissions:read", "serviceaccounts.permissions:write"],
        ),
        "org.users" => (
            &["org.users:read"],
            &[],
            &["org.users:add", "org.users:write", "org.users:remove"],
        ),
        _ => (
            &["users:read"],
            &[],
            &["users:write", "users:delete", "users:disable", "users:enable"],
        ),
    };
    [(1, view), (2, edit), (4, admin)]
}

async fn describe(state: &AppState, me: &Session, kind: &str, list: &str, answer: &mut Value) -> sqlx::Result<()> {
    let found = if list.is_empty() { answer } else { &mut answer[list] };
    let mut items: Vec<&mut Value> = match found {
        Value::Array(items) => items.iter_mut().collect(),
        one => vec![one],
    };
    items.retain(|item| item["id"].is_i64());
    let ids: Vec<i64> = items.iter().filter_map(|item| item["id"].as_i64()).collect();
    let levels: Vec<(i64, i32)> = sqlx::query_as(
        "SELECT id, CASE $5 WHEN 'folders' THEN access_level(NULL, id, $2, $3)
             ELSE resource_level($4, $5, id, $2, $3) END FROM unnest($1::bigint[]) id",
    )
    .bind(ids)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(me.org_id)
    .bind(kind)
    .fetch_all(&state.pool)
    .await?;
    let levels: BTreeMap<i64, i32> = levels.into_iter().collect();
    for item in items {
        let id = item["id"].as_i64().unwrap_or_default();
        let level = match kind {
            "users" => i32::from(me.is_admin) * 4,
            // A Viewer writes nothing in a folder, whatever its list says.
            "folders" if me.require_editor().is_err() => 1,
            _ => levels.get(&id).copied().unwrap_or(0),
        };
        // An admin of the team itself. What is in the answer may be read.
        let own = item["permission"].as_i64().unwrap_or(0) as i32;
        let level = level.max(own).max(1);
        let held = actions(kind).into_iter().filter(|(needs, _)| *needs <= level);
        let held: BTreeMap<&str, bool> = held.flat_map(|(_, names)| names).map(|name| (*name, true)).collect();
        item["accessControl"] = json!(held);
    }
    Ok(())
}

pub async fn add(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let query = request.uri().query().unwrap_or_default();
    let asked = request.method() == Method::GET && query.split('&').any(|pair| pair == "accesscontrol=true");
    let Some((kind, list)) = kind(request.uri().path()).filter(|_| asked) else {
        return next.run(request).await;
    };
    let (mut parts, body) = request.into_parts();
    let me = Session::from_request_parts(&mut parts, &state).await;
    let response = next.run(Request::from_parts(parts, body)).await;
    let (Ok(me), true) = (me, response.status().is_success()) else {
        return response;
    };
    let (mut head, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut answer) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(head, Body::from(bytes));
    };
    if let Err(error) = describe(&state, &me, kind, list, &mut answer).await {
        return Error::from(error).into_response();
    }
    head.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(head, Body::from(answer.to_string()))
}
