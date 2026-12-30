//! The remote Alertmanager of the server settings. When its address is set, it takes the alerts of
//! every org instead of the own policies.
//! Dependencies: settings. Side effects: posts alerts.

use crate::data::egress::Outgoing as _;
use std::time::Duration;

use serde_json::Value;
use sqlx::PgPool;

use super::settings::Settings;
use crate::data::alertmanager::Alertmanager;

/// Marks it among the Alertmanager data sources, whose uids have no colon.
pub const UID: &str = "remote:settings";
const TIMEOUT: Duration = Duration::from_secs(30);
/// Secrets are never stored with the settings, so this one stays in the environment.
const PASSWORD: &str = "ZENITH_REMOTE_ALERTMANAGER_PASSWORD";

pub async fn target(pool: &PgPool) -> Result<Option<Alertmanager>, sqlx::Error> {
    let settings = Settings::load(pool).await?;
    let url = settings.text("remote.alertmanager.url");
    Ok((!url.is_empty()).then(|| Alertmanager {
        uid: UID.into(),
        name: "Remote Alertmanager".into(),
        url: url.to_owned(),
        receives: true,
    }))
}

/// Posts alerts in the shape of the v2 API.
pub async fn post(pool: &PgPool, alerts: &[Value]) -> Result<(), String> {
    let settings = Settings::load(pool).await.map_err(|error| error.to_string())?;
    let url = settings.text("remote.alertmanager.url").trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(settings.duration("remote.alertmanager.timeout").unwrap_or(TIMEOUT))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.post(format!("{url}/alertmanager/api/v2/alerts")).json(alerts);
    let tenant = settings.text("remote.alertmanager.tenant");
    if !tenant.is_empty() {
        request = request.header("X-Scope-OrgID", tenant);
    }
    if let Ok(password) = std::env::var(PASSWORD) {
        request = request.basic_auth(tenant, Some(password));
    }
    let answer = request
        .send_cleaned()
        .await
        .map_err(|error| error.without_url().to_string())?;
    match answer.status() {
        status if status.is_success() => Ok(()),
        status => Err(format!("The remote Alertmanager answered {status}")),
    }
}
