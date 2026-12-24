//! The rule configuration that a Mimir or Loki source keeps itself. Plain Prometheus has none.
//! Dependencies: data sources, their sealed credentials and permissions.
//! Side effects: reads, writes and deletes rule groups in the data source.

use axum::http::StatusCode;
use reqwest::{Method, Url, header::CONTENT_TYPE};
use sqlx::PgPool;

use super::{DataSource, Key, find_uid, http};
use crate::{error::Error, session::Session};

const FAILED: Error = Error::new(StatusCode::BAD_GATEWAY, "The data source did not accept the request");
const KIND: Error = Error::new(
    StatusCode::BAD_REQUEST,
    "Rules are kept by a Prometheus or Loki data source",
);

/// `(uid, name)` of the sources with rules of their own that the caller may query.
pub async fn sources(pool: &PgPool, me: &Session) -> Result<Vec<(String, String)>, Error> {
    let found: Vec<(String, String)> = sqlx::query_as(
        "SELECT uid, name FROM data_source WHERE org_id = $1 AND kind IN ('prometheus', 'loki')
             AND COALESCE(json_data ->> 'manageAlerts', (SELECT value FROM server_setting
                 WHERE key = 'datasources.default_manage_alerts_ui_toggle'), 'true') <> 'false'
         ORDER BY name",
    )
    .bind(me.org_id)
    .fetch_all(pool)
    .await?;
    let mut open = Vec::new();
    for source in found {
        if may_query(pool, me, &source.0).await.is_ok() {
            open.push(source);
        }
    }
    Ok(open)
}

async fn may_query(pool: &PgPool, me: &Session, uid: &str) -> Result<(), Error> {
    let asked = [serde_json::json!({ "datasource": uid })];
    crate::access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &asked).await
}

/// The address of the rule configuration, with `parts` as further path segments.
fn address(source: &DataSource, base: &str, parts: &[&str]) -> Result<Url, Error> {
    let root = match source.kind.as_str() {
        "prometheus" => "config/v1/rules",
        "loki" => "loki/api/v1/rules",
        _ => return Err(KIND),
    };
    // A URL drops these segments, which would name another group or the whole namespace.
    if parts.iter().any(|part| matches!(*part, "" | "." | "..")) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A namespace or group needs another name",
        ));
    }
    let mut url = Url::parse(&format!("{base}/{root}")).map_err(|_| FAILED)?;
    url.path_segments_mut().map_err(|()| FAILED)?.extend(parts);
    Ok(url)
}

/// The YAML answer, nothing when the source has no such thing.
pub async fn request(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    method: Method,
    parts: &[&str],
    body: Option<String>,
) -> Result<Option<String>, Error> {
    if method != Method::GET {
        me.require_editor()?;
    }
    let source = find_uid(pool, me.org_id, uid).await?;
    may_query(pool, me, uid).await?;
    let secrets = Key::from_env().open(&source.owner(), &source.secrets)?;
    let (client, base) = http::client(&source).await.map_err(|_| FAILED)?;
    let mut request = client.request(method, address(&source, &base, parts)?);
    if let Some(body) = body {
        request = request.header(CONTENT_TYPE, "application/yaml").body(body);
    }
    match http::fetch(&source, &secrets, request).await {
        Ok(answer) => Ok(Some(String::from_utf8_lossy(&answer).into_owned())),
        Err(error) if error.starts_with("Data source answered 404") => Ok(None),
        Err(error) => {
            tracing::warn!(source = %source.uid, error, "a rule request to a data source failed");
            Err(FAILED)
        }
    }
}
