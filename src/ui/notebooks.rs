//! Notebooks: a page of markdown, code and query cells that everyone in the org reads and editors change.
//! Dependencies: ui::explore (query cells), ui::dashboards (drawing), ui::markdown.
//! Main functions: router (pages and /api/notebooks). Side effects: Saves notebooks, viewing runs their queries.

use std::{collections::HashMap, time::SystemTime};

use askama::Template;
use axum::{
    Extension, Form, Json as Body, Router,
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
/// Bytes in one cell.
const MAX_TEXT: usize = 100_000;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/notebooks", get(list).post(create))
        .route("/notebooks/{uid}", get(view).post(change))
        .route("/api/notebooks", get(api_list).post(api_create))
        .route(
            "/api/notebooks/{uid}",
            get(api_read).put(api_replace).delete(api_delete),
        )
}

/// A query, code when `language` is set, else markdown.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Cell {
    query: bool,
    text: String,
    source: String,
    view: String,
    /// Code cells only, such as `sql`. It names the block, nothing is run.
    language: String,
    /// Folded until the reader opens it.
    collapsed: bool,
}

impl Cell {
    fn kind(&self) -> &'static str {
        match (self.query, self.language.is_empty()) {
            (true, _) => "query",
            (false, false) => "code",
            (false, true) => "text",
        }
    }

    /// What the folded cell is called.
    fn name(&self) -> String {
        let first = self
            .text
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default();
        let first: String = first.trim_start_matches(['#', ' ']).chars().take(80).collect();
        if first.is_empty() {
            format!("Empty {} cell", self.kind())
        } else {
            first
        }
    }
}

#[derive(sqlx::FromRow, Serialize)]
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

fn check(cells: &[Cell]) -> Result<(), Error> {
    if cells.len() > MAX_CELLS {
        return Err(bad("A notebook has at most 50 cells"));
    }
    let long = |c: &Cell| c.text.len() > MAX_TEXT || c.language.len() > 40;
    if cells.iter().any(long) {
        return Err(bad("A cell is too long"));
    }
    Ok(())
}

/// Saves over the version that was read.
async fn save(pool: &PgPool, me: &Session, uid: &str, name: &str, cells: &[Cell], version: i32) -> Result<(), Error> {
    check(cells)?;
    let done = sqlx::query(
        "UPDATE notebook SET title = $3, cells = $4, version = version + 1, updated_at = now()
         WHERE org_id = $1 AND uid = $2 AND version = $5",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(title(name)?)
    .bind(Json(cells))
    .bind(version)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(
            StatusCode::PRECONDITION_FAILED,
            "It was changed by someone else, copy your text and open it again",
        ));
    }
    Ok(())
}

async fn remove(pool: &PgPool, me: &Session, uid: &str) -> Result<(), Error> {
    let gone = sqlx::query("DELETE FROM notebook WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(uid)
        .execute(pool)
        .await?;
    if gone.rows_affected() == 0 {
        return Err(missing());
    }
    Ok(())
}

// ---- API

/// A notebook as a client writes it.
#[derive(Deserialize)]
struct Written {
    title: String,
    #[serde(default)]
    cells: Vec<Cell>,
    /// The version that was read, needed to replace.
    #[serde(default)]
    version: i32,
}

async fn api_list(me: Session, State(pool): State<PgPool>) -> Result<Body<Value>, Error> {
    let found = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('uid', uid, 'title', title, 'version', version)
                                   ORDER BY lower(title), id), '[]')
         FROM notebook WHERE org_id = $1",
    )
    .bind(me.org_id)
    .fetch_one(&pool)
    .await?;
    Ok(Body(found))
}

async fn api_create(me: Session, State(pool): State<PgPool>, Body(new): Body<Written>) -> Result<Body<Value>, Error> {
    me.require_editor()?;
    check(&new.cells)?;
    let uid: String =
        sqlx::query_scalar("INSERT INTO notebook (org_id, title, cells) VALUES ($1, $2, $3) RETURNING uid")
            .bind(me.org_id)
            .bind(title(&new.title)?)
            .bind(Json(&new.cells))
            .fetch_one(&pool)
            .await?;
    Ok(Body(json!({ "uid": uid, "version": 1 })))
}

async fn api_read(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Body<Value>, Error> {
    Ok(Body(json!(load(&pool, &me, &uid).await?)))
}

async fn api_replace(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Body(new): Body<Written>,
) -> Result<Body<Value>, Error> {
    me.require_editor()?;
    load(&pool, &me, &uid).await?;
    save(&pool, &me, &uid, &new.title, &new.cells, new.version).await?;
    api_read(me, State(pool), Path(uid)).await
}

async fn api_delete(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Body<Value>, Error> {
    me.require_editor()?;
    remove(&pool, &me, &uid).await?;
    Ok(Body(json!({ "message": "Notebook deleted" })))
}

// ---- pages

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
        if cell.query
            && !editing
            && !cell.text.is_empty()
            && let Some(source) = sources.iter().find(|s| s.uid == cell.source)
        {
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
        let html = if cell.kind() != "text" {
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
        .map(|i| {
            let kind = field(format!("kind-{i}"));
            let language = field(format!("language-{i}")).trim().to_owned();
            Cell {
                query: kind == "query",
                text: field(format!("text-{i}")).replace("\r\n", "\n"),
                source: field(format!("source-{i}")),
                view: field(format!("view-{i}")),
                // A code cell stays one when its language box is cleared.
                language: match kind.as_str() {
                    "code" if language.is_empty() => "text".to_owned(),
                    "code" => language,
                    _ => String::new(),
                },
                collapsed: form.contains_key(&format!("collapsed-{i}")),
            }
        })
        .collect();
    let action = field("action".into());
    let (verb, at) = action.split_once('-').unwrap_or((&action, ""));
    let at = at.parse::<usize>().ok().filter(|i| *i < cells.len());
    match (verb, at) {
        ("add", None) if cells.len() < MAX_CELLS => cells.push(Cell {
            query: action == "add-query",
            language: if action == "add-code" { "text" } else { "" }.to_owned(),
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
        return match remove(&pool, &me, &uid).await {
            Ok(()) => Redirect::to(&base.url("/notebooks")).into_response(),
            Err(error) => problem(base, error.status()),
        };
    }
    let cells = edited(&form);
    let version = field("version").parse::<i32>().unwrap_or_default();
    let saved = async {
        if action == "delete" {
            return Err(bad("Tick the box to confirm the removal"));
        }
        save(&pool, &me, &uid, field("title"), &cells, version).await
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
