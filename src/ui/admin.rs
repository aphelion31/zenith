//! The support bundle, the one administration download no API serves.
//! Dependencies: platform, orgs (statistics). Main functions: router. Side effects: none.

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use serde_json::json;
use sqlx::PgPool;

use crate::{AppState, error::Error, orgs, platform, session::Session};

pub fn router() -> Router<AppState> {
    Router::new().route("/admin/server/support-bundle", get(support_bundle))
}

/// The support bundle, for superadmins unless `support_bundles.server_admin_only` is off.
async fn support_bundle(mut me: Session, State(pool): State<PgPool>) -> Result<Response, Error> {
    if platform::stored(&pool, "support_bundles.enabled").await.as_deref() == Some("false") {
        return Err(Error::new(StatusCode::NOT_FOUND, "Not found"));
    }
    let open = platform::stored(&pool, "support_bundles.server_admin_only")
        .await
        .as_deref()
        == Some("false");
    if !(me.is_admin || open && me.org_role == "Admin") {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "Server administrator rights required",
        ));
    }
    // The statistics are the server's, which whoever may have the bundle may read in it.
    me.is_admin = true;
    let Json(stats) = orgs::stats(me, State(pool.clone())).await?;
    let (name, bytes) = platform::support_bundle(&pool, json!(stats)).await?;
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
        (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
    ];
    Ok((headers, bytes).into_response())
}

#[cfg(test)]
mod tests;
