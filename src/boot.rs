//! Frontend bootstrap data for the signed-in Orbit user.

use axum::{Extension, Json, Router, extract::State, routing::get};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::{
    AppState,
    dashboards::preferences,
    data::{self, Key},
    error::Error,
    orgs,
    session::Session,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/bootdata", get(bootdata))
        .route("/api/frontend/settings", get(frontend_settings))
        .layer(Extension(Key::from_env()))
}

fn base_path(value: &str) -> &str {
    let path = value.trim().trim_end_matches('/');
    if (path.is_empty() || path.starts_with('/') && !path.starts_with("//"))
        && path.chars().all(|c| c.is_ascii_alphanumeric() || "/-_".contains(c))
    {
        path
    } else {
        ""
    }
}

async fn settings(pool: &PgPool, me: &Session, key: &Key) -> Result<Value, Error> {
    let Json(sources) = data::list(me.clone(), State(pool.clone()), Extension(key.clone())).await?;
    let mut datasources = Map::new();
    let mut default = String::new();
    for source in sources.as_array().into_iter().flatten() {
        let Some(name) = source["name"].as_str() else { continue };
        let mut item = source.clone();
        if item["isDefault"] == true {
            default = item["uid"].as_str().unwrap_or_default().to_owned();
        }
        let kind = item["type"].as_str().unwrap_or_default();
        item["meta"] = json!({"id":kind, "name":kind, "type":"datasource", "module":"", "baseUrl":"",
            "info":{"author":{"name":"Zenith"},"description":"","logos":{"small":"","large":""},"links":[],"screenshots":[],"updated":"","version":""}});
        datasources.insert(name.to_owned(), item);
    }
    let configured = std::env::var("ZENITH_BASE_PATH").unwrap_or_default();
    let prefix = base_path(&configured);
    Ok(json!({
        "appSubUrl":prefix, "appUrl":format!("{prefix}/"), "windowTitlePrefix":"Zenith - ",
        "buildInfo":{"version":env!("CARGO_PKG_VERSION"),"versionString":env!("CARGO_PKG_VERSION"),"commit":"","commitShort":"","buildstamp":0,"env":"production","edition":"Open Source","latestVersion":"","hasUpdate":false,"hideVersion":false},
        "datasources":datasources,"defaultDatasource":default,"panels":{},"apps":{},"auth":{},"oauth":{},
        "featureToggles":{},"licenseInfo":{},"exploreEnabled":true,"queryHistoryEnabled":true,
        "profileEnabled":true,"newsFeedEnabled":false,"helpEnabled":false,"pluginAdminEnabled":false,
        "pluginCatalogURL":"","pluginsCDNBaseURL":"","feedbackLinksEnabled":false,"liveEnabled":false,
        "disableLoginForm":true,"disableUserSignUp":true,"allowOrgCreate":false,
        "grafanaJavascriptAgent":{"enabled":false,"apiKey":"","customEndpoint":""}
    }))
}

async fn frontend_settings(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
) -> Result<Json<Value>, Error> {
    Ok(Json(settings(&pool, &me, &key).await?))
}

async fn bootdata(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
) -> Result<Json<Value>, Error> {
    let orgs = orgs::memberships(&pool, me.account_id, me.is_admin).await?;
    let org_name = orgs
        .iter()
        .find(|org| org.org_id == me.org_id)
        .map(|org| org.name.as_str())
        .unwrap_or_default();
    let Json(pref) = preferences::mine(me.clone(), State(pool.clone())).await?;
    let setting = |key: &str, default: &str| {
        pref[key]
            .as_str()
            .filter(|v| !v.is_empty())
            .unwrap_or(default)
            .to_owned()
    };
    let user = json!({"isSignedIn":true,"id":me.account_id,"uid":me.account_id.to_string(),"externalUserId":"",
        "login":me.email,"email":me.email,"name":me.name,"orgId":me.org_id,"orgName":org_name,"orgCount":orgs.len(),
        "orgRole":me.org_role,"isGrafanaAdmin":me.is_admin,"theme":setting("theme","dark"),
        "timezone":setting("timezone","browser"),"weekStart":setting("weekStart","monday"),
        "language":setting("language","en-US"),"gravatarUrl":"","permissions":{},"analytics":{},"authenticatedBy":"Orbit"});
    let settings = settings(&pool, &me, &key).await?;
    let prefix = settings["appSubUrl"].as_str().unwrap_or_default();
    let nav = json!([
        {"id":"home","text":"Home","icon":"home-alt","url":format!("{prefix}/")},
        {"id":"dashboards","text":"Dashboards","icon":"apps","url":format!("{prefix}/dashboards")},
        {"id":"explore","text":"Explore","icon":"compass","url":format!("{prefix}/explore")}
    ]);
    Ok(Json(
        json!({"user":user,"settings":settings,"navTree":nav,"assets":{"light":"","dark":"","jsFiles":[],"cssFiles":[]}}),
    ))
}

#[cfg(test)]
mod tests {
    use crate::tests::call;
    use serde_json::json;
    use sqlx::PgPool;

    #[sqlx::test]
    async fn boot_data_and_settings_are_private_and_consistent(pool: PgPool) {
        assert_eq!(call(&pool, "GET", "/bootdata", None, None).await.0, 401);
        assert_eq!(call(&pool, "GET", "/api/frontend/settings", None, None).await.0, 401);
        let (status, boot) = call(&pool, "GET", "/bootdata", Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(boot["user"]["isSignedIn"], true);
        assert_eq!(boot["user"]["orgRole"], "Viewer");
        assert!(boot["navTree"].is_array());
        assert!(boot["settings"]["datasources"].is_object());
        assert_eq!(boot["settings"]["newsFeedEnabled"], false);
        assert_eq!(boot["settings"]["pluginAdminEnabled"], false);
        let (status, settings) = call(&pool, "GET", "/api/frontend/settings", Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(settings["buildInfo"], boot["settings"]["buildInfo"]);
        assert_eq!(settings["grafanaJavascriptAgent"]["enabled"], json!(false));
    }
}
