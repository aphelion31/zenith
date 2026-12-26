//! Administration pages of an org: people, teams, service accounts and the org itself.
//! Dependencies: access, orgs and dashboards::preferences (API handlers).
//! Main functions: router. Side effects: Changes go through those handlers, which check permissions.

use std::collections::HashMap;

mod server;

use askama::Template;
use axum::Extension;
use axum::{
    Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{
    AppState,
    access::{members, teams, tokens},
    advisor,
    dashboards::preferences,
    data::Key,
    error::Error,
    orgs,
    session::Session,
};

const ROLES: [&str; 3] = ["Viewer", "Editor", "Admin"];
/// (seconds, label), 0 never expires.
const LIFETIMES: [(i64, &str); 4] = [
    (2_592_000, "30 days"),
    (7_776_000, "90 days"),
    (31_536_000, "1 year"),
    (0, "No end"),
];

pub fn router() -> Router<AppState> {
    Router::new()
        .merge(server::router())
        .route("/admin", get(hub))
        .route("/admin/advisor", get(advice))
        .route("/admin/users", get(users).post(change_users))
        .route("/admin/teams", get(team_list).post(add_team))
        .route("/admin/teams/{id}", get(team).post(change_team))
        .route("/admin/service-accounts", get(account_list).post(add_account))
        .route("/admin/service-accounts/{id}", get(account).post(change_account))
        .route("/admin/org", get(org).post(change_org))
}

type Posted = Form<HashMap<String, String>>;
type Me = Result<Session, Error>;

fn field<'a>(form: &'a HashMap<String, String>, name: &str) -> &'a str {
    form.get(name).map(|v| v.trim()).unwrap_or_default()
}

/// A request body or query as the API handlers take it.
fn input<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The form is not complete"))
}

/// An API reply as the fields a page shows.
fn output<T: DeserializeOwned>(Json(value): Json<Value>) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "Unexpected reply"))
}

fn number(form: &HashMap<String, String>, name: &str) -> Result<i64, Error> {
    field(form, name)
        .parse()
        .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The form is not complete"))
}

/// A removal needs its box ticked, so one stray click deletes nothing.
fn confirmed(form: &HashMap<String, String>) -> Result<(), Error> {
    if form.contains_key("confirm") {
        return Ok(());
    }
    Err(Error::new(
        StatusCode::BAD_REQUEST,
        "Tick the box to confirm the removal",
    ))
}

fn go(base: &Base, path: &str) -> Response {
    Redirect::to(&base.url(path)).into_response()
}

/// Status and message of a refused change.
fn refusal(refused: Option<Error>) -> (StatusCode, String) {
    refused.map_or((StatusCode::OK, String::new()), |e| (e.status(), e.to_string()))
}

macro_rules! opened {
    ($base:ident, $pool:ident, $me:ident) => {
        match open(&$base, &$pool, $me, "admin").await {
            Ok(opened) => opened,
            Err(status) => return problem($base, status),
        }
    };
}

macro_rules! loaded {
    ($base:ident, $found:expr) => {
        match $found {
            Ok(found) => found,
            Err(error) => return problem($base, Error::status(&error)),
        }
    };
}

#[derive(Template)]
#[template(path = "admin.html")]
struct Hub {
    shell: Shell,
    server: bool,
}

async fn hub(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me);
    if let Err(error) = me.require_org_admin() {
        return problem(base, error.status());
    }
    let server = me.require_admin().is_ok();
    page(StatusCode::OK, &Hub { shell, server })
}

#[derive(Template)]
#[template(path = "admin_advisor.html")]
struct Advice {
    shell: Shell,
    /// Nothing before the checks were asked for: they call every data source.
    checks: Option<Vec<advisor::Check>>,
    /// When the scheduled run shown was made, empty for one asked for now.
    at: String,
}

async fn advice(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    loaded!(base, me.require_org_admin());
    let (at, checks) = match params.contains_key("run") {
        true => {
            let checks = loaded!(base, advisor::run(&pool, &Key::from_env(), &me).await);
            (String::new(), Some(checks))
        }
        false => advisor::last(me.org_id).map_or((String::new(), None), |(at, checks)| (at, Some(checks))),
    };
    page(StatusCode::OK, &Advice { shell, checks, at })
}

// ---- people

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Member {
    user_id: i64,
    email: String,
    name: String,
    role: String,
    is_disabled: bool,
}

#[derive(Template)]
#[template(path = "admin_users.html")]
struct Users {
    shell: Shell,
    members: Vec<Member>,
    query: String,
    can_edit: bool,
    roles: [&'static str; 3],
    error: String,
}

async fn members_of(me: &Session, pool: &PgPool, query: &str) -> Result<Vec<Member>, Error> {
    let find = input(json!({ "query": query }))?;
    output(members::list(me.clone(), State(pool.clone()), Query(find)).await?)
}

async fn users_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    query: String,
    refused: Option<Error>,
) -> Response {
    let members = loaded!(base, members_of(&me, &pool, &query).await);
    let (status, error) = refusal(refused);
    let can_edit = me.require_org_admin().is_ok();
    page(
        status,
        &Users {
            shell,
            members,
            query,
            can_edit,
            roles: ROLES,
            error,
        },
    )
}

async fn users(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    let query = field(&params, "query").to_owned();
    users_page(base, shell, me, pool, query, None).await
}

async fn change_member(me: Session, pool: PgPool, form: &HashMap<String, String>) -> Result<(), Error> {
    let pool = State(pool);
    match field(form, "action") {
        "add" => {
            let new = input(json!({ "loginOrEmail": field(form, "email"), "role": field(form, "role") }))?;
            let _ = members::add(me, pool, Json(new)).await?;
        }
        "remove" => {
            let _ = members::remove(me, pool, Path(number(form, "id")?)).await?;
        }
        _ => {
            let new = input(json!({ "role": field(form, "role") }))?;
            let _ = members::change(me, pool, Path(number(form, "id")?), Json(new)).await?;
        }
    }
    Ok(())
}

async fn change_users(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    match change_member(me.clone(), pool.clone(), &form).await {
        Ok(()) => go(&base, "/admin/users"),
        Err(error) => users_page(base, shell, me, pool, String::new(), Some(error)).await,
    }
}

// ---- teams

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Team {
    id: i64,
    name: String,
    email: String,
    member_count: i64,
}

#[derive(Deserialize)]
struct Teams {
    teams: Vec<Team>,
}

#[derive(Template)]
#[template(path = "admin_teams.html")]
struct TeamList {
    shell: Shell,
    teams: Vec<Team>,
    can_edit: bool,
    error: String,
}

async fn teams_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let found = async {
        let find = input(json!({}))?;
        output::<Teams>(teams::search(me.clone(), State(pool.clone()), Query(find), Query(Vec::new())).await?)
    };
    let teams = loaded!(base, found.await).teams;
    let (status, error) = refusal(refused);
    let can_edit = me.require_org_admin().is_ok();
    page(
        status,
        &TeamList {
            shell,
            teams,
            can_edit,
            error,
        },
    )
}

async fn team_list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me);
    teams_page(base, shell, me, pool, None).await
}

async fn add_team(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    let added = async {
        let new = input(json!({ "name": field(&form, "name"), "email": field(&form, "email") }))?;
        teams::create(me.clone(), State(pool.clone()), Json(new)).await
    };
    match added.await {
        Ok(_) => go(&base, "/admin/teams"),
        Err(error) => teams_page(base, shell, me, pool, Some(error)).await,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TeamMember {
    user_id: i64,
    email: String,
    name: String,
    permission: i64,
}

#[derive(Template)]
#[template(path = "admin_team.html")]
struct TeamPage {
    shell: Shell,
    team: Team,
    members: Vec<TeamMember>,
    /// Org members who are not in the team yet.
    others: Vec<Member>,
    can_edit: bool,
    /// Only an org admin removes a team.
    can_delete: bool,
    /// The language of members who chose none.
    language: String,
    languages: Vec<(&'static str, &'static str)>,
    error: String,
}

async fn team_page(base: Base, shell: Shell, me: Session, pool: PgPool, id: i64, refused: Option<Error>) -> Response {
    let can_edit = teams::manage(&pool, &me, id).await.is_ok();
    let can_delete = me.require_org_admin().is_ok();
    let found = async {
        let team: Team = output(teams::one(me.clone(), State(pool.clone()), Path(id)).await?)?;
        let members: Vec<TeamMember> = output(teams::members(me.clone(), State(pool.clone()), Path(id)).await?)?;
        let mut others = Vec::new();
        if can_edit {
            // Someone who may manage the team but not list the org's people adds nobody here.
            others = members_of(&me, &pool, "").await.unwrap_or_default();
            others.retain(|o| !members.iter().any(|m| m.user_id == o.user_id));
        }
        let language = match can_edit {
            true => {
                let Json(chosen) = preferences::team(me.clone(), State(pool.clone()), Path(id)).await?;
                chosen["language"].as_str().unwrap_or_default().to_owned()
            }
            false => String::new(),
        };
        Ok::<_, Error>((team, members, others, language))
    };
    let (team, members, others, language) = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    page(
        status,
        &TeamPage {
            shell,
            team,
            members,
            others,
            can_edit,
            can_delete,
            language,
            languages: super::i18n::choices("The default of the org"),
            error,
        },
    )
}

async fn team(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me, Path(id): Path<i64>) -> Response {
    let (shell, me) = opened!(base, pool, me);
    team_page(base, shell, me, pool, id, None).await
}

async fn edit_team(me: Session, pool: PgPool, id: i64, form: &HashMap<String, String>) -> Result<(), Error> {
    let pool = State(pool);
    match field(form, "action") {
        "add" => {
            let new = input(json!({ "userId": number(form, "user")? }))?;
            let _ = teams::add_member(me, pool, Path(id), Json(new)).await?;
        }
        "remove" => {
            let _ = teams::remove_member(me, pool, Path((id, number(form, "user")?))).await?;
        }
        "permission" => {
            let new = input(json!({ "permission": number(form, "permission")? }))?;
            let _ = teams::set_member(me, pool, Path((id, number(form, "user")?)), Json(new)).await?;
        }
        "language" => {
            let new = input(json!({ "language": field(form, "language") }))?;
            let _ = preferences::patch_team(me, pool, Path(id), Json(new)).await?;
        }
        "delete" => {
            confirmed(form)?;
            let _ = teams::remove(me, pool, Path(id)).await?;
        }
        _ => {
            let new = input(json!({ "name": field(form, "name"), "email": field(form, "email") }))?;
            let _ = teams::update(me, pool, Path(id), Json(new)).await?;
        }
    }
    Ok(())
}

async fn change_team(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(id): Path<i64>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    match edit_team(me.clone(), pool.clone(), id, &form).await {
        Ok(()) if field(&form, "action") == "delete" => go(&base, "/admin/teams"),
        Ok(()) => go(&base, &format!("/admin/teams/{id}")),
        Err(error) => team_page(base, shell, me, pool, id, Some(error)).await,
    }
}

// ---- service accounts

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    id: i64,
    name: String,
    role: String,
    is_disabled: bool,
    tokens: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Accounts {
    service_accounts: Vec<Account>,
}

#[derive(Template)]
#[template(path = "admin_accounts.html")]
struct AccountList {
    shell: Shell,
    accounts: Vec<Account>,
    can_edit: bool,
    roles: [&'static str; 3],
    error: String,
}

async fn accounts_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let found = async {
        let (find, filter) = (input(json!({}))?, input(json!({}))?);
        output::<Accounts>(tokens::search(me.clone(), State(pool.clone()), Query(find), Query(filter)).await?)
    };
    let accounts = loaded!(base, found.await).service_accounts;
    let (status, error) = refusal(refused);
    let can_edit = me.require_org_admin().is_ok();
    page(
        status,
        &AccountList {
            shell,
            accounts,
            can_edit,
            roles: ROLES,
            error,
        },
    )
}

async fn account_list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me);
    accounts_page(base, shell, me, pool, None).await
}

async fn add_account(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    let added = async {
        let new = input(json!({ "name": field(&form, "name"), "role": field(&form, "role") }))?;
        output::<Account>(tokens::create(me.clone(), State(pool.clone()), Json(new)).await?)
    };
    match added.await {
        Ok(account) => go(&base, &format!("/admin/service-accounts/{}", account.id)),
        Err(error) => accounts_page(base, shell, me, pool, Some(error)).await,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Token {
    id: i64,
    name: String,
    expiration: Option<String>,
    last_used_at: Option<String>,
    has_expired: bool,
}

#[derive(Template)]
#[template(path = "admin_account.html")]
struct AccountPage {
    shell: Shell,
    account: Account,
    tokens: Vec<Token>,
    can_edit: bool,
    roles: [&'static str; 3],
    lifetimes: [(i64, &'static str); 4],
    /// A token just created, shown this once.
    key: String,
    error: String,
}

async fn account_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    id: i64,
    key: String,
    refused: Option<Error>,
) -> Response {
    let found = async {
        let account: Account = output(tokens::one(me.clone(), State(pool.clone()), Path(id)).await?)?;
        let list: Vec<Token> = output(tokens::tokens(me.clone(), State(pool.clone()), Path(id)).await?)?;
        Ok::<_, Error>((account, list))
    };
    let (account, tokens) = loaded!(base, found.await);
    let (status, error) = refusal(refused);
    let can_edit = tokens::managed(&pool, &me, id).await.is_ok();
    let shown = AccountPage {
        shell,
        account,
        tokens,
        can_edit,
        roles: ROLES,
        lifetimes: LIFETIMES,
        key,
        error,
    };
    page(status, &shown)
}

async fn account(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(id): Path<i64>,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    account_page(base, shell, me, pool, id, String::new(), None).await
}

/// Returns the new token when one was created.
async fn edit_account(me: Session, pool: PgPool, id: i64, form: &HashMap<String, String>) -> Result<String, Error> {
    let pool = State(pool);
    match field(form, "action") {
        "token" => {
            let ttl = number(form, "lifetime")?;
            let new = input(json!({ "name": field(form, "name"), "secondsToLive": ttl }))?;
            let Json(made) = tokens::create_token(me, pool, Path(id), Json(new)).await?;
            return Ok(made["key"].as_str().unwrap_or_default().to_owned());
        }
        "revoke" => {
            let _ = tokens::revoke(me, pool, Path((id, number(form, "token")?))).await?;
        }
        "delete" => {
            confirmed(form)?;
            let _ = tokens::remove(me, pool, Path(id)).await?;
        }
        _ => {
            let disabled = form.contains_key("disabled");
            let new =
                input(json!({ "name": field(form, "name"), "role": field(form, "role"), "isDisabled": disabled }))?;
            let _ = tokens::update(me, pool, Path(id), Json(new)).await?;
        }
    }
    Ok(String::new())
}

async fn change_account(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(id): Path<i64>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    match edit_account(me.clone(), pool.clone(), id, &form).await {
        // The key is in this reply only, so no redirect.
        Ok(key) if !key.is_empty() => account_page(base, shell, me, pool, id, key, None).await,
        Ok(_) if field(&form, "action") == "delete" => go(&base, "/admin/service-accounts"),
        Ok(_) => go(&base, &format!("/admin/service-accounts/{id}")),
        Err(error) => account_page(base, shell, me, pool, id, String::new(), Some(error)).await,
    }
}

// ---- the org

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Address {
    address1: String,
    address2: String,
    city: String,
    state: String,
    zip_code: String,
    country: String,
}

#[derive(Deserialize)]
struct Details {
    name: String,
    #[serde(default)]
    address: Option<Address>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Preferences {
    theme: String,
    language: String,
    timezone: String,
    week_start: String,
    #[serde(rename = "homeDashboardUID")]
    home_dashboard_uid: String,
}

#[derive(Template)]
#[template(path = "admin_org.html")]
struct Org {
    shell: Shell,
    name: String,
    /// (field, label, value)
    address: [(&'static str, &'static str, String); 6],
    preferences: Preferences,
    themes: [(&'static str, &'static str); 4],
    days: Vec<(String, String)>,
    languages: Vec<(&'static str, &'static str)>,
    error: String,
}

async fn org_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    if let Err(error) = me.require_org_admin() {
        return problem(base, error.status());
    }
    let found = async {
        let details: Details = output(orgs::current_org(me.clone(), State(pool.clone())).await?)?;
        let preferences: Preferences = output(preferences::org(me.clone(), State(pool.clone())).await?)?;
        Ok::<_, Error>((details, preferences))
    };
    let (details, preferences) = loaded!(base, found.await);
    let a = details.address.unwrap_or_default();
    let (status, error) = refusal(refused);
    let mut days: Vec<(String, String)> = [
        ("", "Follow the browser"),
        ("monday", "Monday"),
        ("saturday", "Saturday"),
        ("sunday", "Sunday"),
    ]
    .map(|(v, l)| (v.to_owned(), l.to_owned()))
    .into();
    // A day set through the API is kept, not silently replaced by the first choice.
    if !days.iter().any(|d| d.0 == preferences.week_start) {
        days.push((preferences.week_start.clone(), preferences.week_start.clone()));
    }
    let shown = Org {
        shell,
        name: details.name,
        address: [
            ("address1", "Street", a.address1),
            ("address2", "Building or floor", a.address2),
            ("city", "City", a.city),
            ("state", "State or province", a.state),
            ("zipCode", "Postal code", a.zip_code),
            ("country", "Country", a.country),
        ],
        preferences,
        themes: [
            ("", "Each person's own"),
            ("system", "Follow the device"),
            ("light", "Light"),
            ("dark", "Dark"),
        ],
        days,
        languages: super::i18n::choices("The server's default"),
        error,
    };
    page(status, &shown)
}

async fn org(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = opened!(base, pool, me);
    org_page(base, shell, me, pool, None).await
}

async fn edit_org(me: Session, pool: PgPool, form: &HashMap<String, String>) -> Result<(), Error> {
    let pool = State(pool);
    match field(form, "action") {
        "address" => {
            let parts = ["address1", "address2", "city", "state", "zipCode", "country"];
            let new: serde_json::Map<String, Value> =
                parts.iter().map(|p| ((*p).to_owned(), json!(field(form, p)))).collect();
            let _ = orgs::address_current(me, pool, Json(input(Value::Object(new))?)).await?;
        }
        "preferences" => {
            let new = input(json!({
                "theme": field(form, "theme"),
                "language": field(form, "language"),
                "timezone": field(form, "timezone"),
                "weekStart": field(form, "weekStart"),
                "homeDashboardUID": field(form, "home"),
            }))?;
            let _ = preferences::patch_org(me, pool, Json(new)).await?;
        }
        _ => {
            let new = input(json!({ "name": field(form, "name") }))?;
            let _ = orgs::rename_current(me, pool, Json(new)).await?;
        }
    }
    Ok(())
}

async fn change_org(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(form): Posted,
) -> Response {
    let (shell, me) = opened!(base, pool, me);
    match edit_org(me.clone(), pool.clone(), &form).await {
        Ok(()) => go(&base, "/admin/org"),
        Err(error) => org_page(base, shell, me, pool, Some(error)).await,
    }
}

#[cfg(test)]
mod tests;
