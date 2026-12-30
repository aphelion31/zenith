//! The buttons of a panel's actions and the page that says how one went.
//! Dependencies: dashboards::{actions, store}, ui::variables. Main: `router`, `buttons`.

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::post,
};
use serde_json::Value;
use sqlx::PgPool;

use crate::{
    AppState,
    dashboards::{actions, store},
    data::query::Range,
    session::Session,
    ui::{Base, dashboards, page, problem, variables},
};

pub(in crate::ui) struct Button {
    pub title: String,
    pub question: Option<String>,
    /// Where the form is sent, with the variables the page shows.
    pub send: String,
    /// The id of the form, for a button that stands elsewhere.
    pub form: String,
}

/// `board` is the address of the dashboard below the base path, `chosen` its `var-` parameters.
pub(in crate::ui) fn buttons(panel: &Value, board: &str, chosen: &str) -> Vec<Button> {
    let Some(id) = panel["id"].as_u64() else {
        return Vec::new();
    };
    actions::defined(panel)
        .enumerate()
        .filter_map(|(index, action)| {
            let action = actions::read(action)?;
            Some(Button {
                title: action.title,
                question: action.question,
                send: format!("{board}/action/{id}/{index}?{chosen}"),
                form: format!("action-{id}-{index}"),
            })
        })
        .collect()
}

pub(in crate::ui) fn router() -> Router<AppState> {
    Router::new().route("/d/{uid}/action/{panel}/{index}", post(run))
}

#[derive(Template)]
#[template(
    source = "<!doctype html><meta charset=\"utf-8\"><title>{{ title }}</title><main><h1>{{ title }}</h1><p role=\"status\">{{ said }}</p><p><a href=\"{{ back }}\">Back to the dashboard</a></p></main>",
    ext = "html"
)]
struct Done {
    title: String,
    said: String,
    back: String,
}

#[derive(serde::Deserialize)]
struct Answer {
    confirm: Option<String>,
}

async fn run(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Session,
    Path((uid, panel, index)): Path<(String, u64, usize)>,
    Query(chosen): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    Form(answer): Form<Answer>,
) -> Response {
    // Read the way the dashboard page reads it, so only who may see it gets further.
    let found = match store::one(me.clone(), State(pool.clone()), Path(uid.clone())).await {
        Ok(Json(found)) => found,
        Err(error) => return problem(base, error.status()),
    };
    let board = &found["dashboard"];
    let now = chrono::Utc::now().timestamp_millis();
    let range = Range {
        from: now - 6 * 3_600_000,
        to: now,
    };
    let Ok(vars) = variables::resolve(&pool, &me, board, &chosen, range).await else {
        return problem(base, StatusCode::INTERNAL_SERVER_ERROR);
    };
    let action = dashboards::panels(board)
        .into_iter()
        .find(|p| p["id"].as_u64() == Some(panel))
        .and_then(|p| actions::defined(p).nth(index))
        .and_then(|action| actions::read(&vars.apply(action)));
    let Some(action) = action else {
        return problem(base, StatusCode::NOT_FOUND);
    };
    let (status, said) = if action.question.is_some() && answer.confirm.is_none() {
        (
            StatusCode::BAD_REQUEST,
            "It was not confirmed, so nothing was sent".into(),
        )
    } else {
        match actions::run(&pool, &me, &action, &headers).await {
            Ok(code) => (StatusCode::OK, format!("The request was answered with status {code}")),
            Err(error) => (StatusCode::BAD_GATEWAY, error),
        }
    };
    let done = Done {
        title: action.title,
        said,
        back: base.url(&format!("/d/{uid}")),
    };
    page(status, &done)
}
