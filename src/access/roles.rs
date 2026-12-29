//! Custom roles, their permissions and who holds them.

use std::collections::HashMap;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, types::Json as Db};

use super::{bad, basic, conflict, name, not_found, require, taken, teams};
use crate::{AppState, error::Error, session, session::Session};

/// The actions that change what someone may do here, the only ones a role may name while
/// permissions are validated. Roles open things for reading, except playlists and the managing of
/// silences and notifications.
pub(crate) const ACTIONS: &[&str] = &[
    "alert.notifications:write",
    "alert.rules:create",
    "alert.rules:delete",
    "alert.rules:read",
    "alert.rules:write",
    "alert.silences:create",
    "alert.silences:write",
    "dashboards:read",
    "datasources:query",
    "folders:read",
    "org.quotas:read",
    "org.users:read",
    "playlists:write",
    "roles:read",
    "secret.securevalues:create",
    "secret.securevalues:delete",
    "secret.securevalues:read",
    "secret.securevalues:write",
    "serviceaccounts:read",
    "teams:read",
];

/// A known action, on nothing in particular, on everything, or on its own kind of thing.
/// What is in a folder can also be named by the folder.
fn known(action: &str, scope: &str) -> bool {
    let kind = action.split([':', '.']).next().unwrap_or_default();
    let kind = if action.starts_with("org.") { "org" } else { kind };
    let of = |kind: &str| scope.strip_prefix(kind).is_some_and(|rest| rest.starts_with(':'));
    ACTIONS.contains(&action)
        && (scope.is_empty()
            || scope == "*"
            || of(kind)
            || (kind == "dashboards" && of("folders"))
            || ((action.starts_with("alert.rules:") || action.starts_with("alert.silences:")) && of("folders"))
            || (kind == "org" && of("users"))
            || (kind == "secret" && of("secret.securevalues")))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/access-control/status", get(status))
        .route("/api/access-control/roles", get(list_shown).post(create))
        .route("/api/access-control/roles/hard-reset", post(basic::reset))
        .route("/api/access-control/roles/{uid}", get(one).put(update).delete(remove))
        .route(
            "/api/access-control/roles/{uid}/assignments",
            get(assignments).put(assign),
        )
        .route(
            "/api/access-control/roles/{uid}/global-bindings",
            get(bindings).put(bind),
        )
        .route("/api/access-control/users/roles/search", post(search_users))
        .route("/api/access-control/teams/roles/search", post(search_teams))
        .route(
            "/api/access-control/users/{id}/roles",
            get(user_roles).put(set_user_roles).post(add_user_role),
        )
        .route("/api/access-control/users/{id}/roles/{uid}", delete(drop_user_role))
        .route(
            "/api/access-control/teams/{id}/roles",
            get(team_roles).put(set_team_roles).post(add_team_role),
        )
        .route("/api/access-control/teams/{id}/roles/{uid}", delete(drop_team_role))
}

/// Who a role is given to: an account (person or service account) or a team.
#[derive(Clone, Copy)]
enum Holder {
    Account,
    Team,
}

impl Holder {
    async fn exists(self, tx: &mut PgConnection, org_id: i64, id: i64) -> Result<(), Error> {
        match self {
            Self::Team => teams::exists(tx, org_id, id).await,
            Self::Account => sqlx::query("SELECT 1 FROM org_member WHERE org_id = $1 AND account_id = $2")
                .bind(org_id)
                .bind(id)
                .fetch_optional(tx)
                .await?
                .map(drop)
                .ok_or(not_found("User not found")),
        }
    }

    async fn give(self, tx: &mut PgConnection, org_id: i64, id: i64, role_id: i64) -> Result<(), Error> {
        let sql = match self {
            Self::Account => {
                "INSERT INTO account_role (org_id, account_id, role_id) VALUES ($1, $2, $3)
                              ON CONFLICT DO NOTHING"
            }
            Self::Team => {
                "INSERT INTO team_role (org_id, team_id, role_id) VALUES ($1, $2, $3)
                           ON CONFLICT DO NOTHING"
            }
        };
        sqlx::query(sql).bind(org_id).bind(id).bind(role_id).execute(tx).await?;
        Ok(())
    }

    /// Takes one role away, or all of them when `role_id` is `None`. Hidden roles stay unless
    /// `hidden` is set.
    async fn take(
        self,
        tx: &mut PgConnection,
        org_id: i64,
        id: i64,
        role_id: Option<i64>,
        hidden: bool,
    ) -> Result<(), Error> {
        let sql = match self {
            Self::Account => {
                "DELETE FROM account_role WHERE org_id = $1 AND account_id = $2
                              AND ($3::bigint IS NULL OR role_id = $3)
                              AND ($4 OR role_id NOT IN (SELECT id FROM role WHERE hidden))"
            }
            Self::Team => {
                "DELETE FROM team_role WHERE org_id = $1 AND team_id = $2
                           AND ($3::bigint IS NULL OR role_id = $3)
                           AND ($4 OR role_id NOT IN (SELECT id FROM role WHERE hidden))"
            }
        };
        sqlx::query(sql)
            .bind(org_id)
            .bind(id)
            .bind(role_id)
            .bind(hidden)
            .execute(tx)
            .await?;
        Ok(())
    }

    async fn roles(self, tx: &mut PgConnection, org_id: i64, id: i64) -> Result<Value, Error> {
        let sql = match self {
            Self::Account => {
                "SELECT coalesce(json_agg(role_json(r) ORDER BY r.name), '[]') FROM role r
                              WHERE r.id IN (SELECT role_id FROM account_role WHERE org_id = $1 AND account_id = $2
                              UNION SELECT role_id FROM global_role_binding WHERE account_id = $2)"
            }
            Self::Team => {
                "SELECT coalesce(json_agg(role_json(r) ORDER BY r.name), '[]') FROM role r
                           JOIN team_role h ON h.role_id = r.id WHERE h.org_id = $1 AND h.team_id = $2"
            }
        };
        let Db(found) = sqlx::query_scalar(sql).bind(org_id).bind(id).fetch_one(tx).await?;
        Ok(found)
    }
}

/// The id of a role this org can see, and whether it is global.
async fn find(tx: &mut PgConnection, org_id: i64, uid: &str) -> Result<(i64, bool), Error> {
    sqlx::query_as("SELECT id, org_id IS NULL FROM role WHERE uid = $1 AND (org_id = $2 OR org_id IS NULL)")
        .bind(uid)
        .bind(org_id)
        .fetch_optional(tx)
        .await?
        .ok_or(not_found("Role not found"))
}

/// Like `find`, for changing the role itself.
async fn writable(me: &Session, tx: &mut PgConnection, uid: &str) -> Result<i64, Error> {
    me.require_org_admin()?;
    // Said outright, so nobody takes a right for gone when it is not.
    if uid.starts_with("basic_") {
        return Err(bad("A basic role cannot be deleted"));
    }
    let (id, global) = find(tx, me.org_id, uid).await?;
    if global {
        me.require_admin()?;
    }
    Ok(id)
}

async fn status(_me: Session) -> Json<Value> {
    Json(json!({ "enabled": true }))
}

async fn load(pool: &PgPool, id: i64) -> Result<Json<Value>, Error> {
    let Db(role) = sqlx::query_scalar("SELECT role_json(r) FROM role r WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(Json(role))
}

pub(crate) async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    require(&me, &pool, "roles:read").await?;
    let Db(roles) = sqlx::query_scalar(
        "SELECT coalesce(json_agg(role_json(r) ORDER BY r.name), '[]') FROM role r
         WHERE org_id = $1 OR org_id IS NULL",
    )
    .bind(me.org_id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(roles))
}

/// What the listings take in the address.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Shown {
    include_hidden: bool,
    delegatable: bool,
    target_org_id: Option<i64>,
}

/// The session as it acts in another org, which only the superadmin may.
fn in_org(mut me: Session, org_id: Option<i64>) -> Result<Session, Error> {
    if let Some(org_id) = org_id.filter(|org_id| *org_id != me.org_id) {
        me.require_admin()?;
        me.org_id = org_id;
        me.org_role = "Admin".into();
    }
    Ok(me)
}

/// The roles a person asked for, each with whether that person may hand it out.
fn without_hidden(Json(mut roles): Json<Value>, include_hidden: bool, admin: bool) -> Json<Value> {
    if let Some(list) = roles.as_array_mut() {
        list.retain(|role| include_hidden || role["hidden"] != true);
        for role in list {
            role["delegatable"] = json!(admin);
        }
    }
    Json(roles)
}

async fn list_shown(me: Session, State(pool): State<PgPool>, Query(by): Query<Shown>) -> Result<Json<Value>, Error> {
    let me = in_org(me, by.target_org_id)?;
    // Only an Admin may hand out roles.
    if by.delegatable && me.org_role != "Admin" {
        return Ok(Json(json!([])));
    }
    let admin = me.org_role == "Admin";
    Ok(without_hidden(list(me, State(pool)).await?, by.include_hidden, admin))
}

pub(crate) async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    require(&me, &pool, "roles:read").await?;
    if let Some(role) = basic::role_of(&uid) {
        return basic::show(&pool, me.org_id, role).await;
    }
    let (id, _) = find(&mut *pool.acquire().await?, me.org_id, &uid).await?;
    let Json(mut role) = load(&pool, id).await?;
    role["delegatable"] = json!(me.org_role == "Admin");
    Ok(Json(role))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
pub(crate) struct Form {
    uid: String,
    name: String,
    display_name: String,
    description: String,
    group: String,
    hidden: bool,
    global: bool,
    permissions: Vec<Permission>,
}

#[derive(Deserialize)]
struct Permission {
    action: String,
    #[serde(default)]
    scope: String,
}

async fn permit(tx: &mut PgConnection, role_id: i64, permissions: &[Permission]) -> Result<(), Error> {
    let off: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM server_setting
         WHERE key = 'rbac.permission_validation_enabled' AND value = 'false')",
    )
    .fetch_one(&mut *tx)
    .await?;
    for permission in permissions {
        if !off && !known(permission.action.trim(), permission.scope.trim()) {
            return Err(bad(
                "No role can give that action with that scope, see the list on the roles page",
            ));
        }
        sqlx::query("INSERT INTO role_permission (role_id, action, scope) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(role_id)
            .bind(name(&permission.action)?)
            .bind(permission.scope.trim())
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(form): Json<Form>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    if form.global {
        me.require_admin()?;
    }
    let uid = match form.uid.trim() {
        "" => session::new_token()?.split_off(48),
        uid => name(uid)?.to_owned(),
    };
    let mut tx = pool.begin().await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO role (org_id, uid, name, display_name, description, group_name, hidden)
         VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind((!form.global).then_some(me.org_id))
    .bind(uid)
    .bind(name(&form.name)?)
    .bind(&form.display_name)
    .bind(&form.description)
    .bind(&form.group)
    .bind(form.hidden)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(conflict("A role with that uid or name exists"))?;
    permit(&mut tx, id, &form.permissions).await?;
    tx.commit().await?;
    load(&pool, id).await
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(form): Json<Form>,
) -> Result<Json<Value>, Error> {
    if let Some(role) = basic::role_of(&uid) {
        let kept: Vec<&str> = form.permissions.iter().map(|p| p.action.trim()).collect();
        return basic::keep(&me, &pool, role, &kept).await;
    }
    let mut tx = pool.begin().await?;
    let id = writable(&me, &mut tx, &uid).await?;
    sqlx::query(
        "UPDATE role SET name = $2, display_name = $3, description = $4, group_name = $5, hidden = $6,
         version = version + 1, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(name(&form.name)?)
    .bind(&form.display_name)
    .bind(&form.description)
    .bind(&form.group)
    .bind(form.hidden)
    .execute(&mut *tx)
    .await
    .map_err(taken)?;
    sqlx::query("DELETE FROM role_permission WHERE role_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    permit(&mut tx, id, &form.permissions).await?;
    tx.commit().await?;
    load(&pool, id).await
}

#[derive(Deserialize)]
pub(crate) struct Force {
    #[serde(default)]
    force: bool,
}

pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Query(how): Query<Force>,
) -> Result<Json<Value>, Error> {
    let mut tx = pool.begin().await?;
    let id = writable(&me, &mut tx, &uid).await?;
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM account_role WHERE role_id = $1)
         OR EXISTS (SELECT 1 FROM global_role_binding WHERE role_id = $1)
         OR EXISTS (SELECT 1 FROM team_role WHERE role_id = $1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if held && !how.force {
        return Err(conflict("The role is assigned, use force to delete it"));
    }
    sqlx::query("DELETE FROM role WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({ "message": "Role deleted" })))
}

/// Writes, or removes, a role that a provisioning file defines.
pub(crate) async fn provision(
    me: Session,
    pool: PgPool,
    uid: &str,
    entry: Value,
    absent: bool,
    exists: bool,
) -> anyhow::Result<()> {
    if absent {
        if exists {
            let force = Query(Force { force: true });
            let _ = remove(me, State(pool), Path(uid.to_owned()), force).await?;
        }
        return Ok(());
    }
    let form: Form = serde_json::from_value(entry)?;
    if exists {
        let _ = update(me, State(pool), Path(uid.to_owned()), Json(form)).await?;
    } else {
        let _ = create(me, State(pool), Json(form)).await?;
    }
    Ok(())
}

/// Gives a role to a team by name, or takes it away.
pub(crate) async fn provision_team(
    pool: &PgPool,
    org_id: i64,
    team: &str,
    uid: &str,
    present: bool,
) -> anyhow::Result<()> {
    let id: i64 = sqlx::query_scalar("SELECT id FROM team WHERE org_id = $1 AND name = $2")
        .bind(org_id)
        .bind(team)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| anyhow::anyhow!("team {team} does not exist"))?;
    let mut tx = pool.begin().await?;
    let (role_id, _) = find(&mut tx, org_id, uid).await?;
    if present {
        Holder::Team.give(&mut tx, org_id, id, role_id).await?;
    } else {
        Holder::Team.take(&mut tx, org_id, id, Some(role_id), true).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The global role of that uid. Only the superadmin says who holds it everywhere.
async fn everywhere(me: &Session, tx: &mut PgConnection, uid: &str) -> Result<i64, Error> {
    me.require_admin()?;
    let (role_id, global) = find(tx, me.org_id, uid).await?;
    if !global {
        return Err(bad("Only a global role can be held in every org"));
    }
    Ok(role_id)
}

async fn bound(tx: &mut PgConnection, role_id: i64) -> Result<Json<Value>, Error> {
    let users: Vec<i64> =
        sqlx::query_scalar("SELECT account_id FROM global_role_binding WHERE role_id = $1 ORDER BY account_id")
            .bind(role_id)
            .fetch_all(tx)
            .await?;
    Ok(Json(json!({ "users": users })))
}

async fn bindings(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    let mut connection = pool.acquire().await?;
    let role_id = everywhere(&me, &mut connection, &uid).await?;
    bound(&mut connection, role_id).await
}

#[derive(Deserialize)]
struct Bindings {
    users: Vec<i64>,
}

/// Replaces who holds the role in every org.
async fn bind(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(new): Json<Bindings>,
) -> Result<Json<Value>, Error> {
    let mut tx = pool.begin().await?;
    let role_id = everywhere(&me, &mut tx, &uid).await?;
    sqlx::query("DELETE FROM global_role_binding WHERE role_id = $1")
        .bind(role_id)
        .execute(&mut *tx)
        .await?;
    let added = sqlx::query(
        "INSERT INTO global_role_binding (account_id, role_id) SELECT id, $2 FROM account WHERE id = ANY($1)",
    )
    .bind(&new.users)
    .bind(role_id)
    .execute(&mut *tx)
    .await?;
    if added.rows_affected() != new.users.len() as u64 {
        return Err(bad("One of the users does not exist, or is named twice"));
    }
    let found = bound(&mut tx, role_id).await?;
    tx.commit().await?;
    Ok(found)
}

async fn holders(tx: &mut PgConnection, org_id: i64, uid: &str) -> Result<Json<Value>, Error> {
    let (role_id, _) = find(tx, org_id, uid).await?;
    let Db(found) = sqlx::query_scalar(
        "SELECT json_build_object('role_uid', $3::text,
         'users', (SELECT coalesce(json_agg(a.id ORDER BY a.id), '[]') FROM account_role h
                   JOIN account a ON a.id = h.account_id
                   WHERE h.org_id = $1 AND h.role_id = $2 AND NOT a.is_service),
         'service_accounts', (SELECT coalesce(json_agg(a.id ORDER BY a.id), '[]') FROM account_role h
                   JOIN account a ON a.id = h.account_id
                   WHERE h.org_id = $1 AND h.role_id = $2 AND a.is_service),
         'teams', (SELECT coalesce(json_agg(team_id ORDER BY team_id), '[]') FROM team_role
                   WHERE org_id = $1 AND role_id = $2))",
    )
    .bind(org_id)
    .bind(role_id)
    .bind(uid)
    .fetch_one(tx)
    .await?;
    Ok(Json(found))
}

pub(crate) async fn assignments(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    require(&me, &pool, "roles:read").await?;
    holders(&mut *pool.acquire().await?, me.org_id, &uid).await
}

#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
pub(crate) struct Assignments {
    users: Vec<i64>,
    teams: Vec<i64>,
    service_accounts: Vec<i64>,
}

/// Replaces who holds the role in this org.
pub(crate) async fn assign(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(new): Json<Assignments>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let mut tx = pool.begin().await?;
    let (role_id, _) = find(&mut tx, me.org_id, &uid).await?;
    for sql in [
        "DELETE FROM account_role WHERE org_id = $1 AND role_id = $2",
        "DELETE FROM team_role WHERE org_id = $1 AND role_id = $2",
    ] {
        sqlx::query(sql).bind(me.org_id).bind(role_id).execute(&mut *tx).await?;
    }
    let accounts = new
        .users
        .iter()
        .chain(&new.service_accounts)
        .map(|id| (Holder::Account, *id));
    for (holder, id) in accounts.chain(new.teams.iter().map(|id| (Holder::Team, *id))) {
        holder.exists(&mut tx, me.org_id, id).await?;
        holder.give(&mut tx, me.org_id, id, role_id).await?;
    }
    let reply = holders(&mut tx, me.org_id, &uid).await?;
    tx.commit().await?;
    Ok(reply)
}

async fn held(me: Session, pool: PgPool, holder: Holder, id: i64) -> Result<Json<Value>, Error> {
    require(&me, &pool, "roles:read").await?;
    let mut db = pool.acquire().await?;
    holder.exists(&mut db, me.org_id, id).await?;
    Ok(Json(holder.roles(&mut db, me.org_id, id).await?))
}

/// How roles are given or taken: replacing what is held, hidden roles too, or in every org.
#[derive(Clone, Copy, Default)]
struct How {
    replace: bool,
    hidden: bool,
    global: bool,
}

/// Adds the roles in `uids`, dropping the others first when `replace` is set.
async fn grant(
    me: Session,
    pool: PgPool,
    holder: Holder,
    id: i64,
    uids: &[String],
    how: How,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    if how.global && matches!(holder, Holder::Team) {
        return Err(bad("A team cannot hold a role in every org"));
    }
    let mut tx = pool.begin().await?;
    holder.exists(&mut tx, me.org_id, id).await?;
    if how.global {
        me.require_admin()?;
        if how.replace {
            sqlx::query(
                "DELETE FROM global_role_binding WHERE account_id = $1
                 AND ($2 OR role_id NOT IN (SELECT id FROM role WHERE hidden))",
            )
            .bind(id)
            .bind(how.hidden)
            .execute(&mut *tx)
            .await?;
        }
        for uid in uids {
            let role_id = everywhere(&me, &mut tx, uid).await?;
            sqlx::query("INSERT INTO global_role_binding (account_id, role_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                .bind(id)
                .bind(role_id)
                .execute(&mut *tx)
                .await?;
        }
    } else {
        if how.replace {
            holder.take(&mut tx, me.org_id, id, None, how.hidden).await?;
        }
        for uid in uids {
            let (role_id, _) = find(&mut tx, me.org_id, uid).await?;
            holder.give(&mut tx, me.org_id, id, role_id).await?;
        }
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Roles updated" })))
}

async fn revoke(
    me: Session,
    pool: PgPool,
    holder: Holder,
    id: i64,
    uid: &str,
    global: bool,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let mut tx = pool.begin().await?;
    holder.exists(&mut tx, me.org_id, id).await?;
    let (role_id, _) = find(&mut tx, me.org_id, uid).await?;
    if global && matches!(holder, Holder::Account) {
        me.require_admin()?;
        sqlx::query("DELETE FROM global_role_binding WHERE account_id = $1 AND role_id = $2")
            .bind(id)
            .bind(role_id)
            .execute(&mut *tx)
            .await?;
    } else {
        holder.take(&mut tx, me.org_id, id, Some(role_id), true).await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Role removed" })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OneRole {
    role_uid: String,
    #[serde(default)]
    global: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManyRoles {
    role_uids: Vec<String>,
    #[serde(default)]
    include_hidden: bool,
    #[serde(default)]
    global: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Everywhere {
    global: bool,
}

macro_rules! holder_routes {
    ($holder:ident, $get:ident, $set:ident, $add:ident, $drop:ident) => {
        async fn $get(
            me: Session,
            State(pool): State<PgPool>,
            Path(id): Path<i64>,
            Query(by): Query<Shown>,
        ) -> Result<Json<Value>, Error> {
            let me = in_org(me, by.target_org_id)?;
            let admin = me.org_role == "Admin";
            Ok(without_hidden(
                held(me, pool, Holder::$holder, id).await?,
                by.include_hidden,
                admin,
            ))
        }

        async fn $set(
            me: Session,
            State(pool): State<PgPool>,
            Path(id): Path<i64>,
            Query(by): Query<Shown>,
            Json(new): Json<ManyRoles>,
        ) -> Result<Json<Value>, Error> {
            let how = How {
                replace: true,
                hidden: new.include_hidden,
                global: new.global,
            };
            grant(
                in_org(me, by.target_org_id)?,
                pool,
                Holder::$holder,
                id,
                &new.role_uids,
                how,
            )
            .await
        }

        async fn $add(
            me: Session,
            State(pool): State<PgPool>,
            Path(id): Path<i64>,
            Json(new): Json<OneRole>,
        ) -> Result<Json<Value>, Error> {
            let how = How {
                global: new.global,
                ..How::default()
            };
            grant(me, pool, Holder::$holder, id, &[new.role_uid], how).await
        }

        async fn $drop(
            me: Session,
            State(pool): State<PgPool>,
            Path((id, uid)): Path<(i64, String)>,
            Query(by): Query<Everywhere>,
        ) -> Result<Json<Value>, Error> {
            revoke(me, pool, Holder::$holder, id, &uid, by.global).await
        }
    };
}
holder_routes!(Account, user_roles, set_user_roles, add_user_role, drop_user_role);
holder_routes!(Team, team_roles, set_team_roles, add_team_role, drop_team_role);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
struct RoleSearch {
    user_ids: Vec<i64>,
    team_ids: Vec<i64>,
    include_hidden: bool,
    org_id: Option<i64>,
}

/// Ids outside this org simply hold no roles.
async fn roles_by_id(me: Session, pool: PgPool, holder: Holder, by: RoleSearch) -> Result<Json<Value>, Error> {
    let me = in_org(me, by.org_id)?;
    require(&me, &pool, "roles:read").await?;
    let ids = match holder {
        Holder::Account => by.user_ids,
        Holder::Team => by.team_ids,
    };
    if ids.len() > 1000 {
        return Err(bad("At most 1000 ids"));
    }
    let mut db = pool.acquire().await?;
    let mut found = HashMap::new();
    for id in ids {
        let roles = Json(holder.roles(&mut db, me.org_id, id).await?);
        found.insert(id, without_hidden(roles, by.include_hidden, me.org_role == "Admin").0);
    }
    Ok(Json(json!(found)))
}

async fn search_users(
    me: Session,
    State(pool): State<PgPool>,
    Json(by): Json<RoleSearch>,
) -> Result<Json<Value>, Error> {
    roles_by_id(me, pool, Holder::Account, by).await
}

async fn search_teams(
    me: Session,
    State(pool): State<PgPool>,
    Json(by): Json<RoleSearch>,
) -> Result<Json<Value>, Error> {
    roles_by_id(me, pool, Holder::Team, by).await
}

#[cfg(test)]
mod tests {
    use super::known;

    #[test]
    fn only_known_actions_with_their_own_scope_pass() {
        assert!(known("teams:read", "teams:*") && known("teams:read", "") && known("dashboards:read", "folders:uid:a"));
        assert!(known("playlists:write", "playlists:uid:a") && known("org.users:read", "users:*"));
        assert!(!known("teams:fly", "") && !known("teams:read", "dashboards:*"));
    }
}
