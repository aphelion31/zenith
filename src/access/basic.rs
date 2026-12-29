//! Taking actions away from the basic roles of an org, and putting them back.
//!
//! As in Grafana (`accesscontrol.GetOrgRoles` and `BuiltInRolesWithParents`), every basic role has
//! its own set: what is taken from Viewer stays with Editor and Admin until taken there too.

use std::{collections::HashSet, sync::LazyLock};

use axum::{
    Json,
    extract::{MatchedPath, State},
    http::{Method, StatusCode, request::Parts},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{bad, granted};
use crate::{error::Error, session::Session};

/// Set on a page navigation, which only answers with the shell of the frontend.
#[derive(Clone, Copy)]
pub struct Shell;

/// Routes outside `/api` that stay with a changed role. Every other page route of `page_access.tsv`
/// is a classic page, which does not ask per action and is refused.
pub(crate) const OUTSIDE: &[(&str, &str, &str)] = &[
    ("GET", "/bootdata", "-:shell"),
    ("GET", "/avatar/{hash}", "-:shell"),
    ("GET", "/public/{*file}", "-:shell"),
    ("GET", "/public/img/attachments/{name}", "-:open"),
    ("GET", "/public/plugins/{id}/{*file}", "-:shell"),
    ("POST", "/ofrep/v1/evaluate/flags", "-:shell"),
    ("GET", "/goto/{uid}", "-:own"),
    ("GET", "/render/d/{uid}/{slug}", "dashboards:read"),
    ("GET", "/render/d-solo/{uid}/{slug}", "dashboards:read"),
    ("GET", "/health", "-:open"),
    ("GET", "/metrics", "-:open"),
];

/// Method, route as written, and the actions of the fourth column.
static ROUTES: LazyLock<Vec<(&str, &str, &str)>> = LazyLock::new(|| {
    let listed = include_str!("../route_access.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut column = line.split('\t');
            let method = column.next()?;
            let path = column.next()?;
            let _least = column.next()?;
            Some((method, path, column.next()?))
        });
    OUTSIDE.iter().copied().chain(listed).collect()
});

/// The role a uid such as `basic_editor` names.
pub(crate) fn role_of(uid: &str) -> Option<&'static str> {
    match uid {
        "basic_viewer" => Some("Viewer"),
        "basic_editor" => Some("Editor"),
        "basic_admin" => Some("Admin"),
        _ => None,
    }
}

/// What a basic role holds when nothing was taken from it.
fn defaults(role: &str) -> Vec<&'static str> {
    let roles: &[&str] = match role {
        "Admin" => &["Viewer", "Editor", "Admin"],
        "Editor" => &["Viewer", "Editor"],
        _ => &["Viewer"],
    };
    let mut found: Vec<&str> = include_str!("../boot_permissions.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(of, _)| roles.contains(of))
        .map(|(_, action)| action)
        .collect();
    // Held by Admins here, though the frontend is not told of them.
    if role == "Admin" {
        found.extend([
            "datasources.permissions:read",
            "datasources.permissions:write",
            "roles:delete",
            "roles:write",
        ]);
    }
    found.sort_unstable();
    found.dedup();
    found
}

pub(crate) async fn removed(pool: &PgPool, org_id: i64, role: &str) -> Result<HashSet<String>, Error> {
    let found: Vec<String> =
        sqlx::query_scalar("SELECT action FROM basic_role_removed WHERE org_id = $1 AND role = $2")
            .bind(org_id)
            .bind(role)
            .fetch_all(pool)
            .await?;
    Ok(found.into_iter().collect())
}

/// The actions under `/apis`, from the group, the kind and the method. `None` is an unknown route.
pub(crate) fn apis(method: &Method, path: &str) -> Option<String> {
    let mut parts = path
        .trim_start_matches("/apis")
        .split('/')
        .filter(|part| !part.is_empty());
    let Some(group) = parts.next() else {
        return Some("-".into());
    };
    let kind = parts.nth(3).unwrap_or_default();
    let verb = match *method {
        Method::GET => "read",
        Method::POST => "create",
        Method::DELETE => "delete",
        _ => "write",
    };
    let of = |prefix: &str| Some(format!("{prefix}:{verb}"));
    match (group, kind) {
        // Discovery, and what is a person's own.
        (_, "") | ("discovery", _) => Some("-".into()),
        (
            "preferences.grafana.app"
            | "userstorage.grafana.app"
            | "collections.grafana.app"
            | "iam.grafana.app"
            | "quotas.grafana.app"
            | "shorturl.grafana.app",
            _,
        ) => Some("-".into()),
        ("dashboard.grafana.app", "search") => Some("dashboards:read|folders:read".into()),
        ("dashboard.grafana.app", "dashboards") => of("dashboards"),
        ("dashboard.grafana.app", "variables") => of("variables"),
        ("folder.grafana.app", "folders") => of("folders"),
        ("playlist.grafana.app", "playlists") => of("playlists"),
        ("rules.alerting.grafana.app", "searchAlertRules" | "searchRecordingRules") => Some("alert.rules:read".into()),
        ("rules.alerting.grafana.app", _) => of("alert.rules"),
        // Both are queries sent as a POST.
        ("historian.alerting.grafana.app", _) => Some("alert.instances:read".into()),
        ("notifications.alerting.grafana.app", _) if verb == "read" => Some("alert.notifications:read".into()),
        ("notifications.alerting.grafana.app", _) => Some("alert.notifications:write".into()),
        ("provisioning.grafana.app", _) => of("provisioning.repositories"),
        _ => None,
    }
}

/// Actions that a permission on the thing itself can still give, which `access_level` and
/// `resource_level` decide.
fn per_object(action: &str) -> bool {
    ["dashboards", "folders", "datasources"]
        .iter()
        .any(|kind| action.split([':', '.']).next() == Some(kind))
        || by_folder_scope(action)
}

/// Actions a role can name on one folder, which the handler decides. Reading silences is not one:
/// the handlers that list them do not filter by folder.
fn by_folder_scope(action: &str) -> bool {
    action.starts_with("alert.rules:") || matches!(action, "alert.silences:create" | "alert.silences:write")
}

fn refused() -> Error {
    Error::new(StatusCode::FORBIDDEN, "Your role no longer allows this")
}

/// Refuses a request whose action was taken from the caller's basic role, unless a custom role or a
/// permission on a thing gives it. A route that cannot be told is refused.
pub(crate) async fn gate(pool: &PgPool, me: &Session, parts: &Parts, removed: &[String]) -> Result<(), Error> {
    let path = parts.uri.path();
    let method = if parts.method == Method::HEAD {
        &Method::GET
    } else {
        &parts.method
    };
    if parts.extensions.get::<Shell>().is_some() {
        return Ok(());
    }
    let actions = if path.starts_with("/apis") {
        apis(method, path)
    } else {
        parts.extensions.get::<MatchedPath>().and_then(|matched| {
            ROUTES
                .iter()
                .find(|(of, route, _)| *of == method.as_str() && *route == matched.as_str())
                .map(|(_, _, actions)| (*actions).to_owned())
        })
    };
    let mut actions = actions.ok_or_else(refused)?;
    if actions.starts_with('-') {
        return Ok(());
    }
    if actions == "*resource" {
        let kind = path.split('/').nth(3).unwrap_or_default();
        let verb = if method == Method::GET { "read" } else { "write" };
        actions = format!("{kind}.permissions:{verb}");
    }
    let gone = |action: &&str| removed.iter().any(|r| r == action);
    let any = actions.contains('|');
    let wanted: Vec<&str> = actions.split(['|', ',']).collect();
    let denied = if any {
        wanted.iter().all(gone)
    } else {
        wanted.iter().any(gone)
    };
    if !denied {
        return Ok(());
    }
    for action in wanted.iter().filter(|action| gone(action)) {
        // A role may give a rule action on one folder, which the handler decides.
        // The rules of another server have no folder here, so nothing on a folder lets them through.
        let outside = by_folder_scope(action) && (path.starts_with("/api/convert/") || external(path));
        let by_thing = !outside && per_object(action) && listed(pool, me).await?;
        let by_folder = !outside && by_folder_scope(action) && named(pool, me, action).await?;
        if granted(me, pool, action, "").await? || by_thing || by_folder {
            continue;
        }
        return Err(refused());
    }
    Ok(())
}

/// `/api/ruler/<source>/...` and `/api/prometheus/<source>/...`, rules that are not kept here.
fn external(path: &str) -> bool {
    let mut parts = path.split('/').skip(2);
    matches!(parts.next(), Some("ruler" | "prometheus")) && parts.next() != Some("grafana")
}

/// Whether a custom role of this person, or of one of their teams, names the action on anything.
pub(crate) async fn named(pool: &PgPool, me: &Session, action: &str) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM role_permission p WHERE p.action = $3 AND role_allows($1, $2, $3, p.scope))",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(action)
    .fetch_one(pool)
    .await?)
}

/// Whether any permission list or custom role names this person, their role or one of their teams.
async fn listed(pool: &PgPool, me: &Session) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "WITH teams AS (SELECT team_id FROM team_member WHERE account_id = $2)
         SELECT EXISTS (
             SELECT 1 FROM dashboard_acl a, jsonb_array_elements(a.items) i
             WHERE (a.folder_id IN (SELECT id FROM folder WHERE org_id = $1)
                    OR a.dashboard_id IN (SELECT id FROM dashboard WHERE org_id = $1))
               AND ((i ->> 'userId')::bigint = $2 OR i ->> 'role' = $3
                    OR (i ->> 'role' = 'Viewer' AND $3 = 'Editor')
                    OR (i ->> 'teamId')::bigint IN (SELECT team_id FROM teams))
         ) OR EXISTS (
             SELECT 1 FROM resource_acl WHERE org_id = $1
               AND (account_id = $2 OR builtin = $3 OR (builtin = 'Viewer' AND $3 = 'Editor')
                    OR team_id IN (SELECT team_id FROM teams))
         )",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(pool)
    .await?)
}

/// A basic role as the roles API shows it.
pub(crate) async fn show(pool: &PgPool, org_id: i64, role: &str) -> Result<Json<Value>, Error> {
    let gone = removed(pool, org_id, role).await?;
    let permissions: Vec<Value> = defaults(role)
        .into_iter()
        .filter(|action| !gone.contains(*action))
        .map(|action| json!({ "action": action, "scope": "" }))
        .collect();
    let name = role.to_ascii_lowercase();
    Ok(Json(
        json!({ "uid": format!("basic_{name}"), "name": format!("basic:{name}"),
        "displayName": role, "global": false, "permissions": permissions, "comesWith": defaults(role) }),
    ))
}

/// Keeps of a basic role exactly the actions given, which must be ones it comes with.
pub(crate) async fn keep(me: &Session, pool: &PgPool, role: &str, kept: &[&str]) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    if role == "Admin" {
        me.require_admin()?;
    }
    let all = defaults(role);
    if kept.iter().any(|action| !all.contains(action)) {
        return Err(bad(
            "A basic role can only lose actions it comes with, give more with a custom role",
        ));
    }
    let gone: Vec<&str> = all.into_iter().filter(|action| !kept.contains(action)).collect();
    if role == "Admin" && gone.iter().any(|action| action.starts_with("roles:")) {
        return Err(bad("The Admin role keeps the managing of roles"));
    }
    // Which of the two a silence needs depends on what is sent, so they go together.
    let has = |action: &str| gone.contains(&action);
    if has("alert.silences:create") != has("alert.silences:write") {
        return Err(bad("Take away creating and changing silences together"));
    }
    // Nobody gives back what was taken from their own role.
    if !me.is_admin {
        let before = removed(pool, me.org_id, role).await?;
        let own = removed(pool, me.org_id, "Admin").await?;
        if before.iter().any(|action| !has(action) && own.contains(action)) {
            return Err(Error::new(StatusCode::FORBIDDEN, "You do not hold that right yourself"));
        }
    }
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM basic_role_removed WHERE org_id = $1 AND role = $2")
        .bind(me.org_id)
        .bind(role)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO basic_role_removed (org_id, role, action) SELECT $1, $2, unnest($3::text[])")
        .bind(me.org_id)
        .bind(role)
        .bind(&gone)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    show(pool, me.org_id, role).await
}

/// Puts the basic roles of the org back as they come. As in Grafana, not an org Admin's to do.
pub(crate) async fn reset(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    sqlx::query("DELETE FROM basic_role_removed WHERE org_id = $1")
        .bind(me.org_id)
        .execute(&pool)
        .await?;
    Ok(Json(json!({ "message": "Reset performed" })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_of_a_route_can_be_taken_from_the_role_that_needs_it() {
        let text = include_str!("../route_access.tsv");
        for line in text.lines().filter(|line| !line.starts_with('#')) {
            let column: Vec<&str> = line.split('\t').collect();
            let (least, actions) = (column[2], column[3]);
            if least == "server" || actions.starts_with(['-', '*']) {
                continue;
            }
            for action in actions.split(['|', ',']) {
                assert!(defaults("Admin").contains(&action), "{line}: no role can lose {action}");
            }
        }
    }
}
