//! Message templates that contact points can name.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, items, open, page, problem, text};
use crate::{alerting::templates, error::Error, session::Session};

#[derive(Template)]
#[template(path = "alerting_templates.html")]
struct List {
    shell: Shell,
    /// (name, address-safe name, body)
    templates: Vec<(String, String, String)>,
    can_edit: bool,
}

#[derive(Template)]
#[template(path = "alerting_template.html")]
struct Editor {
    shell: Shell,
    name: String,
    /// The name it is stored under, empty for a new one.
    stored: String,
    body: String,
    version: String,
    can_edit: bool,
    error: String,
}

async fn all(pool: &PgPool, me: &Session) -> Result<Value, Error> {
    let Json(found) = templates::list(me.clone(), State(pool.clone())).await?;
    Ok(found)
}

pub(super) async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let found = match all(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let templates = items(&found)
        .map(|t| {
            let name = text(&t["name"]);
            (name.clone(), super::encode(&name), text(&t["template"]))
        })
        .collect();
    let can_edit = me.require_editor().is_ok();
    page(
        StatusCode::OK,
        &List {
            shell,
            templates,
            can_edit,
        },
    )
}

pub(super) async fn form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let can_edit = me.require_editor().is_ok();
    let name = params.get("name").cloned().unwrap_or_default();
    let (mut body, mut version) = (String::new(), String::new());
    if name.is_empty() {
        if !can_edit {
            return problem(base, StatusCode::FORBIDDEN);
        }
    } else {
        let found = match all(&pool, &me).await {
            Ok(found) => found,
            Err(error) => return problem(base, error.status()),
        };
        let Some(one) = items(&found).find(|t| t["name"] == name.as_str()) else {
            return problem(base, StatusCode::NOT_FOUND);
        };
        (body, version) = (text(&one["template"]), text(&one["version"]));
    }
    page(
        StatusCode::OK,
        &Editor {
            shell,
            name: name.clone(),
            stored: name,
            body,
            version,
            can_edit,
            error: String::new(),
        },
    )
}

pub(super) async fn save(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let stored = field("stored");
    let name = if stored.is_empty() {
        field("name").trim().to_owned()
    } else {
        stored.clone()
    };
    // Browsers send line ends as CR LF.
    let body = field("body").replace("\r\n", "\n");
    let version = field("version");
    let taken = stored.is_empty()
        && match all(&pool, &me).await {
            Ok(found) => items(&found).any(|t| t["name"] == name.as_str()),
            Err(error) => return problem(base, error.status()),
        };
    let locked = crate::alerting::provenance::unlocked(&pool, me.org_id, "template", &name).await;
    let done = if let Err(error) = locked {
        Err(error)
    } else if taken {
        Err(Error::new(
            StatusCode::CONFLICT,
            "A template with this name exists already",
        ))
    } else {
        match serde_json::from_value(json!({ "template": body, "version": version })) {
            Ok(content) => templates::save(me, State(pool), Path(name.clone()), Json(content))
                .await
                .map(drop),
            Err(_) => return problem(base, StatusCode::BAD_REQUEST),
        }
    };
    match done {
        Ok(()) => Redirect::to(&base.url("/alerting/templates")).into_response(),
        Err(error) => page(
            error.status(),
            &Editor {
                shell,
                name,
                stored,
                body,
                version,
                can_edit: true,
                error: error.to_string(),
            },
        ),
    }
}

pub(super) async fn delete(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let name = params.get("name").cloned().unwrap_or_default();
    let done = match me {
        Ok(me) => match crate::alerting::provenance::unlocked(&pool, me.org_id, "template", &name).await {
            Ok(()) => templates::remove(me, State(pool), Path(name), Query(Default::default())).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    match done {
        Ok(_) => Redirect::to(&base.url("/alerting/templates")).into_response(),
        Err(error) => problem(base, error.status()),
    }
}
