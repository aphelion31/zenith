//! Notebooks: a page of markdown and query cells that everyone in the org reads and editors change.
//! Dependencies: ui::explore (query cells), ui::dashboards (drawing), ui::markdown.
//! Main functions: router. Side effects: Saves notebooks, viewing runs their queries.

use std::{collections::HashMap, time::SystemTime};

use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Json};

use super::{
    Base, Shell,
    dashboards::{PanelView, draw, when, zone},
    explore::{Asked, Source, VIEWS, sources},
    markdown, open, page, problem,
};
use crate::{AppState, error::Error, session::Session};

const MAX_CELLS: usize = 50;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/notebooks", get(list).post(create))
        .route("/notebooks/{uid}", get(view).post(change))
}

/// Text when `source` is empty, else a query.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Cell {
    query: bool,
    text: String,
    source: String,
    view: String,
}

#[derive(sqlx::FromRow)]
struct Notebook {
    uid: String,
    title: String,
    cells: Json<Vec<Cell>>,
    version: i32,
}

type Me = Result<Session, Error>;
type Posted = Form<HashMap<String, String>>;

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn missing() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Notebook not found")
}

async fn load(pool: &PgPool, me: &Session, uid: &str) -> Result<Notebook, Error> {
    sqlx::query_as("SELECT uid, title, cells, version FROM notebook WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(uid)
        .fetch_optional(pool)
        .await?
        .ok_or_else(missing)
}

fn title(typed: &str) -> Result<&str, Error> {
    let typed = typed.trim();
    if typed.is_empty() || typed.chars().count() > 190 {
        return Err(bad("A title is 1 to 190 characters"));
    }
    Ok(typed)
}

#[derive(Template)]
#[template(path = "notebooks.html")]
struct List {
    shell: Shell,
    /// (uid, title)
    notebooks: Vec<(String, String)>,
    can_edit: bool,
    error: String,
}

async fn list_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let found = sqlx::query_as("SELECT uid, title FROM notebook WHERE org_id = $1 ORDER BY lower(title), id")
        .bind(me.org_id)
        .fetch_all(&pool)
        .await;
    let notebooks = match found {
        Ok(found) => found,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let view = List {
        shell,
        notebooks,
        can_edit: me.require_editor().is_ok(),
        error: refused.as_ref().map_or_else(String::new, ToString::to_string),
    };
    page(refused.map_or(StatusCode::OK, |e| e.status()), &view)
}

async fn list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    match open(&base, &pool, me, "explore").await {
        Ok((shell, me)) => list_page(base, shell, me, pool, None).await,
        Err(status) => problem(base, status),
    }
}

async fn create(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me, Form(form): Posted) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let made = async {
        me.require_editor()?;
        let name = title(form.get("title").map_or("", String::as_str))?;
        let uid: String = sqlx::query_scalar("INSERT INTO notebook (org_id, title) VALUES ($1, $2) RETURNING uid")
            .bind(me.org_id)
            .bind(name)
            .fetch_one(&pool)
            .await?;
        Ok::<_, Error>(uid)
    };
    match made.await {
        Ok(uid) => Redirect::to(&base.url(&format!("/notebooks/{uid}?edit=1"))).into_response(),
        Err(error) => list_page(base, shell, me, pool, Some(error)).await,
    }
}

/// A cell as the page shows it.
struct Shown {
    cell: Cell,
    html: String,
    result: Option<PanelView>,
}

#[derive(Template)]
#[template(path = "notebook.html")]
struct Read {
    shell: Shell,
    uid: String,
    title: String,
    version: i32,
    cells: Vec<Shown>,
    sources: Vec<Source>,
    views: [(&'static str, &'static str, &'static str); 3],
    editing: bool,
    can_edit: bool,
    error: String,
}

async fn shown(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    book: Notebook,
    editing: bool,
    refused: Option<Error>,
) -> Response {
    let sources = match sources(&me, &pool).await {
        Ok(sources) => sources,
        Err(error) => return problem(base, error.status()),
    };
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let last_hour = HashMap::from([
        ("from".to_owned(), "now-1h".to_owned()),
        ("to".to_owned(), "now".to_owned()),
    ]);
    let fixed = match zone(&pool, &me, &Value::Null).await {
        Ok(fixed) => fixed,
        Err(error) => return problem(base, error.status()),
    };
    let range = when(&last_hour, &json!({}), now, fixed).range;
    let mut cells = Vec::new();
    for (i, cell) in book.cells.0.into_iter().enumerate() {
        let mut result = None;
        // Editing runs nothing, so a slow query cannot get in the way of fixing it.
        if cell.query && !editing && !cell.text.is_empty() {
            if let Some(source) = sources.iter().find(|s| s.uid == cell.source) {
                let asked = Asked {
                    source: cell.source.clone(),
                    query: cell.text.clone(),
                    view: cell.view.clone(),
                    ..Asked::default()
                };
                let account = (me.account_id, me.org_role.clone());
                let panel = asked.panel(source);
                result = Some(draw(pool.clone(), me.org_id, account, panel, range, format!("cell{i}")).await);
            }
        }
        let html = if cell.query {
            String::new()
        } else {
            markdown::render(&cell.text)
        };
        cells.push(Shown { cell, html, result });
    }
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    let view = Read {
        shell,
        uid: book.uid,
        title: book.title,
        version: book.version,
        cells,
        sources,
        views: VIEWS,
        editing,
        can_edit: me.require_editor().is_ok(),
        error: refused.map_or_else(String::new, |e| e.to_string()),
    };
    page(status, &view)
}

async fn view(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match load(&pool, &me, &uid).await {
        Ok(book) => {
            let editing = params.contains_key("edit") && me.require_editor().is_ok();
            shown(base, shell, me, pool, book, editing, None).await
        }
        Err(error) => problem(base, error.status()),
    }
}

/// The cells of the edit form, then what the pressed button asks for.
fn edited(form: &HashMap<String, String>) -> Vec<Cell> {
    let field = |name: String| form.get(&name).cloned().unwrap_or_default();
    let mut cells: Vec<Cell> = (0..MAX_CELLS)
        .take_while(|i| form.contains_key(&format!("kind-{i}")))
        .map(|i| Cell {
            query: field(format!("kind-{i}")) == "query",
            text: field(format!("text-{i}")).replace("\r\n", "\n"),
            source: field(format!("source-{i}")),
            view: field(format!("view-{i}")),
        })
        .collect();
    let action = field("action".into());
    let (verb, at) = action.split_once('-').unwrap_or((&action, ""));
    let at = at.parse::<usize>().ok().filter(|i| *i < cells.len());
    match (verb, at) {
        ("add", None) if cells.len() < MAX_CELLS => cells.push(Cell {
            query: action == "add-query",
            ..Cell::default()
        }),
        ("remove", Some(i)) => {
            cells.remove(i);
        }
        ("up", Some(i)) if i > 0 => cells.swap(i - 1, i),
        _ => {}
    }
    cells
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
    Form(form): Posted,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if let Err(error) = me.require_editor() {
        return problem(base, error.status());
    }
    let mut book = match load(&pool, &me, &uid).await {
        Ok(book) => book,
        Err(error) => return problem(base, error.status()),
    };
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let action = field("action");
    if action == "delete" && form.contains_key("confirm") {
        let gone = sqlx::query("DELETE FROM notebook WHERE org_id = $1 AND uid = $2")
            .bind(me.org_id)
            .bind(&uid)
            .execute(&pool)
            .await;
        return match gone {
            Ok(_) => Redirect::to(&base.url("/notebooks")).into_response(),
            Err(error) => problem(base, Error::from(error).status()),
        };
    }
    let cells = edited(&form);
    let version = field("version").parse::<i32>().unwrap_or_default();
    let saved = async {
        if action == "delete" {
            return Err(bad("Tick the box to confirm the removal"));
        }
        let done = sqlx::query(
            "UPDATE notebook SET title = $3, cells = $4, version = version + 1, updated_at = now()
             WHERE org_id = $1 AND uid = $2 AND version = $5",
        )
        .bind(me.org_id)
        .bind(&uid)
        .bind(title(field("title"))?)
        .bind(Json(&cells))
        .bind(version)
        .execute(&pool)
        .await?;
        if done.rows_affected() == 0 {
            return Err(Error::new(
                StatusCode::PRECONDITION_FAILED,
                "It was changed by someone else, copy your text and open it again",
            ));
        }
        Ok(())
    };
    match saved.await {
        Ok(()) => {
            let edit = if action == "done" { "" } else { "?edit=1" };
            Redirect::to(&base.url(&format!("/notebooks/{uid}{edit}"))).into_response()
        }
        Err(error) => {
            // What was typed is shown again, not what is stored.
            book.title = field("title").to_owned();
            book.cells = Json(cells);
            shown(base, shell, me, pool, book, true, Some(error)).await
        }
    }
}

#[cfg(test)]
mod tests;
