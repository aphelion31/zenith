//! Zenith entry point: read the environment, serve HTTP, stop cleanly on SIGTERM.

mod sso;

use anyhow::Context as _;
use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use sso::{Identity, Secret};

fn app(secret: Secret) -> Router {
    Router::new()
        .route("/api/user", get(current_user))
        .route("/health", get(health))
        .with_state(secret)
}

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
}

async fn current_user(user: Identity) -> Json<Identity> {
    Json(user)
}

async fn shutdown() {
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler installs");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().init();
    let secret = Secret::new(&std::env::var("ZENITH_SSO_SECRET").context("ZENITH_SSO_SECRET is not set")?)?;
    let bind = std::env::var("ZENITH_BIND").unwrap_or_else(|_| "127.0.0.1:3000".into());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!(%bind, "zenith is listening");
    axum::serve(listener, app(secret))
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt as _;

    async fn get(path: &str, ticket: Option<String>) -> (u16, Value) {
        let mut req = Request::get(path);
        if let Some(ticket) = ticket {
            req = req.header(sso::HEADER, ticket);
        }
        let app = app(Secret::new(sso::tests::SECRET).unwrap());
        let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status().as_u16();
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn health_is_public_and_reports_the_version() {
        let (status, body) = get("/health", None).await;
        assert_eq!(status, 200);
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn the_api_needs_a_valid_orbit_ticket() {
        assert_eq!(get("/api/user", None).await.0, 401);
        assert_eq!(get("/api/user", Some("forged.00".into())).await.0, 401);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let ticket = sso::tests::sign(sso::tests::SECRET, &sso::tests::claims("user", now + 60));
        let (status, body) = get("/api/user", Some(ticket)).await;
        assert_eq!(status, 200);
        assert_eq!(
            body,
            json!({ "email": "ops@example.com", "name": "Ops", "role": "user" })
        );
    }
}
