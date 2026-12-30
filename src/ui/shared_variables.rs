//! Shared variables: one definition that several dashboards link to. List, create, edit, delete.
//! Dependencies: dashboards::library and data (API handlers).
//! Main functions: router. Side effects: Changes go through those handlers, which check permissions.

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

use super::{Base, Shell, folders, open, page, problem, query_fields};
use crate::{
    AppState,
    dashboards::library,
    data::{self, Key},
    error::Error,
    session::Session,
};

/// (type, label)
const TYPES: [(&str, &str); 8] = [
    ("query", "Asked from a data source"),
    ("custom", "A list of values"),
    ("constant", "One fixed value"),
    ("textbox", "Typed by the reader"),
    ("interval", "A list of time steps"),
    ("datasource", "The data sources of one type"),
    ("switch", "On or off"),
    ("groupby", "Labels to group by"),
];
const LIST: &str = "/dashboards/variables";

pub fn router() -> Router<AppState> {
    Router::new()
        .route(LIST, get(list))
        .route("/dashboards/variables/new", get(new).post(create))
        .route("/dashboards/variables/promote", axum::routing::post(promote))
        .route("/dashboards/variables/edit/{uid}", get(edit).post(change))
}

type Me = Result<Session, Error>;
type Posted = Form<HashMap<String, String>>;

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn input<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The form is not complete"))
}

struct Entry {
    uid: String,
    name: String,
    folder: String,
    used: i64,
}

#[derive(Template)]
#[template(path = "variables_list.html")]
struct List {
    shell: Shell,
    variables: Vec<Entry>,
    can_edit: bool,
    /// Local variables defined alike in several dashboards, for who may share them.
    repeated: Vec<(String, String, String)>,
}

async fn promote(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me, Form(form): Posted) -> Response {
    let done = async {
        let id = form.get("cluster").cloned().unwrap_or_default();
        crate::dashboards::variables::share(me?, pool, id).await
    };
    match done.await {
        Ok(()) => axum::response::Redirect::to(&base.url(LIST)).into_response(),
        Err(error) => problem(base, error.status()),
    }
}

async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let can_edit = me.require_editor().is_ok();
    let found = async {
        let folder = params.get("folder").map_or("", String::as_str);
        let wanted = json!({ "kind": 2, "perPage": 500, "folderFilterUIDs": folder });
        let repeated = match can_edit && folder.is_empty() {
            true => crate::dashboards::variables::repeated(&pool, &me).await?,
            false => Vec::new(),
        };
        let Json(found) = library::list(me, State(pool.clone()), Query(input(wanted)?)).await?;
        Ok::<_, Error>((found, repeated))
    };
    let (found, repeated) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let variables = found["result"]["elements"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| Entry {
            uid: text(&e["uid"]),
            name: text(&e["name"]),
            folder: text(&e["meta"]["folderName"]),
            used: e["meta"]["connectedDashboards"].as_i64().unwrap_or_default(),
        })
        .collect();
    let view = List {
        shell,
        variables,
        can_edit,
        repeated,
    };
    page(StatusCode::OK, &view)
}

#[derive(Default)]
struct Fields {
    name: String,
    kind: String,
    query: String,
    source: String,
    multi: bool,
    all: bool,
    /// Appears on every dashboard of its folder without being linked.
    global: bool,
    version: i64,
    /// Folder uid, empty for the top level.
    folder: String,
}

impl Fields {
    fn read(form: &HashMap<String, String>) -> Self {
        let field = |name: &str| form.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
        Self {
            name: field("name"),
            kind: field("type"),
            query: field("query"),
            source: field("source"),
            multi: form.contains_key("multi"),
            all: form.contains_key("all"),
            global: form.contains_key("global"),
            version: field("version").parse().unwrap_or_default(),
            folder: field("folder"),
        }
    }

    fn stored(element: &Value) -> Self {
        let model = &element["model"];
        let query = model["query"]
            .as_str()
            .or_else(|| model["query"]["query"].as_str())
            .or_else(|| model["query"]["rawSql"].as_str());
        Self {
            name: text(&element["name"]),
            kind: text(&model["type"]),
            query: query.unwrap_or_default().to_owned(),
            source: text(&model["datasource"]["uid"]),
            multi: model["multi"] == true,
            all: model["includeAll"] == true,
            global: model["global"] == true,
            version: element["version"].as_i64().unwrap_or_default(),
            folder: text(&element["meta"]["folderUid"]),
        }
    }

    /// The form laid over the stored model, so that what it does not show stays.
    fn model(&self, mut model: Value) -> Result<Value, Error> {
        let named = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if self.name.is_empty() || !self.name.chars().all(named) {
            return Err(Error::new(
                StatusCode::BAD_REQUEST,
                "A variable name is letters, digits and underscores",
            ));
        }
        if !TYPES.iter().any(|t| t.0 == self.kind) {
            return Err(Error::new(StatusCode::BAD_REQUEST, "Choose a type"));
        }
        // An untouched query keeps its stored shape, which may be more than its text.
        if Self::stored(&json!({ "model": model })).query != self.query {
            model["query"] = json!(self.query);
        }
        model["name"] = json!(self.name);
        model["type"] = json!(self.kind);
        model["multi"] = json!(self.multi);
        model["includeAll"] = json!(self.all);
        model["global"] = json!(self.global);
        if matches!(self.kind.as_str(), "query" | "groupby") && !self.source.is_empty() {
            model["datasource"] = json!({ "uid": self.source });
        }
        Ok(model)
    }
}

#[derive(Template)]
#[template(path = "variables_edit.html")]
struct Edit {
    shell: Shell,
    /// Empty for a new variable.
    uid: String,
    f: Fields,
    /// The query boxes of the chosen source.
    inputs: Vec<query_fields::Input>,
    types: [(&'static str, &'static str); 8],
    /// (uid, name) of the sources this account may query.
    sources: Vec<(String, String)>,
    folders: Vec<folders::Choice>,
    error: String,
}

async fn form(
    base: Base,
    shell: Shell,
    me: Session,
    pool: PgPool,
    uid: String,
    f: Fields,
    refused: Option<Error>,
) -> Response {
    let folders = match folders::choices(&pool, &me).await {
        Ok(folders) => folders,
        Err(error) => return problem(base, error.status()),
    };
    let Json(found) = match data::list(me, State(pool), Extension(Key::from_env())).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let chosen = found
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["uid"] == f.source.as_str());
    let table = query_fields::variable_fields(chosen.and_then(|s| s["type"].as_str()).unwrap_or_default());
    let inputs = query_fields::inputs(table, &query_fields::variable_query(&json!(f.query)), "q.");
    let sources = found
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| (text(&s["uid"]), text(&s["name"])))
        .collect();
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    let error = refused.map_or_else(String::new, |e| e.to_string());
    let view = Edit {
        shell,
        uid,
        f,
        inputs,
        types: TYPES,
        sources,
        folders,
        error,
    };
    page(status, &view)
}

/// Writes the query boxes of the chosen source into the query text.
async fn compose(f: &mut Fields, posted: &HashMap<String, String>, me: &Session, pool: &PgPool) -> Result<(), Error> {
    if !posted.keys().any(|name| name.starts_with("q.")) {
        return Ok(());
    }
    let Json(found) = data::list(me.clone(), State(pool.clone()), Extension(Key::from_env())).await?;
    let chosen = found
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["uid"] == f.source.as_str());
    let kind = chosen.and_then(|s| s["type"].as_str()).unwrap_or_default();
    let mut query = query_fields::variable_query(&json!(f.query));
    let before = query.clone();
    query_fields::apply(query_fields::variable_fields(kind), &mut query, posted, "q.");
    if query != before {
        f.query = text(&query_fields::variable_text(kind, query));
    }
    Ok(())
}

/// The page of an editor, or the reason it is not shown.
async fn editor(base: &Base, pool: &PgPool, me: Me) -> Result<(Shell, Session), StatusCode> {
    let (shell, me) = open(base, pool, me, "dashboards").await?;
    me.require_editor().map_err(|e| e.status())?;
    Ok((shell, me))
}

async fn new(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Me) -> Response {
    let (shell, me) = match editor(&base, &pool, me).await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let f = Fields {
        kind: "query".into(),
        ..Fields::default()
    };
    form(base, shell, me, pool, String::new(), f, None).await
}

async fn create(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Form(posted): Posted,
) -> Response {
    let (shell, me) = match editor(&base, &pool, me).await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let mut f = Fields::read(&posted);
    let made = async {
        compose(&mut f, &posted, &me, &pool).await?;
        let model = f.model(json!({}))?;
        let new = json!({ "kind": 2, "name": f.name, "model": model, "folderUid": f.folder });
        library::create(me.clone(), State(pool.clone()), Json(input(new)?)).await
    };
    match made.await {
        Ok(_) => Redirect::to(&base.url(LIST)).into_response(),
        Err(error) => form(base, shell, me, pool, String::new(), f, Some(error)).await,
    }
}

async fn edit(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match editor(&base, &pool, me).await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match library::one(me.clone(), State(pool.clone()), Path(uid.clone())).await {
        Ok(Json(found)) if found["result"]["kind"] == 2 => {
            let f = Fields::stored(&found["result"]);
            form(base, shell, me, pool, uid, f, None).await
        }
        Ok(_) => problem(base, StatusCode::NOT_FOUND),
        Err(error) => problem(base, error.status()),
    }
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Me,
    Path(uid): Path<String>,
    Form(posted): Posted,
) -> Response {
    let (shell, me) = match editor(&base, &pool, me).await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let mut f = Fields::read(&posted);
    let changed = async {
        let (state, path) = (State(pool.clone()), Path(uid.clone()));
        if posted.get("action").is_some_and(|a| a == "delete") {
            if !posted.contains_key("confirm") {
                return Err(Error::new(
                    StatusCode::BAD_REQUEST,
                    "Tick the box to confirm the removal",
                ));
            }
            let _ = library::remove(me.clone(), state, path).await?;
        } else {
            let Json(found) = library::one(me.clone(), state.clone(), Path(uid.clone())).await?;
            compose(&mut f, &posted, &me, &pool).await?;
            let model = f.model(found["result"]["model"].clone())?;
            let patch = json!({ "version": f.version, "name": f.name, "model": model, "folderUid": f.folder });
            let _ = library::update(me.clone(), state, path, Json(input(patch)?)).await?;
        }
        Ok(())
    };
    match changed.await {
        Ok(()) => Redirect::to(&base.url(LIST)).into_response(),
        Err(error) => form(base, shell, me, pool, uid, f, Some(error)).await,
    }
}

#[cfg(test)]
mod tests;
