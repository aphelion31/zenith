//! The pages of one repository: what was done with it, its settings, its dashboard files, their
//! history, and how a file would look before it is read.
//! Dependencies: git_sync, the panel drawing of `dashboards`.
//! Main functions: router. Side effects: Changes go through git_sync, which checks permissions.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde_json::Value;
use sqlx::PgPool;

use crate::ui::{
    Base, Shell,
    dashboards::{PanelView, draw, encode, now_ms, panels, placing, when},
    layout, open, page, problem,
};
use crate::{AppState, error::Error, git_sync, session::Session};

const MAX_PANELS: usize = 50;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/git-sync/{id}", get(repository))
        .route("/admin/git-sync/{id}/edit", get(settings).post(save_settings))
        .route("/admin/git-sync/{id}/file", get(file).post(save_file))
        .route("/admin/git-sync/{id}/history", get(history))
        .route("/admin/git-sync/{id}/preview", get(preview))
}

fn refused(base: Base, error: &Error) -> Response {
    problem(base, error.status())
}

/// One entry of the job list.
struct Job {
    action: String,
    state: String,
    message: String,
    started: String,
}

#[derive(Template)]
#[template(path = "git_repository.html")]
struct Repository {
    shell: Shell,
    r: git_sync::Repository,
    /// (path, the path as it goes into an address)
    files: Vec<(String, String)>,
    unread: String,
    jobs: Vec<Job>,
}

async fn repository(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<i64>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let r = match git_sync::one(&pool, &me, id).await {
        Ok(found) => found,
        Err(error) => return refused(base, &error),
    };
    // A host that does not answer must not take the page down.
    let (files, unread) = match git_sync::file_list(&pool, &me, id, None).await {
        Ok(files) => (
            files.into_keys().map(|path| (path.clone(), encode(&path))).collect(),
            String::new(),
        ),
        Err(error) => (Vec::new(), error.to_string()),
    };
    let jobs = match git_sync::jobs(&pool, &me, id).await {
        Ok(found) => found,
        Err(error) => return refused(base, &error),
    };
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let jobs = jobs
        .as_array()
        .into_iter()
        .flatten()
        .take(20)
        .map(|job| Job {
            action: text(&job["action"]),
            state: text(&job["state"]),
            message: text(&job["message"]),
            started: text(&job["started"]),
        })
        .collect();
    let shown = Repository {
        shell,
        r,
        files,
        unread,
        jobs,
    };
    page(StatusCode::OK, &shown)
}

#[derive(Template)]
#[template(path = "git_edit.html")]
struct Settings {
    shell: Shell,
    r: git_sync::Repository,
    error: String,
}

async fn settings_page(base: Base, shell: Shell, me: Session, pool: PgPool, id: i64, error: Option<Error>) -> Response {
    let r = match git_sync::one(&pool, &me, id).await {
        Ok(found) => found,
        Err(error) => return refused(base, &error),
    };
    let status = error.as_ref().map_or(StatusCode::OK, Error::status);
    let error = error.map_or_else(String::new, |e| e.to_string());
    page(status, &Settings { shell, r, error })
}

async fn settings(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<i64>,
) -> Response {
    match open(&base, &pool, me, "admin").await {
        Ok((shell, me)) => settings_page(base, shell, me, pool, id, None).await,
        Err(status) => problem(base, status),
    }
}

async fn save_settings(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<i64>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| form.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
    let new = git_sync::New {
        url: String::new(),
        kind: String::new(),
        token: field("token"),
        path: field("path"),
        folder: field("folder"),
        interval_minutes: field("minutes").parse().unwrap_or_default(),
        branch: field("branch"),
    };
    match git_sync::change(&pool, &me, id, new).await {
        Ok(()) => Redirect::to(&base.url(&format!("/admin/git-sync/{id}"))).into_response(),
        Err(error) => settings_page(base, shell, me, pool, id, Some(error)).await,
    }
}

#[derive(serde::Deserialize)]
struct Named {
    path: String,
    #[serde(default, rename = "ref")]
    branch: String,
}

/// The text of one file the repository has.
async fn read(pool: &PgPool, me: &Session, id: i64, named: &Named) -> Result<String, Error> {
    let mut files = git_sync::file_list(pool, me, id, Some(&named.branch)).await?;
    let bytes = files
        .remove(&named.path)
        .ok_or(Error::new(StatusCode::NOT_FOUND, "The repository has no such file"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Template)]
#[template(path = "git_file.html")]
struct File {
    shell: Shell,
    id: i64,
    path: String,
    address: String,
    content: String,
    writable: bool,
    error: String,
}

async fn file_page(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    id: i64,
    named: Named,
    typed: Option<(String, Error)>,
) -> Response {
    let repository = match git_sync::one(&pool, &me, id).await {
        Ok(found) => found,
        Err(error) => return refused(base, &error),
    };
    let stored = match read(&pool, &me, id, &named).await {
        Ok(stored) => stored,
        Err(error) => return refused(base, &error),
    };
    // What was typed stays in the box when it is refused.
    let status = typed.as_ref().map_or(StatusCode::OK, |(_, error)| error.status());
    let (content, error) = typed.map_or((stored, String::new()), |(typed, error)| (typed, error.to_string()));
    let shown = File {
        shell,
        id,
        address: encode(&named.path),
        path: named.path,
        content,
        writable: repository.writable(),
        error,
    };
    page(status, &shown)
}

async fn file(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<i64>,
    Query(named): Query<Named>,
) -> Response {
    match open(&base, &pool, me, "admin").await {
        Ok((shell, me)) => file_page(base, shell, me, pool, id, named, None).await,
        Err(status) => problem(base, status),
    }
}

#[derive(serde::Deserialize)]
struct Written {
    content: String,
    #[serde(default)]
    message: String,
}

async fn save_file(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<i64>,
    Query(named): Query<Named>,
    Form(new): Form<Written>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let content = new.content.replace("\r\n", "\n");
    match git_sync::write_file(&pool, &me, id, &named.path, &content, &new.message).await {
        Ok(()) => {
            let to = format!("/admin/git-sync/{id}/file?path={}", encode(&named.path));
            Redirect::to(&base.url(&to)).into_response()
        }
        Err(error) => file_page(base, shell, me, pool, id, named, Some((content, error))).await,
    }
}

#[derive(Template)]
#[template(path = "git_history.html")]
struct History {
    shell: Shell,
    id: i64,
    path: String,
    /// `None` when this kind of repository cannot be asked.
    commits: Option<Vec<[String; 3]>>,
}

async fn history(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<i64>,
    Query(named): Query<Named>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match git_sync::history(&pool, &me, id, &named.path).await {
        Ok(commits) => {
            let path = named.path;
            page(
                StatusCode::OK,
                &History {
                    shell,
                    id,
                    path,
                    commits,
                },
            )
        }
        Err(error) => refused(base, &error),
    }
}

#[derive(Template)]
#[template(path = "git_preview.html")]
struct Preview {
    shell: Shell,
    id: i64,
    path: String,
    branch: String,
    title: String,
    sheet: String,
    auto: bool,
    panels: Vec<PanelView>,
}

/// Draws the dashboard a file holds. Nothing is saved.
async fn preview(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(id): Path<i64>,
    Query(named): Query<Named>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let content = match read(&pool, &me, id, &named).await {
        Ok(content) => content,
        Err(error) => return refused(base, &error),
    };
    let Ok(board) = serde_json::from_str::<Value>(&content) else {
        return problem(base, StatusCode::BAD_REQUEST);
    };
    let range = when(&HashMap::new(), &board, now_ms(), None).range;
    let mut drawn = Vec::new();
    for (i, panel) in panels(&board).into_iter().take(MAX_PANELS).enumerate() {
        // The same rights to data as the Admin has everywhere else.
        let account = (me.account_id, me.org_role.clone());
        drawn.push(draw(pool.clone(), me.org_id, account, panel.clone(), range, format!("p{i}")).await);
    }
    let auto = layout::auto(&board);
    let sheet = match &auto {
        Some(auto) => base.url(&format!("/grid.css?auto={}", auto.spec())),
        None => placing(&base, &drawn),
    };
    let shown = Preview {
        shell,
        id,
        title: board["title"].as_str().unwrap_or_default().to_owned(),
        path: named.path,
        branch: named.branch,
        sheet,
        auto: auto.is_some(),
        panels: drawn,
    };
    page(StatusCode::OK, &shown)
}
