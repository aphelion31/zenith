//! Dashboards area: folders, dashboards and everything organised around them.

use axum::Router;

use crate::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
}

#[cfg(test)]
mod tests;
