//! Dashboards area: folders, dashboards and everything organised around them.

pub(crate) mod actions;
pub(crate) mod annotations;
pub(crate) mod defaults;
pub mod folders;
pub(crate) mod invites;
pub(crate) mod legacy;
pub(crate) mod library;
pub mod permissions;
pub(crate) mod playlists;
pub(crate) mod preferences;
pub(crate) mod public;
pub(crate) mod schema_v2;
pub mod search;
pub(crate) mod sharing;
pub mod store;
pub mod templates;
pub(crate) mod trash;
pub(crate) mod variables;

pub use folders::{ensure as ensure_folder, ensure_under as ensure_folder_under};
pub(crate) use store::remove as delete;
pub use store::{provision, provision_removal};

use axum::{Router, http::StatusCode};
pub use permissions::{ADMIN, dashboard as require_dashboard, folder as require_folder};

use crate::{AppState, error::Error};

pub fn router() -> Router<AppState> {
    Router::new()
        .merge(annotations::router())
        .merge(folders::router())
        .merge(library::router())
        .merge(permissions::router())
        .merge(playlists::router())
        .merge(preferences::router())
        .merge(public::router())
        .merge(search::router())
        .merge(sharing::router())
        .merge(store::router())
        .merge(defaults::router())
        .merge(trash::router())
        .merge(variables::router())
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn not_found(message: &'static str) -> Error {
    Error::new(StatusCode::NOT_FOUND, message)
}

fn stale() -> Error {
    Error::new(StatusCode::PRECONDITION_FAILED, "It was changed by someone else")
}

/// A title or name: 1 to 190 characters after trimming.
fn title(value: &str) -> Result<&str, Error> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 190 {
        return Err(bad("A title or name must be 1 to 190 characters"));
    }
    Ok(value)
}

/// A uid chosen by the client. Empty means "generate one".
fn chosen_uid(value: Option<&str>) -> Result<Option<&str>, Error> {
    let Some(uid) = value.filter(|uid| !uid.is_empty()) else {
        return Ok(None);
    };
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if uid.len() > 40 || !uid.chars().all(safe) {
        return Err(bad("A uid is at most 40 letters, digits, dashes or underscores"));
    }
    Ok(Some(uid))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod access_tests;
