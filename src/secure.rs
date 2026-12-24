//! Named secrets: written, never read back, and usable by data sources and contact points as
//! `$secret:<name>` in a secret field. A new value reaches everything that uses the name.
//! Dependencies: data (the key that seals), tables data_source and contact_point.
//! Main functions: router, refer, rotate. Side effects: rewrites the sealed credentials of users.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use serde::Deserialize;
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

#[derive(Deserialize)]
struct New {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    value: String,
}

fn check(name: &str, new: &New) -> Result<(), Error> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if name.is_empty() || name.len() > 190 || !name.chars().all(plain) {
        return Err(bad("A name is 1 to 190 letters, digits, dots, dashes or underscores"));
    }
    if new.value.is_empty() || new.value.len() > 24_576 || new.description.len() > 200 {
        return Err(bad("Give a value of at most 24576 bytes and a short description"));
    }
    Ok(())
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/secure-values", get(list).post(create))
        .route("/api/secure-values/{name}", put(replace).delete(remove))
}

/// Names, descriptions and versions, never values.
async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let rows: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT name, description, version FROM secure_value WHERE org_id = $1 ORDER BY name")
            .bind(me.org_id)
            .fetch_all(&pool)
            .await?;
    let rows = rows
        .into_iter()
        .map(|(name, description, version)| json!({ "name": name, "description": description, "version": version }));
    Ok(Json(rows.collect()))
}

async fn create(me: Session, State(pool): State<PgPool>, Json(new): Json<New>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    check(&new.name, &new)?;
    let sealed = seal(&Key::from_env(), me.org_id, &new.name, &new.value)?;
    let done = sqlx::query(
        "INSERT INTO secure_value (org_id, name, description, value) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(&new.name)
    .bind(&new.description)
    .bind(sealed)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(StatusCode::CONFLICT, "That name is taken"));
    }
    Ok(Json(json!({ "name": new.name, "version": 1 })))
}

/// A new version of the value, written into everything that uses it.
async fn replace(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Json(new): Json<New>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    check(&name, &new)?;
    let key = Key::from_env();
    let mut tx = pool.begin().await?;
    let version: i64 = sqlx::query_scalar(
        "UPDATE secure_value SET value = $3, description = $4, version = version + 1, updated_at = now()
         WHERE org_id = $1 AND name = $2 RETURNING version",
    )
    .bind(me.org_id)
    .bind(&name)
    .bind(seal(&key, me.org_id, &name, &new.value)?)
    .bind(&new.description)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::new(StatusCode::NOT_FOUND, "Secure value not found"))?;
    for (source, id, owner, mut secrets) in users(&mut tx, &key, me.org_id, &name).await? {
        let fields: Vec<String> = secrets
            .iter()
            .filter(|(_, used)| **used == name)
            .filter_map(|(mark, _)| mark.strip_suffix(MARK).map(str::to_owned))
            .collect();
        for field in fields {
            secrets.insert(field, new.value.clone());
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
    tx.commit().await?;
    Ok(Json(json!({ "name": name, "version": version })))
}

async fn remove(me: Session, State(pool): State<PgPool>, Path(name): Path<String>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let mut tx = pool.begin().await?;
    if !users(&mut tx, &Key::from_env(), me.org_id, &name).await?.is_empty() {
        return Err(Error::new(StatusCode::CONFLICT, "The secure value is in use"));
    }
    let done = sqlx::query("DELETE FROM secure_value WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(&name)
        .execute(&mut *tx)
        .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(StatusCode::NOT_FOUND, "Secure value not found"));
    }
    tx.commit().await?;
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
    Ok(rows.len())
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
            json!([{ "name": "db", "description": "Database", "version": 1 }])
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
