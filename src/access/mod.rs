//! Who may do what: service accounts, org members, users, teams, roles and quotas.

use axum::Router;

use crate::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
}

#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;
