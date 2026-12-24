//! Where alerts go: the own policies, external Alertmanagers, or both.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{
    alerting::{
        alertmanager_sync,
        external::{self, Configuration},
    },
    data::alertmanager::{self, Alertmanager},
    error::Error,
    session::Session,
};

#[derive(Template)]
#[template(path = "alerting_admin.html")]
struct Admin {
    shell: Shell,
    choice: String,
    alertmanagers: Vec<Alertmanager>,
    /// The data source whose settings are kept in step, and the last error.
    synced: (String, String),
}

async fn admin_of(base: &Base, pool: &PgPool, me: Result<Session, Error>) -> Result<(Shell, Session), StatusCode> {
    let (shell, me) = open(base, pool, me, "alerts").await?;
    me.require_org_admin().map_err(|e| e.status())?;
    Ok((shell, me))
}

pub(super) async fn page_of(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    let (shell, me) = match admin_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let found = async {
        let choice = external::choice(&pool, me.org_id).await?;
        let alertmanagers = alertmanager::list(&pool, me.org_id).await?;
        let synced = alertmanager_sync::read(&pool, me.org_id).await?.unwrap_or_default();
        Ok::<_, sqlx::Error>((choice, alertmanagers, synced))
    };
    match found.await {
        Ok((choice, alertmanagers, synced)) => page(
            StatusCode::OK,
            &Admin {
                shell,
                choice: choice.unwrap_or_else(|| "internal".into()),
                alertmanagers,
                synced,
            },
        ),
        Err(error) => problem(base, Error::from(error).status()),
    }
}

pub(super) async fn choose(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(mut form): Form<HashMap<String, String>>,
) -> Response {
    let me = match admin_of(&base, &pool, me).await {
        Ok((_, me)) => me,
        Err(status) => return problem(base, status),
    };
    let configuration = Configuration {
        choice: form.remove("choice"),
    };
    match external::save(me, State(pool), Json(configuration)).await {
        Ok(_) => Redirect::to(&base.url("/alerting/admin")).into_response(),
        Err(error) => problem(base, error.status()),
    }
}

pub(super) async fn keep(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match admin_of(&base, &pool, me).await {
        Ok((_, me)) => me,
        Err(status) => return problem(base, status),
    };
    let source = form.get("source").map(String::as_str).unwrap_or_default();
    match alertmanager_sync::set(&pool, &me, source).await {
        Ok(()) => Redirect::to(&base.url("/alerting/admin")).into_response(),
        Err(error) => problem(base, Error::from(error).status()),
    }
}

pub(super) async fn switch(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match admin_of(&base, &pool, me).await {
        Ok((_, me)) => me,
        Err(status) => return problem(base, status),
    };
    let uid = form.get("uid").map(String::as_str).unwrap_or_default();
    match alertmanager::set_receives(&pool, me.org_id, uid, form.contains_key("receives")).await {
        Ok(true) => Redirect::to(&base.url("/alerting/admin")).into_response(),
        Ok(false) => problem(base, StatusCode::NOT_FOUND),
        Err(error) => problem(base, Error::from(error).status()),
    }
}
