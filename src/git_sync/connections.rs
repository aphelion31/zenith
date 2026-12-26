//! Saved connections: a token kept once and used by repositories as `$connection:<name>`.
//! A connection has an address, and its token is only sent to repositories below it. The token is
//! typed in (`github`) or obtained at the Git host with OAuth (`githubOAuth`, `gitOAuth`).
//! Dependencies: git_sync (limits), data (the key that seals, guarded client), sso (signs the
//! OAuth state), table git_connection.
//! Main functions: resolve, rotate, list, create, remove, authorize, authorized. Side effects:
//! calls the token address of the Git host.

use crate::data::egress::Outgoing as _;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::{bad, limits, owner};
use crate::{
    data::{Key, Secrets, http},
    error::Error,
    session::Session,
    sso::Secret,
};

/// How a repository names a connection in place of a token.
pub(super) const REFERENCE: &str = "$connection:";

pub(super) fn sealed_for(org_id: i64, name: &str) -> String {
    format!("git-connection:{org_id}:{name}")
}

/// The token of `typed`: itself, or the token of the connection it names, for a repository at `url`.
pub(super) async fn resolve(pool: &PgPool, org_id: i64, typed: String, url: &str) -> Result<String, String> {
    let Some(name) = typed.strip_prefix(REFERENCE) else {
        return Ok(typed);
    };
    let found: Option<(String, Vec<u8>, String, Option<Value>)> =
        sqlx::query_as("SELECT url, token, kind, spec FROM git_connection WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .fetch_optional(pool)
            .await
            .map_err(|_| "The database did not answer")?;
    let (address, sealed, kind, spec) = found.ok_or("There is no connection of that name")?;
    // Compared after parsing, so that `..` cannot leave the address.
    let under = reqwest::Url::parse(url).is_ok_and(|url| url.as_str().starts_with(&format!("{address}/")));
    if !under {
        return Err("The connection is for another address".into());
    }
    let mut secrets = Key::from_env()
        .open(&sealed_for(org_id, name), &sealed)
        .map_err(|_| "The stored token cannot be read")?;
    // A GitHub App has no token of its own, one is made each time.
    if kind == "githubApp" {
        let spec = spec.unwrap_or_default();
        let id = |name: &str| spec["github"][name].as_str().unwrap_or_default().to_owned();
        let key = secrets.get("private_key").ok_or("The connection has no private key")?;
        return super::app::installation_token(&address, &id("appID"), &id("installationID"), key).await;
    }
    // Some hosts give tokens that end after a while, with another one to get the next.
    let due = secrets
        .get("expires")
        .and_then(|at| at.parse::<i64>().ok())
        .is_some_and(|at| at < chrono::Utc::now().timestamp() + 60);
    if due && let Some(refresh) = secrets.get("refresh").cloned() {
        let found = Host::of(pool, org_id, name).await.map_err(|_| "No such connection")?;
        let grant = [("grant_type", "refresh_token"), ("refresh_token", refresh.as_str())];
        found.exchange(&mut secrets, &grant).await?;
        found
            .keep(pool, org_id, name, &secrets)
            .await
            .map_err(|_| "The new token could not be stored")?;
    }
    secrets
        .remove("token")
        .ok_or_else(|| "The connection is not authorized at the Git host yet".into())
}

/// What an OAuth connection knows about its Git host.
#[derive(sqlx::FromRow)]
struct Host {
    client_id: String,
    authorize_url: String,
    token_url: String,
    scope: String,
    token: Vec<u8>,
}

impl Host {
    async fn of(pool: &PgPool, org_id: i64, name: &str) -> Result<Self, Error> {
        sqlx::query_as(
            "SELECT client_id, authorize_url, token_url, scope, token FROM git_connection
             WHERE org_id = $1 AND name = $2 AND client_id <> ''",
        )
        .bind(org_id)
        .bind(name)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Connection not found"))
    }

    /// Asks the token address, and puts what it answers into `secrets`.
    async fn exchange(&self, secrets: &mut Secrets, grant: &[(&str, &str)]) -> Result<(), String> {
        let refused = "The Git host did not give a token";
        let client = http::guarded_client(&self.token_url).await?;
        let secret = secrets.get("client_secret").cloned().unwrap_or_default();
        let mut form = grant.to_vec();
        form.extend([
            ("client_id", self.client_id.as_str()),
            ("client_secret", secret.as_str()),
        ]);
        let answer: Value = client
            .post(&self.token_url)
            .header("accept", "application/json")
            .form(&form)
            .send_cleaned()
            .await
            .map_err(|_| "The Git host was not reached")?
            .json()
            .await
            .map_err(|_| refused)?;
        let token = answer["access_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or(refused)?;
        secrets.insert("token".into(), token.to_owned());
        if let Some(refresh) = answer["refresh_token"].as_str() {
            secrets.insert("refresh".into(), refresh.to_owned());
        }
        match answer["expires_in"].as_i64() {
            Some(seconds) => {
                let at = chrono::Utc::now().timestamp().saturating_add(seconds);
                secrets.insert("expires".into(), at.to_string());
            }
            None => drop(secrets.remove("expires")),
        }
        Ok(())
    }

    async fn keep(&self, pool: &PgPool, org_id: i64, name: &str, secrets: &Secrets) -> Result<(), Error> {
        let sealed = Key::from_env().seal(&sealed_for(org_id, name), secrets)?;
        sqlx::query("UPDATE git_connection SET token = $3 WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .bind(sealed)
            .execute(pool)
            .await?;
        Ok(())
    }
}

/// Where the Git host sends the person back to.
async fn callback(pool: &PgPool) -> Result<String, Error> {
    let root = match crate::platform::stored(pool, "provisioning.public_root_url").await {
        Some(root) => root,
        None => crate::platform::stored(pool, "server.root_url")
            .await
            .ok_or(bad("Set ZENITH_SERVER_ROOT_URL to authorize at a Git host"))?,
    };
    Ok(format!(
        "{}/admin/git-connections/oauth-callback",
        root.trim_end_matches('/')
    ))
}

/// Ties an authorization to the person who began it, for one connection of one org.
fn state_of(secret: &Secret, me: &Session, name: &str) -> String {
    let tag = secret.tag(format!("git-oauth:{}:{}:{name}", me.org_id, me.account_id).as_bytes());
    format!("{}:{name}", hex::encode(tag))
}

/// The page of the Git host where the connection is authorized.
pub(super) async fn authorize(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
    Path(name): Path<String>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let host = Host::of(&pool, me.org_id, &name).await?;
    let mut url = reqwest::Url::parse(&host.authorize_url).map_err(|_| bad("The authorize address is not one"))?;
    let back = callback(&pool).await?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &host.client_id)
        .append_pair("redirect_uri", &back)
        .append_pair("state", &state_of(&secret, &me, &name));
    if !host.scope.is_empty() {
        url.query_pairs_mut().append_pair("scope", &host.scope);
    }
    Ok(Json(json!({ "url": url.as_str() })))
}

/// The Git host sent the person back with a code, which is traded for the token.
pub(crate) async fn authorized(
    pool: &PgPool,
    me: &Session,
    secret: &Secret,
    code: &str,
    state: &str,
) -> Result<(), Error> {
    me.require_org_admin()?;
    let wrong = || bad("This authorization was not started here. Start it again.");
    let name = state.split_once(':').map(|(_, name)| name).ok_or_else(wrong)?;
    if code.is_empty() || state_of(secret, me, name) != state {
        return Err(wrong());
    }
    let back = callback(pool).await?;
    exchange_code(pool, me.org_id, name, code, &back).await
}

/// Trades the code of an authorization that was checked to be the caller's for the token.
pub(super) async fn exchange_code(pool: &PgPool, org_id: i64, name: &str, code: &str, back: &str) -> Result<(), Error> {
    let host = Host::of(pool, org_id, name).await?;
    let mut secrets = Key::from_env().open(&sealed_for(org_id, name), &host.token)?;
    let grant = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", back),
    ];
    host.exchange(&mut secrets, &grant).await.map_err(|problem| {
        tracing::warn!(%problem, "authorizing at a Git host");
        Error::new(StatusCode::BAD_GATEWAY, "The Git host did not give a token")
    })?;
    host.keep(pool, org_id, name, &secrets).await
}

/// Names, types and addresses, never tokens.
pub(super) async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT name, kind, url FROM git_connection WHERE org_id = $1 ORDER BY name")
            .bind(me.org_id)
            .fetch_all(&pool)
            .await?;
    let rows = rows
        .into_iter()
        .map(|(name, kind, url)| json!({ "name": name, "type": kind, "url": url }));
    Ok(Json(rows.collect()))
}

#[derive(Deserialize)]
pub(super) struct New {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    url: String,
    /// For `github`.
    #[serde(default)]
    token: String,
    /// For the OAuth types: the application registered at the Git host.
    #[serde(default, rename = "clientId")]
    client_id: String,
    #[serde(default, rename = "clientSecret")]
    client_secret: String,
    /// Empty for `githubOAuth` means GitHub's own addresses on the host of `url`.
    #[serde(default, rename = "authorizeUrl")]
    authorize_url: String,
    #[serde(default, rename = "tokenUrl")]
    token_url: String,
    #[serde(default)]
    scope: String,
}

pub(super) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<New>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let types = limits(&pool).await?.connection_types;
    if !["github", "githubOAuth", "gitOAuth"].contains(&new.kind.as_str())
        || !types.split(['|', ',']).any(|allowed| allowed.trim() == new.kind)
    {
        return Err(bad("This server does not allow that type of connection"));
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    let oauth = new.kind != "github";
    let given = if oauth {
        !new.client_id.is_empty() && !new.client_secret.is_empty()
    } else {
        !new.token.is_empty()
    };
    if new.name.is_empty() || new.name.len() > 100 || !new.name.chars().all(plain) || !given {
        return Err(bad(
            "Give a name of letters, digits, dots, dashes or underscores, and the token or client",
        ));
    }
    let url = reqwest::Url::parse(&new.url).map_err(|_| bad("Give the address the token is for"))?;
    let github = |path: &str| url.join(path).map(String::from).unwrap_or_default();
    let (mut authorize_url, mut token_url, mut scope) = (new.authorize_url, new.token_url, new.scope);
    if new.kind == "githubOAuth" {
        for (address, path) in [
            (&mut authorize_url, "/login/oauth/authorize"),
            (&mut token_url, "/login/oauth/access_token"),
        ] {
            if address.is_empty() {
                *address = github(path);
            }
        }
        if scope.is_empty() {
            scope = "repo".into();
        }
    }
    let web = |address: &String| reqwest::Url::parse(address).is_ok_and(|a| matches!(a.scheme(), "http" | "https"));
    if oauth && !(web(&authorize_url) && web(&token_url)) {
        return Err(bad("Give the authorize and token addresses of the Git host"));
    }
    let url = url.as_str().trim_end_matches('/');
    let secrets = if oauth {
        Secrets::from([("client_secret".to_owned(), new.client_secret)])
    } else {
        Secrets::from([("token".to_owned(), new.token)])
    };
    let client_id = if oauth { new.client_id } else { String::new() };
    let sealed = Key::from_env().seal(&sealed_for(me.org_id, &new.name), &secrets)?;
    let done = sqlx::query(
        "INSERT INTO git_connection (org_id, name, kind, url, token, client_id, authorize_url, token_url, scope)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(&new.name)
    .bind(&new.kind)
    .bind(url)
    .bind(sealed)
    .bind(client_id)
    .bind(authorize_url)
    .bind(token_url)
    .bind(scope)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(StatusCode::CONFLICT, "That name is taken"));
    }
    Ok(Json(json!({ "name": new.name })))
}

pub(super) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let tokens: Vec<Vec<u8>> = sqlx::query_scalar("SELECT token FROM git_sync WHERE org_id = $1")
        .bind(me.org_id)
        .fetch_all(&pool)
        .await?;
    let reference = format!("{REFERENCE}{name}");
    let key = Key::from_env();
    for token in tokens {
        if key.open(&owner(me.org_id), &token)?.get("token") == Some(&reference) {
            return Err(Error::new(StatusCode::CONFLICT, "The connection is in use"));
        }
    }
    let done = sqlx::query("DELETE FROM git_connection WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(&name)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(StatusCode::NOT_FOUND, "Connection not found"));
    }
    Ok(Json(json!({ "message": "Connection deleted" })))
}

/// Seals the tokens of connections and repositories again, for `zenith rotate-key`.
pub(crate) async fn rotate(tx: &mut PgConnection, current: &Key, next: &Key) -> Result<usize, Error> {
    let connections: Vec<(i64, String, Vec<u8>)> =
        sqlx::query_as("SELECT org_id, name, token FROM git_connection FOR UPDATE")
            .fetch_all(&mut *tx)
            .await?;
    for (org_id, name, sealed) in &connections {
        let owner = sealed_for(*org_id, name);
        let sealed = next.seal(&owner, &current.open(&owner, sealed)?)?;
        sqlx::query("UPDATE git_connection SET token = $3 WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .bind(sealed)
            .execute(&mut *tx)
            .await?;
    }
    let repositories: Vec<(i64, i64, Vec<u8>)> = sqlx::query_as("SELECT id, org_id, token FROM git_sync FOR UPDATE")
        .fetch_all(&mut *tx)
        .await?;
    for (id, org_id, sealed) in &repositories {
        let owner = owner(*org_id);
        let sealed = next.seal(&owner, &current.open(&owner, sealed)?)?;
        sqlx::query("UPDATE git_sync SET token = $2 WHERE id = $1")
            .bind(id)
            .bind(sealed)
            .execute(&mut *tx)
            .await?;
    }
    Ok(connections.len() + repositories.len())
}
