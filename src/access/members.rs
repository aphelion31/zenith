//! Org members, and the superadmin's view of all users.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{delete, get, patch, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, types::Json as Db};

use super::{
    Search, avatar, bad, conflict, delete_account, lock_org, name, not_found, org_role, paged, quotas, require, rows,
};
use crate::{AppState, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/org/users", get(list).post(add))
        .route("/api/org/users/lookup", get(lookup))
        .route("/api/org/users/search", get(search_org))
        .route("/api/org/invites", get(invites).post(invite))
        .route("/api/org/invites/{code}/revoke", patch(revoke_invite))
        .route("/api/org/users/{user_id}", patch(change).delete(remove))
        .route("/api/orgs/{org_id}/users", get(list_in).post(add_in))
        .route("/api/orgs/{org_id}/users/search", get(search_in))
        .route("/api/orgs/{org_id}/users/{user_id}", patch(change_in).delete(remove_in))
        .route("/api/users", get(users))
        .route("/api/users/search", get(search_users))
        .route("/api/users/lookup", get(find_user))
        .route("/api/users/{id}", get(user))
        .route("/api/users/{id}/orgs", get(user_orgs))
        .route("/api/admin/users", post(create_user))
        .route("/api/admin/users/{id}", delete(delete_user))
        .route("/api/admin/users/{id}/disable", post(disable))
        .route("/api/admin/users/{id}/enable", post(enable))
        .route("/api/admin/users/{id}/auth-tokens", get(user_sessions))
        .route("/api/admin/users/{id}/logout", post(sessions_elsewhere))
        .route("/api/admin/users/{id}/revoke-auth-token", post(sessions_elsewhere))
}

/// How long ago a person was last seen, such as `5d`, empty if never.
macro_rules! seen_age {
    () => {
        r#"coalesce(CASE
               WHEN last_seen_at < now() - interval '1 year'
                   THEN floor(extract(epoch FROM now() - last_seen_at) / 31536000) || 'y'
               WHEN last_seen_at < now() - interval '30 days'
                   THEN floor(extract(epoch FROM now() - last_seen_at) / 2592000) || 'M'
               WHEN last_seen_at < now() - interval '1 day'
                   THEN floor(extract(epoch FROM now() - last_seen_at) / 86400) || 'd'
               WHEN last_seen_at < now() - interval '1 hour'
                   THEN floor(extract(epoch FROM now() - last_seen_at) / 3600) || 'h'
               WHEN last_seen_at < now() - interval '1 minute'
                   THEN floor(extract(epoch FROM now() - last_seen_at) / 60) || 'm'
               WHEN last_seen_at IS NOT NULL THEN '< 1m' END, '') AS "lastSeenAtAge""#
    };
}

macro_rules! member {
    () => {
        concat!(
            r#"SELECT a.id, a.id AS "userId", a.id::text AS uid, m.org_id AS "orgId", a.email, a.email AS login,
           a.name, m.role, a.is_disabled AS "isDisabled", a.created_at AS created, a.last_seen_at AS "lastSeenAt",
           '[]'::jsonb AS "authLabels", false AS "isExternallySynced", false AS "isProvisioned", "#,
            avatar!("a.email"),
            ", ",
            seen_age!(),
            " FROM account a JOIN org_member m ON m.account_id = a.id"
        )
    };
}

/// People only: service accounts have their own routes.
macro_rules! members {
    () => {
        concat!(
            member!(),
            r#" WHERE NOT a.is_service AND m.org_id = $1
           AND (strpos(a.email, lower($2)) > 0 OR strpos(lower(a.name), lower($2)) > 0)
           AND ($4::bigint IS NULL OR a.id = $4 OR NOT a.email = ANY(string_to_array(lower(replace(coalesce(
               (SELECT value FROM server_setting WHERE key = 'users.hidden_users'), ''), ' ', '')), ',')))
           AND ($5::bigint IS NULL OR a.id = $5)
           ORDER BY a.email LIMIT $3"#
        )
    };
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Find {
    query: Option<String>,
    limit: Option<i64>,
    user_id: Option<i64>,
    /// The uid of a user is its id.
    user_uid: Option<String>,
}

/// `viewer` is the one whom `users.hidden_users` hides others from, none for a superadmin.
async fn members_of(pool: &PgPool, org_id: i64, viewer: Option<i64>, find: Find) -> Result<Json<Value>, Error> {
    let Db(found) = sqlx::query_scalar(rows!(members!()))
        .bind(org_id)
        .bind(find.query.unwrap_or_default())
        .bind(find.limit.filter(|limit| *limit > 0))
        .bind(viewer)
        .bind(
            find.user_id
                .or_else(|| find.user_uid.map(|uid| uid.parse().unwrap_or(0))),
        )
        .fetch_one(pool)
        .await?;
    Ok(Json(found))
}

pub(crate) async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Query(find): Query<Find>,
) -> Result<Json<Value>, Error> {
    require(&me, &pool, "org.users:read").await?;
    let viewer = (!me.is_admin).then_some(me.account_id);
    members_of(&pool, me.org_id, viewer, find).await
}

async fn lookup(me: Session, pool: State<PgPool>, find: Query<Find>) -> Result<Json<Value>, Error> {
    list(me, pool, find).await
}

pub(crate) async fn list_in(
    me: Session,
    State(pool): State<PgPool>,
    Path(org_id): Path<i64>,
    Query(find): Query<Find>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    members_of(&pool, org_id, None, find).await
}

/// One page of the people of the current org, as its users page asks for them.
async fn search_org(me: Session, State(pool): State<PgPool>, Query(page): Query<Search>) -> Result<Json<Value>, Error> {
    let find = Find {
        query: Some(page.text().to_owned()),
        limit: None,
        user_id: None,
        user_uid: None,
    };
    let Json(found) = list(me, State(pool), Query(find)).await?;
    let all = found.as_array().map(Vec::as_slice).unwrap_or_default();
    let size = usize::try_from(page.size()).unwrap_or(1000);
    let skip = usize::try_from(page.page() - 1).unwrap_or(0).saturating_mul(size);
    let shown: Vec<&Value> = all.iter().skip(skip).take(size).collect();
    Ok(Json(
        json!({ "totalCount": all.len(), "orgUsers": shown, "page": page.page(), "perPage": size }),
    ))
}

/// Orbit holds the sessions, this server has none to list or end.
async fn user_sessions(me: Session) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    Ok(Json(json!([])))
}

async fn sessions_elsewhere(me: Session) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    Err(bad("Orbit holds the sessions, end them there"))
}

async fn search_in(
    me: Session,
    State(pool): State<PgPool>,
    Path(org_id): Path<i64>,
    Query(find): Query<Search>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let Db(found) = sqlx::query_scalar(paged!(
        "orgUsers",
        concat!(
            member!(),
            " WHERE NOT a.is_service AND m.org_id = $3
              AND (strpos(a.email, lower($4)) > 0 OR strpos(lower(a.name), lower($4)) > 0)"
        )
    ))
    .bind(find.page())
    .bind(find.size())
    .bind(org_id)
    .bind(find.text())
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

/// Moves an account that no longer belongs to its current org into one it does belong to.
async fn rehome(tx: &mut PgConnection, account_id: i64) -> Result<(), Error> {
    sqlx::query(
        "UPDATE account a SET current_org_id = m.org_id
         FROM (SELECT min(org_id) AS org_id FROM org_member WHERE account_id = $1) m
         WHERE a.id = $1 AND m.org_id IS NOT NULL AND NOT EXISTS
         (SELECT 1 FROM org_member WHERE account_id = $1 AND org_id = a.current_org_id)",
    )
    .bind(account_id)
    .execute(tx)
    .await?;
    Ok(())
}

async fn join(tx: &mut PgConnection, org_id: i64, account_id: i64, role: &str) -> Result<(), Error> {
    quotas::check(tx, "org", org_id, "org_user").await?;
    quotas::check(tx, "user", account_id, "org_user").await?;
    let added =
        sqlx::query("INSERT INTO org_member (org_id, account_id, role) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(org_id)
            .bind(account_id)
            .bind(role)
            .execute(&mut *tx)
            .await?;
    if added.rows_affected() == 0 {
        return Err(conflict("Already a member of this org"));
    }
    rehome(tx, account_id).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewMember {
    login_or_email: String,
    role: String,
}

async fn add_member(pool: &PgPool, org_id: i64, new: NewMember) -> Result<Json<Value>, Error> {
    let role = org_role(&new.role)?;
    let mut tx = pool.begin().await?;
    lock_org(&mut tx, org_id).await?;
    let id: i64 = sqlx::query_scalar("SELECT id FROM account WHERE email = lower($1) AND NOT is_service")
        .bind(new.login_or_email.trim())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(not_found("User not found"))?;
    join(&mut tx, org_id, id, role).await?;
    tx.commit().await?;
    Ok(Json(json!({ "message": "User added", "userId": id })))
}

/// Who is asked into the org and has not signed in yet.
pub(crate) async fn invites(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let Db(found) = sqlx::query_scalar(
        "SELECT coalesce(json_agg(json_build_object('id', i.id, 'code', i.id::text, 'orgId', i.org_id,
             'email', i.email, 'name', '', 'role', i.role, 'createdOn', i.created_at,
             'emailSent', false, 'emailSentOn', i.created_at,
             -- Whoever signs in with the invited address joins, so the link is the address of the server.
             'url', coalesce((SELECT value FROM server_setting WHERE key = 'server.root_url'), '/'),
             'invitedByEmail', coalesce(a.email, ''),
             'invitedByLogin', coalesce(a.email, ''), 'invitedByName', coalesce(a.name, '')) ORDER BY i.email), '[]')
         FROM org_invite i LEFT JOIN account a ON a.id = i.invited_by WHERE i.org_id = $1",
    )
    .bind(me.org_id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

/// Someone who is known joins at once, anyone else at their first sign-in.
pub(crate) async fn invite(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<NewMember>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let email = new.login_or_email.trim().to_lowercase();
    let role = org_role(&new.role)?;
    let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM account WHERE email = $1)")
        .bind(&email)
        .fetch_one(&pool)
        .await?;
    if known {
        return add_member(&pool, me.org_id, new).await;
    }
    let shaped = email
        .split_once('@')
        .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty());
    if !shaped || email.len() > 254 || email.contains(char::is_whitespace) {
        return Err(bad("Give an email address"));
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO org_invite (org_id, email, role, invited_by) VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id, email) DO UPDATE SET role = excluded.role RETURNING id",
    )
    .bind(me.org_id)
    .bind(&email)
    .bind(role)
    .bind(me.account_id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(json!({ "message": "Invited", "inviteId": id })))
}

pub(crate) async fn revoke_invite(
    me: Session,
    State(pool): State<PgPool>,
    Path(code): Path<String>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let id: i64 = code.parse().map_err(|_| not_found("No such invitation"))?;
    let gone = sqlx::query("DELETE FROM org_invite WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .execute(&pool)
        .await?;
    if gone.rows_affected() == 0 {
        return Err(not_found("No such invitation"));
    }
    Ok(Json(json!({ "message": "Invitation revoked" })))
}

/// Gives a known person a role in an org, joining them first if needed. Used by the command line.
pub async fn set_role(pool: &PgPool, org_id: i64, email: &str, role: &str) -> Result<(), Error> {
    let role = org_role(role)?;
    let found: Option<(i64, bool)> = sqlx::query_as(
        "SELECT a.id, m.account_id IS NOT NULL FROM account a
         LEFT JOIN org_member m ON m.account_id = a.id AND m.org_id = $2
         WHERE a.email = lower($1) AND NOT a.is_service",
    )
    .bind(email.trim())
    .bind(org_id)
    .fetch_optional(pool)
    .await?;
    let _ = match found.ok_or(not_found("User not found"))? {
        (id, true) => set_member(pool, org_id, id, Some(role)).await?,
        _ => {
            let new = NewMember {
                login_or_email: email.to_owned(),
                role: role.to_owned(),
            };
            add_member(pool, org_id, new).await?
        }
    };
    Ok(())
}

pub(crate) async fn add(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<NewMember>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    add_member(&pool, me.org_id, new).await
}

pub(crate) async fn add_in(
    me: Session,
    State(pool): State<PgPool>,
    Path(org_id): Path<i64>,
    Json(new): Json<NewMember>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    add_member(&pool, org_id, new).await
}

/// Refuses when `account_id` is the only person who can still administer the org.
async fn keep_an_admin(tx: &mut PgConnection, org_id: i64, account_id: i64) -> Result<(), Error> {
    let last: bool = sqlx::query_scalar(
        "SELECT coalesce(bool_and(m.account_id = $2), false)
         FROM org_member m JOIN account a ON a.id = m.account_id
         WHERE m.org_id = $1 AND m.role = 'Admin' AND NOT a.is_service AND NOT a.is_disabled",
    )
    .bind(org_id)
    .bind(account_id)
    .fetch_one(tx)
    .await?;
    if last {
        return Err(conflict("An org must keep at least one Admin"));
    }
    Ok(())
}

/// Changes the role, or removes the member when `role` is `None`.
async fn set_member(pool: &PgPool, org_id: i64, account_id: i64, role: Option<&str>) -> Result<Json<Value>, Error> {
    let mut tx = pool.begin().await?;
    lock_org(&mut tx, org_id).await?;
    sqlx::query(
        "SELECT 1 FROM org_member m JOIN account a ON a.id = m.account_id
         WHERE m.org_id = $1 AND m.account_id = $2 AND NOT a.is_service",
    )
    .bind(org_id)
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(not_found("Member not found"))?;
    if role != Some("Admin") {
        keep_an_admin(&mut tx, org_id, account_id).await?;
    }
    let change = match role {
        Some(_) => "UPDATE org_member SET role = $3 WHERE org_id = $1 AND account_id = $2",
        None => "DELETE FROM org_member WHERE org_id = $1 AND account_id = $2 AND $3::text IS NULL",
    };
    sqlx::query(change)
        .bind(org_id)
        .bind(account_id)
        .bind(role)
        .execute(&mut *tx)
        .await?;
    rehome(&mut tx, account_id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "message": "Member updated" })))
}

#[derive(Deserialize)]
pub(crate) struct NewRole {
    role: String,
}

pub(crate) async fn change(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(new): Json<NewRole>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    set_member(&pool, me.org_id, id, Some(org_role(&new.role)?)).await
}

pub(crate) async fn change_in(
    me: Session,
    State(pool): State<PgPool>,
    Path((org_id, id)): Path<(i64, i64)>,
    Json(new): Json<NewRole>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    set_member(&pool, org_id, id, Some(org_role(&new.role)?)).await
}

pub(crate) async fn remove(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    set_member(&pool, me.org_id, id, None).await
}

pub(crate) async fn remove_in(
    me: Session,
    State(pool): State<PgPool>,
    Path((org_id, id)): Path<(i64, i64)>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    set_member(&pool, org_id, id, None).await
}

macro_rules! people {
    ($filter:literal) => {
        concat!(
            r#"SELECT id, id::text AS uid, email, email AS login, name, current_org_id AS "orgId",
               is_admin AS "isAdmin", '[]'::jsonb AS "authLabels", true AS "isExternal",
               false AS "isProvisioned", false AS "isExternallySynced",
               -- Orbit says who is a superadmin, at every sign-in.
               true AS "isGrafanaAdminExternallySynced",
               coalesce((SELECT p.data ->> 'theme' FROM preference p
                   WHERE p.account_id = account.id AND p.org_id = current_org_id), '') AS theme,
               (SELECT m.role FROM org_member m
                   WHERE m.account_id = account.id AND m.org_id = current_org_id) AS role, "#,
            avatar!("email"),
            ", ",
            seen_age!(),
            // The name and rights of a person are taken over from Orbit whenever they are seen.
            r#", created_at AS created, last_seen_at AS "updatedAt",
               is_admin AS "isGrafanaAdmin", is_disabled AS "isDisabled", created_at AS "createdAt",
               last_seen_at AS "lastSeenAt" FROM account WHERE "#,
            $filter
        )
    };
}

async fn users(me: Session, State(pool): State<PgPool>, Query(find): Query<Search>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let Db(found) = sqlx::query_scalar(rows!(people!(
        "NOT is_service ORDER BY email LIMIT $2 OFFSET ($1 - 1) * $2"
    )))
    .bind(find.page())
    .bind(find.size())
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

pub(crate) async fn search_users(
    me: Session,
    State(pool): State<PgPool>,
    Query(find): Query<Search>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let Db(found) = sqlx::query_scalar(paged!(
        "users",
        people!("NOT is_service AND (strpos(email, lower($3)) > 0 OR strpos(lower(name), lower($3)) > 0)")
    ))
    .bind(find.page())
    .bind(find.size())
    .bind(find.text())
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lookup {
    login_or_email: String,
}

async fn find_user(me: Session, State(pool): State<PgPool>, Query(by): Query<Lookup>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let found: Option<Db<Value>> = sqlx::query_scalar(concat!(
        "SELECT row_to_json(q) FROM (",
        people!("NOT is_service AND email = lower($1)"),
        ") q"
    ))
    .bind(by.login_or_email.trim())
    .fetch_optional(&pool)
    .await?;
    Ok(Json(found.ok_or(not_found("User not found"))?.0))
}

/// The person who asks.
pub(crate) async fn current(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let Db(mut found): Db<Value> =
        sqlx::query_scalar(concat!("SELECT row_to_json(q) FROM (", people!("id = $1"), ") q"))
            .bind(me.account_id)
            .fetch_one(&pool)
            .await?;
    // A token of a service account and the header that picks an org count for this request only.
    found["orgId"] = json!(me.org_id);
    found["orgRole"] = json!(me.org_role);
    found["isGrafanaAdmin"] = json!(me.is_admin);
    Ok(Json(found))
}

pub(crate) async fn user(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let found: Option<Db<Value>> = sqlx::query_scalar(concat!(
        "SELECT row_to_json(q) FROM (",
        people!("NOT is_service AND id = $1"),
        ") q"
    ))
    .bind(id)
    .fetch_optional(&pool)
    .await?;
    Ok(Json(found.ok_or(not_found("User not found"))?.0))
}

pub(crate) async fn user_orgs(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let Db(found) = sqlx::query_scalar(rows!(
        r#"SELECT o.id AS "orgId", o.name, m.role FROM org_member m JOIN org o ON o.id = m.org_id
           WHERE m.account_id = $1 ORDER BY o.name"#
    ))
    .bind(id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(found))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewUser {
    email: Option<String>,
    login: Option<String>,
    name: Option<String>,
    org_id: Option<i64>,
}

/// Adds a person before their first visit. Orbit signs them in, so there is no password.
pub(crate) async fn create_user(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<NewUser>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let email = new.email.filter(|email| !email.is_empty()).or(new.login);
    let email = email.unwrap_or_default().trim().to_lowercase();
    if !email.contains('@') {
        return Err(bad("An email address is required"));
    }
    let display = name(new.name.as_deref().filter(|n| !n.is_empty()).unwrap_or(&email))?;
    let org_id = new.org_id.unwrap_or(me.org_id);
    let mut tx = pool.begin().await?;
    lock_org(&mut tx, org_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO account (email, name, is_admin, current_org_id) VALUES ($1, $2, false, $3)
         ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(&email)
    .bind(display)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(conflict("That user exists"))?;
    join(&mut tx, org_id, id, "Viewer").await?;
    tx.commit().await?;
    Ok(Json(
        json!({ "message": "User created", "id": id, "uid": id.to_string() }),
    ))
}

/// Starts a change that takes a person out of service, keeping an Admin in each of their orgs.
async fn retire<'a>(me: &Session, pool: &'a PgPool, id: i64) -> Result<sqlx::Transaction<'a, sqlx::Postgres>, Error> {
    if id == me.account_id {
        return Err(bad("You cannot do this to your own account"));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM account WHERE id = $1 AND NOT is_service")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(not_found("User not found"))?;
    let orgs: Vec<i64> = sqlx::query_scalar("SELECT org_id FROM org_member WHERE account_id = $1 ORDER BY org_id")
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
    for org_id in orgs {
        lock_org(&mut tx, org_id).await?;
        keep_an_admin(&mut tx, org_id, id).await?;
    }
    Ok(tx)
}

pub(crate) async fn delete_user(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let mut tx = retire(&me, &pool, id).await?;
    sqlx::query("DELETE FROM quota WHERE kind = 'user' AND subject_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    delete_account(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "message": "User deleted" })))
}

pub(crate) async fn disable(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let mut tx = retire(&me, &pool, id).await?;
    sqlx::query("UPDATE account SET is_disabled = true WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({ "message": "User disabled" })))
}

pub(crate) async fn enable(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    let done = sqlx::query("UPDATE account SET is_disabled = false WHERE id = $1 AND NOT is_service")
        .bind(id)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(not_found("User not found"));
    }
    Ok(Json(json!({ "message": "User enabled" })))
}
