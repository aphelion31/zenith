//! The page where an Admin says which labels and annotations every alert rule needs.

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
use crate::{alerting::requirements, error::Error, session::Session};

#[derive(Template)]
#[template(path = "alerting_requirements.html")]
struct View {
    shell: Shell,
    labels: String,
    annotations: String,
}

pub(super) async fn page_of(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    if let Err(error) = me.require_org_admin() {
        return problem(base, error.status());
    }
    match requirements::read(&pool, me.org_id).await {
        Ok((labels, annotations)) => page(
            StatusCode::OK,
            &View {
                shell,
                labels: labels.join(", "),
                annotations: annotations.join(", "),
            },
        ),
        Err(error) => problem(base, Error::from(error).status()),
    }
}

pub(super) async fn save(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match open(&base, &pool, me, "alerts").await {
        Ok((_, me)) => me,
        Err(status) => return problem(base, status),
    };
    if let Err(error) = me.require_org_admin() {
        return problem(base, error.status());
    }
    let names = |field: &str| {
        let typed = form.get(field).map(String::as_str).unwrap_or_default();
        typed
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    };
    match requirements::save(&pool, me.org_id, (names("labels"), names("annotations"))).await {
        Ok(()) => Redirect::to(&base.url("/alerting/requirements")).into_response(),
        Err(error) => problem(base, Error::from(error).status()),
    }
}
