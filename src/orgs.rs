//! Accounts and orgs: who am I, which orgs exist, and which one I work in.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppState, error::Error, session::Session};

const MAX_NAME_CHARS: usize = 190;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/user", get(current_user))
        .route("/api/user/orgs", get(my_orgs))
        .route("/api/user/using/{org_id}", post(switch_org))
        .route("/api/org", get(current_org).put(rename_current))
        .route("/api/org/address", put(address_current))
        .route("/api/orgs", get(all_orgs).post(create_org))
        .route("/api/orgs/name/{name}", get(by_name))
        .route("/api/orgs/{org_id}", get(by_id).put(rename).delete(remove))
        .route("/api/orgs/{org_id}/address", put(address))
        .route("/api/admin/stats", get(stats))
}

#[derive(Serialize, sqlx::FromRow)]
pub(crate) struct Org {
    id: i64,
    name: String,
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Membership {
    pub org_id: i64,
    pub name: String,
    pub role: String,
}

#[derive(Deserialize)]
pub(crate) struct NewOrg {
    name: String,
}

async fn current_user(me: Session) -> Json<Value> {
    Json(json!({
        "id": me.account_id,
        "email": me.email,
        "login": me.email,
        "name": me.name,
        "orgId": me.org_id,
        "orgRole": me.org_role,
        "isGrafanaAdmin": me.is_admin,
    }))
}

fn not_found() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Org not found")
}

async fn details(pool: &PgPool, id: Option<i64>, name: Option<&str>) -> Result<Json<Value>, Error> {
    let found: Option<Value> = sqlx::query_scalar(
        "SELECT json_build_object('id', id, 'name', name, 'address', address) FROM org
         WHERE id = $1 OR name = $2",
    )
    .bind(id)
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(Json(found.ok_or_else(not_found)?))
}

pub(crate) async fn current_org(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    details(&pool, Some(me.org_id), None).await
}

pub(crate) async fn by_id(
    me: Session,
    State(pool): State<PgPool>,
    Path(org_id): Path<i64>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    details(&pool, Some(org_id), None).await
}

async fn by_name(me: Session, State(pool): State<PgPool>, Path(name): Path<String>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    details(&pool, None, Some(&name)).await
}

fn org_name(name: &str) -> Result<&str, Error> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "Org name must be 1 to 190 characters",
        ));
    }
    Ok(name)
}

async fn set_name(pool: &PgPool, org_id: i64, name: &str) -> Result<Json<Value>, Error> {
    let changed = sqlx::query("UPDATE org SET name = $2 WHERE id = $1")
        .bind(org_id)
        .bind(org_name(name)?)
        .execute(pool)
        .await
        .map_err(|error| match error.as_database_error() {
            Some(db) if db.is_unique_violation() => Error::new(StatusCode::CONFLICT, "Org name is already taken"),
            _ => error.into(),
        })?;
    if changed.rows_affected() == 0 {
        return Err(not_found());
    }
    Ok(Json(json!({ "message": "Org updated" })))
}

pub(crate) async fn rename_current(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<NewOrg>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    set_name(&pool, me.org_id, &new.name).await
}

pub(crate) async fn rename(
    me: Session,
    State(pool): State<PgPool>,
    Path(org_id): Path<i64>,
    Json(new): Json<NewOrg>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    set_name(&pool, org_id, &new.name).await
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Address {
    address1: String,
    address2: String,
    city: String,
    state: String,
    #[serde(rename = "zipCode", alias = "zipcode")]
    zip_code: String,
    country: String,
}

async fn set_address(pool: &PgPool, org_id: i64, new: Address) -> Result<Json<Value>, Error> {
    let changed = sqlx::query("UPDATE org SET address = $2 WHERE id = $1")
        .bind(org_id)
        .bind(json!(new))
        .execute(pool)
        .await?;
    if changed.rows_affected() == 0 {
        return Err(not_found());
    }
    Ok(Json(json!({ "message": "Address updated" })))
}

pub(crate) async fn address_current(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<Address>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    set_address(&pool, me.org_id, new).await
}

async fn address(
    me: Session,
    State(pool): State<PgPool>,
    Path(org_id): Path<i64>,
    Json(new): Json<Address>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    set_address(&pool, org_id, new).await
}

/// Deletes an org with everything in it. Its people stay, its service accounts do not.
pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(org_id): Path<i64>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    if org_id == me.org_id {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "Switch to another org before deleting this one",
        ));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM org WHERE id = $1 FOR UPDATE")
        .bind(org_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    // A retired account keeps its row, because content elsewhere may name it.
    sqlx::query(
        "UPDATE account SET email = 'deleted-' || id, is_disabled = true
         WHERE is_service AND id IN (SELECT account_id FROM org_member WHERE org_id = $1)",
    )
    .bind(org_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE account a SET current_org_id = coalesce(
             (SELECT min(org_id) FROM org_member m WHERE m.account_id = a.id AND m.org_id <> $1), $2)
         WHERE current_org_id = $1",
    )
    .bind(org_id)
    .bind(me.org_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM quota WHERE kind = 'org' AND subject_id = $1")
        .bind(org_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM org WHERE id = $1")
        .bind(org_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({ "message": "Org deleted" })))
}

/// Counts over the whole server. Zenith holds no sessions or devices, so those are zero.
pub(crate) async fn stats(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let found = sqlx::query_scalar(
        "WITH people AS (
             SELECT a.id, a.is_admin, a.last_seen_at, m.role FROM account a
             LEFT JOIN org_member m ON m.account_id = a.id WHERE NOT a.is_service),
         seen AS (
             SELECT role, count(DISTINCT id) AS total,
                    count(DISTINCT id) FILTER (WHERE last_seen_at > now() - interval '30 days') AS month,
                    count(DISTINCT id) FILTER (WHERE last_seen_at > now() - interval '1 day') AS day
             FROM people GROUP BY ROLLUP (role)),
         by_role AS (SELECT r.name, coalesce(s.total, 0) AS total, coalesce(s.month, 0) AS month,
                    coalesce(s.day, 0) AS day
             FROM (VALUES ('Admin'), ('Editor'), ('Viewer')) r(name) LEFT JOIN seen s ON s.role = r.name),
         everyone AS (SELECT count(DISTINCT id) AS total,
                    count(DISTINCT id) FILTER (WHERE last_seen_at > now() - interval '30 days') AS month,
                    count(DISTINCT id) FILTER (WHERE last_seen_at > now() - interval '1 day') AS day
             FROM people)
         SELECT json_build_object(
             'orgs', (SELECT count(*) FROM org),
             'users', everyone.total, 'activeUsers', everyone.month, 'monthlyActiveUsers', everyone.month,
             'dailyActiveUsers', everyone.day,
             'admins', admins.total, 'activeAdmins', admins.month, 'dailyActiveAdmins', admins.day,
             'editors', editors.total, 'activeEditors', editors.month, 'dailyActiveEditors', editors.day,
             'viewers', viewers.total, 'activeViewers', viewers.month, 'dailyActiveViewers', viewers.day,
             'dashboards', (SELECT count(*) FROM dashboard),
             'datasources', (SELECT count(*) FROM data_source),
             'alerts', (SELECT count(*) FROM alert_rule),
             'playlists', (SELECT count(*) FROM playlist),
             'snapshots', (SELECT count(*) FROM snapshot),
             'stars', (SELECT count(*) FROM star),
             'tags', (SELECT count(DISTINCT tag) FROM dashboard, unnest(tags) tag),
             'activeSessions', 0, 'dailyActiveSessions', 0, 'activeDevices', 0)
         FROM everyone,
              (SELECT * FROM by_role WHERE name = 'Admin') admins,
              (SELECT * FROM by_role WHERE name = 'Editor') editors,
              (SELECT * FROM by_role WHERE name = 'Viewer') viewers",
    )
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

/// A superadmin is an Admin of every org, with or without a membership row.
pub async fn memberships(pool: &PgPool, account_id: i64, is_admin: bool) -> Result<Vec<Membership>, Error> {
    let orgs = sqlx::query_as(
        "SELECT o.id AS org_id, o.name, CASE WHEN $2 THEN 'Admin' ELSE m.role END AS role
         FROM org o LEFT JOIN org_member m ON m.org_id = o.id AND m.account_id = $1
         WHERE $2 OR m.account_id IS NOT NULL ORDER BY o.name",
    )
    .bind(account_id)
    .bind(is_admin)
    .fetch_all(pool)
    .await?;
    Ok(orgs)
}

async fn my_orgs(me: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Membership>>, Error> {
    Ok(Json(memberships(&pool, me.account_id, me.is_admin).await?))
}

pub(crate) async fn switch_org(
    me: Session,
    State(pool): State<PgPool>,
    Path(org_id): Path<i64>,
) -> Result<Json<Value>, Error> {
    let changed = sqlx::query(
        "UPDATE account SET current_org_id = $2 WHERE id = $1
         AND EXISTS (SELECT 1 FROM org WHERE id = $2)
         AND ($3 OR EXISTS (SELECT 1 FROM org_member WHERE org_id = $2 AND account_id = $1))",
    )
    .bind(me.account_id)
    .bind(org_id)
    .bind(me.is_admin)
    .execute(&pool)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(Error::new(StatusCode::NOT_FOUND, "Org not found"));
    }
    Ok(Json(json!({ "message": "Org switched" })))
}

#[derive(Deserialize)]
pub(crate) struct Find {
    page: Option<i64>,
    perpage: Option<i64>,
    name: Option<String>,
    query: Option<String>,
}

/// `name` is an exact match, `query` a part of the name. Pages count from zero.
pub(crate) async fn all_orgs(
    me: Session,
    State(pool): State<PgPool>,
    Query(find): Query<Find>,
) -> Result<Json<Vec<Org>>, Error> {
    me.require_admin()?;
    let size = find.perpage.unwrap_or(1000).clamp(1, 1000);
    Ok(Json(
        sqlx::query_as(
            "SELECT id, name FROM org
             WHERE ($1::text IS NULL OR name = $1) AND strpos(lower(name), lower($2)) > 0
             ORDER BY name LIMIT $3 OFFSET $4",
        )
        .bind(find.name)
        .bind(find.query.unwrap_or_default())
        .bind(size)
        .bind(find.page.unwrap_or(0).clamp(0, 1_000_000) * size)
        .fetch_all(&pool)
        .await?,
    ))
}

pub(crate) async fn create_org(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<NewOrg>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let org_id = create(&pool, &new.name, Some(me.account_id)).await?;
    Ok(Json(json!({ "message": "Org created", "orgId": org_id })))
}

/// Creates an org, with `owner` as its first Admin when there is one.
pub async fn create(pool: &PgPool, name: &str, owner: Option<i64>) -> Result<i64, Error> {
    let name = org_name(name)?;
    let mut tx = pool.begin().await?;
    let org_id: i64 = sqlx::query_scalar("INSERT INTO org (name) VALUES ($1) ON CONFLICT DO NOTHING RETURNING id")
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::new(StatusCode::CONFLICT, "Org name is already taken"))?;
    if let Some(owner) = owner {
        sqlx::query("INSERT INTO org_member (org_id, account_id, role) VALUES ($1, $2, 'Admin')")
            .bind(org_id)
            .bind(owner)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(org_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    #[sqlx::test]
    async fn first_visit_creates_a_viewer_of_the_main_org(pool: PgPool) {
        let (status, me) = call(&pool, "GET", "/api/user", Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(
            (&me["email"], &me["orgRole"]),
            (&json!("user@example.com"), &json!("Viewer"))
        );
        assert_eq!(me["isGrafanaAdmin"], false);
        let (_, again) = call(&pool, "GET", "/api/user", Some("user"), None).await;
        assert_eq!(again["id"], me["id"]);
        assert_eq!(
            call(&pool, "GET", "/api/org", Some("user"), None).await.1["name"],
            "Main"
        );
    }

    #[sqlx::test]
    async fn only_a_superadmin_lists_and_creates_orgs(pool: PgPool) {
        let body = Some(json!({ "name": "Ops" }));
        assert_eq!(call(&pool, "GET", "/api/orgs", Some("user"), None).await.0, 403);
        assert_eq!(
            call(&pool, "POST", "/api/orgs", Some("user"), body.clone()).await.0,
            403
        );
        assert_eq!(
            call(&pool, "POST", "/api/orgs", Some("superadmin"), body.clone())
                .await
                .0,
            200
        );
        assert_eq!(call(&pool, "POST", "/api/orgs", Some("superadmin"), body).await.0, 409);
        let blank = Some(json!({ "name": "  " }));
        assert_eq!(call(&pool, "POST", "/api/orgs", Some("superadmin"), blank).await.0, 400);
        let (_, orgs) = call(&pool, "GET", "/api/orgs", Some("superadmin"), None).await;
        assert_eq!(orgs.as_array().unwrap().len(), 2);
    }

    #[sqlx::test]
    async fn another_org_is_not_found_for_a_non_member(pool: PgPool) {
        let created = call(
            &pool,
            "POST",
            "/api/orgs",
            Some("superadmin"),
            Some(json!({ "name": "Ops" })),
        )
        .await
        .1;
        let path = format!("/api/user/using/{}", created["orgId"]);
        assert_eq!(call(&pool, "POST", &path, Some("user"), None).await.0, 404);
        assert_eq!(
            call(&pool, "GET", "/api/org", Some("user"), None).await.1["name"],
            "Main"
        );
        assert_eq!(
            call(&pool, "GET", "/api/user/orgs", Some("user"), None)
                .await
                .1
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(call(&pool, "POST", &path, Some("superadmin"), None).await.0, 200);
        assert_eq!(
            call(&pool, "GET", "/api/org", Some("superadmin"), None).await.1["name"],
            "Ops"
        );
    }

    #[sqlx::test]
    async fn a_removed_member_is_locked_out_and_not_added_again(pool: PgPool) {
        assert_eq!(call(&pool, "GET", "/api/user", Some("user"), None).await.0, 200);
        sqlx::query("DELETE FROM org_member").execute(&pool).await.unwrap();
        assert_eq!(call(&pool, "GET", "/api/user", Some("user"), None).await.0, 403);
        assert_eq!(call(&pool, "GET", "/api/user", Some("user"), None).await.0, 403);
    }

    #[sqlx::test]
    async fn orgs_are_renamed_addressed_found_and_deleted(pool: PgPool) {
        use crate::access::testing::*;
        viewer(&pool).await;
        let org = root(&pool, "POST", "/api/orgs", json!({ "name": "Ops" })).await["orgId"].clone();
        let one = format!("/api/orgs/{org}");
        let address = format!("{one}/address");
        for (method, path, body) in [
            ("PUT", "/api/org", json!({ "name": "x" })),
            ("PUT", "/api/org/address", json!({ "city": "x" })),
            ("GET", &one, Value::Null),
            ("PUT", &one, json!({ "name": "x" })),
            ("DELETE", &one, Value::Null),
            ("PUT", &address, json!({ "city": "x" })),
            ("GET", "/api/orgs/name/Ops", Value::Null),
            ("GET", "/api/admin/stats", Value::Null),
        ] {
            assert_eq!(status(&pool, method, path, USER, body).await, 403, "{method} {path}");
        }
        root(&pool, "PUT", "/api/org", json!({ "name": "Head" })).await;
        root(
            &pool,
            "PUT",
            "/api/org/address",
            json!({ "city": "Jakarta", "zipcode": "1" }),
        )
        .await;
        let mine = root(&pool, "GET", "/api/org", Value::Null).await;
        assert_eq!(
            (&mine["name"], &mine["address"]["city"], &mine["address"]["zipCode"]),
            (&json!("Head"), &json!("Jakarta"), &json!("1"))
        );
        assert_eq!(status(&pool, "PUT", &one, ROOT, json!({ "name": "Head" })).await, 409);
        root(&pool, "PUT", &one, json!({ "name": "Lab" })).await;
        root(&pool, "PUT", &address, json!({ "country": "ID" })).await;
        assert_eq!(
            root(&pool, "GET", "/api/orgs/name/Lab", Value::Null).await["address"]["country"],
            "ID"
        );
        assert_eq!(
            root(&pool, "GET", "/api/orgs?query=la", Value::Null).await[0]["name"],
            "Lab"
        );
        assert_eq!(
            root(&pool, "GET", "/api/orgs?perpage=1&page=1", Value::Null).await[0]["name"],
            "Lab"
        );

        let stats = root(&pool, "GET", "/api/admin/stats", Value::Null).await;
        assert_eq!(
            (&stats["orgs"], &stats["users"], &stats["viewers"], &stats["dashboards"]),
            (&json!(2), &json!(2), &json!(2), &json!(0)),
            "{stats}"
        );

        // Someone working in the org moves out of it, its content and service accounts go.
        let add = json!({ "loginOrEmail": "user@example.com", "role": "Viewer" });
        root(&pool, "POST", &format!("{one}/users"), add).await;
        root(&pool, "POST", &format!("/api/user/using/{org}"), Value::Null).await;
        root(&pool, "POST", "/api/serviceaccounts", json!({ "name": "bot" })).await;
        root(&pool, "POST", "/api/folders", json!({ "title": "F" })).await;
        assert_eq!(status(&pool, "DELETE", &one, ROOT, Value::Null).await, 400);
        assert_eq!(
            status(&pool, "POST", &format!("/api/user/using/{org}"), USER, Value::Null).await,
            200
        );
        root(&pool, "POST", "/api/user/using/1", Value::Null).await;
        root(&pool, "DELETE", &one, Value::Null).await;
        assert_eq!(status(&pool, "GET", "/api/org", USER, Value::Null).await, 200);
        for (method, path) in [("GET", &one), ("DELETE", &one)] {
            assert_eq!(
                status(&pool, method, path, ROOT, Value::Null).await,
                404,
                "{method} {path}"
            );
        }
        assert_eq!(status(&pool, "PUT", &one, ROOT, json!({ "name": "x" })).await, 404);
    }
}
