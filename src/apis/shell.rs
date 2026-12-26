//! What every page of the frontend asks for besides its own data: feature flags, app manifests,
//! stars, provisioning settings and quota usage.
//! Dependencies: dashboards::search (stars), session. Main functions: the handlers of `super::router`.

use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{BAD, within};
use crate::{dashboards::search, error::Error, session::Session};

/// OpenFeature's bulk answer uses the same defaults as frontend settings.
pub(super) async fn flags(_me: Session) -> Json<Value> {
    let flags: Vec<Value> = crate::boot::feature_toggles()
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| json!({"key": key, "value": value, "reason": "STATIC"}))
        .collect();
    Json(json!({ "flags": flags }))
}

/// Zenith runs no app platform apps.
pub(super) async fn manifests(_me: Session) -> Json<Value> {
    Json(json!({ "items": [] }))
}

/// Dashboards are not provisioned from repositories through these addresses.
pub(super) async fn provisioning(me: Session, Path(namespace): Path<String>) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    Ok(Json(
        json!({ "apiVersion": "provisioning.grafana.app/v0alpha1", "kind": "RepositoryViewList",
        "metadata": {}, "items": [] }),
    ))
}

#[derive(Deserialize)]
pub(super) struct Counted {
    #[serde(default)]
    group: String,
    #[serde(default)]
    resource: String,
}

/// A limit of zero or less means there is none.
pub(super) async fn usage(
    me: Session,
    Path(namespace): Path<String>,
    Query(asked): Query<Counted>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    Ok(Json(
        json!({ "namespace": namespace, "group": asked.group, "resource": asked.resource,
        "usage": 0, "limit": -1 }),
    ))
}

#[derive(Deserialize)]
pub(super) struct Selected {
    #[serde(default, rename = "fieldSelector")]
    field: String,
}

/// The stars of the person asking, whatever name the page calls them by.
pub(super) async fn stars(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Query(asked): Query<Selected>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let uids: Vec<String> = sqlx::query_scalar(
        "SELECT d.uid FROM star s JOIN dashboard d ON d.id = s.dashboard_id
         WHERE s.account_id = $1 AND d.org_id = $2 ORDER BY d.uid",
    )
    .bind(me.account_id)
    .bind(me.org_id)
    .fetch_all(&pool)
    .await?;
    let name = match asked.field.strip_prefix("metadata.name=") {
        Some(name) => name.to_owned(),
        None => format!("user-{}", me.account_id),
    };
    let items = match uids.is_empty() {
        true => json!([]),
        false => json!([{ "metadata": { "name": name, "namespace": namespace },
            "spec": { "resource": [{ "group": "dashboard.grafana.app", "kind": "Dashboard", "names": uids }] } }]),
    };
    Ok(Json(
        json!({ "apiVersion": "collections.grafana.app/v1alpha1", "kind": "StarsList",
        "metadata": {}, "items": items }),
    ))
}

type Starred = (String, String, String, String, String);

pub(super) async fn star(
    me: Session,
    pool: State<PgPool>,
    Path((namespace, _, group, kind, uid)): Path<Starred>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    if group != "dashboard.grafana.app" || kind != "Dashboard" {
        return Err(BAD);
    }
    search::star(me, pool, Path(uid)).await
}

pub(super) async fn unstar(
    me: Session,
    pool: State<PgPool>,
    Path((namespace, _, group, kind, uid)): Path<Starred>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    if group != "dashboard.grafana.app" || kind != "Dashboard" {
        return Err(BAD);
    }
    search::unstar(me, pool, Path(uid)).await
}
