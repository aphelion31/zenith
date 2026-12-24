//! Zenith entry point: read the environment, migrate the database, serve HTTP, stop on SIGTERM.

mod access;
mod dashboards;
mod data;
mod error;
mod frame;
mod orgs;
mod session;
mod sso;
mod ui;

use anyhow::Context as _;
use axum::{Json, Router, extract::FromRef, routing::get};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use sso::Secret;

#[derive(Clone, FromRef)]
pub struct AppState {
    pool: PgPool,
    secret: Secret,
}

fn app(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .merge(access::router())
        .merge(orgs::router())
        .merge(dashboards::router())
        .merge(ui::router())
        .merge(data::router())
        .with_state(state)
}

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
}

async fn shutdown() {
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler installs");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

fn required(name: &'static str) -> anyhow::Result<String> {
    std::env::var(name).with_context(|| format!("{name} is not set"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().init();
    let secret = Secret::new(&required("ZENITH_SSO_SECRET")?)?;
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect(&required("ZENITH_DATABASE_URL")?)
        .await
        .context("connect to PostgreSQL")?;
    sqlx::migrate!().run(&pool).await.context("migrate the database")?;
    let bind = std::env::var("ZENITH_BIND").unwrap_or_else(|_| "127.0.0.1:3000".into());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!(%bind, "zenith is listening");
    axum::serve(listener, app(AppState { pool, secret }))
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt as _;

    /// Sends one request through the full router. `role` signs a ticket for `<role>@example.com`.
    pub async fn call(
        pool: &PgPool,
        method: &str,
        path: &str,
        role: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(role) = role {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let mut claims = sso::tests::claims(role, now + 60);
            claims["email"] = json!(format!("{role}@example.com"));
            req = req.header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
        }
        let body = body.map_or(Body::empty(), |json| Body::from(json.to_string()));
        let state = AppState {
            pool: pool.clone(),
            secret: Secret::new(sso::tests::SECRET).unwrap(),
        };
        let req = req.header("content-type", "application/json").body(body).unwrap();
        let res = app(state).oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[sqlx::test]
    async fn health_is_public_and_the_api_is_not(pool: PgPool) {
        let (status, body) = call(&pool, "GET", "/health", None, None).await;
        assert_eq!((status, &body["version"]), (200, &json!(env!("CARGO_PKG_VERSION"))));
        let (status, body) = call(&pool, "GET", "/api/user", None, None).await;
        assert_eq!(status, 401);
        assert!(body["message"].is_string());
    }
}
