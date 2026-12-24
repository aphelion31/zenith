//! Keepers: external stores of secure values. One kind is built, HashiCorp Vault with its KV
//! version 2 engine over HTTP. The token is kept sealed and never returned.
//! Dependencies: data (guarded HTTP client, the key that seals), table secret_keeper.
//! Main functions: add, list, test, remove, read, write, erase, rotate. Side effects: calls Vault.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::{bad, plain_name};
use crate::{
    data::{Key, Secrets, http},
    error::Error,
    session::Session,
};

fn owner(org_id: i64, name: &str) -> String {
    format!("keeper:{org_id}:{name}")
}

fn unanswered() -> Error {
    Error::new(StatusCode::BAD_GATEWAY, "Vault did not do that")
}

/// A path in Vault: plain names between slashes, so that nothing leaves the mount.
fn plain_path(path: &str) -> bool {
    path.split('/')
        .all(|part| plain_name(part) && part != "." && part != "..")
}

pub(super) struct Keeper {
    url: String,
    mount: String,
    token: String,
}

impl Keeper {
    async fn ask(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value, Error> {
        let url = format!("{}/v1/{path}", self.url);
        let client = http::guarded_client(&url).await.map_err(|problem| {
            tracing::warn!(%problem, "reaching Vault");
            unanswered()
        })?;
        let mut request = client.request(method, &url).header("x-vault-token", &self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.map_err(|_| unanswered())?;
        if !response.status().is_success() {
            tracing::warn!(status = %response.status(), "Vault refused");
            return Err(unanswered());
        }
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        response.json().await.map_err(|_| unanswered())
    }

    /// `path` or `path#key`, the key being `value` when not named.
    pub(super) async fn read(&self, reference: &str) -> Result<String, Error> {
        let (path, key) = reference.split_once('#').unwrap_or((reference, "value"));
        if !plain_path(path) {
            return Err(bad("A reference is a path in the mount, then # and a key"));
        }
        let mut found = self
            .ask(Method::GET, &format!("{}/data/{path}", self.mount), None)
            .await?;
        match found["data"]["data"][key].take() {
            Value::String(value) if !value.is_empty() => Ok(value),
            _ => Err(bad("Vault has no text under that reference")),
        }
    }

    /// Where Zenith puts a value that was given to it.
    pub(super) fn own_path(org_id: i64, name: &str) -> String {
        format!("zenith/{org_id}/{name}")
    }

    pub(super) async fn write(&self, path: &str, value: &str) -> Result<(), Error> {
        let body = json!({ "data": { "value": value } });
        let path = format!("{}/data/{path}", self.mount);
        self.ask(Method::POST, &path, Some(body)).await.map(drop)
    }

    /// Every version of the secret at `path`.
    pub(super) async fn erase(&self, path: &str) -> Result<(), Error> {
        let path = format!("{}/metadata/{path}", self.mount);
        self.ask(Method::DELETE, &path, None).await.map(drop)
    }
}

pub(super) async fn open(pool: &PgPool, org_id: i64, name: &str) -> Result<Keeper, Error> {
    let (url, mount, sealed): (String, String, Vec<u8>) =
        sqlx::query_as("SELECT url, mount, token FROM secret_keeper WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .fetch_optional(pool)
            .await?
            .ok_or(bad("There is no keeper of that name"))?;
    let mut secrets = Key::from_env().open(&owner(org_id, name), &sealed)?;
    let token = secrets.remove("token").unwrap_or_default();
    Ok(Keeper { url, mount, token })
}

#[derive(Deserialize)]
pub(crate) struct New {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub url: String,
    /// Empty means `secret`, Vault's usual KV mount.
    #[serde(default)]
    pub mount: String,
    pub token: String,
}

pub(crate) async fn add(pool: &PgPool, me: &Session, new: New) -> Result<(), Error> {
    me.require_org_admin()?;
    let mount = match new.mount.trim_matches('/') {
        "" => "secret",
        mount => mount,
    };
    if !plain_name(&new.name) || !plain_path(mount) || new.token.is_empty() || new.description.len() > 200 {
        return Err(bad(
            "Give a name of letters, digits, dots, dashes or underscores, and a token",
        ));
    }
    let url = new.url.trim().trim_end_matches('/');
    let web = reqwest::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
    if !web || url.contains(['?', '#']) {
        return Err(bad("Give the http or https address of Vault"));
    }
    let secrets = Secrets::from([("token".to_owned(), new.token)]);
    let sealed = Key::from_env().seal(&owner(me.org_id, &new.name), &secrets)?;
    let done = sqlx::query(
        "INSERT INTO secret_keeper (org_id, name, description, url, mount, token)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(&new.name)
    .bind(&new.description)
    .bind(url)
    .bind(mount)
    .bind(sealed)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(StatusCode::CONFLICT, "That name is taken"));
    }
    Ok(())
}

#[derive(sqlx::FromRow, serde::Serialize)]
pub(crate) struct Listed {
    pub name: String,
    pub description: String,
    pub url: String,
    pub mount: String,
}

pub(crate) async fn list(pool: &PgPool, me: &Session) -> Result<Vec<Listed>, Error> {
    me.require_org_admin()?;
    let sql = "SELECT name, description, url, mount FROM secret_keeper WHERE org_id = $1 ORDER BY name";
    Ok(sqlx::query_as(sql).bind(me.org_id).fetch_all(pool).await?)
}

/// Whether Vault is reached and takes the token.
pub(crate) async fn test(pool: &PgPool, me: &Session, name: &str) -> Result<(), Error> {
    me.require_org_admin()?;
    let keeper = open(pool, me.org_id, name).await?;
    keeper.ask(Method::GET, "auth/token/lookup-self", None).await.map(drop)
}

/// A keeper's address cannot be changed, so its token is never sent anywhere else.
pub(crate) async fn remove(pool: &PgPool, me: &Session, name: &str) -> Result<(), Error> {
    me.require_org_admin()?;
    let used: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM secure_value WHERE org_id = $1 AND keeper = $2)")
        .bind(me.org_id)
        .bind(name)
        .fetch_one(pool)
        .await?;
    if used {
        return Err(Error::new(StatusCode::CONFLICT, "Secure values still use this keeper"));
    }
    let done = sqlx::query("DELETE FROM secret_keeper WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(name)
        .execute(pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(StatusCode::NOT_FOUND, "Keeper not found"));
    }
    Ok(())
}

pub(super) async fn list_api(me: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Listed>>, Error> {
    Ok(Json(list(&pool, &me).await?))
}

pub(super) async fn add_api(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<New>,
) -> Result<Json<Value>, Error> {
    let name = new.name.clone();
    add(&pool, &me, new).await?;
    Ok(Json(json!({ "name": name })))
}

pub(super) async fn test_api(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Json<Value>, Error> {
    test(&pool, &me, &name).await?;
    Ok(Json(json!({ "message": "Vault answered" })))
}

pub(super) async fn remove_api(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Json<Value>, Error> {
    remove(&pool, &me, &name).await?;
    Ok(Json(json!({ "message": "Keeper deleted" })))
}

/// Seals every token again, for `zenith rotate-key`.
pub(super) async fn rotate(tx: &mut PgConnection, current: &Key, next: &Key) -> Result<usize, Error> {
    let rows: Vec<(i64, String, Vec<u8>)> = sqlx::query_as("SELECT org_id, name, token FROM secret_keeper FOR UPDATE")
        .fetch_all(&mut *tx)
        .await?;
    for (org_id, name, sealed) in &rows {
        let owner = owner(*org_id, name);
        let sealed = next.seal(&owner, &current.open(&owner, sealed)?)?;
        sqlx::query("UPDATE secret_keeper SET token = $3 WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .bind(sealed)
            .execute(&mut *tx)
            .await?;
    }
    Ok(rows.len())
}
