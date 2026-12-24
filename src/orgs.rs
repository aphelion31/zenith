//! Accounts and orgs: who am I, which orgs exist, and which one I work in.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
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
        .route("/api/org", get(current_org))
        .route("/api/orgs", get(all_orgs).post(create_org))
}

#[derive(Serialize, sqlx::FromRow)]
struct Org {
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
struct NewOrg {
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

async fn current_org(me: Session, State(pool): State<PgPool>) -> Result<Json<Org>, Error> {
    let org = sqlx::query_as("SELECT id, name FROM org WHERE id = $1")
        .bind(me.org_id)
        .fetch_one(&pool)
        .await?;
    Ok(Json(org))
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

async fn switch_org(me: Session, State(pool): State<PgPool>, Path(org_id): Path<i64>) -> Result<Json<Value>, Error> {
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

async fn all_orgs(me: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Org>>, Error> {
    me.require_admin()?;
    Ok(Json(
        sqlx::query_as("SELECT id, name FROM org ORDER BY name")
            .fetch_all(&pool)
            .await?,
    ))
}

async fn create_org(me: Session, State(pool): State<PgPool>, Json(new): Json<NewOrg>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let org_id = create(&pool, &new.name, Some(me.account_id)).await?;
    Ok(Json(json!({ "message": "Org created", "orgId": org_id })))
}

/// Creates an org, with `owner` as its first Admin when there is one.
pub async fn create(pool: &PgPool, name: &str, owner: Option<i64>) -> Result<i64, Error> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "Org name must be 1 to 190 characters",
        ));
    }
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
}
