//! Alertmanager data sources that also take the alerts of this server.
//! Dependencies: data sources and their sealed credentials.
//! Side effects: posts alerts, rewrites Mimir configurations, switches `jsonData.handleGrafanaManagedAlerts`.

use reqwest::header::CONTENT_TYPE;
use serde_json::Value;
use sqlx::PgPool;

use super::{Key, find_uid, http};

#[derive(sqlx::FromRow)]
pub struct Alertmanager {
    pub uid: String,
    pub name: String,
    pub url: String,
    /// Whether the alerts of this server are handed to it.
    pub receives: bool,
}

/// Every Alertmanager data source of an org, by name.
pub async fn list(pool: &PgPool, org_id: i64) -> Result<Vec<Alertmanager>, sqlx::Error> {
    sqlx::query_as(
        "SELECT uid, name, url,
             COALESCE(json_data -> 'handleGrafanaManagedAlerts' = 'true'::jsonb, false) AS receives
         FROM data_source WHERE org_id = $1 AND kind = 'alertmanager' ORDER BY name",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
}

/// False when the org has no such Alertmanager.
pub async fn set_receives(pool: &PgPool, org_id: i64, uid: &str, receives: bool) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE data_source SET version = version + 1,
             json_data = jsonb_set(json_data, '{handleGrafanaManagedAlerts}', to_jsonb($3))
         WHERE org_id = $1 AND uid = $2 AND kind = 'alertmanager'",
    )
    .bind(org_id)
    .bind(uid)
    .bind(receives)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Reads the stored configuration of a Mimir or Cortex Alertmanager, or replaces it with `new`.
/// Reading gives nothing when the tenant has none yet.
pub async fn configuration(
    pool: &PgPool,
    org_id: i64,
    uid: &str,
    new: Option<String>,
) -> Result<Option<String>, String> {
    let source = find_uid(pool, org_id, uid)
        .await
        .map_err(|_| "The Alertmanager data source does not exist".to_owned())?;
    if source.kind != "alertmanager" || !matches!(source.json_data["implementation"].as_str(), Some("mimir" | "cortex"))
    {
        return Err("Only a Mimir or Cortex Alertmanager lets its configuration be changed".into());
    }
    let secrets = Key::from_env()
        .open(&source.owner(), &source.secrets)
        .map_err(|error| error.to_string())?;
    let (client, base) = http::client(&source).await?;
    let url = format!("{base}/api/v1/alerts");
    let request = match new {
        Some(new) => client.post(url).header(CONTENT_TYPE, "application/yaml").body(new),
        None => client.get(url),
    };
    match http::fetch(&source, &secrets, request).await {
        Ok(body) => Ok(Some(String::from_utf8_lossy(&body).into_owned())),
        Err(error) if error.starts_with("Data source answered 404") => Ok(None),
        Err(error) => Err(error),
    }
}

/// Posts alerts in the shape of the v2 API.
pub async fn post_alerts(pool: &PgPool, org_id: i64, uid: &str, alerts: &[Value]) -> Result<(), String> {
    let source = find_uid(pool, org_id, uid)
        .await
        .map_err(|_| "The Alertmanager data source does not exist".to_owned())?;
    let secrets = Key::from_env()
        .open(&source.owner(), &source.secrets)
        .map_err(|error| error.to_string())?;
    let (client, base) = http::client(&source).await?;
    let prefix = match source.json_data["implementation"].as_str() {
        Some("mimir" | "cortex") => "/alertmanager",
        _ => "",
    };
    let request = client
        .post(format!("{base}{prefix}/api/v2/alerts"))
        .header(CONTENT_TYPE, "application/json")
        .body(Value::from(alerts.to_vec()).to_string());
    http::fetch(&source, &secrets, request).await.map(drop)
}
