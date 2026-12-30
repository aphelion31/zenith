//! Rule groups: how often the rules of each one are checked.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use sqlx::PgPool;

use super::{Base, Shell, items, may_edit, open, page, problem, text};
use crate::{alerting::groups, error::Error, session::Session};

struct Group {
    folder: String,
    folder_uid: String,
    name: String,
    every: i64,
    rules: Vec<(String, String)>,
    can_edit: bool,
    sequence: bool,
}

#[derive(Template)]
#[template(path = "alerting_groups.html")]
struct List {
    shell: Shell,
    groups: Vec<Group>,
    error: String,
}

async fn listing(base: Base, pool: PgPool, me: Session, shell: Shell, refused: Option<Error>) -> Response {
    let found = match super::groups(&pool, &me, None).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let sequences = match groups::sequences(&pool, me.org_id).await {
        Ok(found) => found,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let mut groups = Vec::new();
    for group in &found {
        let folder_uid = text(&group["folderUid"]);
        groups.push(Group {
            folder: text(&group["file"]),
            name: text(&group["name"]),
            every: group["interval"].as_i64().unwrap_or(60),
            rules: items(&group["rules"])
                .map(|r| (text(&r["uid"]), text(&r["name"])))
                .collect(),
            can_edit: may_edit(&pool, &me, &folder_uid).await,
            sequence: sequences.contains(&(folder_uid.clone(), text(&group["name"]))),
            folder_uid,
        });
    }
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    let error = refused.map(|e| e.to_string()).unwrap_or_default();
    page(status, &List { shell, groups, error })
}

pub(super) async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    match open(&base, &pool, me, "alerts").await {
        Ok((shell, me)) => listing(base, pool, me, shell, None).await,
        Err(status) => problem(base, status),
    }
}

async fn apply(pool: PgPool, me: Session, form: &HashMap<String, String>) -> Result<(), Error> {
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let place = (field("folder"), field("group"));
    crate::alerting::provenance::unlocked_group(&pool, me.org_id, &place.0, &place.1).await?;
    if field("action") == "delete" {
        groups::remove(me, State(pool), Path(place)).await?;
        return Ok(());
    }
    if field("action") == "sequence" {
        if !may_edit(&pool, &me, &place.0).await {
            return Err(Error::new(
                StatusCode::FORBIDDEN,
                "You may not change the rules of this folder",
            ));
        }
        groups::set_sequence(&pool, me.org_id, &place.0, &place.1, field("on") == "true").await?;
        return Ok(());
    }
    let Json(mut group) = groups::read(me.clone(), State(pool.clone()), Path(place.clone())).await?;
    group.interval = field("every")
        .parse()
        .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The interval is a number of seconds"))?;
    let _ = groups::save(me, State(pool), Path(place), Json(group)).await?;
    Ok(())
}

pub(super) async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match apply(pool.clone(), me.clone(), &form).await {
        Ok(()) => Redirect::to(&base.url("/alerting/groups")).into_response(),
        Err(error) => listing(base, pool, me, shell, Some(error)).await,
    }
}
