//! The page that lists past notification settings and puts one back.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form,
    extract::State,
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{
    alerting::config_history::{self, Saved},
    error::Error,
    session::Session,
};

#[derive(Template)]
#[template(path = "alerting_config_history.html")]
struct View {
    shell: Shell,
    saved: Vec<Saved>,
    error: String,
}

async fn view(base: Base, pool: &PgPool, me: &Session, shell: Shell, refused: Option<Error>) -> Response {
    if let Err(error) = me.require_org_admin() {
        return problem(base, error.status());
    }
    match config_history::saved(pool, me.org_id).await {
        Ok(saved) => {
            let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
            let error = refused.map(|e| e.to_string()).unwrap_or_default();
            page(status, &View { shell, saved, error })
        }
        Err(error) => problem(base, Error::from(error).status()),
    }
}

pub(super) async fn page_of(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    match open(&base, &pool, me, "alerts").await {
        Ok((shell, me)) => view(base, &pool, &me, shell, None).await,
        Err(status) => problem(base, status),
    }
}

pub(super) async fn restore(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let id = form.get("id").and_then(|id| id.parse().ok()).unwrap_or_default();
    match config_history::restore(&pool, &me, id).await {
        Ok(()) => Redirect::to(&base.url("/alerting/config-history")).into_response(),
        Err(error) => view(base, &pool, &me, shell, Some(error)).await,
    }
}
