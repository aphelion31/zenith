//! Alerting: rules, their evaluation state, and who gets notified.

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use sqlx::PgPool;

use crate::{AppState, session::Session};

pub mod alertmanager_sync;
pub mod config_history;
pub mod contact_points;
pub mod convert;
pub mod deliveries;
pub mod evaluator;
pub mod export;
pub mod external;
pub mod frontend;
pub mod groups;
mod historian;
pub mod inhibitions;
mod leader;
mod loki;
pub mod mute_timings;
pub mod notification;
mod notifier;
pub mod policies;
pub mod provenance;
pub mod remote;
pub mod requirements;
pub mod routing;
pub mod ruler;
pub mod ruler_sync;
pub mod rules;
pub mod screenshot;
pub mod send;
mod settings;
pub mod silences;
mod state;
pub mod status;
pub mod templates;
pub mod versions;

pub use contact_points::provision as provision_contact_point;
pub use groups::provision as provision_group;
pub use mute_timings::provision as provision_mute_timing;
pub use policies::provision as provision_policy;

pub use rules::seconds as duration;
pub use templates::provision as provision_template;

/// Removes what a provisioning file lists for deletion. The checks are those of the API.
pub async fn provision_removal(me: Session, pool: PgPool, kind: &str, key: &str) -> anyhow::Result<()> {
    let state = axum::extract::State(pool);
    let path = axum::extract::Path(key.to_owned());
    let done = match kind {
        "rule" => rules::remove(me, state, path).await,
        "contact" => contact_points::remove(me, state, path).await,
        "mute" => mute_timings::remove(me, state, path).await,
        "inhibition" => {
            sqlx::query("DELETE FROM inhibition_rule WHERE org_id = $1 AND name = $2")
                .bind(me.org_id)
                .bind(key)
                .execute(&state.0)
                .await?;
            Ok(StatusCode::NO_CONTENT)
        }
        "template" => templates::remove(me, state, path, Default::default()).await,
        _ => policies::reset(me, state).await.map(|(status, _)| status),
    };
    match done {
        Err(error) if error.status() != StatusCode::NOT_FOUND => Err(error.into()),
        _ => Ok(()),
    }
}

/// Evaluates the rules and sends the notifications, for as long as the server runs.
/// The handle ends once `stop` has resolved and the evaluations are wound up.
pub fn start(
    pool: &PgPool,
    screenshots: Option<screenshot::Screenshots>,
    stop: impl Future<Output = ()> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let leader = Arc::<leader::Leader>::default();
    let evaluator = tokio::spawn(evaluator::run(pool.clone(), leader.clone(), stop));
    tokio::spawn(ruler_sync::run(pool.clone()));
    tokio::spawn(alertmanager_sync::run(pool.clone()));
    let contacts = pool.clone();
    tokio::spawn(notifier::run(pool.clone(), leader, move |org_id, uid, mut note| {
        let pool = contacts.clone();
        let screenshots = screenshots.clone();
        async move {
            if let Some(uid) = uid.strip_prefix(external::PREFIX) {
                return external::deliver(&pool, org_id, uid, &note).await;
            }
            if let Some(screenshots) = screenshots {
                note.image = screenshots.take(&pool, org_id, &note).await;
            }
            send::deliver(&pool, org_id, &uid, &note).await
        }
    }));
    evaluator
}

pub fn router() -> Router<AppState> {
    rules::router()
        .merge(contact_points::router())
        .merge(deliveries::router())
        .merge(templates::router())
        .merge(convert::router())
        .merge(config_history::router())
        .merge(export::router())
        .merge(external::router())
        .merge(frontend::router())
        .merge(ruler::router())
        .merge(groups::router())
        .merge(historian::router())
        .merge(mute_timings::router())
        .merge(policies::router())
        .merge(silences::router())
        .merge(status::router())
        .merge(versions::router())
}
