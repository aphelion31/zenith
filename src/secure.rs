//! Named secrets: written, never read back, and usable by data sources and contact points as
//! `$secret:<name>` in a secret field. A new value reaches everything that uses the name. A value
//! may live in an external keeper, which is read again every few minutes.
//! Dependencies: data (the key that seals), tables data_source, contact_point and secure_value.
//! Main functions: router, refer, add, replace, remove, run, rotate. Side effects: rewrites the
//! sealed credentials of users, and calls the keeper.

mod aws;
pub(crate) mod keepers;

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use crate::{
    AppState,
    alerting::contact_points,
    data::{Key, Secrets},
    error::Error,
    session::Session,
};

/// How a secret field names a secure value instead of holding the value.
const REFERENCE: &str = "$secret:";
/// Beside a field filled from a secure value, under the field's name with this end, is that name.
pub(crate) const MARK: &str = "$secret";

fn plain_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 190 && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn owner(org_id: i64, name: &str) -> String {
    format!("secure:{org_id}:{name}")
}

fn seal(key: &Key, org_id: i64, name: &str, value: &str) -> Result<Vec<u8>, Error> {
    key.seal(
        &owner(org_id, name),
        &Secrets::from([("value".to_owned(), value.to_owned())]),
    )
}

/// Fills the fields that name a secure value, and remembers the name for when the value changes.
/// Only an org Admin may name one: whoever does can send the value to an address they choose.
/// Fields carried over from `stored` unchanged stay tied to their name. Any mark a caller sent
/// itself is dropped.
pub(crate) async fn refer(pool: &PgPool, me: &Session, stored: &Secrets, secrets: &mut Secrets) -> Result<(), Error> {
    secrets.retain(|field, _| !field.ends_with(MARK));
    let mut marks = Secrets::new();
    for (field, value) in secrets.iter_mut() {
        let mark = format!("{field}{MARK}");
        if let Some(name) = value.strip_prefix(REFERENCE).map(str::to_owned) {
            me.require_org_admin()?;
            let sealed: Vec<u8> = sqlx::query_scalar("SELECT value FROM secure_value WHERE org_id = $1 AND name = $2")
                .bind(me.org_id)
                .bind(&name)
                .fetch_optional(pool)
                .await?
                .ok_or(bad("There is no secure value of that name"))?;
            let mut opened = Key::from_env().open(&owner(me.org_id, &name), &sealed)?;
            *value = opened.remove("value").unwrap_or_default();
            marks.insert(mark, name);
        } else if stored.get(field) == Some(value)
            && let Some(name) = stored.get(&mark)
        {
            marks.insert(mark, name.clone());
        }
    }
    secrets.extend(marks);
    Ok(())
}

/// Every data source and contact point of the org that uses `name`, as (is a data source, id,
/// seal owner, opened credentials).
async fn users(
    tx: &mut PgConnection,
    key: &Key,
    org_id: i64,
    name: &str,
) -> Result<Vec<(bool, i64, String, Secrets)>, Error> {
    let rows: Vec<(bool, i64, String, Vec<u8>)> = sqlx::query_as(
        "SELECT true, id, uid, secrets FROM data_source WHERE org_id = $1
         UNION ALL SELECT false, id, uid, secrets FROM contact_point WHERE org_id = $1",
    )
    .bind(org_id)
    .fetch_all(tx)
    .await?;
    let mut found = Vec::new();
    for (source, id, uid, sealed) in rows {
        let owner = if source {
            format!("{org_id}:{uid}")
        } else {
            contact_points::owner(org_id, &uid)
        };
        let secrets = key.open(&owner, &sealed)?;
        if secrets
            .iter()
            .any(|(field, used)| field.ends_with(MARK) && used == name)
        {
            found.push((source, id, owner, secrets));
        }
    }
    Ok(found)
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct New {
    pub name: String,
    pub description: String,
    /// What to keep: in Zenith, or written into the keeper. Empty when `reference` is given.
    pub value: String,
    /// The keeper the value lives in, empty for Zenith itself.
    pub keeper: String,
    /// Where the value already is in the keeper, as `path#key`.
    pub reference: String,
}

fn check(name: &str, new: &New) -> Result<(), Error> {
    if !plain_name(name) {
        return Err(bad("A name is 1 to 190 letters, digits, dots, dashes or underscores"));
    }
    if new.value.len() > 24_576 || new.description.len() > 200 || new.reference.len() > 1024 {
        return Err(bad("Give a value of at most 24576 bytes and a short description"));
    }
    if new.value.is_empty() == new.reference.is_empty() || new.keeper.is_empty() && !new.reference.is_empty() {
        return Err(bad("Give a value, or a keeper and where the value is in it"));
    }
    Ok(())
}

/// The value `new` stands for. A value given for a keeper is written there first.
async fn resolve(pool: &PgPool, org_id: i64, name: &str, new: &New) -> Result<String, Error> {
    if new.keeper.is_empty() {
        return Ok(new.value.clone());
    }
    let keeper = keepers::open(pool, org_id, &new.keeper).await?;
    if !new.reference.is_empty() {
        return keeper.read(&new.reference).await;
    }
    let path = keepers::Keeper::own_path(org_id, name);
    keeper.write(&path, &new.value).await?;
    Ok(new.value.clone())
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/secure-values", get(list_api).post(create_api))
        .route("/api/secure-values/{name}", put(replace_api).delete(remove_api))
        .route("/api/keepers", get(keepers::list_api).post(keepers::add_api))
        .route("/api/keepers/{name}", delete(keepers::remove_api))
        .route("/api/keepers/{name}/test", post(keepers::test_api))
}

#[derive(sqlx::FromRow, Serialize)]
pub(crate) struct Listed {
    pub name: String,
    pub description: String,
    pub version: i64,
    pub keeper: String,
    pub reference: String,
}

/// Names, descriptions, versions and where they live, never values.
pub(crate) async fn list(pool: &PgPool, me: &Session) -> Result<Vec<Listed>, Error> {
    me.require_org_admin()?;
    stored(pool, me.org_id).await
}

/// As `list`, for a caller that has checked the permission.
pub(crate) async fn stored(pool: &PgPool, org_id: i64) -> Result<Vec<Listed>, Error> {
    let sql = "SELECT name, description, version, keeper, reference FROM secure_value WHERE org_id = $1 ORDER BY name";
    Ok(sqlx::query_as(sql).bind(org_id).fetch_all(pool).await?)
}

async fn exists(pool: &PgPool, org_id: i64, name: &str) -> Result<bool, Error> {
    let sql = "SELECT EXISTS (SELECT 1 FROM secure_value WHERE org_id = $1 AND name = $2)";
    Ok(sqlx::query_scalar(sql).bind(org_id).bind(name).fetch_one(pool).await?)
}

pub(crate) async fn add(pool: &PgPool, me: &Session, new: New) -> Result<(), Error> {
    me.require_org_admin()?;
    create(pool, me.org_id, new).await
}

/// As `add`, for a caller that has checked the permission.
pub(crate) async fn create(pool: &PgPool, org_id: i64, new: New) -> Result<(), Error> {
    check(&new.name, &new)?;
    let taken = || Error::new(StatusCode::CONFLICT, "That name is taken");
    // Asked first, so that the keeper's copy of an existing value is not written over.
    if exists(pool, org_id, &new.name).await? {
        return Err(taken());
    }
    let value = resolve(pool, org_id, &new.name, &new).await?;
    let done = sqlx::query(
        "INSERT INTO secure_value (org_id, name, description, value, keeper, reference)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
    )
    .bind(org_id)
    .bind(&new.name)
    .bind(&new.description)
    .bind(seal(&Key::from_env(), org_id, &new.name, &value)?)
    .bind(&new.keeper)
    .bind(&new.reference)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(taken());
    }
    Ok(())
}

/// Writes `value` into everything that uses the name.
async fn spread(tx: &mut PgConnection, key: &Key, org_id: i64, name: &str, value: &str) -> Result<(), Error> {
    for (source, id, owner, mut secrets) in users(&mut *tx, key, org_id, name).await? {
        let fields: Vec<String> = secrets
            .iter()
            .filter(|(_, used)| *used == name)
            .filter_map(|(mark, _)| mark.strip_suffix(MARK).map(str::to_owned))
            .collect();
        for field in fields {
            secrets.insert(field, value.to_owned());
        }
        let sql = if source {
            "UPDATE data_source SET secrets = $2 WHERE id = $1"
        } else {
            "UPDATE contact_point SET secrets = $2 WHERE id = $1"
        };
        sqlx::query(sql)
            .bind(id)
            .bind(key.seal(&owner, &secrets)?)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

/// A new version of the value, written into everything that uses it. Returns the version.
pub(crate) async fn replace(pool: &PgPool, me: &Session, name: &str, new: New) -> Result<i64, Error> {
    me.require_org_admin()?;
    renew(pool, me.org_id, name, new).await
}

/// As `replace`, for a caller that has checked the permission.
pub(crate) async fn renew(pool: &PgPool, org_id: i64, name: &str, new: New) -> Result<i64, Error> {
    check(name, &new)?;
    let missing = || Error::new(StatusCode::NOT_FOUND, "Secure value not found");
    if !exists(pool, org_id, name).await? {
        return Err(missing());
    }
    let value = resolve(pool, org_id, name, &new).await?;
    let key = Key::from_env();
    let mut tx = pool.begin().await?;
    let version: i64 = sqlx::query_scalar(
        "UPDATE secure_value SET value = $3, description = $4, keeper = $5, reference = $6,
             version = version + 1, updated_at = now()
         WHERE org_id = $1 AND name = $2 RETURNING version",
    )
    .bind(org_id)
    .bind(name)
    .bind(seal(&key, org_id, name, &value)?)
    .bind(&new.description)
    .bind(&new.keeper)
    .bind(&new.reference)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(missing)?;
    spread(&mut tx, &key, org_id, name, &value).await?;
    tx.commit().await?;
    Ok(version)
}

/// A value Zenith wrote into a keeper is erased there too. One that was only referred to stays.
pub(crate) async fn remove(pool: &PgPool, me: &Session, name: &str) -> Result<(), Error> {
    me.require_org_admin()?;
    erase(pool, me.org_id, name).await
}

/// As `remove`, for a caller that has checked the permission.
pub(crate) async fn erase(pool: &PgPool, org_id: i64, name: &str) -> Result<(), Error> {
    let missing = || Error::new(StatusCode::NOT_FOUND, "Secure value not found");
    let mut tx = pool.begin().await?;
    if !users(&mut tx, &Key::from_env(), org_id, name).await?.is_empty() {
        return Err(Error::new(StatusCode::CONFLICT, "The secure value is in use"));
    }
    let (keeper, reference): (String, String) =
        sqlx::query_as("DELETE FROM secure_value WHERE org_id = $1 AND name = $2 RETURNING keeper, reference")
            .bind(org_id)
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(missing)?;
    if !keeper.is_empty() && reference.is_empty() {
        let keeper = keepers::open(pool, org_id, &keeper).await?;
        keeper.erase(&keepers::Keeper::own_path(org_id, name)).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Reads the values that live in a keeper again and passes on the ones that changed there.
async fn refresh(pool: &PgPool) -> Result<(), Error> {
    let rows: Vec<(i64, String, String, String, Vec<u8>)> =
        sqlx::query_as("SELECT org_id, name, keeper, reference, value FROM secure_value WHERE keeper <> ''")
            .fetch_all(pool)
            .await?;
    let key = Key::from_env();
    for (org_id, name, keeper, reference, sealed) in rows {
        let path = if reference.is_empty() {
            keepers::Keeper::own_path(org_id, &name)
        } else {
            reference
        };
        let read = match keepers::open(pool, org_id, &keeper).await {
            Ok(keeper) => keeper.read(&path).await,
            Err(error) => Err(error),
        };
        let value = match read {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, %name, "reading a secure value from its keeper");
                continue;
            }
        };
        if key.open(&owner(org_id, &name), &sealed)?.get("value") == Some(&value) {
            continue;
        }
        let mut tx = pool.begin().await?;
        sqlx::query(
            "UPDATE secure_value SET value = $3, version = version + 1, updated_at = now()
             WHERE org_id = $1 AND name = $2",
        )
        .bind(org_id)
        .bind(&name)
        .bind(seal(&key, org_id, &name, &value)?)
        .execute(&mut *tx)
        .await?;
        spread(&mut tx, &key, org_id, &name, &value).await?;
        tx.commit().await?;
    }
    Ok(())
}

pub async fn run(pool: PgPool) {
    let mut every = tokio::time::interval(Duration::from_secs(300));
    loop {
        every.tick().await;
        if let Err(error) = refresh(&pool).await {
            tracing::warn!(%error, "reading keepers");
        }
    }
}

async fn list_api(me: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Listed>>, Error> {
    Ok(Json(list(&pool, &me).await?))
}

async fn create_api(me: Session, State(pool): State<PgPool>, Json(new): Json<New>) -> Result<Json<Value>, Error> {
    let name = new.name.clone();
    add(&pool, &me, new).await?;
    Ok(Json(json!({ "name": name, "version": 1 })))
}

async fn replace_api(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Json(new): Json<New>,
) -> Result<Json<Value>, Error> {
    let version = replace(&pool, &me, &name, new).await?;
    Ok(Json(json!({ "name": name, "version": version })))
}

async fn remove_api(me: Session, State(pool): State<PgPool>, Path(name): Path<String>) -> Result<Json<Value>, Error> {
    remove(&pool, &me, &name).await?;
    Ok(Json(json!({ "message": "Secure value deleted" })))
}

/// Seals every value again, for `zenith rotate-key`.
pub(crate) async fn rotate(tx: &mut PgConnection, current: &Key, next: &Key) -> Result<usize, Error> {
    let rows: Vec<(i64, String, Vec<u8>)> = sqlx::query_as("SELECT org_id, name, value FROM secure_value FOR UPDATE")
        .fetch_all(&mut *tx)
        .await?;
    for (org_id, name, sealed) in &rows {
        let opened = current.open(&owner(*org_id, name), sealed)?;
        sqlx::query("UPDATE secure_value SET value = $3 WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .bind(next.seal(&owner(*org_id, name), &opened)?)
            .execute(&mut *tx)
            .await?;
    }
    Ok(rows.len() + keepers::rotate(tx, current, next).await?)
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;

    use super::*;
    use crate::access::testing::*;

    /// The password of the stored data source.
    async fn password(pool: &PgPool) -> String {
        let (uid, sealed): (String, Vec<u8>) = sqlx::query_as("SELECT uid, secrets FROM data_source")
            .fetch_one(pool)
            .await
            .unwrap();
        let mut secrets = Key::from_env().open(&format!("1:{uid}"), &sealed).unwrap();
        secrets.remove("password").unwrap_or_default()
    }

    type Stored = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>;

    /// Just enough of Vault's KV version 2 for one token.
    async fn vault(stored: Stored) -> String {
        use axum::{body::Bytes, http::HeaderMap, http::Method, http::Uri, response::IntoResponse as _};
        let answer = move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let mut stored = stored.lock().unwrap();
            let path = uri.path().to_owned();
            let reply = if headers.get("x-vault-token").is_none_or(|token| token != "root") {
                StatusCode::FORBIDDEN.into_response()
            } else if path == "/v1/auth/token/lookup-self" {
                Json(json!({})).into_response()
            } else if method == Method::POST {
                let body: Value = serde_json::from_slice(&body).unwrap();
                stored.insert(path, body["data"]["value"].as_str().unwrap().to_owned());
                Json(json!({})).into_response()
            } else if method == Method::DELETE {
                stored.remove(&path.replace("/metadata/", "/data/"));
                StatusCode::NO_CONTENT.into_response()
            } else {
                match stored.get(&path) {
                    Some(value) => Json(json!({ "data": { "data": { "value": value } } })).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            };
            std::future::ready(reply)
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    /// Secrets Manager and STS, as far as a keeper asks them.
    async fn secrets_manager(stored: Stored) -> String {
        use axum::{body::Bytes, http::HeaderMap, response::IntoResponse as _};
        let answer = move |headers: HeaderMap, body: Bytes| {
            let mut stored = stored.lock().unwrap();
            let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
            let (target, signed) = (header("x-amz-target"), header("authorization"));
            let reply = if target.is_empty() && signed.contains("Credential=AKIA/") {
                let keys = json!({ "AccessKeyId": "ROLE", "SecretAccessKey": "s", "SessionToken": "t" });
                Json(json!({ "AssumeRoleResponse": { "AssumeRoleResult": { "Credentials": keys } } })).into_response()
            } else if !signed.contains("Credential=ROLE/")
                || !signed.contains("/eu-west-1/secretsmanager/aws4_request")
                || header("x-amz-security-token") != "t"
            {
                StatusCode::FORBIDDEN.into_response()
            } else {
                let input: Value = serde_json::from_slice(&body).unwrap();
                let id = input["SecretId"]
                    .as_str()
                    .or(input["Name"].as_str())
                    .unwrap_or_default()
                    .to_owned();
                let text = input["SecretString"].as_str().unwrap_or_default().to_owned();
                let id = input["VersionId"]
                    .as_str()
                    .map_or(id.clone(), |version| format!("{id}@{version}"));
                let missing = || {
                    let error = json!({ "__type": "ResourceNotFoundException" });
                    (StatusCode::BAD_REQUEST, Json(error)).into_response()
                };
                match target.trim_start_matches("secretsmanager.") {
                    "GetSecretValue" => match stored.get(&id) {
                        Some(value) => Json(json!({ "SecretString": value })).into_response(),
                        None => missing(),
                    },
                    "PutSecretValue" if !stored.contains_key(&id) => missing(),
                    "PutSecretValue" | "CreateSecret" => {
                        stored.insert(id, text);
                        Json(json!({})).into_response()
                    }
                    "DeleteSecret" => {
                        stored.remove(&id);
                        Json(json!({})).into_response()
                    }
                    _ => Json(json!({ "SecretList": [] })).into_response(),
                }
            };
            std::future::ready(reply)
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    #[sqlx::test]
    async fn a_value_can_live_in_aws_secrets_manager(pool: PgPool) {
        let stored = Stored::default();
        let url = secrets_manager(stored.clone()).await;
        let keeper = json!({ "name": "aws", "type": "aws", "url": url, "region": "eu-west-1",
            "accessKey": "AKIA", "secretKey": "hush", "assumeRoleArn": "arn:aws:iam::1:role/z" });
        root(&pool, "POST", "/api/keepers", keeper).await;
        root(&pool, "POST", "/api/keepers/aws/test", Value::Null).await;
        let listed = root(&pool, "GET", "/api/keepers", Value::Null).await;
        assert!(!listed.to_string().contains("hush"), "{listed}");

        let new = json!({ "name": "own", "value": "first", "keeper": "aws" });
        root(&pool, "POST", "/api/secure-values", new).await;
        assert_eq!(stored.lock().unwrap().get("zenith/1/own"), Some(&"first".to_owned()));
        root(
            &pool,
            "PUT",
            "/api/secure-values/own",
            json!({ "value": "second", "keeper": "aws" }),
        )
        .await;
        assert_eq!(stored.lock().unwrap().get("zenith/1/own"), Some(&"second".to_owned()));

        stored
            .lock()
            .unwrap()
            .insert("team/db".into(), r#"{"password":"now"}"#.into());
        stored
            .lock()
            .unwrap()
            .insert("team/db@v1".into(), r#"{"password":"before"}"#.into());
        let new = json!({ "name": "old", "keeper": "aws", "reference": "team/db#password#v1" });
        root(&pool, "POST", "/api/secure-values", new).await;
        let source = json!({ "name": "s", "uid": "s", "type": "testdata",
            "secureJsonData": { "password": "$secret:old" } });
        root(&pool, "POST", "/api/datasources", source).await;
        assert_eq!(password(&pool).await, "before");

        root(&pool, "DELETE", "/api/secure-values/own", Value::Null).await;
        assert!(!stored.lock().unwrap().contains_key("zenith/1/own"));
    }

    #[sqlx::test]
    async fn a_value_can_live_in_vault(pool: PgPool) {
        let stored = Stored::default();
        let url = vault(stored.clone()).await;
        let keeper = json!({ "name": "vault", "url": url, "token": "root" });
        root(&pool, "POST", "/api/keepers", keeper).await;
        root(&pool, "POST", "/api/keepers/vault/test", Value::Null).await;
        let listed = root(&pool, "GET", "/api/keepers", Value::Null).await;
        assert_eq!(listed[0].get("token"), None);

        // A value given to Zenith is written into Vault.
        let new = json!({ "name": "own", "value": "first", "keeper": "vault" });
        root(&pool, "POST", "/api/secure-values", new).await;
        let at = "/v1/secret/data/zenith/1/own".to_owned();
        assert_eq!(stored.lock().unwrap().get(&at), Some(&"first".to_owned()));

        // A value already there is named by reference, and followed when it changes.
        let other = "/v1/secret/data/team/db".to_owned();
        stored.lock().unwrap().insert(other.clone(), "theirs".into());
        let new = json!({ "name": "db", "keeper": "vault", "reference": "team/db" });
        root(&pool, "POST", "/api/secure-values", new).await;
        let source = json!({ "name": "s", "uid": "s", "type": "testdata",
            "secureJsonData": { "password": "$secret:db" } });
        root(&pool, "POST", "/api/datasources", source).await;
        assert_eq!(password(&pool).await, "theirs");
        stored.lock().unwrap().insert(other.clone(), "changed".into());
        refresh(&pool).await.unwrap();
        assert_eq!(password(&pool).await, "changed");

        let gone = json!({ "name": "no", "keeper": "vault", "reference": "team/none" });
        assert_eq!(status(&pool, "POST", "/api/secure-values", ROOT, gone).await, 502);
        let outside = json!({ "name": "no", "keeper": "vault", "reference": "../sys" });
        assert_eq!(status(&pool, "POST", "/api/secure-values", ROOT, outside).await, 400);
        let path = "/api/keepers/vault";
        assert_eq!(status(&pool, "DELETE", path, ROOT, Value::Null).await, 409);

        // Deleting erases what Zenith wrote and leaves what it was only told about.
        root(&pool, "DELETE", "/api/secure-values/own", Value::Null).await;
        assert_eq!(stored.lock().unwrap().get(&at), None);
        root(&pool, "DELETE", "/api/datasources/uid/s", Value::Null).await;
        root(&pool, "DELETE", "/api/secure-values/db", Value::Null).await;
        assert!(stored.lock().unwrap().contains_key(&other));
        root(&pool, "DELETE", path, Value::Null).await;
    }

    #[sqlx::test]
    async fn a_secure_value_is_never_shown_and_reaches_its_users(pool: PgPool) {
        let new = json!({ "name": "db", "description": "Database", "value": "first" });
        assert_eq!(
            status(&pool, "POST", "/api/secure-values", USER, new.clone()).await,
            403
        );
        root(&pool, "POST", "/api/secure-values", new.clone()).await;
        assert_eq!(status(&pool, "POST", "/api/secure-values", ROOT, new).await, 409);
        let listed = root(&pool, "GET", "/api/secure-values", Value::Null).await;
        assert_eq!(
            listed,
            json!([{ "name": "db", "description": "Database", "version": 1, "keeper": "", "reference": "" }])
        );

        let source = json!({ "name": "s", "uid": "s", "type": "testdata",
            "secureJsonData": { "password": "$secret:db", "other$secret": "db" } });
        root(&pool, "POST", "/api/datasources", source).await;
        assert_eq!(password(&pool).await, "first");
        let found = root(&pool, "GET", "/api/datasources/uid/s", Value::Null).await;
        assert_eq!(found["secureJsonFields"], json!({ "password": true }));

        root(&pool, "PUT", "/api/secure-values/db", json!({ "value": "second" })).await;
        assert_eq!(password(&pool).await, "second");
        let path = "/api/secure-values/db";
        assert_eq!(status(&pool, "DELETE", path, ROOT, Value::Null).await, 409);

        let point = json!({ "uid": "p", "name": "p", "type": "webhook",
            "settings": { "url": "https://example.com/hook", "password": "$secret:db" } });
        assert_eq!(
            status(&pool, "POST", "/api/v1/provisioning/contact-points", ROOT, point).await,
            202
        );
        let listed = root(&pool, "GET", "/api/v1/provisioning/contact-points", Value::Null).await;
        assert_eq!(listed[0]["settings"].get("password$secret"), None);

        // A password of its own unties the field.
        let own = json!({ "name": "s", "uid": "s", "type": "testdata", "secureJsonData": { "password": "mine" } });
        root(&pool, "PUT", "/api/datasources/uid/s", own).await;
        root(&pool, "PUT", path, json!({ "value": "third" })).await;
        assert_eq!(password(&pool).await, "mine");
        // The contact point still uses it.
        assert_eq!(status(&pool, "DELETE", path, ROOT, Value::Null).await, 409);
        let point = "/api/v1/provisioning/contact-points/p";
        assert_eq!(status(&pool, "DELETE", point, ROOT, Value::Null).await, 202);
        root(&pool, "DELETE", path, Value::Null).await;
    }
}
