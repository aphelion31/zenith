//! Frontend bootstrap data for the signed-in Orbit user.

use axum::{
    Extension, Json, Router,
    extract::{FromRequestParts, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Response},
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
        .route("/api/access-control/user/actions", get(my_actions))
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
    // These four are part of the frontend itself, the others are files of their own.
    let core = ["alertmanager", "dashboard", "grafana", "mixed"].contains(&id);
    let base = format!("public/app/plugins/datasource/{id}{}", if core { "" } else { "/dist" });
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
        "baseUrl":format!("public/app/plugins/panel/{id}"),"enabled":true,"signature":"internal","signatureType":"core",
        "hideFromList":false,"skipDataQuery":false,"sort":0,"info":{"author":{"name":"Zenith"},
        "description":"","logos":{"small":"","large":""},"links":[],"screenshots":[],"updated":"","version":""},
        "dependencies":{"grafanaVersion":"*","plugins":[]}})
}

fn plugin_catalog(input: &Value) -> Vec<Value> {
    input
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let id = entry["id"].as_str()?;
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
                return None;
            }
            let kind = entry["type"].as_str()?;
            let base = match kind {
                "panel" => panel_meta(id, entry["name"].as_str().unwrap_or(id)),
                "datasource" => source_meta(id, entry["name"].as_str().unwrap_or(id)),
                _ => return None,
            };
            let mut result = base;
            for (key, value) in entry.as_object()? {
                result[key] = value.clone();
            }
            Some(result)
        })
        .collect()
}

/// The picture the list of data sources draws beside each one.
pub(crate) fn type_logos(sources: &mut [Value]) {
    logos_from(&installed_plugins(), sources);
}

fn logos_from(plugins: &[Value], sources: &mut [Value]) {
    for source in sources {
        let kind = match source["type"].as_str() {
            Some("testdata") => "grafana-testdata-datasource",
            kind => kind.unwrap_or_default(),
        };
        if let Some(plugin) = plugins.iter().find(|p| p["id"] == kind) {
            source["typeLogoUrl"] = plugin["info"]["logos"]["small"].clone();
        }
    }
}

fn installed_plugins() -> Vec<Value> {
    let data = std::env::var_os("ZENITH_FRONTEND")
        .and_then(|root| std::fs::read(std::path::Path::new(&root).join("plugin-metadata.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if let Some(data) = data {
        return plugin_catalog(&data);
    }
    PANELS
        .iter()
        .map(|(id, name)| panel_meta(id, name))
        .chain(SOURCES.iter().map(|(id, name)| source_meta(id, name)))
        .collect()
}

/// The plugins built in, one to a line: id, type and name, for `zenith plugins`.
pub fn plugin_list() -> String {
    let lines: Vec<String> = installed_plugins()
        .iter()
        .map(|plugin| {
            let field = |key| plugin[key].as_str().unwrap_or_default();
            format!("{}\t{}\t{}", field("id"), field("type"), field("name"))
        })
        .collect();
    lines.join("\n")
}

/// The ids no installed plugin may take.
pub(crate) fn builtin_plugin_ids() -> Vec<String> {
    let ids = installed_plugins();
    let ids = ids.iter().filter_map(|plugin| plugin["id"].as_str());
    ids.map(str::to_owned).collect()
}

async fn plugins(
    me: Session,
    State(pool): State<PgPool>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, Error> {
    let kind = query.get("type").map(String::as_str).unwrap_or_default();
    let mut all = installed_plugins();
    all.extend(crate::plugins::catalog::installed(&pool, &crate::plugins::policy(), me.org_id).await?);
    all.retain(|p| kind.is_empty() || p["type"] == kind);
    Ok(Json(all.into()))
}

async fn plugin_settings(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    if let Some(plugin) = installed_plugins().into_iter().find(|plugin| plugin["id"] == id) {
        return Ok(Json(plugin));
    }
    let policy = crate::plugins::policy();
    crate::plugins::catalog::settings(&pool, &policy, me.org_id, &id, &key)
        .await
        .map(Json)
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

/// `solo` is one panel by itself, which other pages embed.
fn start_html(boot: &Value, solo: bool) -> String {
    let prefix = base_path(boot["settings"]["appSubUrl"].as_str().unwrap_or_default());
    // Under Orbit: its button at the bottom right and the bar of a borrowed account, as on the other tools.
    let orbit = if prefix.starts_with("/tools/") && !solo {
        "<script defer src=\"/api/v1/orbit/session-bar.js\"></script>"
    } else {
        ""
    };
    let theme = if boot["user"]["theme"] == "light" {
        "light"
    } else {
        "dark"
    };
    let language = boot["user"]["locale"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .unwrap_or("en-US");
    let json = boot
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    let links = boot["assets"]["cssFiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["filePath"].as_str())
        .map(|path| format!("<link rel=\"stylesheet\" href=\"{path}\">"))
        .collect::<String>();
    let theme_path = boot["assets"][theme].as_str().unwrap_or_default();
    let scripts = boot["assets"]["jsFiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["filePath"].as_str())
        .map(|path| format!("<script type=\"module\" src=\"{path}\"></script>"))
        .collect::<String>();
    format!(
        "<!doctype html><html lang=\"{language}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Zenith</title><base href=\"{prefix}/\"><link rel=\"icon\" href=\"{prefix}/static/zenith-mark.svg\">{links}<link rel=\"stylesheet\" href=\"{theme_path}\"><style>{LOADER_CSS}</style>{orbit}</head><body class=\"theme-{theme}\">{LOADER}<div id=\"reactRoot\"></div><script id=\"zenith-boot\" type=\"application/json\">{json}</script><script src=\"{prefix}/static/grafana-boot.js\"></script>{scripts}</body></html>"
    )
}

/// Shown until the frontend is ready: `AppWrapper` then removes `.preloader`. The same mark as the other Orbit tools.
const LOADER: &str = concat!(
    "<div class=\"preloader orbit-loader\" role=\"status\" aria-label=\"Loading Orbit Zenith\"><div class=\"orbit-loader-badge\">",
    "<div class=\"orbit-loader-ring\"></div><img src=\"static/zenith-mark.svg\" alt=\"\" width=\"24\" height=\"24\" class=\"orbit-loader-logo\">",
    "</div><span class=\"orbit-loader-label\">Orbit · Zenith</span></div>"
);
const LOADER_CSS: &str = include_str!("../static/loader.css");

/// What the server answers itself even to a navigation. A short link is one: its redirect is made
/// here, and the frontend page for it only loads the same address again.
fn answered_here(path: &str) -> bool {
    matches!(path, "/bootdata" | "/health" | "/dates.js")
        || ["/api/", "/apis/", "/static/", "/public/", "/goto/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
}

/// Only HTML navigations switch to Grafana; existing APIs, form posts, and assets remain intact.
pub(crate) async fn grafana_pages(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let html = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    if std::env::var("ZENITH_UI").as_deref() != Ok("grafana")
        || request.method() != Method::GET
        || !html
        || answered_here(path)
    {
        return next.run(request).await;
    }
    let solo = path.starts_with("/d-solo/");
    let (mut parts, body) = request.into_parts();
    parts.extensions.insert(crate::access::basic::Shell);
    let me = match Session::from_request_parts(&mut parts, &state).await {
        Ok(me) => me,
        Err(error) => return error.into_response(),
    };
    drop(body);
    match bootdata(me, State(state.pool), parts.headers).await {
        Ok(Json(boot)) if !boot["assets"]["jsFiles"].as_array().is_none_or(Vec::is_empty) => (
            [
                // Map tiles, pictures in text panels and logos come from any server, as in Grafana. GeoJSON and
                // map styles are fetched over HTTPS. Programs run only from here.
                (header::CONTENT_SECURITY_POLICY, "default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self'; img-src * data: blob:; connect-src 'self' https:; font-src 'self' data:; worker-src 'self' blob:; object-src 'none'; frame-ancestors 'self'; base-uri 'self'; form-action 'self'"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::REFERRER_POLICY, "no-referrer"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Html(start_html(&boot, solo)),
        ).into_response(),
        Ok(_) => Error::new(StatusCode::SERVICE_UNAVAILABLE, "Frontend assets unavailable").into_response(),
        Err(error) => error.into_response(),
    }
}

async fn settings(pool: &PgPool, me: &Session, key: &Key) -> Result<Value, Error> {
    let Json(sources) = data::list(me.clone(), State(pool.clone()), Extension(key.clone())).await?;
    let mut plugins = installed_plugins();
    plugins.extend(crate::plugins::catalog::installed(pool, &crate::plugins::policy(), me.org_id).await?);
    let apps: Map<String, Value> = plugins
        .iter()
        .filter(|p| p["type"] == "app" && p["enabled"] == true)
        .filter_map(|p| Some((p["id"].as_str()?.to_owned(), crate::plugins::catalog::app_config(p))))
        .collect();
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
        let metadata = plugins
            .iter()
            .find(|p| p["id"] == plugin_id)
            .cloned()
            .unwrap_or_else(|| source_meta(plugin_id, plugin_id));
        item["type"] = plugin_id.to_owned().into();
        item["meta"] = metadata;
        datasources.insert(name.to_owned(), item);
    }
    // The sources built into the frontend, which dashboards name without adding them.
    for (id, uid, plugin, name) in [
        (-1, "grafana", "grafana", "-- Grafana --"),
        (-2, "-- Mixed --", "mixed", "-- Mixed --"),
        (-3, "-- Dashboard --", "dashboard", "-- Dashboard --"),
    ] {
        let mut meta = plugins
            .iter()
            .find(|p| p["id"] == plugin)
            .cloned()
            .unwrap_or_else(|| source_meta(plugin, name));
        meta["builtIn"] = true.into();
        meta["annotations"] = (plugin == "grafana").into();
        meta["mixed"] = (plugin == "mixed").into();
        datasources.insert(
            name.to_owned(),
            json!({ "id": id, "uid": uid, "name": name, "type": "datasource", "meta": meta,
                    "jsonData": {}, "access": "proxy", "readOnly": true }),
        );
    }
    let configured = std::env::var("ZENITH_BASE_PATH").unwrap_or_default();
    let prefix = base_path(&configured);
    // On unless an admin turned it off, as `data::ruler::sources` reads it.
    let manage = crate::platform::stored(pool, "datasources.default_manage_alerts_ui_toggle").await;
    // `version` is the frontend's release, which its libraries read. `versionString` is what is shown.
    let mut result = json!({
        "appSubUrl":prefix, "defaultDatasourceManageAlertsUiToggle":manage.as_deref() != Some("false"), "appUrl":format!("{prefix}/"), "windowTitlePrefix":"Zenith - ",
        "buildInfo":{"version":"13.4.1","versionString":env!("CARGO_PKG_VERSION"),"commit":"","commitShort":"","buildstamp":0,"env":"production","edition":"Open Source","latestVersion":"","hasUpdate":false,"hideVersion":false},
        "datasources":datasources,"defaultDatasource":default,"panels":plugins.into_iter().filter(|p| p["type"] == "panel").filter_map(|p| Some((p["id"].as_str()?.to_owned(),p))).collect::<Map<String,Value>>(),"apps":apps,"auth":{"basicAuthStrongPasswordPolicy":false,"disableLogin":true,"disableSignoutMenu":true},"oauth":{},
        "featureToggles":feature_toggles(),"unifiedAlertingEnabled":true,"unifiedAlerting":{"minInterval":"10s"},"licenseInfo":{"edition":"Open Source","enabledFeatures":{},"expiry":0,"licenseUrl":"","stateInfo":""},"exploreEnabled":true,"queryHistoryEnabled":true,
        "profileEnabled":true,"newsFeedEnabled":false,"helpEnabled":false,"pluginAdminEnabled":false,
        "pluginCatalogURL":"","pluginsCDNBaseURL":"","feedbackLinksEnabled":false,"liveEnabled":false,
        "disableLoginForm":true,"disableUserSignUp":true,"allowOrgCreate":false,
        "grafanaJavascriptAgent":{"enabled":false,"apiKey":"","customEndpoint":""}
    });
    let defaults = json!({
        "GoogleAnalytics4SendManualPageViews":false,"analytics":{"enabled":false},"analyticsConsoleReporting":false,
        "annotationAppPlatformEnabled":false,"anonymousDeviceLimit":0,"anonymousEnabled":false,
        "applicationInsightsAutoRouteTracking":false,"applicationInsightsConnectionString":"","applicationInsightsEndpointUrl":"",
        "authProxyEnabled":false,"autoAssignOrg":true,"awsAllowedAuthProviders":["keys"],"awsAssumeRoleEnabled":true,
        "awsPerDatasourceHTTPProxyEnabled":false,"azure":{"cloud":"AzureCloud"},"azureAuthEnabled":false,
        "caching":{"enabled":false,"cleanCacheEnabled":false,"defaultTTLMs":300000},
        "cloudMigrationEnabled":false,"cloudMigrationIsTarget":false,"cloudMigrationPollIntervalMs":2000
    });
    result
        .as_object_mut()
        .unwrap()
        .extend(defaults.as_object().unwrap().clone());
    let defaults = json!({
        "cspReportOnlyEnabled":false,"dashboardDefaultPreload":false,"dashboardPerformanceMetrics":[],
        "dateFormats":{"defaultTimezone":"browser","defaultWeekStart":"browser","fullDate":"YYYY-MM-DD HH:mm:ss","useBrowserLocale":false,
            "interval":{"day":"MM/DD","hour":"MM/DD HH:mm","millisecond":"HH:mm:ss.SSS","minute":"HH:mm","month":"YYYY-MM","second":"HH:mm:ss","year":"YYYY"}},
        "defaultAllowRecordingRulesTargetAlertsUiToggle":true,
        "disableSanitizeHtml":false,"enableFrontendSandboxForPlugins":null,"exploreDefaultTimeOffset":"1h",
        "exploreHideLogsDownload":false,"expressionsEnabled":true,"externalUserMngAnalytics":false,
        "externalUserMngAnalyticsParams":"","externalUserMngInfo":"","externalUserMngLinkName":"",
        "externalUserMngLinkUrl":"","externalUserUpgradeLinkUrl":"","geomapDisableCustomBaseLayer":false,
        "googleAnalytics4Id":"","googleAnalyticsId":"","http2Enabled":false,"jwtHeaderName":"","jwtUrlLogin":false,
        "ldapEnabled":false,"listDashboardScopesEndpoint":"","listScopesEndpoint":"","liveMessageSizeLimit":8388608
    });
    result
        .as_object_mut()
        .unwrap()
        .extend(defaults.as_object().unwrap().clone());
    let defaults = json!({
        "liveNamespaced":false,"localFileSystemAvailable":false,"loginHint":"","minRefreshInterval":"5s","namespace":"default",
        "navigation":{},"openFeatureContext":{"grafana_version":"13.4.1","namespace":"default"},"panelSeriesLimit":0,
        "passwordHint":"","pluginAdminExternalManageEnabled":false,"pluginCatalogHiddenPlugins":[]
    });
    result
        .as_object_mut()
        .unwrap()
        .extend(defaults.as_object().unwrap().clone());
    let defaults = json!({
        "pluginCatalogPreinstalledAutoUpdate":false,"pluginCatalogPreinstalledPlugins":[],"pluginImportTelemetryPackages":[],
        "pluginRestrictedAPIsAllowList":{},"pluginRestrictedAPIsBlockList":{},"postHogHost":"","postHogToken":"",
        "provisioningEnabled":true,"publicDashboardAccessToken":"","publicDashboardsEnabled":true,"rbacEnabled":true,
        "recordedQueries":{"enabled":false},"rendererAvailable":false,"rendererDefaultImageHeight":500,
        "rendererDefaultImageScale":1,"rendererDefaultImageWidth":1000,"rendererVersion":"","reporting":{"enabled":true}
    });
    result
        .as_object_mut()
        .unwrap()
        .extend(defaults.as_object().unwrap().clone());
    let defaults = json!({
        "reportingStaticContext":{},"rootFolderUID":"general","rudderstackBatchInterval":0,"rudderstackConfigUrl":"",
        "rudderstackDataPlaneUrl":"","rudderstackIntegrationsUrl":"","rudderstackSdkUrl":"","rudderstackV3SdkUrl":"",
        "rudderstackWriteKey":"","samlEnabled":false,"samlName":"","secureSocksDSProxyEnabled":false,
        "sharedWithMeFolderUID":"sharedwithme","sigV4AuthEnabled":false,"snapshotEnabled":true,
        "sqlConnectionLimits":{"connMaxLifetime":14400,"maxIdleConns":100,"maxOpenConns":100},
        "supportBundlesEnabled":false,"tokenExpirationDayLimit":"","trustedTypesDefaultPolicyEnabled":false,
        "unifiedAlerting":{"alertStateHistoryBackend":"annotations","minInterval":"10s","notificationHistoryEnabled":true,
            "recordingRulesEnabled":true,"stateHistory":{"backend":"annotations","prometheusMetricName":"GRAFANA_ALERTS"}},
        "unifiedAlertingEnabled":true,"verifyEmailEnabled":false,"viewersCanEdit":false
    });
    result
        .as_object_mut()
        .unwrap()
        .extend(defaults.as_object().unwrap().clone());
    for (key, pointer) in [
        ("dashboards.min_refresh_interval", "/minRefreshInterval"),
        ("unified_alerting.min_interval", "/unifiedAlerting/minInterval"),
        (
            "unified_alerting.state_history.backend",
            "/unifiedAlerting/stateHistory/backend",
        ),
        (
            "unified_alerting.state_history.prometheus_metric_name",
            "/unifiedAlerting/stateHistory/prometheusMetricName",
        ),
        ("date_formats.full_date", "/dateFormats/fullDate"),
        ("date_formats.default_week_start", "/dateFormats/defaultWeekStart"),
        ("date_formats.interval_millisecond", "/dateFormats/interval/millisecond"),
        ("date_formats.default_timezone", "/dateFormats/defaultTimezone"),
        ("date_formats.interval_day", "/dateFormats/interval/day"),
        ("date_formats.interval_hour", "/dateFormats/interval/hour"),
        ("date_formats.interval_minute", "/dateFormats/interval/minute"),
        ("date_formats.interval_second", "/dateFormats/interval/second"),
        ("date_formats.interval_month", "/dateFormats/interval/month"),
        ("date_formats.interval_year", "/dateFormats/interval/year"),
        ("explore.defaultTimeOffset", "/exploreDefaultTimeOffset"),
        ("azure.cloud", "/azure/cloud"),
    ] {
        if let Some(value) = crate::platform::stored(pool, key).await {
            *result.pointer_mut(pointer).unwrap() = value.into();
        }
    }
    if let Some(target) = crate::platform::stored(pool, "recording_rules.default_datasource_uid").await {
        result["unifiedAlerting"]["defaultRecordingRulesTargetDatasourceUID"] = target.into();
    }
    if let Some(backend) = crate::platform::stored(pool, "unified_alerting.state_history.backend").await {
        result["unifiedAlerting"]["alertStateHistoryBackend"] = backend.into();
    }
    if let Some(primary) = crate::platform::stored(pool, "unified_alerting.state_history.primary").await {
        result["unifiedAlerting"]["alertStateHistoryPrimary"] = primary.clone().into();
        result["unifiedAlerting"]["stateHistory"]["primary"] = primary.into();
    }
    if crate::platform::stored(pool, "unified_alerting.state_history.enabled")
        .await
        .as_deref()
        == Some("false")
    {
        result["unifiedAlerting"]["alertStateHistoryBackend"] = "noop".into();
        result["unifiedAlerting"]["stateHistory"]["backend"] = "noop".into();
    }
    result["secureSocksDSProxyEnabled"] = (crate::platform::stored(pool, "secure_socks_datasource_proxy.enabled")
        .await
        .as_deref()
        == Some("true")
        && crate::platform::stored(pool, "secure_socks_datasource_proxy.show_ui")
            .await
            .as_deref()
            != Some("false"))
    .into();
    if let Some(providers) = crate::platform::stored(pool, "aws.allowed_auth_providers").await {
        result["awsAllowedAuthProviders"] = providers.split(',').map(str::trim).collect::<Vec<_>>().into();
    }
    for (key, pointer) in [
        ("auth.azure_auth_enabled", "/azureAuthEnabled"),
        (
            "datasources.default_allow_recording_rules_target_alerts_ui_toggle",
            "/defaultAllowRecordingRulesTargetAlertsUiToggle",
        ),
        ("auth.sigv4_auth_enabled", "/sigV4AuthEnabled"),
        ("aws.assume_role_enabled", "/awsAssumeRoleEnabled"),
        ("recording_rules.enabled", "/unifiedAlerting/recordingRulesEnabled"),
        ("date_formats.use_browser_locale", "/dateFormats/useBrowserLocale"),
        ("explore.enabled", "/exploreEnabled"),
        ("explore.hide_logs_download", "/exploreHideLogsDownload"),
        ("profile.enabled", "/profileEnabled"),
        ("query_history.enabled", "/queryHistoryEnabled"),
        ("public_dashboards.enabled", "/publicDashboardsEnabled"),
        ("snapshots.enabled", "/snapshotEnabled"),
        ("expressions.enabled", "/expressionsEnabled"),
        ("provisioning.enabled", "/provisioningEnabled"),
        ("unified_alerting.enabled", "/unifiedAlertingEnabled"),
    ] {
        if let Some(value) = crate::platform::stored(pool, key)
            .await
            .and_then(|v| v.parse::<bool>().ok())
        {
            *result.pointer_mut(pointer).unwrap() = value.into();
        }
    }
    // What the form of a new SQL source starts with. The source keeps its own values after that.
    for (key, field) in [
        ("sql_datasources.max_open_conns_default", "maxOpenConns"),
        ("sql_datasources.max_idle_conns_default", "maxIdleConns"),
        ("sql_datasources.max_conn_lifetime_default", "connMaxLifetime"),
    ] {
        if let Some(value) = crate::platform::stored(pool, key)
            .await
            .and_then(|v| v.parse::<u32>().ok())
        {
            result["sqlConnectionLimits"][field] = value.into();
        }
    }
    if let Some(value) = crate::platform::stored(pool, "dashboards.panel_series_limit")
        .await
        .and_then(|v| v.parse::<u64>().ok())
    {
        result["panelSeriesLimit"] = value.into();
    }
    Ok(result)
}

pub(crate) fn feature_toggles() -> Value {
    let mut flags: Value =
        serde_json::from_str(include_str!("boot_features.json")).expect("valid bundled feature defaults");
    // Orbit owns identity. Notification history and alert triage lack
    // their frontend APIs. The ruler does not filter, so the frontend must filter its own list.
    // The upstream feedback form is not a Zenith support channel.
    for name in [
        "feedbackButton",
        "enableSCIM",
        "alertingNotificationHistory",
        "alertingTriage",
        "alertingUIUseBackendFilters",
        "alertingUIUseFullyCompatBackendFilters",
    ] {
        flags[name] = false.into();
    }
    flags
}

async fn frontend_settings(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
) -> Result<Json<Value>, Error> {
    Ok(Json(settings(&pool, &me, &key).await?))
}

fn navigation(prefix: &str, role: &str, superadmin: bool, name: &str, org: &str) -> Value {
    let editor = matches!(role, "Editor" | "Admin") || superadmin;
    let admin = role == "Admin" || superadmin;
    let node = |id: &str, text: &str, icon: &str, path: &str| {
        let mut item =
            json!({"id":id,"text":text,"url":if path == "#" { "#".to_owned() } else { format!("{prefix}{path}") }});
        if !icon.is_empty() {
            item["icon"] = icon.into();
        }
        item
    };
    let mut dashboard = vec![
        node("dashboards/playlists", "Playlists", "presentation-play", "/playlists"),
        node("dashboards/snapshots", "Snapshots", "camera", "/dashboard/snapshots"),
        node(
            "dashboards/library-panels",
            "Library panels",
            "library-panel",
            "/library-panels",
        ),
        node(
            "dashboards/variables",
            "Cross-dashboard variables",
            "gf-variable",
            "/dashboards/variables",
        ),
        node(
            "dashboards/public",
            "Public dashboards",
            "library-panel",
            "/dashboard/public",
        ),
        node(
            "dashboards/recently-deleted",
            "Recently deleted",
            "",
            "/dashboard/recently-deleted",
        ),
    ];
    if admin {
        dashboard.push(node("reports", "Reporting", "", "/reports"));
    }
    if editor {
        for (id, text, path) in [
            ("dashboards/new", "New dashboard", "/dashboard/new"),
            ("dashboards/import", "Import dashboard", "/dashboard/import"),
        ] {
            let mut item = node(id, text, "plus", path);
            item["hideFromTabs"] = true.into();
            item["isCreateAction"] = true.into();
            dashboard.push(item);
        }
    }
    let mut dashboards = node("dashboards/browse", "Dashboards", "apps", "/dashboards");
    dashboards["children"] = dashboard.into();
    let mut alert = node("alerting", "Alerting", "bell", "/alerting");
    let mut alerts = vec![
        node("alert-rules", "Alert rules", "list-ul", "/alerting/list"),
        node(
            "notification-config",
            "Notification configuration",
            "comment-alt-share",
            "/alerting/notifications",
        ),
        node("silences", "Silences", "bell-slash", "/alerting/silences"),
        node("groups", "Alert groups", "layer-group", "/alerting/groups"),
    ];
    if admin {
        alerts.push(node("alerting-admin", "Settings", "cog", "/alerting/admin"));
    }
    if editor {
        let mut create = node("alert", "Create alert rule", "plus", "/alerting/new");
        create["hideFromTabs"] = true.into();
        create["isCreateAction"] = true.into();
        alerts.push(create);
    }
    alert["children"] = alerts.into();
    let mut tree = vec![
        node("home", "Home", "home-alt", "/"),
        node("bookmarks", "Bookmarks", "bookmark", "/bookmarks"),
        node("starred", "Starred", "star", "/dashboards?starred"),
        dashboards,
    ];
    tree[1]["emptyMessageId"] = "bookmarks-empty".into();
    tree[2]["emptyMessageId"] = "starred-empty".into();
    if editor {
        tree.push(node("explore", "Explore", "compass", "/explore"));
    }
    tree.push(alert);
    tree.push(node("issues", "Issues", "bug", "/issues"));
    if admin {
        let mut connections = node("connections", "Connections", "adjust-circle", "/connections");
        connections["children"] = json!([
            node(
                "connections-add-new-connection",
                "Add new connection",
                "",
                "/connections/add-new-connection"
            ),
            node(
                "connections-datasources",
                "Data sources",
                "",
                "/connections/datasources"
            )
        ]);
        tree.push(connections);
        let mut general = node("cfg/general", "General", "shield", "/admin/general");
        let mut general_children = vec![node("org-settings", "Default preferences", "sliders-v-alt", "/org")];
        if superadmin {
            general_children.push(node("server-settings", "Settings", "sliders-v-alt", "/admin/settings"));
            general_children.push(node("global-orgs", "Organizations", "building", "/admin/orgs"));
        }
        general_children.push(node(
            "provisioning",
            "Provisioning",
            "code-branch",
            "/admin/provisioning",
        ));
        for (id, text, path) in [
            ("banner-settings", "Announcement banner", "/admin/banner"),
            ("secrets", "Secrets", "/admin/secrets"),
            ("custom-kinds", "Custom kinds", "/admin/custom"),
        ] {
            general_children.push(node(id, text, "", path));
        }
        general["children"] = general_children.into();
        let mut access = node("cfg/access", "Users and access", "shield", "/admin/access");
        access["children"] = json!([
            node("global-users", "Users", "user", "/admin/users"),
            node("roles", "Roles", "lock", "/admin/roles"),
            node("teams", "Teams", "users-alt", "/org/teams"),
            node(
                "serviceaccounts",
                "Service accounts",
                "gf-service-account",
                "/org/serviceaccounts"
            )
        ]);
        let mut administration = node("cfg", "Administration", "cog", "/admin");
        administration["subTitle"] = format!("Organization: {org}").into();
        let mut plugin_data = node("cfg/plugins", "Plugins and data", "shield", "/admin/plugins");
        plugin_data["children"] = json!([node(
            "correlations",
            "Correlations",
            "gf-glue",
            "/datasources/correlations"
        )]);
        if superadmin {
            let mut children = vec![node("plugins", "Plugins", "plug", "/plugins")];
            children.extend(plugin_data["children"].as_array().cloned().unwrap_or_default());
            plugin_data["children"] = children.into();
        }
        let mut sections = vec![general, plugin_data, access];
        if superadmin {
            sections.push(node(
                "authentication",
                "Authentication",
                "key-skeleton-alt",
                "/admin/authentication",
            ));
        }
        administration["children"] = sections.into();
        tree.push(administration);
    } else if editor {
        let mut plugin_data = node("cfg/plugins", "Plugins and data", "shield", "/admin/plugins");
        plugin_data["children"] = json!([node(
            "correlations",
            "Correlations",
            "gf-glue",
            "/datasources/correlations"
        )]);
        let mut administration = node("cfg", "Administration", "cog", "/admin");
        administration["subTitle"] = format!("Organization: {org}").into();
        administration["children"] = json!([plugin_data]);
        tree.push(administration);
    }
    let mut profile = node("profile", name, "", "/profile");
    profile["roundIcon"] = true.into();
    profile["children"] = json!([
        node("profile/settings", "Profile", "sliders-v-alt", "/profile"),
        node(
            "profile/notifications",
            "Notification history",
            "bell",
            "/profile/notifications"
        ),
    ]);
    tree.push(profile);
    tree.push(node("help", "Help", "question-circle", "#"));
    tree.into()
}

/// What the frontend may offer this person: the actions of their role, and those of their custom
/// roles. It only decides what is shown, the server checks every request on its own.
pub(crate) async fn actions(pool: &PgPool, me: &Session) -> Result<Map<String, Value>, Error> {
    let roles: &[&str] = match me.org_role.as_str() {
        _ if me.is_admin => &["Viewer", "Editor", "Admin", "Server"],
        "Admin" => &["Viewer", "Editor", "Admin"],
        "Editor" => &["Viewer", "Editor"],
        "Viewer" => &["Viewer"],
        _ => &[],
    };
    let gone = match me.is_admin {
        true => Default::default(),
        false => crate::access::basic::removed(pool, me.org_id, &me.org_role).await?,
    };
    let of_role = include_str!("boot_permissions.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(role, _)| roles.contains(role))
        .map(|(_, action)| action.to_owned())
        .filter(|action| !gone.contains(action));
    let custom: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT action FROM role_permission WHERE role_id IN (
             SELECT role_id FROM account_role WHERE org_id = $1 AND account_id = $2
             UNION SELECT role_id FROM global_role_binding WHERE account_id = $2
             UNION SELECT r.role_id FROM team_role r JOIN team_member t USING (org_id, team_id)
                 WHERE r.org_id = $1 AND t.account_id = $2)",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .fetch_all(pool)
    .await?;
    Ok(of_role
        .chain(custom)
        .map(|action| (action, Value::Bool(true)))
        .collect())
}

async fn my_actions(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    Ok(Json(actions(&pool, &me).await?.into()))
}

/// The languages the dashboard frontend ships translations for, upstream's own list.
const LANGUAGES: [&str; 19] = [
    "cs-CZ", "de-DE", "en-US", "es-ES", "fr-FR", "hu-HU", "id-ID", "it-IT", "ja-JP", "ko-KR", "nl-NL", "pl-PL",
    "pt-BR", "pt-PT", "ru-RU", "sv-SE", "tr-TR", "zh-Hans", "zh-Hant",
];

/// The tag dates and numbers are written in: the chosen language when it is one of ours, else what
/// the browser asks for first. The frontend translates `detect` and unknown codes by itself.
fn locale<'a>(language: &'a str, headers: &'a HeaderMap) -> &'a str {
    if LANGUAGES.contains(&language) {
        return language;
    }
    let asked = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok());
    let first = asked.and_then(|asked| asked.split([',', ';']).next()).map(str::trim);
    // Only a tag the browser's date formatting can take.
    first
        .filter(|tag| {
            let mut parts = tag.split('-');
            parts
                .next()
                .is_some_and(|p| (2..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphabetic()))
                && parts.all(|p| (2..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
        })
        .unwrap_or("en-US")
}

pub(crate) async fn bootdata(
    me: Session,
    State(pool): State<PgPool>,
    headers: HeaderMap,
) -> Result<Json<Value>, Error> {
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
    let permissions = actions(&pool, &me).await?;
    let language = crate::platform::stored(&pool, "users.default_language").await;
    let language = setting("language", language.as_deref().unwrap_or("en-US"));
    let theme = setting("theme", "dark");
    let locale = locale(&language, &headers);
    let configured = std::env::var("ZENITH_BASE_PATH").unwrap_or_default();
    let avatar = format!("{}/static/user-avatar.svg", base_path(&configured));
    let user = json!({"isSignedIn":true,"id":me.account_id,"uid":me.account_id.to_string(),"externalUserId":"",
        "login":me.email,"email":me.email,"name":me.name,"orgId":me.org_id,"orgName":org_name,"orgCount":orgs.len(),
        "orgRole":me.org_role,"isGrafanaAdmin":me.is_admin,"theme":theme,"lightTheme":theme == "light",
        "timezone":setting("timezone","browser"),"weekStart":setting("weekStart","monday"),
        "language":language,"locale":locale,"gravatarUrl":avatar,"permissions":permissions,"analytics":{},"authenticatedBy":"Orbit"});
    let settings = settings(&pool, &me, &key).await?;
    let installed = crate::plugins::catalog::installed(&pool, &crate::plugins::policy(), me.org_id).await?;
    let prefix = settings["appSubUrl"].as_str().unwrap_or_default();
    let mut nav = navigation(prefix, &me.org_role, me.is_admin, &me.name, org_name);
    // An app an org turned on gets its entry, which also gives its pages their route.
    let apps = settings["apps"].as_object().into_iter().flatten();
    for (id, _) in apps {
        let name = installed
            .iter()
            .find(|plugin| plugin["id"] == id.as_str())
            .and_then(|plugin| plugin["name"].as_str())
            .unwrap_or(id);
        let entry = json!({ "id": format!("plugin-page-{id}"), "text": name, "icon": "apps",
            "url": format!("{prefix}/a/{id}"), "pluginId": id });
        if let Some(nav) = nav.as_array_mut() {
            nav.push(entry);
        }
    }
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

    // These are product decisions, not an escape hatch for unimplemented upstream entries.
    const NAV_DIFFERENCES: &[(&str, &str)] = &[
        ("support-bundles", "unsupported support bundles"),
        ("drilldown", "drilldown plugins are not installed"),
        ("plugin-page-grafana-assistant-app", "assistant plugin is not installed"),
        ("profile/password", "Orbit owns authentication"),
        ("profile/sessions", "Orbit owns sessions"),
        ("ldap", "Orbit owns authentication"),
        ("saml", "Orbit owns authentication"),
        ("plugins", "plugin catalogue is disabled"),
        ("migrate-to-cloud", "cloud migration is unsupported"),
        ("upgrading", "licensing is unsupported"),
        ("reports", "Zenith reporting page"),
        ("banner-settings", "Zenith banner page"),
        ("secrets", "Zenith secrets page"),
        ("custom-kinds", "Zenith custom kinds page"),
        ("roles", "Zenith custom roles page"),
        ("issues", "Zenith issues page"),
    ];

    fn comparable_navigation(nodes: &Value) -> Value {
        Value::Array(
            nodes
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|node| {
                    let id = node["id"].as_str().unwrap_or_default();
                    if NAV_DIFFERENCES.iter().any(|(excluded, _)| *excluded == id) {
                        return None;
                    }
                    let mut item = Map::new();
                    for key in ["id", "text", "url", "icon"] {
                        item.insert(key.to_owned(), node.get(key).cloned().unwrap_or(Value::Null));
                    }
                    if let Some(children) = node.get("children").filter(|v| v.is_array()) {
                        item.insert("children".to_owned(), comparable_navigation(children));
                    } else {
                        item.insert("children".to_owned(), json!([]));
                    }
                    Some(Value::Object(item))
                })
                .collect(),
        )
    }

    #[test]
    fn a_short_link_is_followed_by_the_server() {
        assert!(super::answered_here("/goto/abc"));
        assert!(!super::answered_here("/d/abc"));
        assert!(!super::answered_here("/explore"));
    }

    #[test]
    fn navigation_matches_recorded_grafana_for_each_role() {
        for (fixture, role, admin, name) in [
            (
                include_str!("../tests/grafana-fixtures/recorded/viewer.json"),
                "Viewer",
                false,
                "fixture-viewer",
            ),
            (
                include_str!("../tests/grafana-fixtures/recorded/editor.json"),
                "Editor",
                false,
                "fixture-editor",
            ),
            (
                include_str!("../tests/grafana-fixtures/recorded/org-admin.json"),
                "Admin",
                false,
                "fixture-admin",
            ),
            (
                include_str!("../tests/grafana-fixtures/recorded/server-admin.json"),
                "Admin",
                true,
                "admin",
            ),
        ] {
            let reference: Value = serde_json::from_str(fixture).unwrap();
            let actual = navigation("", role, admin, name, "Main Org.");
            assert_eq!(
                comparable_navigation(&actual),
                comparable_navigation(&reference["navTree"]),
                "role {role}, server admin {admin}"
            );
        }
    }

    #[test]
    fn the_command_line_lists_a_plugin_to_a_line() {
        let list = plugin_list();
        assert!(
            list.lines().any(|line| line.starts_with("timeseries\tpanel\t")),
            "{list}"
        );
        assert!(list.lines().all(|line| line.split('\t').count() == 3), "{list}");
    }

    #[test]
    fn plugin_catalog_preserves_upstream_metadata_and_resolves_modules() {
        let input = json!([
            {"id":"timeseries","name":"Time series","type":"panel","info":{"description":"upstream"}},
            {"id":"prometheus","name":"Prometheus","type":"datasource","metrics":true}
        ]);
        let plugins = plugin_catalog(&input);
        assert_eq!(plugins[0]["module"], "core:plugin/timeseries");
        assert_eq!(plugins[0]["info"]["description"], "upstream");
        assert_eq!(
            plugins[1]["module"],
            "public/app/plugins/datasource/prometheus/dist/module.js"
        );
        assert_eq!(plugins[1]["metrics"], true);
    }

    #[test]
    fn navigation_limits_creation_and_administration_to_authorized_roles() {
        let viewer = navigation("/tools/zenith", "Viewer", false, "Viewer", "Org");
        let editor = navigation("/tools/zenith", "Editor", false, "Editor", "Org");
        let admin = navigation("/tools/zenith", "Admin", false, "Admin", "Org");
        let root = navigation("/tools/zenith", "Admin", true, "Root", "Org");
        assert!(!viewer.to_string().contains("dashboards/new"));
        assert!(editor.to_string().contains("dashboards/new"));
        assert!(!viewer.to_string().contains("cfg/access"));
        assert!(!viewer.to_string().contains("correlations"));
        assert!(editor.to_string().contains("correlations"));
        assert!(!viewer.to_string().contains("\"id\":\"reports\""));
        assert!(!editor.to_string().contains("\"id\":\"reports\""));
        assert!(admin.to_string().contains("\"id\":\"reports\""));
        assert!(root.to_string().contains("\"id\":\"reports\""));
        for id in ["banner-settings", "secrets", "custom-kinds"] {
            assert!(!viewer.to_string().contains(id));
            assert!(!editor.to_string().contains(id));
            assert!(admin.to_string().contains(id), "missing {id}");
            assert!(root.to_string().contains(id), "missing {id}");
        }
        assert!(admin.to_string().contains("cfg/access"));
        assert!(!admin.to_string().contains("global-orgs"));
        assert!(root.to_string().contains("global-orgs"));
        assert!(viewer.to_string().contains("/tools/zenith/dashboards"));
        for tree in [&viewer, &editor, &admin, &root] {
            let text = tree.to_string();
            assert!(!text.contains("grafana-exploretraces-app"));
            assert!(!text.contains("grafana-pyroscope-app"));
            assert!(!text.contains("grafana-assistant-app"));
            assert!(!text.contains("profile/password"));
            assert!(text.contains("dashboards/variables"));
        }
    }

    #[test]
    fn start_page_escapes_user_data_and_sets_prefixed_base() {
        let boot = json!({"user":{"name":"</script><script>alert(1)</script>","theme":"dark","language":"en-US"},
            "settings":{"appSubUrl":"/tools/zenith"},"assets":{"dark":"/tools/zenith/public/build/dark.css", "jsFiles":[{"filePath":"/tools/zenith/public/build/app.js"}]}});
        let html = start_html(&boot, false);
        let bar = "<script defer src=\"/api/v1/orbit/session-bar.js\"></script>";
        assert!(html.contains(bar) && !start_html(&boot, true).contains(bar));
        assert!(html.contains("<base href=\"/tools/zenith/\">"));
        assert!(html.contains("\\u003c/script\\u003e"));
        assert!(!html.contains("</script><script>alert"));
        assert!(html.contains("/tools/zenith/static/grafana-boot.js"));
        assert!(html.contains("<body class=\"theme-dark\"><div class=\"preloader orbit-loader\""));
        assert!(html.contains("@keyframes orbitSpin"));
        assert!(html.contains(".theme-dark .orbit-loader { --orbit-loader-bg: #111217;"));
        assert!(html.contains("<script type=\"module\" src=\"/tools/zenith/public/build/app.js\"></script>"));
        let mut alone = boot;
        alone["settings"]["appSubUrl"] = "".into();
        assert!(
            !start_html(&alone, false).contains(bar),
            "outside Orbit there is no such script"
        );
    }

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
        assert!(
            boot["user"]["gravatarUrl"]
                .as_str()
                .unwrap()
                .ends_with("/static/user-avatar.svg")
        );
        assert_eq!(boot["user"]["orgRole"], "Viewer");
        let may = &boot["user"]["permissions"];
        assert_eq!(may["dashboards:read"], true);
        assert!(
            may["datasources:explore"].is_null() && may["users:read"].is_null(),
            "{may}"
        );
        assert!(boot["navTree"].is_array());
        assert_eq!(boot["settings"]["datasources"]["-- Grafana --"]["uid"], "grafana");
        assert_eq!(boot["settings"]["newsFeedEnabled"], false);
        assert_eq!(boot["settings"]["pluginAdminEnabled"], false);
        assert_eq!(boot["settings"]["defaultDatasourceManageAlertsUiToggle"], true);
        let (status, settings) = call(&pool, "GET", "/api/frontend/settings", Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(settings["buildInfo"], boot["settings"]["buildInfo"]);
        // The frontend gates behaviour on its own release. Below 10.4.8 the scenes library hands the
        // whole scene to every query result, and the panel editor deep copies it.
        let version = settings["buildInfo"]["version"].as_str().unwrap();
        assert!(include_str!("../web/upstream.env").contains(&format!("TAG=v{version}\n")));
        assert_eq!(settings["unifiedAlertingEnabled"], true);
        assert_eq!(settings["unifiedAlerting"]["notificationHistoryEnabled"], true);
        assert_eq!(settings["grafanaJavascriptAgent"]["enabled"], json!(false));
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/grafana-fixtures/recorded/viewer.json")).unwrap();
        for (key, expected) in fixture["user"].as_object().unwrap() {
            let actual = boot["user"]
                .get(key)
                .unwrap_or_else(|| panic!("missing boot user field {key}"));
            assert_eq!(
                std::mem::discriminant(actual),
                std::mem::discriminant(expected),
                "boot user {key}"
            );
        }
        let mut expected_permissions = fixture["user"]["permissions"].clone();
        expected_permissions["dashboards:read"] = true.into();
        assert_eq!(boot["user"]["permissions"], expected_permissions);
        let mut expected_flags = fixture["settings"]["featureToggles"].clone();
        for name in [
            "feedbackButton",
            "enableSCIM",
            "alertingNotificationHistory",
            "alertingTriage",
            "alertingUIUseBackendFilters",
            "alertingUIUseFullyCompatBackendFilters",
        ] {
            expected_flags[name] = false.into();
        }
        assert_eq!(settings["featureToggles"], expected_flags);
        for (key, expected) in fixture["settings"].as_object().unwrap() {
            let actual = settings
                .get(key)
                .unwrap_or_else(|| panic!("missing frontend setting {key}"));
            assert_eq!(
                std::mem::discriminant(actual),
                std::mem::discriminant(expected),
                "frontend setting {key}"
            );
        }
    }

    #[test]
    fn a_listed_source_carries_the_logo_of_its_type() {
        let logo = "public/app/plugins/datasource/loki/img/loki.svg";
        let plugins = plugin_catalog(&json!([{"id":"loki","type":"datasource","info":{"logos":{"small":logo}}}]));
        let mut sources = vec![
            json!({"type":"loki","typeLogoUrl":""}),
            json!({"type":"other","typeLogoUrl":""}),
        ];
        logos_from(&plugins, &mut sources);
        assert_eq!(sources[0]["typeLogoUrl"], logo);
        assert_eq!(sources[1]["typeLogoUrl"], "");
    }

    #[sqlx::test]
    async fn the_frontend_is_told_the_actions_of_the_role_and_of_custom_roles(pool: PgPool) {
        let actions = async |who: &str| {
            call(&pool, "GET", "/api/access-control/user/actions", Some(who), None)
                .await
                .1
        };
        let viewer = actions("user").await;
        assert_eq!(viewer["folders:read"], true);
        assert_eq!(viewer["alert.rules:read"], true);
        assert!(viewer["datasources:explore"].is_null());
        assert!(viewer["teams:read"].is_null());
        let root = actions("superadmin").await;
        assert_eq!(root["datasources:explore"], true);
        assert_eq!(root["users:read"], true);
        assert!(root["ldap.status:read"].is_null());
        for (role, more, less) in [
            ("Editor", "datasources:explore", "datasources:write"),
            ("Admin", "datasources:write", "users:read"),
        ] {
            sqlx::query(
                "UPDATE org_member SET role = $1 WHERE account_id = (SELECT id FROM account WHERE NOT is_admin)",
            )
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
            let found = actions("user").await;
            assert_eq!(found[more], true, "{role}");
            assert!(found[less].is_null(), "{role}");
        }
        sqlx::query("INSERT INTO server_setting (key, value) VALUES ('users.default_language', 'id-ID')")
            .execute(&pool)
            .await
            .unwrap();
        let boot = call(&pool, "GET", "/bootdata", Some("user"), None).await.1;
        assert_eq!(boot["user"]["language"], "id-ID");
        assert_eq!(boot["user"]["permissions"]["datasources:write"], true);
    }

    #[sqlx::test]
    async fn every_shipped_language_reaches_the_frontend(pool: PgPool) {
        let me = Session {
            account_id: 0,
            email: "ana@example.com".into(),
            name: "Ana".into(),
            is_admin: true,
            org_id: 1,
            org_role: "Admin".into(),
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_LANGUAGE, "de-AT,de;q=0.9".parse().unwrap());
        let shown = async || {
            let boot = bootdata(me.clone(), State(pool.clone()), headers.clone()).await;
            let user = boot.unwrap().0["user"].clone();
            (user["language"].clone(), user["locale"].clone())
        };
        // English stays the default, whatever the browser asks for.
        assert_eq!(shown().await, (json!("en-US"), json!("en-US")));
        // `detect` and a code nobody ships go to the frontend as they are, which detects and
        // falls back to English as upstream does.
        let others = [("detect", "de-AT"), ("xx-YY", "de-AT")];
        for (chosen, locale) in LANGUAGES.map(|code| (code, code)).into_iter().chain(others) {
            sqlx::query(
                "INSERT INTO server_setting (key, value) VALUES ('users.default_language', $1)
                 ON CONFLICT (key) DO UPDATE SET value = $1",
            )
            .bind(chosen)
            .execute(&pool)
            .await
            .unwrap();
            assert_eq!(shown().await, (json!(chosen), json!(locale)), "{chosen}");
        }
    }

    #[sqlx::test]
    async fn frontend_settings_follow_stored_server_settings(pool: PgPool) {
        for (key, value) in [
            ("auth.azure_auth_enabled", "true"),
            ("auth.sigv4_auth_enabled", "true"),
            ("secure_socks_datasource_proxy.enabled", "true"),
            ("secure_socks_datasource_proxy.show_ui", "false"),
            ("aws.allowed_auth_providers", "default, keys"),
            ("aws.assume_role_enabled", "false"),
            ("dashboards.panel_series_limit", "42"),
            ("dashboards.min_refresh_interval", "1m"),
            ("unified_alerting.min_interval", "2m"),
            ("unified_alerting.state_history.backend", "loki"),
            ("unified_alerting.state_history.primary", "annotations"),
            ("unified_alerting.state_history.prometheus_metric_name", "CUSTOM_ALERTS"),
            ("recording_rules.enabled", "false"),
            ("recording_rules.default_datasource_uid", "metrics-target"),
            ("date_formats.full_date", "DD/MM/YYYY"),
            ("date_formats.default_week_start", "monday"),
            ("date_formats.interval_millisecond", "ss.SSS"),
            ("date_formats.interval_day", "DD/MM"),
            ("date_formats.default_timezone", "UTC"),
            ("date_formats.use_browser_locale", "true"),
            ("explore.enabled", "false"),
            ("explore.hide_logs_download", "true"),
            ("unified_alerting.enabled", "false"),
        ] {
            sqlx::query(
                "INSERT INTO server_setting (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2",
            )
            .bind(key)
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
        }
        for who in ["user", "superadmin"] {
            let settings = call(&pool, "GET", "/bootdata", Some(who), None).await.1["settings"].clone();
            assert_eq!(settings["azureAuthEnabled"], true);
            assert_eq!(settings["exploreHideLogsDownload"], true);
            assert_eq!(settings["sigV4AuthEnabled"], true);
            assert_eq!(settings["secureSocksDSProxyEnabled"], false);
            assert_eq!(settings["awsAllowedAuthProviders"], json!(["default", "keys"]));
            assert_eq!(settings["awsAssumeRoleEnabled"], false);
            assert_eq!(settings["panelSeriesLimit"], 42);
            assert_eq!(settings["minRefreshInterval"], "1m");
            assert_eq!(settings["unifiedAlerting"]["minInterval"], "2m");
            assert_eq!(settings["unifiedAlerting"]["alertStateHistoryBackend"], "loki");
            assert_eq!(settings["unifiedAlerting"]["stateHistory"]["backend"], "loki");
            assert_eq!(settings["unifiedAlerting"]["stateHistory"]["primary"], "annotations");
            assert_eq!(
                settings["unifiedAlerting"]["stateHistory"]["prometheusMetricName"],
                "CUSTOM_ALERTS"
            );
            assert_eq!(settings["unifiedAlerting"]["recordingRulesEnabled"], false);
            assert_eq!(
                settings["unifiedAlerting"]["defaultRecordingRulesTargetDatasourceUID"],
                "metrics-target"
            );
            assert_eq!(settings["dateFormats"]["fullDate"], "DD/MM/YYYY");
            assert_eq!(settings["dateFormats"]["defaultWeekStart"], "monday");
            assert_eq!(settings["dateFormats"]["interval"]["millisecond"], "ss.SSS");
            assert_eq!(settings["dateFormats"]["interval"]["day"], "DD/MM");
            assert_eq!(settings["dateFormats"]["defaultTimezone"], "UTC");
            assert_eq!(settings["dateFormats"]["useBrowserLocale"], true);
            assert_eq!(settings["exploreEnabled"], false);
            assert_eq!(settings["unifiedAlertingEnabled"], false);
        }
        sqlx::query(
            "INSERT INTO server_setting (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2",
        )
        .bind("unified_alerting.state_history.enabled")
        .bind("false")
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE server_setting SET value = $1 WHERE key = $2")
            .bind("true")
            .bind("secure_socks_datasource_proxy.show_ui")
            .execute(&pool)
            .await
            .unwrap();
        let boot = call(&pool, "GET", "/bootdata", Some("user"), None).await.1;
        assert_eq!(boot["settings"]["secureSocksDSProxyEnabled"], true);
        assert_eq!(boot["settings"]["unifiedAlerting"]["stateHistory"]["backend"], "noop");
    }

    #[sqlx::test]
    async fn the_form_of_a_new_source_starts_from_the_stored_defaults(pool: PgPool) {
        let read = async || call(&pool, "GET", "/bootdata", Some("user"), None).await.1["settings"].clone();
        let settings = read().await;
        assert_eq!(settings["defaultAllowRecordingRulesTargetAlertsUiToggle"], true);
        assert_eq!(
            settings["sqlConnectionLimits"],
            json!({"connMaxLifetime":14400,"maxIdleConns":100,"maxOpenConns":100})
        );
        for (key, value) in [
            (
                "datasources.default_allow_recording_rules_target_alerts_ui_toggle",
                "false",
            ),
            ("sql_datasources.max_open_conns_default", "7"),
            ("sql_datasources.max_idle_conns_default", "3"),
            ("sql_datasources.max_conn_lifetime_default", "60"),
        ] {
            sqlx::query("INSERT INTO server_setting (key, value) VALUES ($1, $2)")
                .bind(key)
                .bind(value)
                .execute(&pool)
                .await
                .unwrap();
        }
        let settings = read().await;
        assert_eq!(settings["defaultAllowRecordingRulesTargetAlertsUiToggle"], false);
        assert_eq!(
            settings["sqlConnectionLimits"],
            json!({"connMaxLifetime":60,"maxIdleConns":3,"maxOpenConns":7})
        );
    }

    #[sqlx::test]
    async fn boot_user_matches_recorded_types_and_role_permissions(pool: PgPool) {
        // Custom roles are there without a license, so an Admin may hand them out.
        let roles = [
            "roles:read",
            "teams.roles:add",
            "teams.roles:read",
            "teams.roles:remove",
            "users.roles:add",
            "users.roles:read",
            "users.roles:remove",
        ];
        for (who, role, fixture, extras, omitted) in [
            (
                "user",
                "Viewer",
                include_str!("../tests/grafana-fixtures/recorded/viewer.json"),
                &["dashboards:read"][..],
                &[][..],
            ),
            (
                "user",
                "Editor",
                include_str!("../tests/grafana-fixtures/recorded/editor.json"),
                &[
                    "dashboards:delete",
                    "dashboards:read",
                    "dashboards:write",
                    "folders:delete",
                    "folders:write",
                ][..],
                &[][..],
            ),
            (
                "user",
                "Admin",
                include_str!("../tests/grafana-fixtures/recorded/org-admin.json"),
                &[][..],
                &[][..],
            ),
            (
                "superadmin",
                "Admin",
                include_str!("../tests/grafana-fixtures/recorded/server-admin.json"),
                &[][..],
                &[
                    "ldap.config:reload",
                    "ldap.status:read",
                    "ldap.user:read",
                    "ldap.user:sync",
                    "migrationassistant:migrate",
                    "plugins:install",
                    "support.bundles:create",
                    "support.bundles:delete",
                    "support.bundles:read",
                ][..],
            ),
        ] {
            sqlx::query(
                "UPDATE org_member SET role = $1 WHERE account_id = (SELECT id FROM account WHERE NOT is_admin)",
            )
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
            let actual = call(&pool, "GET", "/bootdata", Some(who), None).await.1;
            let reference: Value = serde_json::from_str(fixture).unwrap();
            for (key, expected) in reference["user"].as_object().unwrap() {
                let value = actual["user"]
                    .get(key)
                    .unwrap_or_else(|| panic!("missing {role} user field {key}"));
                assert_eq!(
                    std::mem::discriminant(value),
                    std::mem::discriminant(expected),
                    "{role} user {key}"
                );
            }
            let mut permissions = reference["user"]["permissions"].clone();
            // Fixture sanitization redacts permission values whose names contain "secret".
            for value in permissions.as_object_mut().unwrap().values_mut() {
                if value == "[redacted]" {
                    *value = true.into();
                }
            }
            for action in extras.iter().chain(roles.iter().filter(|_| role == "Admin")) {
                permissions[*action] = true.into();
            }
            for action in omitted {
                permissions.as_object_mut().unwrap().remove(*action);
            }
            assert_eq!(actual["user"]["permissions"], permissions, "{who} {role}");
            assert_eq!(actual["user"]["orgRole"], role);
            assert_eq!(actual["user"]["isGrafanaAdmin"], who == "superadmin");
            assert!(actual["user"]["orgCount"].as_u64().unwrap() > 0);
            assert!(!actual["user"]["theme"].as_str().unwrap().is_empty());
            for path in [
                "/auth/disableLogin",
                "/auth/disableSignoutMenu",
                "/licenseInfo/edition",
                "/licenseInfo/enabledFeatures",
                "/licenseInfo/expiry",
                "/licenseInfo/licenseUrl",
                "/licenseInfo/stateInfo",
                "/dateFormats/interval/day",
                "/dateFormats/interval/hour",
                "/dateFormats/interval/minute",
                "/dateFormats/interval/second",
                "/dateFormats/interval/millisecond",
                "/dateFormats/interval/month",
                "/dateFormats/interval/year",
                "/unifiedAlerting/minInterval",
                "/unifiedAlerting/recordingRulesEnabled",
                "/unifiedAlerting/notificationHistoryEnabled",
                "/unifiedAlerting/stateHistory/backend",
                "/unifiedAlerting/stateHistory/prometheusMetricName",
                "/caching/enabled",
                "/caching/cleanCacheEnabled",
                "/caching/defaultTTLMs",
                "/recordedQueries/enabled",
                "/reporting/enabled",
                "/azure/cloud",
                "/sqlConnectionLimits/connMaxLifetime",
                "/sqlConnectionLimits/maxIdleConns",
                "/sqlConnectionLimits/maxOpenConns",
                "/openFeatureContext/namespace",
                "/openFeatureContext/grafana_version",
                "/analytics/enabled",
            ] {
                let expected = reference["settings"]
                    .pointer(path)
                    .unwrap_or_else(|| panic!("fixture missing {path}"));
                let value = actual["settings"]
                    .pointer(path)
                    .unwrap_or_else(|| panic!("{role} missing {path}"));
                assert_eq!(
                    std::mem::discriminant(value),
                    std::mem::discriminant(expected),
                    "{role} {path}"
                );
            }
            assert_eq!(actual["settings"]["auth"]["disableSignoutMenu"], true);
            assert_eq!(actual["settings"]["licenseInfo"]["enabledFeatures"], json!({}));
        }
    }

    #[test]
    fn the_sources_inside_the_frontend_have_no_file_of_their_own() {
        assert_eq!(source_meta("mixed", "Mixed")["module"], "core:plugin/mixed");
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
