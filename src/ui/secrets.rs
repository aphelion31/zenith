//! The secrets page of an org Admin: secure values and the keepers they may live in.
//! Dependencies: secure.
//! Main functions: router. Side effects: Changes go through secure, which checks permissions.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{
    AppState,
    error::Error,
    secure::{self, keepers},
    session::Session,
};

pub fn router() -> Router<AppState> {
    Router::new().route("/admin/secrets", get(list).post(change))
}

#[derive(Template)]
#[template(path = "secrets.html")]
struct Page {
    shell: Shell,
    values: Vec<secure::Listed>,
    keepers: Vec<keepers::Listed>,
    notice: &'static str,
    error: String,
}

async fn shown(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    notice: &'static str,
    refused: Option<Error>,
) -> Response {
    let values = match secure::list(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let keepers = match keepers::list(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    let error = refused.map_or_else(String::new, |e| e.to_string());
    page(
        status,
        &Page {
            shell,
            values,
            keepers,
            notice,
            error,
        },
    )
}

async fn list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    match open(&base, &pool, me, "admin").await {
        Ok((shell, me)) => shown(base, shell, me, pool, "", None).await,
        Err(status) => problem(base, status),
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
    // A value is taken as typed, spaces included.
    let value = || secure::New {
        name: field("name"),
        description: field("description"),
        value: form.get("value").cloned().unwrap_or_default(),
        keeper: field("keeper"),
        reference: field("reference"),
    };
    let name = field("name");
    let done = match field("action").as_str() {
        "add-value" => secure::add(&pool, &me, value()).await,
        "replace-value" => secure::replace(&pool, &me, &name, value()).await.map(drop),
        "remove-value" => secure::remove(&pool, &me, &name).await,
        "test-keeper" => match keepers::test(&pool, &me, &name).await {
            Ok(()) => return shown(base, shell, me, pool, "The keeper answered.", None).await,
            Err(error) => Err(error),
        },
        "remove-keeper" => keepers::remove(&pool, &me, &name).await,
        _ => {
            let new = keepers::New {
                kind: field("kind"),
                name,
                description: field("description"),
                url: field("url"),
                mount: field("mount"),
                token: field("token"),
                region: field("region"),
                access_key: field("access_key"),
                secret_key: field("secret_key"),
                role_arn: field("role_arn"),
                external_id: field("external_id"),
                kms_key_id: field("kms_key_id"),
            };
            keepers::add(&pool, &me, new).await
        }
    };
    match done {
        Ok(()) => Redirect::to(&base.url("/admin/secrets")).into_response(),
        Err(error) => shown(base, shell, me, pool, "", Some(error)).await,
    }
}

#[cfg(test)]
mod tests;
