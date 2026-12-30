//! The repositories page of an org Admin: add, read now, remove.
//! Dependencies: git_sync.
//! Main functions: router. Side effects: Changes go through git_sync, which checks permissions.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{AppState, error::Error, git_sync, session::Session, sso::Secret};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/git-sync", get(list).post(change))
        .route("/admin/git-connections/oauth-callback", get(authorized))
        .merge(pages::router())
}

#[derive(Template)]
#[template(path = "git_sync.html")]
struct Page {
    shell: Shell,
    repositories: Vec<git_sync::Repository>,
    error: String,
}

async fn shown(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let repositories = match git_sync::list(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    let error = refused.map_or_else(String::new, |e| e.to_string());
    page(
        status,
        &Page {
            shell,
            repositories,
            error,
        },
    )
}

async fn list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    match open(&base, &pool, me, "admin").await {
        Ok((shell, me)) => shown(base, shell, me, pool, None).await,
        Err(status) => problem(base, status),
    }
}

/// The Git host sends the person here after they allowed an OAuth connection.
async fn authorized(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
    me: Result<Session, Error>,
    Query(back): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| back.get(name).map(String::as_str).unwrap_or_default();
    match git_sync::connections::authorized(&pool, &me, &secret, field("code"), field("state")).await {
        Ok(()) => Redirect::to(&base.url("/admin/git-sync")).into_response(),
        Err(error) => shown(base, shell, me, pool, Some(error)).await,
    }
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| form.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
    let id = field("id").parse::<i64>().unwrap_or_default();
    let done = match field("action").as_str() {
        "sync" => git_sync::sync_now(&pool, &me, id).await,
        "remove" => git_sync::remove(&pool, &me, id).await,
        _ => {
            let new = git_sync::New {
                url: field("url"),
                token: field("token"),
                path: field("path"),
                folder: field("folder"),
                interval_minutes: field("minutes").parse().unwrap_or_default(),
                kind: field("kind"),
                branch: field("branch"),
            };
            git_sync::add(&pool, &me, new).await
        }
    };
    match done {
        Ok(()) => Redirect::to(&base.url("/admin/git-sync")).into_response(),
        Err(error) => shown(base, shell, me, pool, Some(error)).await,
    }
}

mod pages;
#[cfg(test)]
mod tests;
