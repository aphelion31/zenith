//! Keepers: external stores of secure values: HashiCorp Vault with its KV version 2 engine, and
//! AWS Secrets Manager. Tokens and keys are kept sealed and never returned.
//! Dependencies: data (guarded HTTP client, the key that seals), table secret_keeper.
//! Main functions: add, list, test, remove, read, write, erase, rotate. Side effects: calls the store.

use crate::data::egress::Outgoing as _;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{FromRow as _, PgConnection, PgPool, Row as _};

use super::{aws::Aws, bad, plain_name};
use crate::{
    data::{Key, Secrets, http},
    error::Error,
    session::Session,
};

fn owner(org_id: i64, name: &str) -> String {
    format!("keeper:{org_id}:{name}")
}

pub(super) fn unanswered() -> Error {
    Error::new(StatusCode::BAD_GATEWAY, "The keeper did not do that")
}

/// A path in Vault: plain names between slashes, so that nothing leaves the mount.
fn plain_path(path: &str) -> bool {
    path.split('/')
        .all(|part| plain_name(part) && part != "." && part != "..")
}

pub(super) enum Keeper {
    Vault(Vault),
    Aws(Aws),
}

pub(super) struct Vault {
    url: String,
    mount: String,
    token: String,
}

impl Vault {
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
        let response = request.send_cleaned().await.map_err(|_| unanswered())?;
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

impl Keeper {
    /// Where Zenith puts a value that was given to it.
    pub(super) fn own_path(org_id: i64, name: &str) -> String {
        format!("zenith/{org_id}/{name}")
    }

    pub(super) async fn read(&self, reference: &str) -> Result<String, Error> {
        match self {
            Self::Vault(vault) => vault.read(reference).await,
            Self::Aws(aws) => aws.read(reference).await,
        }
    }

    pub(super) async fn write(&self, path: &str, value: &str) -> Result<(), Error> {
        match self {
            Self::Vault(vault) => vault.write(path, value).await,
            Self::Aws(aws) => aws.write(path, value).await,
        }
    }

    pub(super) async fn erase(&self, path: &str) -> Result<(), Error> {
        match self {
            Self::Vault(vault) => vault.erase(path).await,
            Self::Aws(aws) => aws.erase(path).await,
        }
    }
}

pub(super) async fn open(pool: &PgPool, org_id: i64, name: &str) -> Result<Keeper, Error> {
    let sql = "SELECT kind, mount, token, url, region, role_arn, external_id, kms_key_id
               FROM secret_keeper WHERE org_id = $1 AND name = $2";
    let row = sqlx::query(sql)
        .bind(org_id)
        .bind(name)
        .fetch_optional(pool)
        .await?
        .ok_or(bad("There is no keeper of that name"))?;
    let sealed: Vec<u8> = row.try_get("token")?;
    let mut secrets = Key::from_env().open(&owner(org_id, name), &sealed)?;
    let mut secret = |field: &str| secrets.remove(field).unwrap_or_default();
    if row.try_get::<String, _>("kind")? == "aws" {
        return Ok(Keeper::Aws(Aws {
            access_key: secret("access_key"),
            secret_key: secret("secret_key"),
            ..Aws::from_row(&row)?
        }));
    }
    Ok(Keeper::Vault(Vault {
        url: row.try_get("url")?,
        mount: row.try_get("mount")?,
        token: secret("token"),
    }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct New {
    /// `vault` when empty, or `aws`.
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub description: String,
    /// Vault's address. For AWS another endpoint than its own, usually empty.
    pub url: String,
    /// Empty means `secret`, Vault's usual KV mount.
    pub mount: String,
    pub token: String,
    pub region: String,
    #[serde(rename = "accessKey")]
    pub access_key: String,
    #[serde(rename = "secretKey")]
    pub secret_key: String,
    #[serde(rename = "assumeRoleArn")]
    pub role_arn: String,
    #[serde(rename = "externalId")]
    pub external_id: String,
    #[serde(rename = "kmsKeyId")]
    pub kms_key_id: String,
}

pub(crate) async fn add(pool: &PgPool, me: &Session, new: New) -> Result<(), Error> {
    me.require_org_admin()?;
    let kind = match new.kind.as_str() {
        "" | "vault" => "vault",
        "aws" => "aws",
        _ => return Err(bad("A keeper is vault or aws")),
    };
    if !plain_name(&new.name) || new.description.len() > 200 {
        return Err(bad("Give a name of letters, digits, dots, dashes or underscores"));
    }
    let url = new.url.trim().trim_end_matches('/');
    let web = reqwest::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
    let (mount, secrets) = if kind == "aws" {
        let region = !new.region.is_empty() && new.region.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !region || new.access_key.is_empty() || new.secret_key.is_empty() {
            return Err(bad("Give the region, the access key and the secret key"));
        }
        if !url.is_empty() && !web {
            return Err(bad("The endpoint is an http or https address, or empty"));
        }
        let keys = [
            ("access_key".to_owned(), new.access_key),
            ("secret_key".to_owned(), new.secret_key),
        ];
        ("", Secrets::from(keys))
    } else {
        let mount = match new.mount.trim_matches('/') {
            "" => "secret",
            mount => mount,
        };
        if !plain_path(mount) || new.token.is_empty() {
            return Err(bad("Give a token, and a mount of plain names"));
        }
        if !web || url.contains(['?', '#']) {
            return Err(bad("Give the http or https address of Vault"));
        }
        (mount, Secrets::from([("token".to_owned(), new.token)]))
    };
    let sealed = Key::from_env().seal(&owner(me.org_id, &new.name), &secrets)?;
    let done = sqlx::query(
        "INSERT INTO secret_keeper
             (org_id, name, description, url, mount, token, kind, region, role_arn, external_id, kms_key_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(&new.name)
    .bind(&new.description)
    .bind(url)
    .bind(mount)
    .bind(sealed)
    .bind(kind)
    .bind(&new.region)
    .bind(&new.role_arn)
    .bind(&new.external_id)
    .bind(&new.kms_key_id)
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
    pub kind: String,
    pub region: String,
}

pub(crate) async fn list(pool: &PgPool, me: &Session) -> Result<Vec<Listed>, Error> {
    me.require_org_admin()?;
    let sql = "SELECT name, description, url, mount, kind, region FROM secret_keeper WHERE org_id = $1 ORDER BY name";
    Ok(sqlx::query_as(sql).bind(me.org_id).fetch_all(pool).await?)
}

/// Whether the store is reached and takes the credentials.
pub(crate) async fn test(pool: &PgPool, me: &Session, name: &str) -> Result<(), Error> {
    me.require_org_admin()?;
    match open(pool, me.org_id, name).await? {
        Keeper::Vault(vault) => vault.ask(Method::GET, "auth/token/lookup-self", None).await.map(drop),
        Keeper::Aws(aws) => aws.test().await,
    }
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
    Ok(Json(json!({ "message": "The keeper answered" })))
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
