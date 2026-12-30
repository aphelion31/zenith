//! Kinds an org declares for itself: an API groups kinds, a kind has a schema for its `spec`, and
//! its objects are listed, read, created, replaced and deleted under /api/custom/apis. Admins
//! declare and change declarations, Editors write objects, everyone in the org reads. Names stand
//! in addresses, so a declaration keeps its name.
//! Dependencies: session, schema. Main functions: router. Side effects: Database.

mod schema;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppState, error::Error, session::Session};

const MAX_APIS: i64 = 20;
const MAX_KINDS: i64 = 20;
const MAX_OBJECTS: i64 = 1000;
/// Bytes of a schema, and of the spec of one object.
const MAX_SCHEMA: usize = 32_768;
const MAX_SPEC: usize = 65_536;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/custom/apis", get(apis).post(declare_api))
        .route("/api/custom/apis/{api}", put(change_api).delete(drop_api))
        .route("/api/custom/apis/{api}/kinds", get(kinds).post(declare_kind))
        .route(
            "/api/custom/apis/{api}/kinds/{resource}",
            put(change_kind).delete(drop_kind),
        )
        .route("/api/custom/apis/{api}/{resource}", get(list).post(create))
        .route(
            "/api/custom/apis/{api}/{resource}/{name}",
            get(read).put(replace).delete(remove),
        )
}

pub(crate) type Answer = Result<Json<Value>, Error>;

fn refused(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn missing() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Not found")
}

fn conflict(message: &'static str) -> Error {
    Error::new(StatusCode::CONFLICT, message)
}

/// Names stand in addresses. `kinds` is taken by the list of kinds.
fn name(given: &str) -> Result<&str, Error> {
    let fits = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if given.is_empty() || given.len() > 63 || !given.chars().all(fits) || given == "kinds" {
        return Err(refused(
            "A name is 1 to 63 lower case letters, digits or -, and not kinds",
        ));
    }
    Ok(given)
}

fn room(used: i64, most: i64) -> Result<(), Error> {
    if used >= most {
        return Err(Error::new(StatusCode::FORBIDDEN, "The limit of this is reached"));
    }
    Ok(())
}

/// Declaring is for the org's Admins.
pub(crate) fn require_org_admin(me: &Session) -> Result<(), Error> {
    if me.org_role == "Admin" || me.is_admin {
        return Ok(());
    }
    Err(Error::new(StatusCode::FORBIDDEN, "Only an org Admin can do this"))
}

#[derive(Deserialize)]
pub(crate) struct Api {
    name: String,
    title: String,
    #[serde(default)]
    description: String,
}

pub(crate) async fn apis(me: Session, State(pool): State<PgPool>) -> Answer {
    let found = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('name', name, 'title', title, 'description', description)
                                   ORDER BY name), '[]')
         FROM custom_api WHERE org_id = $1",
    )
    .bind(me.org_id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

fn titled<'a>(title: &'a str, description: &str) -> Result<&'a str, Error> {
    let title = title.trim();
    if title.is_empty() || title.len() > 190 || description.len() > 2000 {
        return Err(refused("A title is 1 to 190 characters and a description at most 2000"));
    }
    Ok(title)
}

pub(crate) async fn declare_api(me: Session, State(pool): State<PgPool>, Json(api): Json<Api>) -> Answer {
    require_org_admin(&me)?;
    let title = titled(&api.title, &api.description)?;
    let used = sqlx::query_scalar("SELECT count(*) FROM custom_api WHERE org_id = $1")
        .bind(me.org_id)
        .fetch_one(&pool)
        .await?;
    // ponytail: counted, then inserted. Two at the same moment can pass the limit by one.
    room(used, MAX_APIS)?;
    let done = sqlx::query(
        "INSERT INTO custom_api (org_id, name, title, description) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(name(&api.name)?)
    .bind(title)
    .bind(&api.description)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(conflict("There is an API of that name"));
    }
    Ok(Json(json!({ "name": api.name })))
}

#[derive(Deserialize)]
pub(crate) struct ApiChange {
    title: String,
    #[serde(default)]
    description: String,
}

pub(crate) async fn change_api(
    me: Session,
    State(pool): State<PgPool>,
    Path(api): Path<String>,
    Json(new): Json<ApiChange>,
) -> Answer {
    require_org_admin(&me)?;
    let title = titled(&new.title, &new.description)?;
    let done = sqlx::query("UPDATE custom_api SET title = $3, description = $4 WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(&api)
        .bind(title)
        .bind(&new.description)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(missing());
    }
    Ok(Json(json!({ "name": api })))
}

pub(crate) async fn drop_api(me: Session, State(pool): State<PgPool>, Path(api): Path<String>) -> Answer {
    require_org_admin(&me)?;
    let done = sqlx::query(
        "DELETE FROM custom_api a WHERE org_id = $1 AND name = $2
             AND NOT EXISTS (SELECT 1 FROM custom_kind k WHERE k.org_id = a.org_id AND k.api = a.name)",
    )
    .bind(me.org_id)
    .bind(&api)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(conflict("It does not exist, or still has kinds"));
    }
    Ok(Json(json!({ "message": "Deleted" })))
}

#[derive(Deserialize)]
pub(crate) struct Kind {
    kind: String,
    resource: String,
    /// The schema of `spec`.
    schema: Value,
}

pub(crate) async fn kinds(me: Session, State(pool): State<PgPool>, Path(api): Path<String>) -> Answer {
    let found = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('kind', kind, 'resource', resource, 'schema', schema)
                                   ORDER BY resource), '[]')
         FROM custom_kind WHERE org_id = $1 AND api = $2",
    )
    .bind(me.org_id)
    .bind(api)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

pub(crate) async fn declare_kind(
    me: Session,
    State(pool): State<PgPool>,
    Path(api): Path<String>,
    Json(new): Json<Kind>,
) -> Answer {
    require_org_admin(&me)?;
    declarable(&new.kind, &new.schema)?;
    let (known, used): (bool, i64) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM custom_api WHERE org_id = $1 AND name = $2),
             (SELECT count(*) FROM custom_kind WHERE org_id = $1 AND api = $2)",
    )
    .bind(me.org_id)
    .bind(&api)
    .fetch_one(&pool)
    .await?;
    if !known {
        return Err(missing());
    }
    room(used, MAX_KINDS)?;
    let done = sqlx::query(
        "INSERT INTO custom_kind (org_id, api, resource, kind, schema) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(&api)
    .bind(name(&new.resource)?)
    .bind(&new.kind)
    .bind(&new.schema)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(conflict("There is a kind of that resource name"));
    }
    Ok(Json(json!({ "resource": new.resource })))
}

/// Holds a declaration to what can be checked.
fn declarable(kind: &str, schema: &Value) -> Result<(), Error> {
    if kind.is_empty() || kind.len() > 63 || !kind.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(refused("A kind is 1 to 63 letters or digits"));
    }
    if schema.to_string().len() > MAX_SCHEMA {
        return Err(refused("The schema is too large"));
    }
    schema::supported(schema).map_err(refused)
}

#[derive(Deserialize)]
pub(crate) struct KindChange {
    kind: String,
    schema: Value,
}

/// A new schema is taken only when every stored object fits it, so that nothing goes unchecked.
pub(crate) async fn change_kind(
    me: Session,
    State(pool): State<PgPool>,
    Path((api, resource)): Path<(String, String)>,
    Json(new): Json<KindChange>,
) -> Answer {
    require_org_admin(&me)?;
    declarable(&new.kind, &new.schema)?;
    // ponytail: checked, then stored. An object written in between is checked against the old one.
    let specs: Vec<Value> =
        sqlx::query_scalar("SELECT spec FROM custom_object WHERE org_id = $1 AND api = $2 AND resource = $3")
            .bind(me.org_id)
            .bind(&api)
            .bind(&resource)
            .fetch_all(&pool)
            .await?;
    if specs.iter().any(|spec| schema::check(&new.schema, spec).is_err()) {
        return Err(conflict("A stored object does not fit this schema"));
    }
    let done =
        sqlx::query("UPDATE custom_kind SET kind = $4, schema = $5 WHERE org_id = $1 AND api = $2 AND resource = $3")
            .bind(me.org_id)
            .bind(api)
            .bind(&resource)
            .bind(&new.kind)
            .bind(&new.schema)
            .execute(&pool)
            .await?;
    if done.rows_affected() == 0 {
        return Err(missing());
    }
    Ok(Json(json!({ "resource": resource })))
}

pub(crate) async fn drop_kind(
    me: Session,
    State(pool): State<PgPool>,
    Path((api, resource)): Path<(String, String)>,
) -> Answer {
    require_org_admin(&me)?;
    let done = sqlx::query(
        "DELETE FROM custom_kind k WHERE org_id = $1 AND api = $2 AND resource = $3
             AND NOT EXISTS (SELECT 1 FROM custom_object o
                             WHERE o.org_id = k.org_id AND o.api = k.api AND o.resource = k.resource)",
    )
    .bind(me.org_id)
    .bind(api)
    .bind(resource)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(conflict("It does not exist, or still has objects"));
    }
    Ok(Json(json!({ "message": "Deleted" })))
}

/// The kind name and schema, or 404.
async fn declared(pool: &PgPool, me: &Session, api: &str, resource: &str) -> Result<(String, Value), Error> {
    sqlx::query_as("SELECT kind, schema FROM custom_kind WHERE org_id = $1 AND api = $2 AND resource = $3")
        .bind(me.org_id)
        .bind(api)
        .bind(resource)
        .fetch_optional(pool)
        .await?
        .ok_or_else(missing)
}

/// Holds a spec to its size and schema.
fn fits(schema: &Value, spec: &Value) -> Result<(), Error> {
    if spec.to_string().len() > MAX_SPEC {
        return Err(refused("The spec is too large"));
    }
    schema::check(schema, spec).map_err(refused)
}

#[derive(Deserialize)]
struct Object {
    #[serde(default)]
    name: String,
    spec: Value,
    /// The version that was read, needed to replace.
    #[serde(default)]
    version: i32,
}

async fn list(me: Session, State(pool): State<PgPool>, Path((api, resource)): Path<(String, String)>) -> Answer {
    let (kind, _) = declared(&pool, &me, &api, &resource).await?;
    let items: Value = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('name', name, 'version', version, 'spec', spec)
                                   ORDER BY name), '[]')
         FROM custom_object WHERE org_id = $1 AND api = $2 AND resource = $3",
    )
    .bind(me.org_id)
    .bind(api)
    .bind(resource)
    .fetch_one(&pool)
    .await?;
    Ok(Json(json!({ "kind": kind, "items": items })))
}

async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path((api, resource)): Path<(String, String)>,
    Json(new): Json<Object>,
) -> Answer {
    me.require_editor()?;
    let (_, schema) = declared(&pool, &me, &api, &resource).await?;
    fits(&schema, &new.spec)?;
    let used =
        sqlx::query_scalar("SELECT count(*) FROM custom_object WHERE org_id = $1 AND api = $2 AND resource = $3")
            .bind(me.org_id)
            .bind(&api)
            .bind(&resource)
            .fetch_one(&pool)
            .await?;
    room(used, MAX_OBJECTS)?;
    let done = sqlx::query(
        "INSERT INTO custom_object (org_id, api, resource, name, spec) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(&api)
    .bind(&resource)
    .bind(name(&new.name)?)
    .bind(&new.spec)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(conflict("There is an object of that name"));
    }
    Ok(Json(json!({ "name": new.name, "version": 1 })))
}

type One = Path<(String, String, String)>;

async fn read(me: Session, State(pool): State<PgPool>, Path((api, resource, name)): One) -> Answer {
    let (kind, _) = declared(&pool, &me, &api, &resource).await?;
    let (version, spec): (i32, Value) = sqlx::query_as(
        "SELECT version, spec FROM custom_object WHERE org_id = $1 AND api = $2 AND resource = $3 AND name = $4",
    )
    .bind(me.org_id)
    .bind(api)
    .bind(resource)
    .bind(&name)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(missing)?;
    Ok(Json(
        json!({ "kind": kind, "name": name, "version": version, "spec": spec }),
    ))
}

async fn replace(
    me: Session,
    State(pool): State<PgPool>,
    Path((api, resource, name)): One,
    Json(new): Json<Object>,
) -> Answer {
    me.require_editor()?;
    let (_, schema) = declared(&pool, &me, &api, &resource).await?;
    fits(&schema, &new.spec)?;
    let version: Option<i32> = sqlx::query_scalar(
        "UPDATE custom_object SET spec = $5, version = version + 1, updated_at = now()
         WHERE org_id = $1 AND api = $2 AND resource = $3 AND name = $4 AND version = $6 RETURNING version",
    )
    .bind(me.org_id)
    .bind(api)
    .bind(resource)
    .bind(&name)
    .bind(&new.spec)
    .bind(new.version)
    .fetch_optional(&pool)
    .await?;
    let version = version.ok_or(Error::new(
        StatusCode::PRECONDITION_FAILED,
        "It was changed by someone else, or is gone",
    ))?;
    Ok(Json(json!({ "name": name, "version": version })))
}

async fn remove(me: Session, State(pool): State<PgPool>, Path((api, resource, name)): One) -> Answer {
    me.require_editor()?;
    let done = sqlx::query("DELETE FROM custom_object WHERE org_id = $1 AND api = $2 AND resource = $3 AND name = $4")
        .bind(me.org_id)
        .bind(api)
        .bind(resource)
        .bind(name)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(missing());
    }
    Ok(Json(json!({ "message": "Deleted" })))
}

#[cfg(test)]
mod tests;
