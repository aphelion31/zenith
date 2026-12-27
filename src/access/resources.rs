//! Permissions on one object: folders, dashboards, data sources, teams, service accounts and
//! contact points.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, not_found};
use crate::{AppState, dashboards, data::query, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/access-control/{resource}/description", get(description))
        .route("/api/access-control/{resource}/{id}", get(list).post(set_many))
        .route("/api/access-control/{resource}/{id}/users/{user}", post(set_user))
        .route("/api/access-control/{resource}/{id}/teams/{team}", post(set_team))
        .route(
            "/api/access-control/{resource}/{id}/builtInRoles/{role}",
            post(set_builtin),
        )
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Folders,
    Dashboards,
    DataSources,
    Teams,
    ServiceAccounts,
    Receivers,
}

impl Kind {
    fn parse(name: &str) -> Result<Self, Error> {
        match name {
            "folders" => Ok(Self::Folders),
            "dashboards" => Ok(Self::Dashboards),
            "datasources" => Ok(Self::DataSources),
            "teams" => Ok(Self::Teams),
            "serviceaccounts" => Ok(Self::ServiceAccounts),
            "receivers" => Ok(Self::Receivers),
            _ => Err(not_found("Unknown resource")),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Folders => "folders",
            Self::Dashboards => "dashboards",
            Self::DataSources => "datasources",
            Self::Teams => "teams",
            Self::ServiceAccounts => "serviceaccounts",
            Self::Receivers => "receivers",
        }
    }

    /// Permission names and their levels, lowest first.
    fn levels(self) -> &'static [(&'static str, i32)] {
        match self {
            Self::Folders | Self::Dashboards | Self::Receivers => &[("View", 1), ("Edit", 2), ("Admin", 4)],
            Self::DataSources => &[("Query", 1), ("Edit", 2), ("Admin", 4)],
            Self::Teams => &[("Member", 0), ("Admin", 4)],
            Self::ServiceAccounts => &[("Edit", 2), ("Admin", 4)],
        }
    }

    /// What everyone holds while nothing was set.
    fn defaults(self) -> Vec<Grant> {
        match self {
            Self::Folders | Self::Dashboards | Self::DataSources | Self::Receivers => {
                vec![Grant::role("Viewer", 1), Grant::role("Editor", 2)]
            }
            Self::Teams | Self::ServiceAccounts => Vec::new(),
        }
    }
}

/// One entry of a list, stored for folders and dashboards in this shape.
#[derive(Clone, Deserialize, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct Grant {
    permission: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[sqlx(rename = "builtin")]
    role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    team_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<i64>,
}

impl Grant {
    fn role(role: &str, permission: i32) -> Self {
        Self {
            permission,
            role: Some(role.into()),
            team_id: None,
            user_id: None,
        }
    }

    fn same_holder(&self, other: &Self) -> bool {
        (&self.role, self.team_id, self.user_id) == (&other.role, other.team_id, other.user_id)
    }
}

/// The object a request is about, after checking that the caller may manage its permissions.
struct Target {
    kind: Kind,
    /// Row id of the object.
    id: i64,
    /// For a dashboard the folder it is in.
    folder: Option<i64>,
}

async fn target(pool: &PgPool, me: &Session, resource: &str, id: &str) -> Result<Target, Error> {
    let kind = Kind::parse(resource)?;
    let mut folder = None;
    let row = match kind {
        Kind::Receivers => {
            // Named as the resource of the frontend is: the name of the contact point, encoded.
            let name = URL_SAFE_NO_PAD
                .decode(id)
                .ok()
                .and_then(|name| String::from_utf8(name).ok())
                .ok_or(not_found("Not found"))?;
            if crate::alerting::contact_points::level(me, pool, &name).await? < 4 {
                me.require_org_admin()?;
            }
            sqlx::query_scalar(
                "INSERT INTO receiver_resource (org_id, name) SELECT $1, $2
                 WHERE EXISTS (SELECT 1 FROM contact_point WHERE org_id = $1 AND name = $2)
                 ON CONFLICT (org_id, name) DO UPDATE SET name = excluded.name RETURNING id",
            )
            .bind(me.org_id)
            .bind(name)
            .fetch_optional(pool)
            .await?
            .ok_or(not_found("Not found"))?
        }
        Kind::Folders => {
            let mut conn = pool.acquire().await?;
            dashboards::require_folder(&mut conn, me, id, dashboards::ADMIN).await?
        }
        Kind::Dashboards => {
            let row = dashboards::require_dashboard(pool, me, id, dashboards::ADMIN).await?;
            folder = sqlx::query_scalar("SELECT folder_id FROM dashboard WHERE org_id = $1 AND id = $2")
                .bind(me.org_id)
                .bind(row)
                .fetch_one(pool)
                .await?;
            row
        }
        _ => {
            let sql = match kind {
                Kind::DataSources => {
                    "SELECT id, resource_level(org_id, 'datasources', id, $3, $4) FROM data_source
                     WHERE org_id = $1 AND uid = $2"
                }
                Kind::Teams => {
                    "SELECT t.id, CASE WHEN $4 = 'Admin' THEN 4 ELSE coalesce((SELECT permission FROM team_member m
                     WHERE m.team_id = t.id AND m.account_id = $3), 0) END FROM team t
                     WHERE t.org_id = $1 AND t.id::text = $2"
                }
                _ => {
                    "SELECT a.id, resource_level(m.org_id, 'serviceaccounts', a.id, $3, $4) FROM account a
                     JOIN org_member m ON m.account_id = a.id
                     WHERE m.org_id = $1 AND a.id::text = $2 AND a.is_service"
                }
            };
            let (row, level): (i64, i32) = sqlx::query_as(sql)
                .bind(me.org_id)
                .bind(id)
                .bind(me.account_id)
                .bind(&me.org_role)
                .fetch_optional(pool)
                .await?
                .ok_or(not_found("Not found"))?;
            if level < 4 {
                me.require_org_admin()?;
            }
            row
        }
    };
    Ok(Target { kind, id: row, folder })
}

/// The entries set on the object itself, `None` when nothing was set.
async fn own(pool: &PgPool, me: &Session, target: &Target) -> Result<Option<Vec<Grant>>, Error> {
    Ok(match target.kind {
        Kind::Folders | Kind::Dashboards => {
            let column = if target.kind == Kind::Folders {
                "SELECT items FROM dashboard_acl WHERE org_id = $1 AND folder_id = $2"
            } else {
                "SELECT items FROM dashboard_acl WHERE org_id = $1 AND dashboard_id = $2"
            };
            let items: Option<sqlx::types::Json<Vec<Grant>>> = sqlx::query_scalar(column)
                .bind(me.org_id)
                .bind(target.id)
                .fetch_optional(pool)
                .await?;
            items.map(|items| items.0)
        }
        Kind::Teams => Some(
            sqlx::query_as(
                "SELECT permission, NULL::text AS builtin, NULL::bigint AS team_id, account_id AS user_id
                 FROM team_member WHERE org_id = $1 AND team_id = $2",
            )
            .bind(me.org_id)
            .bind(target.id)
            .fetch_all(pool)
            .await?,
        ),
        Kind::DataSources | Kind::ServiceAccounts | Kind::Receivers => {
            let rows: Vec<Grant> = sqlx::query_as(
                "SELECT permission, builtin, team_id, account_id AS user_id FROM resource_acl
                 WHERE org_id = $1 AND kind = $2 AND resource_id = $3",
            )
            .bind(me.org_id)
            .bind(target.kind.name())
            .bind(target.id)
            .fetch_all(pool)
            .await?;
            (!rows.is_empty()).then_some(rows)
        }
    })
}

/// Entries coming from the folders above.
async fn inherited(pool: &PgPool, target: &Target) -> Result<Vec<Grant>, Error> {
    let (dashboard, folder) = match target.kind {
        Kind::Dashboards => (Some(target.id), target.folder),
        Kind::Folders => (None, Some(target.id)),
        _ => return Ok(Vec::new()),
    };
    let lists: Vec<sqlx::types::Json<Vec<Grant>>> = sqlx::query_scalar(
        "SELECT items FROM acl_of($1, $2)
         WHERE node_dashboard IS DISTINCT FROM $1 AND ($1::bigint IS NOT NULL OR node_folder IS DISTINCT FROM $2)",
    )
    .bind(dashboard)
    .bind(folder)
    .fetch_all(pool)
    .await?;
    Ok(lists.into_iter().flat_map(|list| list.0).collect())
}

async fn description(_: Session, Path(resource): Path<String>) -> Result<Json<Value>, Error> {
    let kind = Kind::parse(&resource)?;
    let teams = kind != Kind::Teams;
    let names: Vec<&str> = kind.levels().iter().map(|level| level.0).collect();
    let builtin = matches!(
        kind,
        Kind::Folders | Kind::Dashboards | Kind::DataSources | Kind::Receivers
    );
    Ok(Json(json!({
        "assignments": { "users": true, "serviceAccounts": teams, "teams": teams, "builtInRoles": builtin },
        "permissions": names,
    })))
}

pub(crate) async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Path((resource, id)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    let target = target(&pool, &me, &resource, &id).await?;
    let above = inherited(&pool, &target).await?;
    let set = own(&pool, &me, &target).await?;
    // The defaults show while nothing is set here or above.
    let set = match set {
        Some(set) => set,
        None if above.is_empty() => target.kind.defaults(),
        None => Vec::new(),
    };
    let mut found = Vec::new();
    for (grant, is_inherited) in set.iter().map(|g| (g, false)).chain(above.iter().map(|g| (g, true))) {
        type Who = (
            Option<String>,
            Option<bool>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let (login, is_service, team, picture, team_picture): Who = sqlx::query_as(
            "SELECT a.email, a.is_service, t.name, '/avatar/' || md5(a.email),
                    '/avatar/' || md5(coalesce(nullif(t.email, ''), t.name))
             FROM (SELECT) one LEFT JOIN account a ON a.id = $2
             LEFT JOIN team t ON t.org_id = $1 AND t.id = $3",
        )
        .bind(me.org_id)
        .bind(grant.user_id)
        .bind(grant.team_id)
        .fetch_one(&pool)
        .await?;
        let level = target
            .kind
            .levels()
            .iter()
            .rev()
            .find(|level| grant.permission >= level.1);
        let resource = target.kind.name();
        let mut actions = vec![format!("{resource}:read")];
        if grant.permission >= 2 {
            actions.extend([format!("{resource}:write"), format!("{resource}:delete")]);
        }
        if grant.permission >= 4 {
            actions.extend([
                format!("{resource}.permissions:read"),
                format!("{resource}.permissions:write"),
            ]);
        }
        found.push(json!({
            "id": found.len() + 1,
            "permission": level.map(|level| level.0),
            "actions": actions,
            "userId": grant.user_id, "userLogin": login, "isServiceAccount": is_service.unwrap_or(false),
            "teamId": grant.team_id, "team": team, "builtInRole": grant.role,
            "userUid": grant.user_id.map(|id| id.to_string()), "teamUid": grant.team_id.map(|id| id.to_string()),
            "userAvatarUrl": picture, "teamAvatarUrl": team_picture,
            // The set of rights behind an entry is not a role anyone else can hold.
            "roleName": format!("managed:{resource}:{id}:permissions"),
            "isManaged": true, "isInherited": is_inherited,
        }));
    }
    Ok(Json(found.into()))
}

/// Sets, or with an empty permission removes, the entries of some holders.
async fn apply(pool: &PgPool, me: &Session, target: Target, changes: Vec<Change>) -> Result<Json<Value>, Error> {
    let kind = target.kind;
    if matches!(kind, Kind::Folders | Kind::Dashboards) {
        me.require_editor()?;
    }
    let mut grants = Vec::new();
    for change in changes {
        let holders = [
            change.user_id.is_some(),
            change.team_id.is_some(),
            change.built_in_role.is_some(),
        ];
        let allowed = match (kind, &change) {
            (Kind::Teams, change) => change.user_id.is_some(),
            (Kind::ServiceAccounts, change) => change.built_in_role.is_none(),
            _ => true,
        };
        let role_ok = matches!(
            change.built_in_role.as_deref(),
            None | Some("Viewer" | "Editor" | "Admin")
        );
        if holders.iter().filter(|set| **set).count() != 1 || !allowed || !role_ok {
            return Err(bad("Name one user, team or basic role that this resource accepts"));
        }
        let level = match change.permission.as_str() {
            "" => None,
            name => Some(
                kind.levels()
                    .iter()
                    .find(|level| level.0 == name)
                    .ok_or(bad("Unknown permission"))?
                    .1,
            ),
        };
        let known: bool = sqlx::query_scalar(
            "SELECT ($2::bigint IS NULL OR EXISTS (SELECT 1 FROM team WHERE org_id = $1 AND id = $2))
                AND ($3::bigint IS NULL OR EXISTS (SELECT 1 FROM org_member WHERE org_id = $1 AND account_id = $3))",
        )
        .bind(me.org_id)
        .bind(change.team_id)
        .bind(change.user_id)
        .fetch_one(pool)
        .await?;
        if !known {
            return Err(not_found("No such team or member in this org"));
        }
        let holder = Grant {
            permission: level.unwrap_or(0),
            role: change.built_in_role,
            team_id: change.team_id,
            user_id: change.user_id,
        };
        grants.push((holder, level.is_some()));
    }

    // A first change starts from the defaults, so that it does not take them away from everyone.
    let untouched = inherited(pool, &target).await?.is_empty();
    let mut list = match own(pool, me, &target).await? {
        Some(list) => list,
        None if untouched => kind.defaults(),
        None => Vec::new(),
    };
    for (grant, keep) in &grants {
        list.retain(|entry| !entry.same_holder(grant));
        if *keep {
            list.push(grant.clone());
        }
    }

    let mut tx = pool.begin().await?;
    match kind {
        Kind::Folders | Kind::Dashboards => {
            let (folder, dashboard) = if kind == Kind::Folders {
                (Some(target.id), None)
            } else {
                (None, Some(target.id))
            };
            sqlx::query("DELETE FROM dashboard_acl WHERE org_id = $1 AND (folder_id = $2 OR dashboard_id = $3)")
                .bind(me.org_id)
                .bind(folder)
                .bind(dashboard)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO dashboard_acl (org_id, folder_id, dashboard_id, items) VALUES ($1, $2, $3, $4)")
                .bind(me.org_id)
                .bind(folder)
                .bind(dashboard)
                .bind(sqlx::types::Json(&list))
                .execute(&mut *tx)
                .await?;
        }
        Kind::Teams => {
            for (grant, keep) in &grants {
                let sql = if *keep {
                    "INSERT INTO team_member (org_id, team_id, account_id, permission) VALUES ($1, $2, $3, $4)
                     ON CONFLICT (team_id, account_id) DO UPDATE SET permission = excluded.permission"
                } else {
                    "DELETE FROM team_member WHERE org_id = $1 AND team_id = $2 AND account_id = $3 AND $4 >= 0"
                };
                sqlx::query(sql)
                    .bind(me.org_id)
                    .bind(target.id)
                    .bind(grant.user_id)
                    .bind(grant.permission)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        Kind::DataSources | Kind::ServiceAccounts | Kind::Receivers => {
            sqlx::query("DELETE FROM resource_acl WHERE org_id = $1 AND kind = $2 AND resource_id = $3")
                .bind(me.org_id)
                .bind(kind.name())
                .bind(target.id)
                .execute(&mut *tx)
                .await?;
            // An entry for the Admin role changes nothing but keeps an emptied list from
            // falling back to the defaults.
            if list.is_empty() && matches!(kind, Kind::DataSources | Kind::Receivers) {
                list.push(Grant::role("Admin", 4));
            }
            for grant in &list {
                sqlx::query(
                    "INSERT INTO resource_acl (org_id, kind, resource_id, account_id, team_id, builtin, permission)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(me.org_id)
                .bind(kind.name())
                .bind(target.id)
                .bind(grant.user_id)
                .bind(grant.team_id)
                .bind(&grant.role)
                .bind(grant.permission)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Permissions updated" })))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Change {
    user_id: Option<i64>,
    team_id: Option<i64>,
    built_in_role: Option<String>,
    permission: String,
}

#[derive(Deserialize)]
pub(crate) struct Changes {
    permissions: Vec<Change>,
}

pub(crate) async fn set_many(
    me: Session,
    State(pool): State<PgPool>,
    Path((resource, id)): Path<(String, String)>,
    Json(new): Json<Changes>,
) -> Result<Json<Value>, Error> {
    let target = target(&pool, &me, &resource, &id).await?;
    apply(&pool, &me, target, new.permissions).await
}

async fn set_one(
    me: Session,
    pool: PgPool,
    resource: String,
    id: String,
    change: Change,
) -> Result<Json<Value>, Error> {
    let target = target(&pool, &me, &resource, &id).await?;
    apply(&pool, &me, target, vec![change]).await
}

async fn set_user(
    me: Session,
    State(pool): State<PgPool>,
    Path((resource, id, user)): Path<(String, String, i64)>,
    Json(change): Json<Change>,
) -> Result<Json<Value>, Error> {
    let change = Change {
        user_id: Some(user),
        permission: change.permission,
        ..Change::default()
    };
    set_one(me, pool, resource, id, change).await
}

async fn set_team(
    me: Session,
    State(pool): State<PgPool>,
    Path((resource, id, team)): Path<(String, String, i64)>,
    Json(change): Json<Change>,
) -> Result<Json<Value>, Error> {
    let change = Change {
        team_id: Some(team),
        permission: change.permission,
        ..Change::default()
    };
    set_one(me, pool, resource, id, change).await
}

async fn set_builtin(
    me: Session,
    State(pool): State<PgPool>,
    Path((resource, id, role)): Path<(String, String, String)>,
    Json(change): Json<Change>,
) -> Result<Json<Value>, Error> {
    let change = Change {
        built_in_role: Some(role),
        permission: change.permission,
        ..Change::default()
    };
    set_one(me, pool, resource, id, change).await
}

/// The level the session holds on a data source, by its uid. `None` when the org has no such one.
pub async fn source_level(pool: &PgPool, me: &Session, uid: &str) -> Result<Option<i32>, Error> {
    Ok(sqlx::query_scalar(
        "SELECT resource_level(org_id, 'datasources', id, $3, $4) FROM data_source WHERE org_id = $1 AND uid = $2",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(pool)
    .await?)
}

/// Refuses when the account may not query one of the data sources. Unknown uids pass, the query
/// itself reports them.
pub async fn require_sources(
    pool: &PgPool,
    org_id: i64,
    account_id: i64,
    role: &str,
    queries: &[Value],
) -> Result<(), Error> {
    let uids: Vec<&str> = queries.iter().filter_map(query::source_uid).collect();
    // A service map also reads the Prometheus source its Tempo source names.
    let maps: Vec<&str> = queries
        .iter()
        .filter(|query| query["queryType"] == "serviceMap")
        .filter_map(query::source_uid)
        .collect();
    let closed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM data_source WHERE org_id = $1 AND (uid = ANY($2) OR name = ANY($2) OR uid IN (
             SELECT json_data->'serviceMap'->>'datasourceUid' FROM data_source
             WHERE org_id = $1 AND uid = ANY($5)))
         AND resource_level(org_id, 'datasources', id, $3, $4) < 1)",
    )
    .bind(org_id)
    .bind(&uids)
    .bind(account_id)
    .bind(role)
    .bind(&maps)
    .fetch_one(pool)
    .await?;
    if closed {
        return Err(Error::new(
            axum::http::StatusCode::FORBIDDEN,
            "You may not query one of these data sources",
        ));
    }
    Ok(())
}
