//! Small texts a program keeps for the person it works for, by service and key.
//! Dependencies: sqlx, session. Main functions: router. Side effects: changes the user_storage table.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Json as Stored};

use crate::{AppState, error::Error, session::Session};

/// What one service may keep for one person, in bytes, and for how many services.
const LARGEST: usize = 64 * 1024;
const SERVICES: i64 = 50;

pub fn router() -> Router<AppState> {
    Router::new().route(
        "/api/user/storage/{service}",
        get(read).put(write).patch(merge).delete(remove),
    )
}

#[derive(Default, Deserialize, Serialize)]
struct Kept {
    data: BTreeMap<String, String>,
}

async fn stored(pool: &PgPool, me: &Session, service: &str) -> Result<Option<Kept>, Error> {
    Ok(data(pool, me, service).await?.map(|(data, _)| Kept { data }))
}

/// What a service keeps for the caller, for the `/apis` shape of the same storage.
pub(crate) async fn data(
    pool: &PgPool,
    me: &Session,
    service: &str,
) -> Result<Option<(BTreeMap<String, String>, i64)>, Error> {
    let found: Option<(Stored<BTreeMap<String, String>>, i64)> = sqlx::query_as(
        "SELECT data, revision FROM user_storage WHERE org_id = $1 AND account_id = $2 AND service = $3",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(service)
    .fetch_optional(pool)
    .await?;
    Ok(found.map(|(data, revision)| (data.0, revision)))
}

/// Validates a service name and data size shared by both APIs.
fn validate(service: &str, data: &BTreeMap<String, String>) -> Result<(), Error> {
    let named = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if service.len() > 100 || !service.chars().all(named) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "The name of the service is not valid",
        ));
    }
    if data.iter().map(|(key, value)| key.len() + value.len()).sum::<usize>() > LARGEST {
        return Err(Error::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "A service may keep 64 KiB for each person",
        ));
    }
    Ok(())
}

/// Create only if absent, without overwriting a concurrent creation.
pub(crate) async fn create(
    pool: &PgPool,
    me: &Session,
    service: &str,
    data: &BTreeMap<String, String>,
) -> Result<i64, Error> {
    validate(service, data)?;
    let mut transaction = pool.begin().await?;
    sqlx::query("SELECT id FROM account WHERE id = $1 FOR UPDATE")
        .bind(me.account_id)
        .execute(&mut *transaction)
        .await?;
    let done: Option<i64> = sqlx::query_scalar("INSERT INTO user_storage (org_id, account_id, service, data) SELECT $1, $2, $3, $4 WHERE (SELECT count(*) FROM user_storage WHERE org_id = $1 AND account_id = $2) < $5 ON CONFLICT DO NOTHING RETURNING revision")
        .bind(me.org_id).bind(me.account_id).bind(service).bind(Stored(data)).bind(SERVICES).fetch_optional(&mut *transaction).await?;
    transaction.commit().await?;
    done.ok_or(Error::new(
        StatusCode::CONFLICT,
        "It exists already or the service limit was reached",
    ))
}

/// Replace only the exact data read earlier.
pub(crate) async fn compare_and_swap(
    pool: &PgPool,
    me: &Session,
    service: &str,
    before: i64,
    after: &BTreeMap<String, String>,
) -> Result<Option<i64>, Error> {
    validate(service, after)?;
    let revision = sqlx::query_scalar(
        "UPDATE user_storage SET data = $1, revision = nextval('user_storage_revision_seq') WHERE org_id = $2 AND account_id = $3 AND service = $4 AND revision = $5 RETURNING revision",
    )
    .bind(Stored(after))
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(service)
    .bind(before)
    .fetch_optional(pool)
    .await?;
    Ok(revision)
}

async fn store(pool: &PgPool, me: &Session, service: &str, kept: Kept) -> Result<Json<Kept>, Error> {
    validate(service, &kept.data)?;
    let mut transaction = pool.begin().await?;
    sqlx::query("SELECT id FROM account WHERE id = $1 FOR UPDATE")
        .bind(me.account_id)
        .execute(&mut *transaction)
        .await?;
    let done = sqlx::query(
        "INSERT INTO user_storage (org_id, account_id, service, data)
         SELECT $1, $2, $3, $4
         WHERE (SELECT count(*) FROM user_storage WHERE org_id = $1 AND account_id = $2 AND service <> $3) < $5
         ON CONFLICT (org_id, account_id, service) DO UPDATE SET data = excluded.data, revision = nextval('user_storage_revision_seq')",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(service)
    .bind(Stored(&kept.data))
    .bind(SERVICES)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    match done.rows_affected() {
        0 => Err(Error::new(
            StatusCode::BAD_REQUEST,
            "Too many services keep something for you",
        )),
        _ => Ok(Json(kept)),
    }
}

async fn read(me: Session, State(pool): State<PgPool>, Path(service): Path<String>) -> Result<Json<Kept>, Error> {
    let found = stored(&pool, &me, &service).await?;
    found
        .map(Json)
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Nothing is kept under this name"))
}

async fn write(
    me: Session,
    State(pool): State<PgPool>,
    Path(service): Path<String>,
    Json(new): Json<Kept>,
) -> Result<Json<Kept>, Error> {
    store(&pool, &me, &service, new).await
}

/// Changes the given keys and leaves the others.
async fn merge(
    me: Session,
    State(pool): State<PgPool>,
    Path(service): Path<String>,
    Json(new): Json<Kept>,
) -> Result<Json<Kept>, Error> {
    // ponytail: two changes at the same moment keep the last one, lock the row if that ever matters.
    let mut kept = stored(&pool, &me, &service).await?.unwrap_or_default();
    kept.data.extend(new.data);
    store(&pool, &me, &service, kept).await
}

async fn remove(me: Session, State(pool): State<PgPool>, Path(service): Path<String>) -> Result<Json<Value>, Error> {
    sqlx::query("DELETE FROM user_storage WHERE org_id = $1 AND account_id = $2 AND service = $3")
        .bind(me.org_id)
        .bind(me.account_id)
        .bind(service)
        .execute(&pool)
        .await?;
    Ok(Json(json!({ "message": "Removed" })))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use crate::tests::call;

    #[sqlx::test]
    async fn concurrent_new_services_respect_the_quota(pool: PgPool) {
        call(&pool, "GET", "/api/user", Some("user"), None).await;
        let account: i64 = sqlx::query_scalar("SELECT id FROM account WHERE NOT is_admin LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO user_storage (org_id, account_id, service, data) SELECT 1, $1, 'existing-' || n, '{}'::jsonb FROM generate_series(1, 49) n")
            .bind(account).execute(&pool).await.unwrap();
        let me = crate::session::Session {
            account_id: account,
            email: String::new(),
            name: String::new(),
            is_admin: false,
            org_id: 1,
            org_role: "Viewer".into(),
        };
        let data = Default::default();
        let first = super::create(&pool, &me, "new-a", &data);
        let second = super::store(&pool, &me, "new-b", super::Kept::default());
        let (a, b) = tokio::join!(first, second);
        assert_ne!(a.is_ok(), b.is_ok());
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM user_storage WHERE org_id = $1 AND account_id = $2")
            .bind(1_i64)
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 50);
    }

    #[sqlx::test]
    async fn everyone_has_their_own_storage(pool: PgPool) {
        let path = "/api/user/storage/notes";
        let user = Some("user");
        assert_eq!(call(&pool, "GET", path, user, None).await.0, 404);
        let new = json!({ "data": { "a": "1", "b": "2" } });
        assert_eq!(call(&pool, "PUT", path, user, Some(new)).await.0, 200);
        let (_, kept) = call(&pool, "PATCH", path, user, Some(json!({ "data": { "b": "3" } }))).await;
        assert_eq!(kept, json!({ "data": { "a": "1", "b": "3" } }));
        assert_eq!(call(&pool, "GET", path, user, None).await.1, kept);
        assert_eq!(call(&pool, "GET", path, Some("superadmin"), None).await.0, 404);
        let large = json!({ "data": { "a": "x".repeat(70_000) } });
        assert_eq!(call(&pool, "PUT", path, user, Some(large)).await.0, 413);
        assert_eq!(call(&pool, "DELETE", path, user, None).await.0, 200);
        assert_eq!(call(&pool, "GET", path, user, None).await.0, 404);
        assert_eq!(call(&pool, "GET", path, None, None).await.0, 401);
    }
}
