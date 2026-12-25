//! Teams and their members.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgExecutor, PgPool, types::Json as Db};

use super::{Search, avatar, bad, conflict, lock_org, name, not_found, paged, quotas, require, rows, taken};
use crate::{AppState, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/teams", post(create))
        .route("/api/teams/search", get(search))
        .route("/api/teams/{id}", get(one).put(update).delete(remove))
        .route(
            "/api/teams/{id}/members",
            get(members).post(add_member).put(set_members),
        )
        .route(
            "/api/teams/{id}/members/{user_id}",
            put(set_member).delete(remove_member),
        )
        .route("/api/user/teams", get(mine))
        .route("/api/users/{id}/teams", get(of_user))
}

macro_rules! teams {
    ($me:literal, $filter:literal) => {
        concat!(
            r#"SELECT t.id, t.id::text AS uid, t.org_id AS "orgId", t.name, t.email, '' AS "externalUID",
               false AS "isProvisioned",
               (SELECT count(*) FROM team_member m WHERE m.team_id = t.id) AS "memberCount",
               coalesce((SELECT m.permission FROM team_member m WHERE m.team_id = t.id AND m.account_id = "#,
            $me,
            "), 0) AS permission, ",
            avatar!("coalesce(nullif(t.email, ''), t.name)"),
            " FROM team t WHERE ",
            $filter
        )
    };
}

/// An org Admin, or an admin of this team, which must be in the org.
pub(crate) async fn manage(pool: &PgPool, me: &Session, id: i64) -> Result<(), Error> {
    exists(pool, me.org_id, id).await?;
    let leads: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM team_member WHERE org_id = $1 AND team_id = $2 AND account_id = $3
         AND permission = 4)",
    )
    .bind(me.org_id)
    .bind(id)
    .bind(me.account_id)
    .fetch_one(pool)
    .await?;
    if leads { Ok(()) } else { me.require_org_admin() }
}

/// 404 unless the team is in `org_id`.
pub async fn exists(db: impl PgExecutor<'_>, org_id: i64, id: i64) -> Result<(), Error> {
    sqlx::query("SELECT 1 FROM team WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(id)
        .fetch_optional(db)
        .await?
        .map(drop)
        .ok_or(not_found("Team not found"))
}

pub(crate) async fn search(
    me: Session,
    State(pool): State<PgPool>,
    Query(find): Query<Search>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Json<Value>, Error> {
    // `teamId` repeats, so it is not a field of the search.
    let ids: Vec<i64> = params
        .iter()
        .filter(|p| p.0 == "teamId")
        .filter_map(|p| p.1.parse().ok())
        .collect();
    let exact = params.iter().find(|p| p.0 == "name" && !p.1.is_empty());
    require(&me, &pool, "teams:read").await?;
    let Db(found) = sqlx::query_scalar(paged!(
        "teams",
        teams!(
            "$7",
            "t.org_id = $3 AND strpos(lower(t.name), lower($4)) > 0 AND ($5::text IS NULL OR t.name = $5)
             AND (cardinality($6::bigint[]) = 0 OR t.id = ANY($6))"
        )
    ))
    .bind(find.page())
    .bind(find.size())
    .bind(me.org_id)
    .bind(find.text())
    .bind(exact.map(|p| p.1.as_str()))
    .bind(&ids)
    .bind(me.account_id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

pub(crate) async fn one(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    require(&me, &pool, "teams:read").await?;
    let found: Option<Db<Value>> = sqlx::query_scalar(concat!(
        "SELECT row_to_json(q) FROM (",
        teams!("$3", "t.org_id = $1 AND t.id = $2"),
        ") q"
    ))
    .bind(me.org_id)
    .bind(id)
    .bind(me.account_id)
    .fetch_optional(&pool)
    .await?;
    Ok(Json(found.ok_or(not_found("Team not found"))?.0))
}

#[derive(Deserialize)]
pub(crate) struct Form {
    name: String,
    #[serde(default)]
    email: String,
    /// Also make a folder that the new team owns. Only read when a team is created.
    #[serde(default)]
    folder: bool,
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(form): Json<Form>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let name = name(&form.name)?;
    let mut tx = pool.begin().await?;
    lock_org(&mut tx, me.org_id).await?;
    quotas::check(&mut tx, "org", me.org_id, "team").await?;
    let id: i64 = sqlx::query_scalar("INSERT INTO team (org_id, name, email) VALUES ($1, $2, $3) RETURNING id")
        .bind(me.org_id)
        .bind(name)
        .bind(form.email.trim())
        .fetch_one(&mut *tx)
        .await
        .map_err(taken)?;
    if form.folder {
        let folder: i64 = sqlx::query_scalar(
            "INSERT INTO folder (org_id, uid, title, description, created_by, updated_by, owner_team_id)
             VALUES ($1, replace(gen_random_uuid()::text, '-', ''), $2, '', $3, $3, $4) RETURNING id",
        )
        .bind(me.org_id)
        .bind(name)
        .bind(me.account_id)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        // The team may change what is in its folder.
        let items = json!([
            { "role": "Editor", "permission": 2 }, { "role": "Viewer", "permission": 1 },
            { "teamId": id, "permission": 2 },
        ]);
        sqlx::query("INSERT INTO dashboard_acl (org_id, folder_id, items) VALUES ($1, $2, $3)")
            .bind(me.org_id)
            .bind(folder)
            .bind(items)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Json(
        json!({ "message": "Team created", "teamId": id, "uid": id.to_string() }),
    ))
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(form): Json<Form>,
) -> Result<Json<Value>, Error> {
    manage(&pool, &me, id).await?;
    sqlx::query("UPDATE team SET name = $3, email = $4 WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .bind(name(&form.name)?)
        .bind(form.email.trim())
        .execute(&pool)
        .await
        .map_err(taken)?;
    Ok(Json(json!({ "message": "Team updated" })))
}

pub(crate) async fn remove(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    exists(&pool, me.org_id, id).await?;
    sqlx::query("DELETE FROM team WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .execute(&pool)
        .await?;
    Ok(Json(json!({ "message": "Team deleted" })))
}

pub(crate) async fn members(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, Error> {
    require(&me, &pool, "teams:read").await?;
    exists(&pool, me.org_id, id).await?;
    let Db(found) = sqlx::query_scalar(rows!(
        r#"SELECT t.org_id AS "orgId", t.team_id AS "teamId", t.team_id::text AS "teamUID", a.id AS "userId",
           a.id::text AS "userUID", a.id::text AS uid, a.email, a.email AS login, a.name, t.permission,
           '[]'::jsonb AS labels, 'authproxy' AS auth_module, "#,
        avatar!("a.email"),
        r#" FROM team_member t JOIN account a ON a.id = t.account_id
           WHERE t.org_id = $1 AND t.team_id = $2 ORDER BY a.email"#
    ))
    .bind(me.org_id)
    .bind(id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewMember {
    user_id: i64,
}

pub(crate) async fn add_member(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(new): Json<NewMember>,
) -> Result<Json<Value>, Error> {
    manage(&pool, &me, id).await?;
    sqlx::query("SELECT 1 FROM org_member WHERE org_id = $1 AND account_id = $2")
        .bind(me.org_id)
        .bind(new.user_id)
        .fetch_optional(&pool)
        .await?
        .ok_or(not_found("User not found"))?;
    let added =
        sqlx::query("INSERT INTO team_member (org_id, team_id, account_id) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(me.org_id)
            .bind(id)
            .bind(new.user_id)
            .execute(&pool)
            .await?;
    if added.rows_affected() == 0 {
        return Err(conflict("Already in this team"));
    }
    Ok(Json(json!({ "message": "Member added" })))
}

#[derive(Deserialize)]
struct Roster {
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    admins: Vec<String>,
}

/// Replaces the whole roster. Someone listed twice is an admin.
async fn set_members(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(roster): Json<Roster>,
) -> Result<Json<Value>, Error> {
    manage(&pool, &me, id).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM team_member WHERE org_id = $1 AND team_id = $2")
        .bind(me.org_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    for (emails, permission) in [(&roster.admins, 4), (&roster.members, 0)] {
        for email in emails {
            let account: i64 = sqlx::query_scalar(
                "SELECT a.id FROM account a JOIN org_member m ON m.account_id = a.id
                 WHERE m.org_id = $1 AND a.email = lower($2)",
            )
            .bind(me.org_id)
            .bind(email.trim())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(not_found("User not found"))?;
            sqlx::query(
                "INSERT INTO team_member (org_id, team_id, account_id, permission) VALUES ($1, $2, $3, $4)
                 ON CONFLICT DO NOTHING",
            )
            .bind(me.org_id)
            .bind(id)
            .bind(account)
            .bind(permission)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Members updated" })))
}

#[derive(Deserialize)]
pub(crate) struct Permission {
    permission: i32,
}

pub(crate) async fn set_member(
    me: Session,
    State(pool): State<PgPool>,
    Path((id, user_id)): Path<(i64, i64)>,
    Json(new): Json<Permission>,
) -> Result<Json<Value>, Error> {
    manage(&pool, &me, id).await?;
    if !matches!(new.permission, 0 | 4) {
        return Err(bad("Permission is 0 or 4"));
    }
    let done =
        sqlx::query("UPDATE team_member SET permission = $4 WHERE org_id = $1 AND team_id = $2 AND account_id = $3")
            .bind(me.org_id)
            .bind(id)
            .bind(user_id)
            .bind(new.permission)
            .execute(&pool)
            .await?;
    if done.rows_affected() == 0 {
        return Err(not_found("Member not found"));
    }
    Ok(Json(json!({ "message": "Member updated" })))
}

pub(crate) async fn remove_member(
    me: Session,
    State(pool): State<PgPool>,
    Path((id, user_id)): Path<(i64, i64)>,
) -> Result<Json<Value>, Error> {
    manage(&pool, &me, id).await?;
    let done = sqlx::query("DELETE FROM team_member WHERE org_id = $1 AND team_id = $2 AND account_id = $3")
        .bind(me.org_id)
        .bind(id)
        .bind(user_id)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(not_found("Member not found"));
    }
    Ok(Json(json!({ "message": "Member removed" })))
}

async fn teams_of(pool: &PgPool, org_id: i64, account_id: i64) -> Result<Json<Value>, Error> {
    let Db(found) = sqlx::query_scalar(rows!(teams!(
        "$2",
        "t.org_id = $1 AND EXISTS (SELECT 1 FROM team_member m WHERE m.team_id = t.id AND m.account_id = $2)
         ORDER BY t.name"
    )))
    .bind(org_id)
    .bind(account_id)
    .fetch_one(pool)
    .await?;
    Ok(Json(found))
}

pub(crate) async fn mine(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    teams_of(&pool, me.org_id, me.account_id).await
}

async fn of_user(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    teams_of(&pool, me.org_id, id).await
}
