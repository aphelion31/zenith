//! Pages for the whole server (superadmin) and the custom roles of an org.
//! Dependencies: access, orgs and platform (API handlers).
//! Main functions: router. Side effects: Changes go through those handlers, which check permissions.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Me, Member, Posted, ROLES, Teams, confirmed, field, go, input, members_of, number, output, refusal};
use crate::AppState;
use crate::{
    access::{members, quotas, roles, teams},
    error::Error,
    orgs, platform,
    session::Session,
    ui::{Base, Shell, open, page, problem},
};

const PER_PAGE: i64 = 50;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/server/accounts", get(accounts).post(add_account))
        .route("/admin/server/accounts/{id}", get(account).post(change_account))
        .route("/admin/server/orgs", get(org_list).post(add_org))
        .route("/admin/server/orgs/{id}", get(org).post(change_org))
        .route("/admin/server/stats", get(stats))
        .route("/admin/server/settings", get(settings))
        .route("/admin/server/support-bundle", get(support_bundle))
        .route("/admin/roles", get(role_list).post(add_role))
        .route("/admin/roles/{uid}", get(role).post(change_role))
}

macro_rules! opened {
    ($base:ident, $pool:ident, $me:ident) => {
        match open(&$base, &$pool, $me, "admin").await {
            Ok(opened) => opened,
            Err(status) => return problem($base, status),
        }
    };
}

/// Like `opened!`, and only for the superadmin.
macro_rules! superadmin {
    ($base:ident, $pool:ident, $me:ident) => {{
        let (shell, me) = opened!($base, $pool, $me);
        if let Err(error) = me.require_admin() {
            return problem($base, error.status());
        }
        (shell, me)
    }};
}

macro_rules! loaded {
    ($base:ident, $found:expr) => {
        match $found {
            Ok(found) => found,
            Err(error) => return problem($base, Error::status(&error)),
        }
    };
}

#[derive(Deserialize)]
struct Quota {
    target: String,
    limit: i64,
    used: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Membership {
    org_id: i64,
    name: String,
    role: String,
}

// ---- accounts

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Person {
    id: i64,
    email: String,
    name: String,
    is_admin: bool,
    is_disabled: bool,
    last_seen_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct People {
    total_count: i64,
    users: Vec<Person>,
}

#[derive(Template)]
#[template(path = "admin_server_accounts.html")]
struct Accounts {
    shell: Shell,
    people: Vec<Person>,
    query: String,
    page: i64,
    more: bool,
    error: String,
}

async fn accounts_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    params: HashMap<String, String>,
    refused: Option<Error>,
) -> Response {
    let query = field(&params, "query").to_owned();
    let number = field(&params, "page").parse::<i64>().unwrap_or(1).clamp(1, 1_000_000);
    let found = async {
        let find = input(json!({ "query": query, "page": number, "perpage": PER_PAGE }))?;
        output::<People>(members::search_users(me, State(pool), Query(find)).await?)
    };
    let found = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    let shown = Accounts {
        shell,
        more: number * PER_PAGE < found.total_count,
        people: found.users,
        query,
        page: number,
        error,
    };
    page(status, &shown)
}

async fn accounts(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    accounts_page(base, shell, me, pool, params, None).await
}

async fn add_account(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    let added = async {
        let new = input(json!({ "email": field(&form, "email"), "name": field(&form, "name") }))?;
        members::create_user(me.clone(), State(pool.clone()), Json(new)).await
    };
    match added.await {
        Ok(Json(made)) => go(&base, &format!("/admin/server/accounts/{}", made["id"])),
        Err(error) => accounts_page(base, shell, me, pool, HashMap::new(), Some(error)).await,
    }
}

#[derive(Template)]
#[template(path = "admin_server_account.html")]
struct Account {
    shell: Shell,
    person: Person,
    orgs: Vec<Membership>,
    quotas: Vec<Quota>,
    own: bool,
    error: String,
}

async fn account_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    id: i64,
    refused: Option<Error>,
) -> Response {
    let found = async {
        let person: Person = output(members::user(me.clone(), State(pool.clone()), Path(id)).await?)?;
        let orgs: Vec<Membership> = output(members::user_orgs(me.clone(), State(pool.clone()), Path(id)).await?)?;
        let limits: Vec<Quota> = output(quotas::of_user(me.clone(), State(pool.clone()), Path(id)).await?)?;
        Ok::<_, Error>((person, orgs, limits))
    };
    let (person, orgs, quotas) = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    let own = id == me.account_id;
    page(
        status,
        &Account {
            shell,
            person,
            orgs,
            quotas,
            own,
            error,
        },
    )
}

async fn account(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(id): Path<i64>,
) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    account_page(base, shell, me, pool, id, None).await
}

async fn edit_account(me: Session, pool: PgPool, id: i64, form: &HashMap<String, String>) -> Result<(), Error> {
    let pool = State(pool);
    match field(form, "action") {
        "disable" => {
            let _ = members::disable(me, pool, Path(id)).await?;
        }
        "enable" => {
            let _ = members::enable(me, pool, Path(id)).await?;
        }
        "delete" => {
            confirmed(form)?;
            let _ = members::delete_user(me, pool, Path(id)).await?;
        }
        "quota" => {
            let limit = input(json!({ "limit": number(form, "limit")? }))?;
            let target = field(form, "target").to_owned();
            let _ = quotas::set_user(me, pool, Path((id, target)), Json(limit)).await?;
        }
        _ => return Err(Error::new(StatusCode::BAD_REQUEST, "The form is not complete")),
    }
    Ok(())
}

async fn change_account(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(id): Path<i64>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    match edit_account(me.clone(), pool.clone(), id, &form).await {
        Ok(()) if field(&form, "action") == "delete" => go(&base, "/admin/server/accounts"),
        Ok(()) => go(&base, &format!("/admin/server/accounts/{id}")),
        Err(error) => account_page(base, shell, me, pool, id, Some(error)).await,
    }
}

// ---- orgs

#[derive(Deserialize)]
struct Named {
    id: i64,
    name: String,
}

#[derive(Template)]
#[template(path = "admin_server_orgs.html")]
struct OrgList {
    shell: Shell,
    orgs: Vec<Named>,
    error: String,
}

async fn orgs_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let found = async {
        let find = input(json!({}))?;
        let Json(found) = orgs::all_orgs(me, State(pool), Query(find)).await?;
        output::<Vec<Named>>(Json(json!(found)))
    };
    let orgs = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    page(status, &OrgList { shell, orgs, error })
}

async fn org_list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    orgs_page(base, shell, me, pool, None).await
}

async fn add_org(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me, Form(form): Posted) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    let added = async {
        let new = input(json!({ "name": field(&form, "name") }))?;
        orgs::create_org(me.clone(), State(pool.clone()), Json(new)).await
    };
    match added.await {
        Ok(Json(made)) => go(&base, &format!("/admin/server/orgs/{}", made["orgId"])),
        Err(error) => orgs_page(base, shell, me, pool, Some(error)).await,
    }
}

#[derive(Template)]
#[template(path = "admin_server_org.html")]
struct OrgPage {
    shell: Shell,
    org: Named,
    members: Vec<Member>,
    quotas: Vec<Quota>,
    roles: [&'static str; 3],
    /// The org the superadmin works in cannot be deleted.
    current: bool,
    error: String,
}

async fn org_page(base: Base, shell: Shell, me: Session, pool: PgPool, id: i64, refused: Option<Error>) -> Response {
    let found = async {
        let org: Named = output(orgs::by_id(me.clone(), State(pool.clone()), Path(id)).await?)?;
        let find = input(json!({}))?;
        let list: Vec<Member> =
            output(members::list_in(me.clone(), State(pool.clone()), Path(id), Query(find)).await?)?;
        let limits: Vec<Quota> = output(quotas::of_org(me.clone(), State(pool.clone()), Path(id)).await?)?;
        Ok::<_, Error>((org, list, limits))
    };
    let (org, members, quotas) = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    let current = id == me.org_id;
    page(
        status,
        &OrgPage {
            shell,
            org,
            members,
            quotas,
            roles: ROLES,
            current,
            error,
        },
    )
}

async fn org(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me, Path(id): Path<i64>) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    org_page(base, shell, me, pool, id, None).await
}

async fn edit_org(me: Session, pool: PgPool, id: i64, form: &HashMap<String, String>) -> Result<(), Error> {
    let pool = State(pool);
    match field(form, "action") {
        "add" => {
            let new = input(json!({ "loginOrEmail": field(form, "email"), "role": field(form, "role") }))?;
            let _ = members::add_in(me, pool, Path(id), Json(new)).await?;
        }
        "role" => {
            let new = input(json!({ "role": field(form, "role") }))?;
            let _ = members::change_in(me, pool, Path((id, number(form, "id")?)), Json(new)).await?;
        }
        "remove" => {
            let _ = members::remove_in(me, pool, Path((id, number(form, "id")?))).await?;
        }
        "quota" => {
            let limit = input(json!({ "limit": number(form, "limit")? }))?;
            let target = field(form, "target").to_owned();
            let _ = quotas::set_org(me, pool, Path((id, target)), Json(limit)).await?;
        }
        "delete" => {
            confirmed(form)?;
            let _ = orgs::remove(me, pool, Path(id)).await?;
        }
        _ => {
            let new = input(json!({ "name": field(form, "name") }))?;
            let _ = orgs::rename(me, pool, Path(id), Json(new)).await?;
        }
    }
    Ok(())
}

async fn change_org(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(id): Path<i64>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    match edit_org(me.clone(), pool.clone(), id, &form).await {
        Ok(()) if field(&form, "action") == "delete" => go(&base, "/admin/server/orgs"),
        Ok(()) => go(&base, &format!("/admin/server/orgs/{id}")),
        Err(error) => org_page(base, shell, me, pool, id, Some(error)).await,
    }
}

// ---- statistics and settings

#[derive(Template)]
#[template(path = "admin_server_values.html")]
struct Values {
    shell: Shell,
    title: &'static str,
    about: &'static str,
    values: Vec<(String, String)>,
}

/// (key in the reply, label)
const STATS: [(&str, &str); 12] = [
    ("orgs", "Orgs"),
    ("users", "Accounts"),
    ("dailyActiveUsers", "Seen in the last day"),
    ("monthlyActiveUsers", "Seen in the last 30 days"),
    ("admins", "Org admins"),
    ("editors", "Editors"),
    ("viewers", "Viewers"),
    ("dashboards", "Dashboards"),
    ("datasources", "Data sources"),
    ("alerts", "Alert rules"),
    ("playlists", "Playlists"),
    ("snapshots", "Snapshots"),
];

async fn stats(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    let Json(found) = loaded!(base, orgs::stats(me, State(pool)).await);
    let values = STATS
        .iter()
        .map(|(key, label)| ((*label).to_owned(), found[*key].to_string()))
        .collect();
    let shown = Values {
        shell,
        title: "Statistics",
        about: "Counted over every org.",
        values,
    };
    page(StatusCode::OK, &shown)
}

/// The support bundle, for superadmins unless `support_bundles.server_admin_only` is off.
async fn support_bundle(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    if platform::stored(&pool, "support_bundles.enabled").await.as_deref() == Some("false") {
        return problem(base, StatusCode::NOT_FOUND);
    }
    let open = platform::stored(&pool, "support_bundles.server_admin_only")
        .await
        .as_deref()
        == Some("false");
    let mut me = match me {
        Ok(me) if open && me.org_role == "Admin" => me,
        me => superadmin!(base, pool, me).1,
    };
    // The statistics are the server's, which whoever may have the bundle may read in it.
    me.is_admin = true;
    let Json(stats) = loaded!(base, orgs::stats(me, State(pool.clone())).await);
    let (name, bytes) = loaded!(base, platform::support_bundle(&pool, json!(stats)).await);
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
        (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
    ];
    (headers, bytes).into_response()
}

async fn settings(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = superadmin!(base, pool, me);
    let Json(found) = loaded!(base, platform::settings(me, State(pool)).await);
    let mut values = Vec::new();
    for (section, names) in found.as_object().into_iter().flatten() {
        for (name, value) in names.as_object().into_iter().flatten() {
            let key = if section.is_empty() {
                name.clone()
            } else {
                format!("{section}.{name}")
            };
            values.push((key, value.as_str().unwrap_or_default().to_owned()));
        }
    }
    values.sort();
    let shown = Values {
        shell,
        title: "Settings",
        about: "Read from the environment when the server started. Change them there and restart. Secrets are not listed.",
        values,
    };
    page(StatusCode::OK, &shown)
}

// ---- custom roles

#[derive(Deserialize)]
struct Permission {
    action: String,
    #[serde(default)]
    scope: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
struct Role {
    uid: String,
    name: String,
    display_name: String,
    description: String,
    global: bool,
    group: String,
    hidden: bool,
    permissions: Vec<Permission>,
}

#[derive(Template)]
#[template(path = "admin_roles.html")]
struct RoleList {
    shell: Shell,
    roles: Vec<Role>,
    can_edit: bool,
    error: String,
    known: &'static [&'static str],
}

async fn roles_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let can_edit = me.require_org_admin().is_ok();
    let found = async { output::<Vec<Role>>(roles::list(me, State(pool)).await?) };
    let roles = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    page(
        status,
        &RoleList {
            shell,
            roles,
            can_edit,
            error,
            known: roles::ACTIONS,
        },
    )
}

async fn role_list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me);
    roles_page(base, shell, me, pool, None).await
}

/// The role form: one permission per line, the action and then an optional scope.
fn role_body(form: &HashMap<String, String>) -> Value {
    let permissions: Vec<Value> = field(form, "permissions")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            // A scope that names something may hold spaces.
            let (action, scope) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            json!({ "action": action, "scope": scope.trim() })
        })
        .collect();
    json!({
        "name": field(form, "name"),
        "displayName": field(form, "displayName"),
        "description": field(form, "description"),
        "permissions": permissions,
    })
}

async fn add_role(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    let added = async {
        let new = input(role_body(&form))?;
        output::<Role>(roles::create(me.clone(), State(pool.clone()), Json(new)).await?)
    };
    match added.await {
        Ok(role) => go(&base, &format!("/admin/roles/{}", role.uid)),
        Err(error) => roles_page(base, shell, me, pool, Some(error)).await,
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Holders {
    users: Vec<i64>,
    teams: Vec<i64>,
    service_accounts: Vec<i64>,
}

#[derive(Template)]
#[template(path = "admin_role.html")]
struct RolePage {
    shell: Shell,
    role: Role,
    permissions: String,
    /// (form name, label, holds the role)
    holders: Vec<(String, String, bool)>,
    can_edit: bool,
    error: String,
    known: &'static [&'static str],
}

async fn role_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    uid: String,
    refused: Option<Error>,
) -> Response {
    let can_edit = me.require_org_admin().is_ok();
    let found = async {
        let role: Role = output(roles::one(me.clone(), State(pool.clone()), Path(uid.clone())).await?)?;
        let held: Holders = output(roles::assignments(me.clone(), State(pool.clone()), Path(uid)).await?)?;
        let mut holders = Vec::new();
        if can_edit {
            for person in members_of(&me, &pool, "").await? {
                let held = held.users.contains(&person.user_id);
                holders.push((format!("user_{}", person.user_id), person.email, held));
            }
            // Holders the lists below do not reach are kept too.
            let listed: Vec<String> = holders.iter().map(|h| h.0.clone()).collect();
            let find = input(json!({}))?;
            let all: Teams =
                output(teams::search(me.clone(), State(pool.clone()), Query(find), Query(Vec::new())).await?)?;
            for id in held.teams.iter().filter(|id| !all.teams.iter().any(|t| t.id == **id)) {
                holders.push((format!("team_{id}"), String::new(), true));
            }
            for id in &held.users {
                let name = format!("user_{id}");
                if !listed.contains(&name) {
                    holders.push((name, String::new(), true));
                }
            }
            for team in all.teams {
                let held = held.teams.contains(&team.id);
                holders.push((format!("team_{}", team.id), format!("Team {}", team.name), held));
            }
            // Kept as they are, service accounts are not picked here.
            holders.extend(
                held.service_accounts
                    .iter()
                    .map(|id| (format!("service_{id}"), String::new(), true)),
            );
        }
        Ok::<_, Error>((role, holders))
    };
    let (role, holders) = loaded!(base, found.await);
    let permissions: Vec<String> = role
        .permissions
        .iter()
        .map(|p| format!("{} {}", p.action, p.scope).trim_end().to_owned())
        .collect();
    let (status, error) = refusal(refused);
    let shown = RolePage {
        known: roles::ACTIONS,
        shell,
        permissions: permissions.join("\n"),
        role,
        holders,
        can_edit,
        error,
    };
    page(status, &shown)
}

async fn role(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    role_page(base, shell, me, pool, uid, None).await
}

async fn edit_role(me: Session, pool: PgPool, uid: String, form: &HashMap<String, String>) -> Result<(), Error> {
    let pool = State(pool);
    match field(form, "action") {
        "assign" => {
            let ids = |prefix: &str| {
                form.keys()
                    .filter_map(|key| key.strip_prefix(prefix)?.parse::<i64>().ok())
                    .collect::<Vec<_>>()
            };
            let new = input(json!({
                "users": ids("user_"),
                "teams": ids("team_"),
                "service_accounts": ids("service_"),
            }))?;
            let _ = roles::assign(me, pool, Path(uid), Json(new)).await?;
        }
        "delete" => {
            confirmed(form)?;
            // Confirmed on the page, so holders lose it with the role.
            let force = input(json!({ "force": true }))?;
            let _ = roles::remove(me, pool, Path(uid), Query(force)).await?;
        }
        _ => {
            // The form has no group and no hidden box, so those stay as they are.
            let old: Role = output(roles::one(me.clone(), pool.clone(), Path(uid.clone())).await?)?;
            let mut body = role_body(form);
            body["group"] = json!(old.group);
            body["hidden"] = json!(old.hidden);
            let new = input(body)?;
            let _ = roles::update(me, pool, Path(uid), Json(new)).await?;
        }
    }
    Ok(())
}

async fn change_role(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    match edit_role(me.clone(), pool.clone(), uid.clone(), &form).await {
        Ok(()) if field(&form, "action") == "delete" => go(&base, "/admin/roles"),
        Ok(()) => go(&base, &format!("/admin/roles/{uid}")),
        Err(error) => role_page(base, shell, me, pool, uid, Some(error)).await,
    }
}
