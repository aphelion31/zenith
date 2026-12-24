//! Saved queries: queries with a name, kept for oneself or shared with the org.
//! Dependencies: ui::explore (sources, addresses). Main functions: router, save.
//! Side effects: Changes the saved_query table.

use std::collections::{BTreeMap, HashMap};

use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use sqlx::{PgPool, types::Json};

use super::{
    Base, Shell,
    explore::{Asked, Source, sources},
    open, page, problem,
};
use crate::{AppState, error::Error, session::Session};

/// Of one person in one org.
const MOST: i64 = 500;
const SHOWN: usize = 200;

pub fn router() -> Router<AppState> {
    Router::new().route("/explore/saved", get(list).post(change))
}

type Fields = HashMap<String, String>;

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

/// What a person types about a query: its title, a description and whether the org sees it.
fn typed<'a>(me: &Session, form: &'a Fields) -> Result<(&'a str, &'a str, bool), Error> {
    let field = |name: &str| form.get(name).map_or("", |v| v.trim());
    let (title, description, shared) = (field("title"), field("description"), form.contains_key("shared"));
    if title.is_empty() || title.chars().count() > 190 {
        return Err(bad("A title is 1 to 190 characters"));
    }
    if description.chars().count() > 2000 {
        return Err(bad("A description is at most 2000 characters"));
    }
    if shared {
        me.require_editor()?;
    }
    Ok((title, description, shared))
}

/// Keeps the query of the Explore form under the title typed there.
pub(super) async fn save(pool: &PgPool, me: &Session, asked: &Asked, form: &Fields) -> Result<(), Error> {
    let (title, description, shared) = typed(me, form)?;
    // Some sources are asked through the other boxes alone.
    if asked.query.is_empty() && asked.more.values().all(String::is_empty) {
        return Err(bad("There is no query to save"));
    }
    let done = sqlx::query(
        "INSERT INTO saved_query (org_id, account_id, datasource_uid, title, description, query, view, shared, more)
         SELECT $1, $2, $3, $4, $5, $6, $7, $8, $10
         WHERE (SELECT count(*) FROM saved_query WHERE org_id = $1 AND account_id = $2) < $9",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&asked.source)
    .bind(title)
    .bind(description)
    .bind(&asked.query)
    .bind(&asked.view)
    .bind(shared)
    .bind(MOST)
    .bind(Json(&asked.more))
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(bad("You have 500 saved queries, delete one first"));
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Saved {
    uid: String,
    title: String,
    description: String,
    datasource_uid: String,
    query: String,
    more: Json<BTreeMap<String, String>>,
    view: String,
    shared: bool,
    /// Empty when the account is gone.
    author: String,
    mine: bool,
}

struct Shown {
    saved: Saved,
    source: String,
    address: String,
    /// The author, and an org admin for what is shared.
    can_change: bool,
}

#[derive(Template)]
#[template(path = "saved_queries.html")]
struct List {
    shell: Shell,
    sources: Vec<Source>,
    source: String,
    find: String,
    found: Vec<Shown>,
    cut: bool,
    can_share: bool,
    error: String,
}

async fn list_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    params: &Fields,
    refused: Option<Error>,
) -> Response {
    let sources = match sources(&me, &pool).await {
        Ok(sources) => sources,
        Err(error) => return problem(base, error.status()),
    };
    let field = |name: &str| params.get(name).map_or("", |v| v.trim());
    // A query on a source this person may not ask is not shown to them either.
    let within: Vec<&str> = sources
        .iter()
        .map(|s| s.uid.as_str())
        .filter(|uid| field("source").is_empty() || *uid == field("source"))
        .collect();
    let found = sqlx::query_as(
        "SELECT q.uid, q.title, q.description, q.datasource_uid, q.query, q.more, q.view, q.shared,
             coalesce(nullif(a.name, ''), a.email, '') AS author, q.account_id IS NOT DISTINCT FROM $2 AS mine
         FROM saved_query q LEFT JOIN account a ON a.id = q.account_id
         WHERE q.org_id = $1 AND (q.shared OR q.account_id = $2) AND q.datasource_uid = ANY($3)
             AND strpos(lower(concat_ws(' ', q.title, q.description, q.query)), lower($4)) > 0
         ORDER BY lower(q.title), q.id LIMIT $5",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&within)
    .bind(field("find"))
    .bind(SHOWN as i64 + 1)
    .fetch_all(&pool)
    .await;
    let mut found: Vec<Saved> = match found {
        Ok(found) => found,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let cut = found.len() > SHOWN;
    found.truncate(SHOWN);
    let admin = me.require_org_admin().is_ok();
    let found = found
        .into_iter()
        .map(|saved| {
            let mut asked = Asked::of(&saved.datasource_uid, &saved.query, &saved.view);
            asked.more.clone_from(&saved.more.0);
            let source = sources.iter().find(|s| s.uid == saved.datasource_uid);
            Shown {
                source: source.map(|s| s.name.clone()).unwrap_or_default(),
                address: asked.address(&base),
                can_change: saved.mine || admin,
                saved,
            }
        })
        .collect();
    let view = List {
        shell,
        source: field("source").to_owned(),
        find: field("find").to_owned(),
        sources,
        found,
        cut,
        can_share: me.require_editor().is_ok(),
        error: refused.as_ref().map_or_else(String::new, ToString::to_string),
    };
    page(refused.map_or(StatusCode::OK, |e| e.status()), &view)
}

async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<Fields>,
) -> Response {
    match open(&base, &pool, me, "explore").await {
        Ok((shell, me)) => list_page(base, shell, me, pool, &params, None).await,
        Err(status) => problem(base, status),
    }
}

async fn changed(pool: &PgPool, me: &Session, form: &Fields) -> Result<(), Error> {
    let uid = form.get("uid").map_or("", String::as_str);
    let admin = me.require_org_admin().is_ok();
    let done = if form.get("action").is_some_and(|action| action == "delete") {
        sqlx::query("DELETE FROM saved_query WHERE org_id = $1 AND uid = $2 AND (account_id = $3 OR shared AND $4)")
            .bind(me.org_id)
            .bind(uid)
            .bind(me.account_id)
            .bind(admin)
            .execute(pool)
            .await?
    } else {
        let (title, description, shared) = typed(me, form)?;
        // Whoever takes over a query without an author becomes its author.
        sqlx::query(
            "UPDATE saved_query SET title = $5, description = $6, shared = $7, updated_at = now(),
                 account_id = coalesce(account_id, $3)
             WHERE org_id = $1 AND uid = $2 AND (account_id = $3 OR shared AND $4)",
        )
        .bind(me.org_id)
        .bind(uid)
        .bind(me.account_id)
        .bind(admin)
        .bind(title)
        .bind(description)
        .bind(shared)
        .execute(pool)
        .await?
    };
    if done.rows_affected() == 0 {
        return Err(Error::new(
            StatusCode::NOT_FOUND,
            "You have no such saved query to change",
        ));
    }
    Ok(())
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<Fields>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match changed(&pool, &me, &form).await {
        Ok(()) => Redirect::to(&base.url("/explore/saved")).into_response(),
        Err(error) => list_page(base, shell, me, pool, &Fields::new(), Some(error)).await,
    }
}
