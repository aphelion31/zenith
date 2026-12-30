//! Notebooks: a page of markdown, code and query cells that everyone in the org reads and editors change.
//! Dependencies: ui::explore (query cells), ui::dashboards (drawing), ui::markdown.
//! Main functions: router (pages and /api/notebooks). Side effects: Saves notebooks, viewing runs their queries.

use std::{
    collections::{BTreeMap, HashMap},
    time::SystemTime,
};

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
    dashboards::{PanelView, draw, panels, when, zone},
    explore::{Asked, Source, VIEWS, sources},
    folders, markdown, open, page, problem,
};
use crate::{AppState, dashboards::permissions, error::Error, session::Session};

const MAX_CELLS: usize = 50;
/// Bytes in one cell.
const MAX_TEXT: usize = 100_000;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/notebooks", get(list).post(create))
        .route("/notebooks/{uid}", get(view).post(change))
        .route("/notebooks/{uid}/render", get(printed))
        .route("/notebooks/{uid}/comments", axum::routing::post(comment))
        .route("/d/{uid}/notebook", axum::routing::post(take_panel))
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
    /// Given on the first save, comments hang on it.
    id: String,
    query: bool,
    text: String,
    source: String,
    view: String,
    /// The other boxes of the query, as Explore names them.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    more: BTreeMap<String, String>,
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

    /// The other boxes, carried through the edit form.
    fn boxes(&self) -> String {
        json!(self.more).to_string()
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
    /// The folder's uid, none for the top level.
    folder: Option<String>,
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

/// A notebook in a folder follows the folder: `need` is the level the caller must have on it.
async fn load(pool: &PgPool, me: &Session, uid: &str, need: i32) -> Result<Notebook, Error> {
    sqlx::query_as(
        "SELECT n.uid, f.uid AS folder, n.title, n.cells, n.version
         FROM notebook n LEFT JOIN folder f ON f.id = n.folder_id
         WHERE n.org_id = $1 AND n.uid = $2
             AND (n.folder_id IS NULL OR access_level(NULL, n.folder_id, $3, $4) >= $5)",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(need)
    .fetch_optional(pool)
    .await?
    .ok_or_else(missing)
}

/// The row id of a folder this person may put a notebook in, none for the top level.
async fn folder_id(pool: &PgPool, me: &Session, uid: &str) -> Result<Option<i64>, Error> {
    if uid.is_empty() {
        return Ok(None);
    }
    let mut conn = pool.acquire().await?;
    permissions::folder(&mut conn, me, uid, permissions::EDIT)
        .await
        .map(Some)
}

/// Every cell gets an id of its own.
async fn named(pool: &PgPool, cells: &mut [Cell]) -> Result<(), Error> {
    for cell in cells.iter_mut().filter(|c| c.id.is_empty()) {
        cell.id = sqlx::query_scalar("SELECT gen_random_uuid()::text")
            .fetch_one(pool)
            .await?;
    }
    Ok(())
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
async fn save(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    name: &str,
    folder: Option<i64>,
    cells: &mut [Cell],
    version: i32,
) -> Result<(), Error> {
    check(cells)?;
    named(pool, cells).await?;
    let done = sqlx::query(
        "UPDATE notebook SET title = $3, cells = $4, folder_id = $6, version = version + 1, updated_at = now()
         WHERE org_id = $1 AND uid = $2 AND version = $5",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(title(name)?)
    .bind(Json(&*cells))
    .bind(version)
    .bind(folder)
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

/// Notebooks this person may add to, as (uid, title).
pub(super) async fn writable(pool: &PgPool, me: &Session) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT uid, title FROM notebook WHERE org_id = $1
             AND (folder_id IS NULL OR access_level(NULL, folder_id, $2, $3) >= 2) ORDER BY lower(title) LIMIT 200",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await
}

/// Adds queries at the end of a notebook, or to a new one called `name` when `uid` is empty.
/// Returns the uid of the notebook.
pub(super) async fn append(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    name: &str,
    queries: &[Asked],
) -> Result<String, Error> {
    me.require_editor()?;
    let mut added = queries.iter().map(|asked| Cell {
        query: true,
        text: asked.query.clone(),
        source: asked.source.clone(),
        view: asked.view.clone(),
        more: asked.more.clone(),
        ..Cell::default()
    });
    if uid.is_empty() {
        let new = Written {
            title: name.to_owned(),
            cells: added.collect(),
            folder_uid: None,
            version: 0,
        };
        let Body(made) = api_create(me.clone(), State(pool.clone()), Body(new)).await?;
        return Ok(made["uid"].as_str().unwrap_or_default().to_owned());
    }
    let mut book = load(pool, me, uid, permissions::EDIT).await?;
    let folder = folder_id(pool, me, book.folder.as_deref().unwrap_or_default()).await?;
    book.cells.0.extend(&mut added);
    save(pool, me, uid, &book.title, folder, &mut book.cells.0, book.version).await?;
    Ok(book.uid)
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
    /// Empty for the top level. Left out on a replace, the notebook stays where it is.
    #[serde(default, rename = "folderUid")]
    folder_uid: Option<String>,
    /// The version that was read, needed to replace.
    #[serde(default)]
    version: i32,
}

async fn api_list(me: Session, State(pool): State<PgPool>) -> Result<Body<Value>, Error> {
    let found = sqlx::query_scalar(
        "SELECT coalesce(jsonb_agg(jsonb_build_object('uid', uid, 'title', title, 'version', version)
                                   ORDER BY lower(title), id), '[]')
         FROM notebook WHERE org_id = $1 AND (folder_id IS NULL OR access_level(NULL, folder_id, $2, $3) > 0)",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_one(&pool)
    .await?;
    Ok(Body(found))
}

async fn api_create(
    me: Session,
    State(pool): State<PgPool>,
    Body(mut new): Body<Written>,
) -> Result<Body<Value>, Error> {
    me.require_editor()?;
    check(&new.cells)?;
    named(&pool, &mut new.cells).await?;
    let folder = folder_id(&pool, &me, new.folder_uid.as_deref().unwrap_or_default()).await?;
    let uid: String = sqlx::query_scalar(
        "INSERT INTO notebook (org_id, title, cells, folder_id) VALUES ($1, $2, $3, $4) RETURNING uid",
    )
    .bind(me.org_id)
    .bind(title(&new.title)?)
    .bind(Json(&new.cells))
    .bind(folder)
    .fetch_one(&pool)
    .await?;
    Ok(Body(json!({ "uid": uid, "version": 1 })))
}

async fn api_read(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Body<Value>, Error> {
    Ok(Body(json!(load(&pool, &me, &uid, permissions::VIEW).await?)))
}

async fn api_replace(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Body(mut new): Body<Written>,
) -> Result<Body<Value>, Error> {
    me.require_editor()?;
    let book = load(&pool, &me, &uid, permissions::EDIT).await?;
    let wanted = new.folder_uid.or(book.folder).unwrap_or_default();
    let folder = folder_id(&pool, &me, &wanted).await?;
    save(&pool, &me, &uid, &new.title, folder, &mut new.cells, new.version).await?;
    api_read(me, State(pool), Path(uid)).await
}

async fn api_delete(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Body<Value>, Error> {
    me.require_editor()?;
    load(&pool, &me, &uid, permissions::EDIT).await?;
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
    /// (uid, title, folder title)
    notebooks: Vec<(String, String, String)>,
    folders: Vec<folders::Choice>,
    can_edit: bool,
    error: String,
}

async fn list_page(base: Base, shell: Shell, me: Session, pool: PgPool, refused: Option<Error>) -> Response {
    let found = sqlx::query_as(
        "SELECT n.uid, n.title, coalesce(f.title, '') FROM notebook n LEFT JOIN folder f ON f.id = n.folder_id
         WHERE n.org_id = $1 AND (n.folder_id IS NULL OR access_level(NULL, n.folder_id, $2, $3) > 0)
         ORDER BY lower(coalesce(f.title, '')), lower(n.title), n.id",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(&pool)
    .await;
    let notebooks = match found {
        Ok(found) => found,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let folders = match folders::choices(&pool, &me).await {
        Ok(folders) => folders,
        Err(error) => return problem(base, error.status()),
    };
    let view = List {
        shell,
        folders,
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
        let folder = folder_id(&pool, &me, form.get("folder").map_or("", String::as_str)).await?;
        let uid: String =
            sqlx::query_scalar("INSERT INTO notebook (org_id, title, folder_id) VALUES ($1, $2, $3) RETURNING uid")
                .bind(me.org_id)
                .bind(name)
                .bind(folder)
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
    /// (id, who, when, text, whether this person may remove it)
    comments: Vec<(i64, String, String, String, bool)>,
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
    folder: String,
    folders: Vec<folders::Choice>,
    sources: Vec<Source>,
    views: [(&'static str, &'static str, &'static str); 5],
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
    let said: Vec<(i64, String, String, String, bool, String)> = match sqlx::query_as(
        "SELECT c.id, a.name, to_char(c.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"'), c.text,
             c.account_id = $3 OR $4, c.cell
         FROM notebook_comment c JOIN notebook n ON n.id = c.notebook_id JOIN account a ON a.id = c.account_id
         WHERE n.org_id = $1 AND n.uid = $2 ORDER BY c.id LIMIT 1000",
    )
    .bind(me.org_id)
    .bind(&book.uid)
    .bind(me.account_id)
    .bind(me.org_role == "Admin")
    .fetch_all(&pool)
    .await
    {
        Ok(said) => said,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let folders = match folders::choices(&pool, &me).await {
        Ok(folders) => folders,
        Err(error) => return problem(base, error.status()),
    };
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
                more: cell.more.clone(),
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
        let comments = said
            .iter()
            .filter(|c| c.5 == cell.id)
            .map(|c| (c.0, c.1.clone(), c.2.clone(), c.3.clone(), c.4))
            .collect();
        cells.push(Shown {
            cell,
            comments,
            html,
            result,
        });
    }
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    let view = Read {
        shell,
        uid: book.uid,
        title: book.title,
        version: book.version,
        cells,
        folder: book.folder.unwrap_or_default(),
        folders,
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
    match load(&pool, &me, &uid, permissions::VIEW).await {
        Ok(book) => {
            let editing = params.contains_key("edit")
                && me.require_editor().is_ok()
                && load(&pool, &me, &uid, permissions::EDIT).await.is_ok();
            shown(base, shell, me, pool, book, editing, None).await
        }
        Err(error) => problem(base, error.status()),
    }
}

/// The notebook without menu, editing or comments, to print or to save from the browser.
async fn printed(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match load(&pool, &me, &uid, permissions::VIEW).await {
        Ok(book) => shown(base, Shell { user: None, ..shell }, me, pool, book, false, None).await,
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
                id: field(format!("id-{i}")),
                query: kind == "query",
                text: field(format!("text-{i}")).replace("\r\n", "\n"),
                source: field(format!("source-{i}")),
                view: field(format!("view-{i}")),
                more: serde_json::from_str(&field(format!("more-{i}"))).unwrap_or_default(),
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
    let mut book = match load(&pool, &me, &uid, permissions::EDIT).await {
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
    let mut cells = edited(&form);
    let version = field("version").parse::<i32>().unwrap_or_default();
    let saved = async {
        if action == "delete" {
            return Err(bad("Tick the box to confirm the removal"));
        }
        let folder = folder_id(&pool, &me, field("folder")).await?;
        save(&pool, &me, &uid, field("title"), folder, &mut cells, version).await
    };
    match saved.await {
        Ok(()) => {
            let edit = if action == "done" { "" } else { "?edit=1" };
            Redirect::to(&base.url(&format!("/notebooks/{uid}{edit}"))).into_response()
        }
        Err(error) => {
            // What was typed is shown again, not what is stored.
            book.title = field("title").to_owned();
            book.folder = Some(field("folder").to_owned());
            book.cells = Json(cells);
            shown(base, shell, me, pool, book, true, Some(error)).await
        }
    }
}

/// Anyone who may read a notebook may comment on its cells and remove their own comments.
async fn comment(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
    Form(form): Posted,
) -> Response {
    let (_, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let done = async {
        let book = load(&pool, &me, &uid, permissions::VIEW).await?;
        if let Ok(gone) = field("delete").parse::<i64>() {
            sqlx::query(
                "DELETE FROM notebook_comment c USING notebook n
                 WHERE c.id = $1 AND c.notebook_id = n.id AND n.org_id = $2 AND n.uid = $3
                     AND (c.account_id = $4 OR $5)",
            )
            .bind(gone)
            .bind(me.org_id)
            .bind(&uid)
            .bind(me.account_id)
            .bind(me.org_role == "Admin")
            .execute(&pool)
            .await?;
            return Ok::<_, Error>(());
        }
        let text = field("text");
        let cell = field("cell");
        if text.is_empty() || text.len() > 4000 || !book.cells.0.iter().any(|c| c.id == cell) {
            return Err(bad("A comment is 1 to 4000 characters on a cell of this notebook"));
        }
        sqlx::query(
            "INSERT INTO notebook_comment (notebook_id, cell, account_id, text)
             SELECT id, $3, $4, $5 FROM notebook WHERE org_id = $1 AND uid = $2",
        )
        .bind(me.org_id)
        .bind(&uid)
        .bind(cell)
        .bind(me.account_id)
        .bind(text)
        .execute(&pool)
        .await?;
        Ok(())
    };
    match done.await {
        Ok(()) => Redirect::to(&base.url(&format!("/notebooks/{}", super::dashboards::encode(&uid)))).into_response(),
        Err(error) => problem(base, error.status()),
    }
}

/// Appends a dashboard panel to a notebook: its queries as query cells, and the annotations the
/// panel shows as a text cell.
async fn take_panel(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
    Form(form): Posted,
) -> Response {
    let (_, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let target = field("notebook").to_owned();
    let done = async {
        me.require_editor()?;
        permissions::dashboard(&pool, &me, &uid, permissions::VIEW).await?;
        let (dashboard, board): (i64, Value) =
            sqlx::query_as("SELECT id, data FROM dashboard WHERE org_id = $1 AND uid = $2")
                .bind(me.org_id)
                .bind(&uid)
                .fetch_one(&pool)
                .await?;
        let wanted = field("panel").parse::<i64>().ok();
        let panel = panels(&board)
            .into_iter()
            .find(|p| p["id"].as_i64() == wanted && wanted.is_some())
            .ok_or_else(missing)?;
        let mut book = load(&pool, &me, &target, permissions::EDIT).await?;
        let notes: Vec<(String, String)> = sqlx::query_as(
            "SELECT to_char(to_timestamp(time / 1000.0) AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"'), text
             FROM annotation WHERE org_id = $1 AND dashboard_id = $2 AND (panel_id IS NULL OR panel_id = $3)
             ORDER BY time DESC LIMIT 50",
        )
        .bind(me.org_id)
        .bind(dashboard)
        .bind(wanted)
        .fetch_all(&pool)
        .await?;
        book.cells.0.extend(cells_of(panel, &notes));
        check(&book.cells.0)?;
        let folder = folder_id(&pool, &me, book.folder.as_deref().unwrap_or_default()).await?;
        save(
            &pool,
            &me,
            &target,
            &book.title,
            folder,
            &mut book.cells.0,
            book.version,
        )
        .await
    };
    match done.await {
        Ok(()) => {
            let to = format!("/notebooks/{}", super::dashboards::encode(&target));
            Redirect::to(&base.url(&to)).into_response()
        }
        Err(error) => problem(base, error.status()),
    }
}

fn cells_of(panel: &Value, notes: &[(String, String)]) -> Vec<Cell> {
    let title = panel["title"].as_str().unwrap_or("Panel");
    let mut cells = vec![Cell {
        text: format!("## {title}"),
        ..Cell::default()
    }];
    let view = match panel["type"].as_str() {
        Some("table") => "table",
        Some("logs") => "logs",
        _ => "chart",
    };
    for target in panel["targets"].as_array().into_iter().flatten() {
        let query = target["expr"].as_str().or_else(|| target["rawSql"].as_str());
        let own = &target["datasource"];
        let source = if own.is_null() { &panel["datasource"] } else { own };
        if let (Some(query), Some(source)) = (query, source["uid"].as_str().or_else(|| source.as_str())) {
            cells.push(Cell {
                query: true,
                text: query.to_owned(),
                source: source.to_owned(),
                view: view.to_owned(),
                ..Cell::default()
            });
        }
    }
    if !notes.is_empty() {
        let lines: Vec<String> = notes.iter().map(|(when, text)| format!("- {when}: {text}")).collect();
        cells.push(Cell {
            text: format!("Annotations of the panel\n\n{}", lines.join("\n")),
            ..Cell::default()
        });
    }
    cells
}

#[cfg(test)]
mod tests;
