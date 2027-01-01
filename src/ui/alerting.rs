//! The alert settings that have no API yet, and what fires now for the start page.
//! Dependencies: alerting, ui. Main functions: router. Side effects: Writes those settings.

mod external;
pub(super) mod firing;
mod groups;
mod import;
mod requirements;
mod source_rules;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::{get, post},
};
use chrono::DateTime;
use serde_json::Value;
use sqlx::PgPool;

use super::{Base, Shell, chart::clock, dashboards::encode, open, page, problem};
use crate::{
    AppState,
    alerting::{rules, status},
    error::Error,
    session::Session,
};

/// The settings no API reaches: these keep their classic pages.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/alerting/requirements",
            get(requirements::page_of).post(requirements::save),
        )
        .route("/alerting/admin", get(external::page_of).post(external::choose))
        .route("/alerting/admin/sync", post(external::keep))
        .route(
            "/alerting/admin/alertmanager",
            get(external::page_of).post(external::switch),
        )
        .route("/alerting/sources", get(source_rules::list).post(source_rules::keep))
        .route("/alerting/groups", get(groups::list).post(groups::change))
        .route("/alerting/import", get(import::form).post(import::import))
        .route("/alerting/import/alertmanager", post(import::alertmanager))
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn pairs(value: &Value) -> Vec<(String, String)> {
    let map = value.as_object().into_iter().flatten();
    map.map(|(name, value)| (name.clone(), text(value))).collect()
}

/// A moment the browser rewrites into the reader's zone.
struct Moment {
    t: i64,
    text: String,
}

fn moment(value: &Value) -> Option<Moment> {
    let t = DateTime::parse_from_rfc3339(value.as_str()?).ok()?.timestamp();
    Some(Moment {
        t,
        text: format!("{} UTC", clock(t, true)),
    })
}

/// The rule groups of the state API.
async fn groups(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    let Json(mut found) = status::rules(me.clone(), State(pool.clone()), Query(Vec::new())).await?;
    Ok(found["data"]["groups"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default())
}

async fn may_edit(pool: &PgPool, me: &Session, folder: &str) -> bool {
    rules::require_folder(pool, me, folder, rules::Verb::Write)
        .await
        .is_ok()
}
