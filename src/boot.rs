//! Frontend bootstrap data for the signed-in Orbit user.

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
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
        .route("/api/frontend/settings", get(frontend_settings))
        .route("/api/plugins", get(plugins))
        .route("/api/plugins/{id}/settings", get(plugin_settings))
        .layer(Extension(Key::from_env()))
}

const PANELS: &[(&str, &str)] = &[
    ("timeseries", "Time series"),
    ("barchart", "Bar chart"),
    ("stat", "Stat"),
    ("table", "Table"),
    ("text", "Text"),
    ("gauge", "Gauge"),
    ("bargauge", "Bar gauge"),
    ("piechart", "Pie chart"),
    ("histogram", "Histogram"),
    ("heatmap", "Heatmap"),
    ("state-timeline", "State timeline"),
    ("status-history", "Status history"),
    ("logs", "Logs"),
    ("alertlist", "Alert list"),
    ("annolist", "Annotations"),
    ("dashlist", "Dashboard list"),
    ("logstable", "Logs table"),
    ("debug", "Debug"),
    ("live", "Live"),
    ("trend", "Trend"),
    ("candlestick", "Candlestick"),
    ("xychart", "XY chart"),
    ("traces", "Traces"),
    ("flamegraph", "Flame graph"),
    ("nodeGraph", "Node graph"),
    ("canvas", "Canvas"),
    ("geomap", "Geomap"),
];

const SOURCES: &[(&str, &str)] = &[("grafana-testdata-datasource", "TestData"), ("graphite", "Graphite")];

fn source_meta(id: &str, name: &str) -> Value {
    let core = id == "graphite";
    let base = if core {
        format!("app/plugins/datasource/{id}")
    } else {
        format!("app/plugins/datasource/{id}/dist")
    };
    let module = if core {
        format!("core:plugin/{id}")
    } else {
        format!("{base}/module.js")
    };
    json!({"id":id,"name":name,"type":"datasource","module":module,"baseUrl":base,"enabled":true,
        "signature":"internal","signatureType":"core","metrics":true,"logs":false,"tracing":false,
        "info":{"author":{"name":"Zenith"},"description":"","logos":{"small":"","large":""},
        "links":[],"screenshots":[],"updated":"","version":""},"dependencies":{"grafanaVersion":"*","plugins":[]}})
}

fn panel_meta(id: &str, name: &str) -> Value {
    json!({"id":id,"name":name,"type":"panel","module":format!("core:plugin/{id}"),
        "baseUrl":format!("app/plugins/panel/{id}"),"enabled":true,"signature":"internal","signatureType":"core",
        "hideFromList":false,"skipDataQuery":false,"sort":0,"info":{"author":{"name":"Zenith"},
        "description":"","logos":{"small":"","large":""},"links":[],"screenshots":[],"updated":"","version":""},
        "dependencies":{"grafanaVersion":"*","plugins":[]}})
}

async fn plugins(_me: Session, Query(query): Query<std::collections::HashMap<String, String>>) -> Json<Value> {
    let kind = query.get("type").map(String::as_str).unwrap_or_default();
    let mut list: Vec<Value> = PANELS
        .iter()
        .filter(|_| kind.is_empty() || kind == "panel")
        .map(|(id, name)| panel_meta(id, name))
        .collect();
    if kind.is_empty() || kind == "datasource" {
        list.extend(SOURCES.iter().map(|(id, name)| source_meta(id, name)));
    }
    Json(json!(list))
}

async fn plugin_settings(_me: Session, Path(id): Path<String>) -> Result<Json<Value>, Error> {
    PANELS
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(id, name)| Json(panel_meta(id, name)))
        .or_else(|| {
            SOURCES
                .iter()
                .find(|(known, _)| *known == id)
                .map(|(id, name)| Json(source_meta(id, name)))
        })
        .ok_or(Error::new(axum::http::StatusCode::NOT_FOUND, "Plugin not found"))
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

fn manifest_assets(manifest: &Value, prefix: &str) -> Result<Value, &'static str> {
    let asset = |path: &str| -> Result<String, &'static str> {
        if !path.starts_with("public/build/")
            || !path.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
            || path.split('/').any(|part| part == "." || part == "..")
        {
            return Err("Invalid frontend asset path");
        }
        Ok(format!("{prefix}/{path}"))
    };
    let entry = |name: &str, ext: &str| -> Result<Vec<Value>, &'static str> {
        manifest["entrypoints"][name]["assets"][ext]
            .as_array()
            .into_iter()
            .flatten()
            .map(|value| {
                let path = value.as_str().ok_or("Invalid frontend asset")?;
                let integrity = manifest
                    .as_object()
                    .into_iter()
                    .flat_map(|map| map.values())
                    .find(|entry| entry["src"].as_str() == Some(path))
                    .and_then(|entry| entry["integrity"].as_str())
                    .unwrap_or_default();
                Ok(json!({"filePath":asset(path)?,"integrity":integrity}))
            })
            .collect()
    };
    let js = entry("app", "js")?;
    if js.is_empty() {
        return Err("Missing frontend entrypoint");
    }
    let css = entry("app", "css")?;
    let theme = |name| -> Result<String, &'static str> {
        let path = manifest["entrypoints"][name]["assets"]["css"][0]
            .as_str()
            .unwrap_or_default();
        if path.is_empty() {
            Ok(String::new())
        } else {
            asset(path)
        }
    };
    Ok(json!({"jsFiles":js,"cssFiles":css,"dark":theme("dark")?,"light":theme("light")?}))
}

fn assets(prefix: &str) -> Result<Value, Error> {
    let Some(root) = std::env::var_os("ZENITH_FRONTEND") else {
        return Ok(json!({"light":"","dark":"","jsFiles":[],"cssFiles":[]}));
    };
    let file = std::path::Path::new(&root).join("build/assets-manifest.json");
    let bytes = std::fs::read(file).map_err(|_| {
        Error::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Frontend manifest unavailable",
        )
    })?;
    let manifest: Value = serde_json::from_slice(&bytes).map_err(|_| {
        Error::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid frontend manifest",
        )
    })?;
    manifest_assets(&manifest, prefix).map_err(|_| {
        Error::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid frontend manifest",
        )
    })
}

async fn settings(pool: &PgPool, me: &Session, key: &Key) -> Result<Value, Error> {
    let Json(sources) = data::list(me.clone(), State(pool.clone()), Extension(key.clone())).await?;
    let mut datasources = Map::new();
    let mut default = String::new();
    for source in sources.as_array().into_iter().flatten() {
        let Some(name) = source["name"].as_str() else { continue };
        let mut item = source.clone();
        if item["access"] == "proxy" {
            let uid = item["uid"].as_str().unwrap_or_default();
            item["url"] = format!("/api/datasources/proxy/uid/{uid}").into();
        }
        if item["isDefault"] == true {
            default = item["uid"].as_str().unwrap_or_default().to_owned();
        }
        let kind = item["type"].as_str().unwrap_or_default();
        let plugin_id = if kind == "testdata" {
            "grafana-testdata-datasource"
        } else {
            kind
        };
        if plugin_id.is_empty()
            || !plugin_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            continue;
        }
        let metadata = SOURCES.iter().find(|(id, _)| *id == plugin_id).map_or_else(
            || source_meta(plugin_id, plugin_id),
            |(id, label)| source_meta(id, label),
        );
        item["type"] = plugin_id.to_owned().into();
        item["meta"] = metadata;
        datasources.insert(name.to_owned(), item);
    }
    let configured = std::env::var("ZENITH_BASE_PATH").unwrap_or_default();
    let prefix = base_path(&configured);
    Ok(json!({
        "appSubUrl":prefix, "appUrl":format!("{prefix}/"), "windowTitlePrefix":"Zenith - ",
        "buildInfo":{"version":env!("CARGO_PKG_VERSION"),"versionString":env!("CARGO_PKG_VERSION"),"commit":"","commitShort":"","buildstamp":0,"env":"production","edition":"Open Source","latestVersion":"","hasUpdate":false,"hideVersion":false},
        "datasources":datasources,"defaultDatasource":default,"panels":PANELS.iter().map(|(id,name)| ((*id).to_owned(),panel_meta(id,name))).collect::<Map<String,Value>>(),"apps":{},"auth":{},"oauth":{},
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

pub(crate) async fn bootdata(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let key = Key::from_env();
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
    let assets = assets(prefix)?;
    Ok(Json(
        json!({"user":user,"settings":settings,"navTree":nav,"assets":assets}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;
    use serde_json::json;
    use sqlx::PgPool;

    #[test]
    fn manifest_assets_use_only_local_prefixed_paths() {
        let manifest = json!({"entrypoints":{"app":{"assets":{"js":["public/build/app.js"],"css":["public/build/app.css"]}},
            "dark":{"assets":{"css":["public/build/dark.css"]}},"light":{"assets":{"css":["public/build/light.css"]}}},
            "app.js":{"src":"public/build/app.js","integrity":"sha384-example"}});
        let assets = manifest_assets(&manifest, "/tools/zenith").unwrap();
        assert_eq!(assets["jsFiles"][0]["filePath"], "/tools/zenith/public/build/app.js");
        assert_eq!(assets["jsFiles"][0]["integrity"], "sha384-example");
        assert_eq!(assets["dark"], "/tools/zenith/public/build/dark.css");
        let bad = json!({"entrypoints":{"app":{"assets":{"js":["https://example.com/app.js"]}}}});
        assert!(manifest_assets(&bad, "").is_err());
    }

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

    #[sqlx::test]
    async fn plugin_metadata_lists_bundled_panels_and_rejects_unknown_ids(pool: PgPool) {
        assert_eq!(call(&pool, "GET", "/api/plugins", None, None).await.0, 401);
        let (status, panels) = call(&pool, "GET", "/api/plugins?type=panel", Some("user"), None).await;
        assert_eq!(status, 200);
        assert!(panels.as_array().unwrap().iter().any(|p| p["id"] == "timeseries"));
        let (status, plugin) = call(&pool, "GET", "/api/plugins/timeseries/settings", Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(plugin["module"], "core:plugin/timeseries");
        assert_eq!(
            call(&pool, "GET", "/api/plugins/not-installed/settings", Some("user"), None)
                .await
                .0,
            404
        );
        let (status, sources) = call(&pool, "GET", "/api/plugins?type=datasource", Some("user"), None).await;
        assert_eq!(status, 200);
        assert!(
            sources
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == "grafana-testdata-datasource")
        );
        let (status, source) = call(
            &pool,
            "GET",
            "/api/plugins/grafana-testdata-datasource/settings",
            Some("user"),
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert!(source["module"].as_str().unwrap().ends_with("/dist/module.js"));
    }
}
