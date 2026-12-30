//! Plugins that run in the browser alone: panels, apps and data sources reached through the
//! proxy. Off unless `ZENITH_PLUGINS_ENABLED` is true.
//! Dependencies: package, signature, catalog, files, the `plugin` table. Main functions: router,
//! install.
//! Side effects: keeps the uploaded ZIP in the database.

pub(crate) mod catalog;
mod files;
mod package;
pub(crate) mod proxy;
mod signature;
#[cfg(test)]
mod tests;

use std::sync::{Arc, LazyLock};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    routing::{get, post},
};
use pgp::packet::PublicKey;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use crate::{AppState, data::Key, error::Error, session::Session};

/// What may be installed. Read from the environment only, so no page can loosen it.
pub(crate) struct Policy {
    enabled: bool,
    unsigned: Vec<String>,
    key: PublicKey,
    key_id: String,
}

impl Policy {
    fn from_env(env: impl Fn(&str) -> Option<String>) -> Self {
        let unsigned = env("ZENITH_PLUGINS_ALLOW_LOADING_UNSIGNED_PLUGINS").unwrap_or_default();
        Self {
            enabled: env("ZENITH_PLUGINS_ENABLED").as_deref() == Some("true"),
            unsigned: unsigned
                .split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect(),
            key: signature::grafana_key(),
            key_id: signature::GRAFANA_KEY_ID.into(),
        }
    }

    /// An unsigned plugin is used only while it is still on the list.
    fn allows(&self, id: &str, signature: &str) -> bool {
        signature != "unsigned" || self.unsigned.iter().any(|allowed| allowed == id)
    }

    fn require_enabled(&self) -> Result<(), Error> {
        if self.enabled {
            return Ok(());
        }
        Err(Error::new(
            StatusCode::NOT_FOUND,
            "Plugins are off, set ZENITH_PLUGINS_ENABLED",
        ))
    }
}

pub(crate) fn policy() -> Arc<Policy> {
    static POLICY: LazyLock<Arc<Policy>> =
        LazyLock::new(|| Arc::new(Policy::from_env(|name| std::env::var(name).ok())));
    POLICY.clone()
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/plugins/{id}/install",
            post(add).layer(DefaultBodyLimit::max(package::ARCHIVE)),
        )
        .route(
            "/api/plugins/upload",
            post(upload).layer(DefaultBodyLimit::max(package::ARCHIVE)),
        )
        .route("/api/plugins/{id}/uninstall", post(remove))
        .route("/api/plugins/{id}/settings", post(catalog::change))
        .route("/public/plugins/{id}/{*file}", get(files::serve))
        .route(
            "/api/plugin-proxy/{id}/{*path}",
            get(proxy::app)
                .post(proxy::app)
                .put(proxy::app)
                .patch(proxy::app)
                .delete(proxy::app),
        )
        .layer(Extension(policy()))
        .layer(Extension(Key::from_env()))
}

/// Takes the ZIP of one plugin, in place of an earlier version of it.
async fn add(
    me: Session,
    State(pool): State<PgPool>,
    Extension(policy): Extension<Arc<Policy>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    policy.require_enabled()?;
    install(&pool, &policy, Some(&id), &body).await.map(Json)
}

/// The same for whoever has the file and not the id, such as the plugins page.
async fn upload(
    me: Session,
    State(pool): State<PgPool>,
    Extension(policy): Extension<Arc<Policy>>,
    body: Bytes,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    policy.require_enabled()?;
    install(&pool, &policy, None, &body).await.map(Json)
}

pub(crate) async fn install(
    pool: &PgPool,
    policy: &Policy,
    named: Option<&str>,
    archive: &[u8],
) -> Result<Value, Error> {
    let refused = |why: String| Error::owned(StatusCode::BAD_REQUEST, why);
    let found = package::read(archive).map_err(refused)?;
    if let Some(id) = named.filter(|id| *id != found.id) {
        return Err(refused(format!("the archive holds {}, not {id}", found.id)));
    }
    let ids: Vec<&str> = std::iter::once(found.id.as_str())
        .chain(found.children.iter().filter_map(|(_, meta)| meta["id"].as_str()))
        .collect();
    let builtin = crate::boot::builtin_plugin_ids();
    if let Some(taken) = ids.iter().find(|id| builtin.iter().any(|b| b == *id)) {
        return Err(refused(format!("{taken} is a built in plugin")));
    }
    let others: Vec<(String, Value)> = sqlx::query_as("SELECT id, children FROM plugin WHERE id <> $1")
        .bind(&found.id)
        .fetch_all(pool)
        .await?;
    for (other, children) in &others {
        let held = children.as_array().into_iter().flatten();
        let mut held = std::iter::once(other.as_str()).chain(held.filter_map(|child| child["meta"]["id"].as_str()));
        if let Some(taken) = held.find(|held| ids.contains(held)) {
            return Err(refused(format!("{taken} already belongs to the plugin {other}")));
        }
    }
    let app_url = crate::platform::stored(pool, "server.root_url")
        .await
        .unwrap_or_default();
    let signed = signature::check(&found, &policy.key, &policy.key_id, &app_url).map_err(refused)?;
    if signed.is_none() && !policy.unsigned.contains(&found.id) {
        let id = &found.id;
        return Err(refused(format!(
            "{id} is not signed, list it in ZENITH_PLUGINS_ALLOW_LOADING_UNSIGNED_PLUGINS to allow it"
        )));
    }
    let signature = signed.unwrap_or_else(|| "unsigned".into());
    let children: Vec<Value> = found
        .children
        .iter()
        .map(|(path, meta)| json!({ "path": path, "meta": meta }))
        .collect();
    sqlx::query(
        "INSERT INTO plugin (id, version, kind, meta, signature, sha256, archive, children)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (id) DO UPDATE SET version = $2, kind = $3, meta = $4, signature = $5, sha256 = $6,
             archive = $7, children = $8, installed_at = now()",
    )
    .bind(&found.id)
    .bind(&found.version)
    .bind(&found.kind)
    .bind(&found.meta)
    .bind(&signature)
    .bind(Sha256::digest(archive).as_slice())
    .bind(archive)
    .bind(Value::Array(children))
    .execute(pool)
    .await?;
    Ok(json!({ "id": found.id, "version": found.version, "signature": signature }))
}

async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Extension(policy): Extension<Arc<Policy>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    policy.require_enabled()?;
    let gone = sqlx::query("DELETE FROM plugin WHERE id = $1")
        .bind(&id)
        .execute(&pool)
        .await?;
    if gone.rows_affected() == 0 {
        return Err(Error::new(StatusCode::NOT_FOUND, "Plugin not installed"));
    }
    Ok(Json(json!({ "message": "Uninstalled" })))
}
