//! What the frontend is told about the installed plugins, and what an org chose for them.
//! Dependencies: the `plugin` and `plugin_setting` tables. Main functions: installed, settings,
//! save. Side effects: writes `plugin_setting`.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::Policy;
use crate::{
    data::{Key, Secrets},
    error::Error,
    session::Session,
};

/// The metadata of one `plugin.json` whose files are served below `base`.
fn describe(mut meta: Value, base: &str, signature: &str) -> Value {
    if !meta.is_object() {
        meta = json!({});
    }
    // Proxy routes are for the server alone.
    meta.as_object_mut().expect("an object").remove("routes");
    if !meta["info"].is_object() {
        meta["info"] = json!({});
    }
    let local = |path: &str| {
        let path = path.trim_start_matches("./");
        match super::package::inside(path) {
            true => format!("{base}/{path}"),
            false => String::new(),
        }
    };
    let mut logos = json!({ "small": "", "large": "" });
    for size in ["small", "large"] {
        if let Some(path) = meta["info"]["logos"][size].as_str() {
            logos[size] = local(path).into();
        }
    }
    meta["info"]["logos"] = logos;
    // The frontend lists these without asking whether they are there.
    for list in ["links", "screenshots"] {
        if !meta["info"][list].is_array() {
            meta["info"][list] = json!([]);
        }
    }
    if !meta["info"]["author"].is_object() {
        meta["info"]["author"] = json!({ "name": "" });
    }
    for shot in meta["info"]["screenshots"].as_array_mut().into_iter().flatten() {
        if shot.is_object() {
            shot["path"] = local(shot["path"].as_str().unwrap_or_default()).into();
        }
    }
    // The frontend looks the loading strategy up only for a plugin that names a version.
    if meta["info"]["version"]
        .as_str()
        .is_none_or(|v| v.is_empty() || v.starts_with('%'))
    {
        meta["info"]["version"] = "0.0.0".into();
    }
    if meta["dependencies"].is_null() {
        meta["dependencies"] = json!({ "grafanaDependency": "*", "plugins": [] });
    }
    meta["module"] = format!("{base}/module.js").into();
    meta["baseUrl"] = base.into();
    // As a script tag: the other way evaluates the file, which the page's policy forbids.
    meta["loadingStrategy"] = "script".into();
    let signed = signature != "unsigned";
    meta["signature"] = if signed { "valid" } else { "unsigned" }.into();
    meta["signatureType"] = if signed { signature } else { "" }.into();
    meta["enabled"] = true.into();
    meta["pinned"] = false.into();
    meta
}

/// Every installed plugin and the plugins inside them, as this org sees them.
pub(crate) async fn installed(pool: &PgPool, policy: &Policy, org_id: i64) -> Result<Vec<Value>, Error> {
    if !policy.enabled {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, Value, Value, String)> =
        sqlx::query_as("SELECT id, meta, children, signature FROM plugin ORDER BY id")
            .fetch_all(pool)
            .await?;
    let chosen: Vec<(String, bool, bool)> =
        sqlx::query_as("SELECT plugin_id, enabled, pinned FROM plugin_setting WHERE org_id = $1")
            .bind(org_id)
            .fetch_all(pool)
            .await?;
    let mut all = Vec::new();
    for (id, meta, children, signature) in rows {
        if !policy.allows(&id, &signature) {
            continue;
        }
        let base = format!("public/plugins/{id}");
        let own = chosen.iter().find(|(plugin, ..)| *plugin == id);
        // An app does nothing until an org turns it on.
        let app = meta["type"] == "app";
        let enabled = own.map_or(!app, |(_, enabled, _)| *enabled || !app);
        let mut plugin = describe(meta, &base, &signature);
        plugin["enabled"] = enabled.into();
        plugin["pinned"] = own.is_some_and(|(.., pinned)| *pinned).into();
        all.push(plugin);
        for child in children.as_array().into_iter().flatten() {
            let folder = child["path"].as_str().unwrap_or_default();
            let mut inner = describe(child["meta"].clone(), &format!("{base}/{folder}"), &signature);
            inner["enabled"] = enabled.into();
            all.push(inner);
        }
    }
    Ok(all)
}

/// What the frontend loads an app from.
pub(crate) fn app_config(plugin: &Value) -> Value {
    let extensions = match plugin["extensions"].is_object() {
        true => plugin["extensions"].clone(),
        false => json!({ "addedComponents": [], "addedLinks": [], "addedFunctions": [],
            "exposedComponents": [], "extensionPoints": [] }),
    };
    json!({ "id": plugin["id"], "path": plugin["module"], "version": plugin["info"]["version"],
        "preload": plugin["preload"] == true, "angular": { "detected": false, "hideDeprecation": false },
        "loadingStrategy": "script", "dependencies": plugin["dependencies"], "extensions": extensions })
}

fn owner(org_id: i64, id: &str) -> String {
    format!("plugin:{org_id}:{id}")
}

/// Whether the org turned the plugin on, and its settings with the secrets opened.
pub(crate) async fn stored(pool: &PgPool, org_id: i64, id: &str, key: &Key) -> Result<(bool, Value, Secrets), Error> {
    let found: Option<(bool, Value, Vec<u8>)> =
        sqlx::query_as("SELECT enabled, json_data, secrets FROM plugin_setting WHERE org_id = $1 AND plugin_id = $2")
            .bind(org_id)
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(match found {
        Some((enabled, data, sealed)) => (enabled, data, key.open(&owner(org_id, id), &sealed)?),
        None => (false, json!({}), Secrets::new()),
    })
}

/// One installed plugin with the settings of the org. The secrets are only named.
pub(crate) async fn settings(pool: &PgPool, policy: &Policy, org_id: i64, id: &str, key: &Key) -> Result<Value, Error> {
    let mut plugin = installed(pool, policy, org_id)
        .await?
        .into_iter()
        .find(|plugin| plugin["id"] == id)
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Plugin not found"))?;
    let (_, json_data, secrets) = stored(pool, org_id, id, key).await?;
    plugin["jsonData"] = json_data;
    plugin["secureJsonFields"] = secrets
        .keys()
        .map(|name| (name.clone(), true.into()))
        .collect::<Map<_, _>>()
        .into();
    Ok(plugin)
}

/// The body of Grafana's plugin settings. What is left out stays as it is.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Chosen {
    enabled: Option<bool>,
    pinned: Option<bool>,
    json_data: Option<Map<String, Value>>,
    secure_json_data: Secrets,
}

/// `E` is what a database error becomes: the API hides it, a provisioning file names it.
pub(crate) async fn save<E: From<Error> + From<sqlx::Error>>(
    pool: &PgPool,
    org_id: i64,
    id: &str,
    key: &Key,
    chosen: Chosen,
) -> Result<(), E> {
    let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM plugin WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await?;
    if !known {
        return Err(Error::new(StatusCode::NOT_FOUND, "Plugin not installed").into());
    }
    let old: Option<(bool, bool, Value, Vec<u8>)> = sqlx::query_as(
        "SELECT enabled, pinned, json_data, secrets FROM plugin_setting WHERE org_id = $1 AND plugin_id = $2",
    )
    .bind(org_id)
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let owner = owner(org_id, id);
    let (enabled, pinned, json_data, mut secrets) = match old {
        Some((enabled, pinned, data, sealed)) => (enabled, pinned, data, key.open(&owner, &sealed)?),
        None => (false, false, json!({}), Secrets::new()),
    };
    secrets.extend(chosen.secure_json_data);
    secrets.retain(|_, value| !value.is_empty());
    sqlx::query(
        "INSERT INTO plugin_setting (org_id, plugin_id, enabled, pinned, json_data, secrets)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (org_id, plugin_id) DO UPDATE SET enabled = $3, pinned = $4, json_data = $5, secrets = $6",
    )
    .bind(org_id)
    .bind(id)
    .bind(chosen.enabled.unwrap_or(enabled))
    .bind(chosen.pinned.unwrap_or(pinned))
    .bind(chosen.json_data.map_or(json_data, Value::Object))
    .bind(key.seal(&owner, &secrets)?)
    .execute(pool)
    .await?;
    Ok(())
}

/// One entry of `apps` in `provisioning/plugins/*.yaml`, as Grafana writes it.
pub(crate) async fn provision(pool: &PgPool, policy: &Policy, entry: &Value) -> anyhow::Result<()> {
    anyhow::ensure!(policy.enabled, "plugins are off, set ZENITH_PLUGINS_ENABLED");
    let id = entry["type"].as_str().filter(|id| !id.is_empty());
    let id = id.ok_or_else(|| anyhow::anyhow!("an app needs its id as `type`"))?;
    let org_id: i64 = match (entry["org_id"].as_i64(), entry["org_name"].as_str()) {
        (Some(org_id), _) if org_id > 0 => org_id,
        (_, Some(name)) => sqlx::query_scalar("SELECT id FROM org WHERE name = $1")
            .bind(name)
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| anyhow::anyhow!("there is no org {name}"))?,
        _ => 1,
    };
    let enabled = entry["disabled"] != true;
    // A field of the wrong shape is refused by name, never with its value, which may be a secret.
    let object = |field: &str| match &entry[field] {
        Value::Null => Ok(None),
        Value::Object(found) => Ok(Some(found)),
        _ => Err(anyhow::anyhow!("{id}: {field} has to be a map of names to values")),
    };
    let mut secrets = Secrets::new();
    for (name, value) in object("secureJsonData")?.into_iter().flatten() {
        let text = value.as_str();
        let text = text.ok_or_else(|| anyhow::anyhow!("{id}: secureJsonData.{name} has to be text, quote it"))?;
        secrets.insert(name.clone(), text.to_owned());
    }
    let chosen = Chosen {
        enabled: Some(enabled),
        pinned: Some(enabled),
        json_data: object("jsonData")?.cloned(),
        secure_json_data: secrets,
    };
    save::<anyhow::Error>(pool, org_id, id, &Key::from_env(), chosen)
        .await
        .map_err(|error| anyhow::anyhow!("{id} of org {org_id} was not written: {error}"))
}

pub(super) async fn change(
    me: Session,
    State(pool): State<PgPool>,
    Extension(policy): Extension<Arc<Policy>>,
    Extension(key): Extension<Key>,
    Path(id): Path<String>,
    Json(chosen): Json<Chosen>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    policy.require_enabled()?;
    save::<Error>(&pool, me.org_id, &id, &key, chosen).await?;
    Ok(Json(json!({ "message": "Plugin settings updated" })))
}
