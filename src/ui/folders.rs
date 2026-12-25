//! Folder pages and the page that moves, tags and deletes a dashboard. Permissions for both.
//! Dependencies: dashboards (API handlers).
//! Main functions: router. Side effects: Changes folders, dashboards and permissions through the API.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{
    AppState,
    dashboards::{annotations, folders, permissions, sharing, store, templates},
    error::Error,
    session::Session,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/dashboard/folder/new", get(new_form).post(create))
        .route("/dashboard/folder/{uid}", get(folder).post(change_folder))
        .route("/dashboard/manage/{uid}", get(board).post(change_board))
}

/// One line of a permission list.
pub(super) struct Grant {
    /// `role:Editor`, `team:4` or `user:7`, what the form sends back.
    pub(super) who: String,
    pub(super) name: String,
    pub(super) permission: i64,
    pub(super) inherited: bool,
}

pub(super) struct Access {
    pub(super) grants: Vec<Grant>,
    /// (value, label) of everyone who can be added.
    pub(super) candidates: Vec<(String, String)>,
}

const LEVELS: [(i64, &str); 3] = [(1, "View"), (2, "Edit"), (4, "Admin")];

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn parsed<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The form is not complete"))
}

/// A folder to pick, drawn by `folder_options.html`.
#[derive(sqlx::FromRow)]
pub(super) struct Choice {
    pub uid: String,
    pub title: String,
    /// The titles from the top down, without folders the account cannot see.
    pub path: String,
    /// One that is only viewed is listed, so its absence does not puzzle anyone, but cannot be picked.
    pub editable: bool,
}

/// Every folder the account can see.
pub(super) async fn choices(pool: &PgPool, me: &Session) -> Result<Vec<Choice>, Error> {
    let found = sqlx::query_as(
        "WITH RECURSIVE tree AS (
             SELECT id, uid, title, title AS path, access_level(NULL, id, $2, $3) AS level
             FROM folder WHERE org_id = $1 AND parent_id IS NULL
             UNION ALL
             SELECT f.id, f.uid, f.title, CASE WHEN t.level > 0 THEN t.path || ' / ' || f.title ELSE f.title END,
                 access_level(NULL, f.id, $2, $3)
             FROM folder f JOIN tree t ON f.parent_id = t.id
         )
         SELECT uid, title, path, level >= 2 AS editable FROM tree WHERE level > 0 ORDER BY lower(path), uid",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_all(pool)
    .await?;
    Ok(found)
}

/// The permission list as the page shows it, `None` when this account may not manage it.
pub(super) async fn access(
    pool: &PgPool,
    me: &Session,
    items: Result<Json<Value>, Error>,
) -> Result<Option<Access>, Error> {
    let Ok(Json(items)) = items else {
        return Ok(None);
    };
    let grants = items
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            let (who, name) = if let Some(role) = item["role"].as_str() {
                (format!("role:{role}"), format!("Everyone with the {role} role"))
            } else if let Some(id) = item["teamId"].as_i64().filter(|id| *id > 0) {
                (format!("team:{id}"), format!("Team {}", text(&item["team"])))
            } else {
                let id = item["userId"].as_i64().unwrap_or_default();
                (format!("user:{id}"), text(&item["userEmail"]))
            };
            Grant {
                who,
                name,
                permission: item["permission"].as_i64().unwrap_or(1),
                inherited: item["inherited"] == true,
            }
        })
        .collect();
    let mut candidates: Vec<(String, String)> = ["Viewer", "Editor"]
        .map(|role| (format!("role:{role}"), format!("{role} role")))
        .into();
    let others: Vec<(String, String)> = sqlx::query_as(
        "SELECT 'team:' || id, 'Team ' || name FROM team WHERE org_id = $1
         UNION ALL
         SELECT 'user:' || a.id, a.email FROM org_member m JOIN account a ON a.id = m.account_id
         WHERE m.org_id = $1 AND ($2::bigint IS NULL OR a.id = $2 OR NOT a.email = ANY(string_to_array(
             lower(replace(coalesce((SELECT value FROM server_setting WHERE key = 'users.hidden_users'), ''),
             ' ', '')), ',')))
         ORDER BY 2 LIMIT 1000",
    )
    .bind(me.org_id)
    .bind((!me.is_admin).then_some(me.account_id))
    .fetch_all(pool)
    .await?;
    candidates.extend(others);
    Ok(Some(Access { grants, candidates }))
}

/// The list the form describes: the rows kept, then the one added.
fn grants(form: &HashMap<String, String>) -> Value {
    // Every row the form sent, however long the list: a row left out here loses its access.
    let items: Vec<Value> = form
        .iter()
        .filter_map(|(name, who)| {
            let level = form.get(&format!("level{}", name.strip_prefix("who")?))?;
            let level: i64 = level.parse().ok().filter(|level| *level > 0)?;
            let (kind, id) = who.split_once(':')?;
            Some(match kind {
                "role" => json!({ "role": id, "permission": level }),
                "team" => json!({ "teamId": id.parse::<i64>().ok()?, "permission": level }),
                "user" => json!({ "userId": id.parse::<i64>().ok()?, "permission": level }),
                _ => return None,
            })
        })
        .collect();
    json!({ "items": items })
}

// ---- folders

#[derive(Template)]
#[template(path = "folder_new.html")]
struct NewPage {
    shell: Shell,
    parent: String,
    folders: Vec<Choice>,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "folder.html")]
struct FolderPage {
    shell: Shell,
    uid: String,
    title: String,
    description: String,
    version: i64,
    parent: String,
    folders: Vec<Choice>,
    dashboards: i64,
    subfolders: i64,
    access: Option<Access>,
    levels: [(i64, &'static str); 3],
    action: String,
    error: Option<String>,
}

async fn editor(base: &Base, pool: &PgPool, me: Result<Session, Error>) -> Result<(Shell, Session), StatusCode> {
    let (shell, me) = open(base, pool, me, "dashboards").await?;
    me.require_editor().map_err(|e| e.status())?;
    Ok((shell, me))
}

async fn new_page(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    parent: String,
    error: Option<Error>,
) -> Response {
    let (shell, me) = match editor(&base, &pool, me).await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let folders = match choices(&pool, &me).await {
        Ok(folders) => folders,
        Err(error) => return problem(base, error.status()),
    };
    let status = error.as_ref().map_or(StatusCode::OK, Error::status);
    let error = error.map(|e| e.to_string());
    page(
        status,
        &NewPage {
            shell,
            parent,
            folders,
            error,
        },
    )
}

async fn new_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let parent = params.get("parent").cloned().unwrap_or_default();
    new_page(base, pool, me, parent, None).await
}

async fn create(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let new = json!({ "title": field("title"), "parentUid": field("parent") });
    let made = async { folders::create(me.clone(), State(pool.clone()), Json(parsed(new)?)).await };
    match made.await {
        Ok(Json(folder)) => Redirect::to(&base.url(&format!("/dashboards/f/{}", text(&folder["uid"])))).into_response(),
        Err(error) => new_page(base, pool, Ok(me), field("parent"), Some(error)).await,
    }
}

async fn folder_page(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    uid: String,
    error: Option<Error>,
) -> Response {
    let (shell, me) = match editor(&base, &pool, me).await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let data = async {
        let path = || Path(uid.clone());
        let Json(found) = folders::one(me.clone(), State(pool.clone()), path()).await?;
        let Json(counts) = folders::counts(me.clone(), State(pool.clone()), path()).await?;
        let listed = permissions::folder_list(me.clone(), State(pool.clone()), path()).await;
        let access = access(&pool, &me, listed).await?;
        let mut folders = choices(&pool, &me).await?;
        folders.retain(|f| f.uid != uid);
        Ok::<_, Error>((found, counts, access, folders))
    };
    let (found, counts, access, folders) = match data.await {
        Ok(data) => data,
        Err(error) => return problem(base, error.status()),
    };
    let status = error.as_ref().map_or(StatusCode::OK, Error::status);
    page(
        status,
        &FolderPage {
            action: base.url(&format!("/dashboard/folder/{uid}")),
            shell,
            title: text(&found["title"]),
            description: text(&found["description"]),
            version: found["version"].as_i64().unwrap_or_default(),
            parent: text(&found["parentUid"]),
            folders,
            dashboards: counts["dashboard"].as_i64().unwrap_or_default(),
            subfolders: counts["folder"].as_i64().unwrap_or_default(),
            access,
            levels: LEVELS,
            error: error.map(|e| e.to_string()),
            uid,
        },
    )
}

async fn folder(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    folder_page(base, pool, me, uid, None).await
}

async fn change_folder(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let here = format!("/dashboard/folder/{uid}");
    let done = async {
        let (who, state, path) = (me.clone(), State(pool.clone()), Path(uid.clone()));
        match field("action").as_str() {
            "rename" => {
                let change = json!({ "title": field("title"), "description": field("description"),
                                     "version": field("version").parse::<i32>().ok() });
                let _ = folders::update(who, state, path, Json(parsed(change)?)).await?;
            }
            "move" => {
                let to = json!({ "parentUid": field("parent") });
                let _ = folders::relocate(who, state, path, Json(parsed(to)?)).await?;
            }
            "permissions" => {
                let _ = permissions::folder_set(who, state, path, Json(parsed(grants(&form))?)).await?;
            }
            "delete" if field("confirm") == "yes" => {
                let how = json!({ "forceDeleteDashboards": field("contents") == "yes" });
                let _ = folders::remove(who, state, path, Query(parsed(how)?)).await?;
                return Ok("/dashboards".to_owned());
            }
            _ => return Err(Error::new(StatusCode::BAD_REQUEST, "Tick the box to confirm")),
        }
        Ok(here)
    };
    match done.await {
        Ok(next) => Redirect::to(&base.url(&next)).into_response(),
        Err(error) => folder_page(base, pool, Ok(me), uid, Some(error)).await,
    }
}

// ---- one dashboard

#[derive(Template)]
#[template(path = "manage.html")]
struct BoardPage {
    shell: Shell,
    uid: String,
    title: String,
    tags: String,
    version: i64,
    folder: String,
    folders: Vec<Choice>,
    access: Option<Access>,
    levels: [(i64, &'static str); 3],
    action: String,
    back: String,
    error: Option<String>,
    /// The newest annotations of the dashboard, as (id, text).
    notes: Vec<(i64, String)>,
    /// The short link just made.
    short: Option<String>,
}

async fn board_page(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    uid: String,
    error: Option<Error>,
    short: Option<String>,
) -> Response {
    let (shell, me) = match editor(&base, &pool, me).await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let data = async {
        let path = || Path(uid.clone());
        let Json(found) = store::one(me.clone(), State(pool.clone()), path()).await?;
        let listed = permissions::dashboard_list(me.clone(), State(pool.clone()), path()).await;
        let access = access(&pool, &me, listed).await?;
        let wanted = [("dashboardUID", uid.as_str()), ("limit", "50"), ("type", "annotation")];
        let wanted = wanted.map(|(key, value)| (key.to_owned(), value.to_owned()));
        let Json(notes) = annotations::list(me.clone(), State(pool.clone()), Query(wanted.to_vec())).await?;
        Ok::<_, Error>((found, access, choices(&pool, &me).await?, notes))
    };
    let (found, access, folders, notes) = match data.await {
        Ok(data) => data,
        Err(error) => return problem(base, error.status()),
    };
    let board = &found["dashboard"];
    let tags: Vec<String> = board["tags"].as_array().into_iter().flatten().map(text).collect();
    let status = error.as_ref().map_or(StatusCode::OK, Error::status);
    page(
        status,
        &BoardPage {
            action: base.url(&format!("/dashboard/manage/{uid}")),
            back: base.url(&format!("/d/{uid}")),
            shell,
            title: text(&board["title"]),
            tags: tags.join(", "),
            version: board["version"].as_i64().unwrap_or_default(),
            folder: text(&found["meta"]["folderUid"]),
            folders,
            access,
            levels: LEVELS,
            error: error.map(|e| e.to_string()),
            short: short.map(|code| base.url(&format!("/goto/{code}"))),
            notes: notes
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| Some((n["id"].as_i64()?, text(&n["text"]))))
                .collect(),
            uid,
        },
    )
}

async fn board(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    // Only a code, so that the address cannot put other words on the page.
    let short = params
        .get("short")
        .filter(|c| c.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    board_page(base, pool, me, uid, None, short.cloned()).await
}

async fn change_board(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let here = format!("/dashboard/manage/{uid}");
    let done = async {
        let (who, state, path) = (me.clone(), State(pool.clone()), Path(uid.clone()));
        let action = field("action");
        match action.as_str() {
            // Both are a new version of the dashboard, and refuse to overwrite a newer one.
            "move" | "tags" => {
                let Json(found) = store::one(who.clone(), state.clone(), path).await?;
                let mut dashboard = found["dashboard"].clone();
                dashboard["version"] = json!(field("version").parse::<i64>().ok());
                let folder = if action == "move" {
                    field("folder")
                } else {
                    let tags = field("tags");
                    let tags: Vec<&str> = tags.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
                    dashboard["tags"] = json!(tags);
                    text(&found["meta"]["folderUid"])
                };
                let save = store::Save {
                    dashboard,
                    folder_uid: Some(folder),
                    folder_id: None,
                    message: None,
                    overwrite: false,
                };
                let _ = store::save(who, state, Json(save)).await?;
            }
            "permissions" => {
                let _ = permissions::dashboard_set(who, state, path, Json(parsed(grants(&form))?)).await?;
            }
            "template" => templates::keep(&pool, &who, &uid, &field("name")).await?,
            "delete" if field("confirm") == "yes" => {
                let _ = store::remove(who, state, path).await?;
                return Ok("/dashboards".to_owned());
            }
            "shorten" => {
                let new = json!({ "path": format!("d/{uid}") });
                let Json(made) = sharing::shorten(who, state, Json(parsed(new)?)).await?;
                return Ok(format!("{here}?short={}", text(&made["uid"])));
            }
            "note-save" | "note-delete" => {
                let id = field("note")
                    .parse::<i64>()
                    .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "No such annotation"))?;
                if action == "note-delete" {
                    let _ = annotations::remove(who, state, Path(id)).await?;
                } else {
                    let note = json!({ "text": field("text") });
                    let _ = annotations::patch(who, state, Path(id), Json(parsed(note)?)).await?;
                }
            }
            "annotate" => {
                let time = field("time");
                let time = match time.as_str() {
                    "" => None,
                    typed => Some(
                        chrono::NaiveDateTime::parse_from_str(typed, "%Y-%m-%dT%H:%M")
                            .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The time is not valid"))?
                            .and_utc()
                            .timestamp_millis(),
                    ),
                };
                let tags = field("tags");
                let tags: Vec<&str> = tags.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
                let note = json!({ "dashboardUID": uid, "text": field("text"), "tags": tags, "time": time });
                let _ = annotations::create(who, state, Json(parsed(note)?)).await?;
            }
            _ => return Err(Error::new(StatusCode::BAD_REQUEST, "Tick the box to confirm")),
        }
        Ok(here)
    };
    match done.await {
        Ok(next) => Redirect::to(&base.url(&next)).into_response(),
        Err(error) => board_page(base, pool, Ok(me), uid, Some(error), None).await,
    }
}

#[cfg(test)]
mod tests;
