//! Pages that list, declare, change and remove custom APIs and their kinds, for an org Admin.
//! Dependencies: custom (API handlers). Main functions: router.
//! Side effects: Changes go through those handlers, which check permissions.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{AppState, custom, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/custom", get(list).post(add_api))
        .route("/admin/custom/{api}", get(one_api).post(change_api))
        .route("/admin/custom/{api}/{resource}", get(one_kind).post(change_kind))
}

type Posted = Form<HashMap<String, String>>;
type Me = Result<Session, Error>;

#[derive(Deserialize)]
struct Api {
    name: String,
    title: String,
    description: String,
}

#[derive(Deserialize)]
struct Kind {
    kind: String,
    resource: String,
    schema: Value,
}

#[derive(Template)]
#[template(path = "custom_apis.html")]
struct List {
    shell: Shell,
    apis: Vec<Api>,
    /// What was typed into the form of a refused declaration.
    name: String,
    title: String,
    description: String,
    error: String,
}

#[derive(Template)]
#[template(path = "custom_api.html")]
struct ApiPage {
    shell: Shell,
    api: Api,
    kinds: Vec<Kind>,
    /// What was typed into the form of a refused declaration.
    kind: String,
    resource: String,
    schema: String,
    error: String,
}

#[derive(Template)]
#[template(path = "custom_kind.html")]
struct KindPage {
    shell: Shell,
    api: String,
    resource: String,
    kind: String,
    schema: String,
    error: String,
}

fn read<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The form is not complete"))
}

fn field<'a>(form: &'a HashMap<String, String>, name: &str) -> &'a str {
    form.get(name).map(|v| v.trim()).unwrap_or_default()
}

/// The typed schema as the API takes it.
fn parsed(typed: &str) -> Result<Value, Error> {
    serde_json::from_str(typed).map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The schema is not JSON"))
}

/// A removal needs its box ticked, so one stray click deletes nothing.
fn confirmed(form: &HashMap<String, String>) -> Result<(), Error> {
    if form.contains_key("confirm") {
        return Ok(());
    }
    Err(Error::new(
        StatusCode::BAD_REQUEST,
        "Tick the box to confirm the removal",
    ))
}

/// The page shell and session of an org Admin.
async fn admin(base: &Base, pool: &PgPool, me: Me) -> Result<(Shell, Session), StatusCode> {
    let (shell, me) = open(base, pool, me, "admin").await?;
    custom::require_org_admin(&me).map_err(|e| e.status())?;
    Ok((shell, me))
}

macro_rules! admin {
    ($base:ident, $pool:ident, $me:ident) => {
        match admin(&$base, &$pool, $me).await {
            Ok(opened) => opened,
            Err(status) => return problem($base, status),
        }
    };
}

async fn apis(me: &Session, pool: &PgPool) -> Result<Vec<Api>, Error> {
    let Json(found) = custom::apis(me.clone(), State(pool.clone())).await?;
    read(found)
}

async fn kinds(me: &Session, pool: &PgPool, api: &str) -> Result<Vec<Kind>, Error> {
    let Json(found) = custom::kinds(me.clone(), State(pool.clone()), Path(api.to_owned())).await?;
    read(found)
}

fn status(refused: Option<&Error>) -> StatusCode {
    refused.map_or(StatusCode::OK, Error::status)
}

async fn list_page(
    base: Base,
    pool: PgPool,
    me: Session,
    shell: Shell,
    form: HashMap<String, String>,
    refused: Option<Error>,
) -> Response {
    let apis = match apis(&me, &pool).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let typed = |name: &str| field(&form, name).to_owned();
    page(
        status(refused.as_ref()),
        &List {
            shell,
            apis,
            name: typed("name"),
            title: typed("title"),
            description: typed("description"),
            error: refused.map(|e| e.to_string()).unwrap_or_default(),
        },
    )
}

async fn list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = admin!(base, pool, me);
    list_page(base, pool, me, shell, HashMap::new(), None).await
}

async fn add_api(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me, Form(form): Posted) -> Response {
    let (shell, me) = admin!(base, pool, me);
    let added = async {
        let new = read(json!({ "name": field(&form, "name"), "title": field(&form, "title"),
            "description": field(&form, "description") }))?;
        custom::declare_api(me.clone(), State(pool.clone()), Json(new)).await
    };
    match added.await {
        // A declared name is letters, digits and dashes, so it needs no escaping.
        Ok(_) => Redirect::to(&base.url(&format!("/admin/custom/{}", field(&form, "name")))).into_response(),
        Err(error) => list_page(base, pool, me, shell, form, Some(error)).await,
    }
}

async fn api_page(
    base: Base,
    pool: PgPool,
    me: Session,
    shell: Shell,
    name: String,
    form: HashMap<String, String>,
    refused: Option<Error>,
) -> Response {
    let found = async { Ok::<_, Error>((apis(&me, &pool).await?, kinds(&me, &pool, &name).await?)) };
    let (apis, kinds) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let Some(mut api) = apis.into_iter().find(|api| api.name == name) else {
        return problem(base, StatusCode::NOT_FOUND);
    };
    // A refused change keeps what was typed.
    let action = field(&form, "action");
    if action == "save" {
        api.title = field(&form, "title").to_owned();
        api.description = field(&form, "description").to_owned();
    }
    let typed = |name: &str| field(&form, name).to_owned();
    let schema = match typed("schema") {
        schema if schema.is_empty() => "{\n  \"type\": \"object\"\n}".to_owned(),
        schema => schema,
    };
    page(
        status(refused.as_ref()),
        &ApiPage {
            shell,
            api,
            kinds,
            kind: typed("kind"),
            resource: typed("resource"),
            schema,
            error: refused.map(|e| e.to_string()).unwrap_or_default(),
        },
    )
}

async fn one_api(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(name): Path<String>,
) -> Response {
    let (shell, me) = admin!(base, pool, me);
    api_page(base, pool, me, shell, name, HashMap::new(), None).await
}

/// Where to go after the change.
async fn edit_api(me: Session, pool: PgPool, name: &str, form: &HashMap<String, String>) -> Result<String, Error> {
    let pool = State(pool);
    let here = format!("/admin/custom/{name}");
    let path = Path(name.to_owned());
    match field(form, "action") {
        "delete" => {
            confirmed(form)?;
            let _ = custom::drop_api(me, pool, path).await?;
            return Ok("/admin/custom".into());
        }
        "kind" => {
            let new = read(
                json!({ "kind": field(form, "kind"), "resource": field(form, "resource"),
                "schema": parsed(field(form, "schema"))? }),
            )?;
            let _ = custom::declare_kind(me, pool, path, Json(new)).await?;
        }
        _ => {
            let new = read(json!({ "title": field(form, "title"), "description": field(form, "description") }))?;
            let _ = custom::change_api(me, pool, path, Json(new)).await?;
        }
    }
    Ok(here)
}

async fn change_api(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(name): Path<String>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = admin!(base, pool, me);
    match edit_api(me.clone(), pool.clone(), &name, &form).await {
        Ok(to) => Redirect::to(&base.url(&to)).into_response(),
        Err(error) => api_page(base, pool, me, shell, name, form, Some(error)).await,
    }
}

async fn kind_page(
    base: Base,
    pool: PgPool,
    me: Session,
    shell: Shell,
    (api, resource): (String, String),
    form: HashMap<String, String>,
    refused: Option<Error>,
) -> Response {
    let found = match kinds(&me, &pool, &api).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let Some(found) = found.into_iter().find(|kind| kind.resource == resource) else {
        return problem(base, StatusCode::NOT_FOUND);
    };
    // A refused change keeps what was typed.
    let (kind, schema) = match field(&form, "action") {
        "save" => (field(&form, "kind").to_owned(), field(&form, "schema").to_owned()),
        _ => (
            found.kind,
            serde_json::to_string_pretty(&found.schema).unwrap_or_default(),
        ),
    };
    page(
        status(refused.as_ref()),
        &KindPage {
            shell,
            api,
            resource,
            kind,
            schema,
            error: refused.map(|e| e.to_string()).unwrap_or_default(),
        },
    )
}

async fn one_kind(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(at): Path<(String, String)>,
) -> Response {
    let (shell, me) = admin!(base, pool, me);
    kind_page(base, pool, me, shell, at, HashMap::new(), None).await
}

async fn edit_kind(
    me: Session,
    pool: PgPool,
    at: (String, String),
    form: &HashMap<String, String>,
) -> Result<(), Error> {
    let pool = State(pool);
    if field(form, "action") == "delete" {
        confirmed(form)?;
        let _ = custom::drop_kind(me, pool, Path(at)).await?;
    } else {
        let new = read(json!({ "kind": field(form, "kind"), "schema": parsed(field(form, "schema"))? }))?;
        let _ = custom::change_kind(me, pool, Path(at), Json(new)).await?;
    }
    Ok(())
}

async fn change_kind(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(at): Path<(String, String)>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = admin!(base, pool, me);
    match edit_kind(me.clone(), pool.clone(), at.clone(), &form).await {
        Ok(()) => Redirect::to(&base.url(&format!("/admin/custom/{}", at.0))).into_response(),
        Err(error) => kind_page(base, pool, me, shell, at, form, Some(error)).await,
    }
}

#[cfg(test)]
mod tests;
