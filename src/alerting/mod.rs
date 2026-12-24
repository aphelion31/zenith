//! Alerting: rules, their evaluation state, and who gets notified.

use axum::Router;

use crate::AppState;

pub mod contact_points;
mod evaluator;
mod groups;
#[allow(dead_code)] // called by the notifier, the next commit on this branch
mod mute_timings;
#[allow(dead_code)] // filled by the notifier, read by the contact points
pub mod notification;
mod policies;
#[allow(dead_code)] // called by the notifier, the next commit on this branch
mod routing;
mod rules;
#[allow(dead_code)] // deliver() is called by the notifier
pub mod send;
mod silences;
mod state;
pub mod templates;

pub use evaluator::run;

pub fn router() -> Router<AppState> {
    rules::router()
        .merge(contact_points::router())
        .merge(templates::router())
        .merge(groups::router())
        .merge(mute_timings::router())
        .merge(policies::router())
        .merge(silences::router())
}
