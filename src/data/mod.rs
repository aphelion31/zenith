//! Data sources and queries.

use axum::Router;

use crate::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
}

#[cfg(test)]
mod tests;
