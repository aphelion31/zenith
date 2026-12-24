//! Alerting: rules, their evaluation state, and who gets notified.

use axum::Router;
use sqlx::PgPool;

use crate::AppState;

pub mod contact_points;
mod evaluator;
mod groups;
mod mute_timings;
pub mod notification;
mod notifier;
mod policies;
mod routing;
mod rules;
#[allow(dead_code)] // deliver() is called by the notifier
pub mod send;
mod silences;
mod state;
pub mod templates;

/// Evaluates the rules and sends the notifications, for as long as the server runs.
pub fn start(pool: &PgPool) {
    tokio::spawn(evaluator::run(pool.clone()));
    let contacts = pool.clone();
    tokio::spawn(notifier::run(pool.clone(), move |org_id, uid, note| {
        let pool = contacts.clone();
        async move { send::deliver(&pool, org_id, &uid, &note).await }
    }));
}

pub fn router() -> Router<AppState> {
    rules::router()
        .merge(contact_points::router())
        .merge(templates::router())
        .merge(groups::router())
        .merge(mute_timings::router())
        .merge(policies::router())
        .merge(silences::router())
}
