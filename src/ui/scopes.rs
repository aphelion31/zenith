//! Scopes: the list of them, the dashboards of each, and the form that changes one.
//! Dependencies: scopes (storage and rules), dashboards::search. Main functions: router.
//! Side effects: Changes scopes through that module.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde_json::Value;
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{
    AppState,
    dashboards::search,
    error::Error,
    scopes::{self, Scope},
    session::Session,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/scopes", get(list).post(create))
        .route("/scopes/{uid}", get(view).post(change))
}

type Fields = HashMap<String, String>;
type Me = Result<Session, Error>;

/// uid, title, address within the scope, whether it belongs to it.
type Board = (String, String, String, bool);

#[derive(Template)]
#[template(path = "scopes.html")]
struct List {
    shell: Shell,
    find: String,
    scopes: Vec<Scope>,
    can_edit: bool,
    draft: Scope,
    boards: Vec<Board>,
    error: String,
}

#[derive(Template)]
#[template(path = "scope.html")]
struct View {
    shell: Shell,
    /// (title, address)
    places: Vec<(String, String)>,
    can_edit: bool,
    draft: Scope,
    boards: Vec<Board>,
    error: String,
}

fn typed(uid: &str, pairs: &[(String, String)]) -> Scope {
    let one = |name: &str| {
        pairs
            .iter()
            .find(|p| p.0 == name)
            .map(|p| p.1.clone())
            .unwrap_or_default()
    };
    let chosen = pairs.iter().filter(|p| p.0 == "dashboard").map(|p| p.1.clone());
    Scope {
        uid: uid.to_owned(),
        title: one("title"),
        section: one("section"),
        filters: one("filters").lines().map(str::to_owned).collect(),
        dashboards: chosen.collect(),
        links: one("links").lines().map(str::to_owned).collect(),
        is_default: !one("default").is_empty(),
    }
}

/// Every dashboard this person sees.
async fn boards(base: &Base, pool: &PgPool, me: &Session, scope: &Scope) -> Result<Vec<Board>, Error> {
    let wanted = vec![("type".to_owned(), "dash-db".to_owned())];
    let Json(found) = search::search(me.clone(), State(pool.clone()), Query(wanted)).await?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let all = found.as_array().into_iter().flatten().map(|d| {
        let uid = text(&d["uid"]);
        let address = base.url(&format!("{}?var-scopes={}", text(&d["url"]), scope.uid));
        let belongs = scope.dashboards.contains(&uid);
        (uid, text(&d["title"]), address, belongs)
    });
    Ok(all.collect())
}

fn told(refused: Option<Error>) -> (StatusCode, String) {
    refused.map_or((StatusCode::OK, String::new()), |e| (e.status(), e.to_string()))
}

async fn list_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    find: &str,
    draft: Scope,
    refused: Option<Error>,
) -> Response {
    let found = async {
        let all = scopes::list(&pool, me.org_id).await?;
        Ok::<_, Error>((all, boards(&base, &pool, &me, &draft).await?))
    };
    let (mut scopes, boards) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let wanted = find.trim().to_lowercase();
    scopes.retain(|scope| scope.name().to_lowercase().contains(&wanted));
    let (status, error) = told(refused);
    let view = List {
        shell,
        find: find.to_owned(),
        scopes,
        can_edit: me.require_editor().is_ok(),
        draft,
        boards,
        error,
    };
    page(status, &view)
}

async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Query(params): Query<Fields>,
) -> Response {
    let find = params.get("find").map_or("", String::as_str);
    match open(&base, &pool, me, "dashboards").await {
        Ok((shell, me)) => list_page(base, shell, me, pool, find, Scope::default(), None).await,
        Err(status) => problem(base, status),
    }
}

async fn create(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let draft = typed("", &pairs);
    match scopes::save(&pool, &me, draft.clone()).await {
        Ok(uid) => Redirect::to(&base.url(&format!("/scopes/{uid}"))).into_response(),
        Err(error) => list_page(base, shell, me, pool, "", draft, Some(error)).await,
    }
}

async fn one_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    draft: Scope,
    refused: Option<Error>,
) -> Response {
    let boards = match boards(&base, &pool, &me, &draft).await {
        Ok(boards) => boards,
        Err(error) => return problem(base, error.status()),
    };
    let (status, error) = told(refused);
    let to = |path: &str| base.url(path);
    let places = draft
        .links
        .iter()
        .filter_map(|typed| scopes::place(typed, &to))
        .collect();
    let view = View {
        shell,
        places,
        can_edit: me.require_editor().is_ok(),
        draft,
        boards,
        error,
    };
    page(status, &view)
}

async fn view(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match scopes::find(&pool, &me, &uid).await {
        Ok(scope) => one_page(base, shell, me, pool, scope, None).await,
        Err(error) => problem(base, error.status()),
    }
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let stored = match scopes::find(&pool, &me, &uid).await {
        Ok(stored) => stored,
        Err(error) => return problem(base, error.status()),
    };
    if pairs.iter().any(|(name, value)| name == "action" && value == "delete") {
        return match scopes::delete(&pool, &me, &uid).await {
            Ok(()) => Redirect::to(&base.url("/scopes")).into_response(),
            Err(error) => one_page(base, shell, me, pool, stored, Some(error)).await,
        };
    }
    let mut draft = typed(&uid, &pairs);
    // The form lists what this person sees, a dashboard hidden from them stays in the scope.
    let seen = match boards(&base, &pool, &me, &stored).await {
        Ok(seen) => seen,
        Err(error) => return problem(base, error.status()),
    };
    let hidden = stored
        .dashboards
        .into_iter()
        .filter(|uid| !seen.iter().any(|b| b.0 == *uid));
    draft.dashboards.extend(hidden);
    match scopes::save(&pool, &me, draft.clone()).await {
        Ok(_) => Redirect::to(&base.url(&format!("/scopes/{uid}"))).into_response(),
        Err(error) => one_page(base, shell, me, pool, draft, Some(error)).await,
    }
}

#[cfg(test)]
mod tests;
