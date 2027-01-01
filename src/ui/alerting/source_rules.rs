//! Rule groups that data sources keep themselves, and which of them Zenith copies.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form,
    extract::State,
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use sqlx::PgPool;

use super::{Base, Shell, encode, items, open, page, problem, text};
use crate::{
    alerting::ruler_sync,
    data::{self, ruler},
    error::Error,
    session::Session,
};

struct Source {
    name: String,
    safe: String,
    /// (namespace, group, link to it)
    groups: Vec<(String, String, String)>,
    /// (name, address) of the Alertmanager its settings name.
    receiver: Option<(String, String)>,
    error: String,
}

#[derive(Template)]
#[template(path = "alerting_sources.html")]
struct List {
    shell: Shell,
    sources: Vec<Source>,
    can_edit: bool,
    /// Set for an Admin: the choices and state of the sync.
    sync: Option<Syncing>,
}

struct Syncing {
    source: String,
    folder: String,
    /// (uid, name)
    sources: Vec<(String, String)>,
    /// (uid, title)
    folders: Vec<(String, String)>,
    at: Option<i64>,
    error: String,
}

fn link(base: &Base, uid: &str, namespace: &str, group: &str, action: &str) -> String {
    let (uid, namespace, group) = (encode(uid), encode(namespace), encode(group));
    base.url(&format!(
        "/alerting/{uid}/namespaces/{namespace}/groups/{group}/{action}"
    ))
}

async fn source(base: &Base, pool: &PgPool, me: &Session, uid: String, name: String) -> Source {
    let listed = data::ruler_groups(pool, me, &uid).await;
    let receiver: Option<(String, String)> = sqlx::query_as(
        "SELECT a.name, a.uid FROM data_source s
         JOIN data_source a ON a.org_id = s.org_id AND a.uid = s.json_data->>'alertmanagerUid'
         WHERE s.org_id = $1 AND s.uid = $2",
    )
    .bind(me.org_id)
    .bind(&uid)
    .fetch_optional(pool)
    .await
    .unwrap_or_default();
    let error = listed.as_ref().err().map(ToString::to_string).unwrap_or_default();
    let groups = items(&listed.unwrap_or_default())
        .map(|group| {
            let (namespace, name) = (text(&group["file"]), text(&group["name"]));
            let href = link(base, &uid, &namespace, &name, "view");
            (namespace, name, href)
        })
        .collect();
    Source {
        name,
        safe: encode(&uid),
        groups,
        receiver: receiver.map(|(name, uid)| (name, base.url(&format!("/sources/edit/{}", encode(&uid))))),
        error,
    }
}

pub(super) async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let found = match ruler::sources(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let sync = match me.require_org_admin() {
        Ok(()) => {
            let read = async {
                let current = ruler_sync::read(&pool, me.org_id).await?;
                let folders: Vec<(String, String)> =
                    sqlx::query_as("SELECT uid, title FROM folder WHERE org_id = $1 ORDER BY title")
                        .bind(me.org_id)
                        .fetch_all(&pool)
                        .await?;
                Ok::<_, sqlx::Error>((current, folders))
            };
            match read.await {
                Ok((current, folders)) => {
                    let (source, folder, at, error) = current.unwrap_or_default();
                    Some(Syncing {
                        source,
                        folder,
                        sources: found.clone(),
                        folders,
                        at,
                        error,
                    })
                }
                Err(error) => return problem(base, Error::from(error).status()),
            }
        }
        Err(_) => None,
    };
    // Side by side, so one dead source does not hold up the others.
    let asked = found
        .into_iter()
        .map(|(uid, name)| source(&base, &pool, &me, uid, name));
    let sources = futures_util::future::join_all(asked).await;
    let can_edit = me.require_editor().is_ok();
    page(
        StatusCode::OK,
        &List {
            shell,
            sources,
            can_edit,
            sync,
        },
    )
}

pub(super) async fn keep(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match open(&base, &pool, me, "alerts").await {
        Ok((_, me)) => me,
        Err(status) => return problem(base, status),
    };
    if let Err(error) = me.require_org_admin() {
        return problem(base, error.status());
    }
    let field = |name: &str| form.get(name).map(String::as_str).unwrap_or_default();
    match ruler_sync::set(&pool, &me, field("source"), field("folder")).await {
        Ok(()) => Redirect::to(&base.url("/alerting/sources")).into_response(),
        Err(error) => problem(base, Error::from(error).status()),
    }
}
