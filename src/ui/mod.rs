//! The Zenith interface: page shell, home, chart samples, error pages, embedded assets and the
//! security headers of everything a browser renders.
//! Dependencies: axum, askama, session, orgs, ui::chart, ui::sources.
//! Main functions: router. Side effects: Reads ZENITH_BASE_PATH.

mod admin;
mod alerting;
mod announcements;
mod bookmarks;
mod browse;
pub mod chart;
mod compat;
mod conditions;
mod custom;
pub(crate) use conditions::panel_range;
mod dashboards;
mod diagnostics;
mod events;
mod explore;
mod files;
mod finder;
mod folders;
mod follow;
mod git_sync;
pub(crate) mod i18n;
mod image;
mod image_page;
mod layout;
mod library;
pub(crate) mod links;
mod logs;
mod markdown;
mod notebooks;
mod options;
#[cfg(test)]
mod pages_tests;
mod panels;
pub(crate) use panels::tiles::baselayer;
mod public;
mod query_fields;
mod query_history;
mod reports;
mod saved_queries;
mod saved_views;
mod scopes;
mod secrets;
mod settings;
mod shared;
mod shared_variables;
mod source_pages;
mod sources;
mod starters;
mod table;
mod units;
mod variables;

pub use dashboards::{default_source, panels as board_panels, queries as panel_queries};
pub(crate) use image::parse as parse_svg;
pub use image::{Wanted, render as render_image, render_board};
pub(crate) use variables::{adhoc as matcher, resolve as resolve_variables};

use std::{
    hash::{DefaultHasher, Hash as _, Hasher as _},
    sync::{Arc, LazyLock},
};

use askama::Template;
use axum::{
    Extension, Json, Router,
    extract::{Path, Request, State},
    http::{HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use crate::{
    AppState,
    dashboards::preferences,
    error::Error,
    orgs::{self, Membership},
    session::Session,
};
use chart::{Chart, Kind, Series};

const ASSETS: &[(&str, &str, &str)] = &[
    (
        "grafana-boot.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/grafana-boot.js"),
    ),
    (
        "app.css",
        "text/css; charset=utf-8",
        include_str!("../../static/app.css"),
    ),
    (
        "app.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/app.js"),
    ),
    (
        "board.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/board.js"),
    ),
    (
        "theme.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/theme.js"),
    ),
    (
        "basecoat.min.css",
        "text/css; charset=utf-8",
        include_str!("../../static/vendor/basecoat.min.css"),
    ),
    (
        "htmx.min.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/vendor/htmx.min.js"),
    ),
    (
        "zenith-mark.svg",
        "image/svg+xml",
        include_str!("../../static/zenith-mark.svg"),
    ),
    (
        "user-avatar.svg",
        "image/svg+xml",
        include_str!("../../static/user-avatar.svg"),
    ),
];

/// Changes with any asset, so browsers may cache them for good.
static VERSION: LazyLock<String> = LazyLock::new(|| {
    let mut hasher = DefaultHasher::new();
    ASSETS.hash(&mut hasher);
    format!("{:x}", hasher.finish())
});

/// The path prefix Zenith is reached under, without a trailing slash. Empty when served at the root.
#[derive(Clone)]
struct Base(Arc<str>, Arc<Web>);

/// Where the assets come from and what pages may post to, from the settings.
#[derive(Default)]
struct Web {
    /// `server.cdn_url`, empty when the assets come from Zenith itself.
    cdn: String,
    /// `security.asset_sri_checks_enabled`.
    sri: bool,
    /// `security.form_action_additional_hosts`.
    forms: String,
    /// Where browsers send their errors, empty when they are not collected.
    log: String,
    /// Which errors besides uncaught ones: `console`, `csp`.
    log_kinds: String,
    /// `log.frontend.api_key`, the key browsers show a `custom_endpoint`. Not a secret of this server.
    log_key: String,
}

impl Web {
    fn read(settings: &crate::platform::Settings) -> Self {
        let get = |key: &str| crate::platform::value(settings, key).unwrap_or_default();
        Self {
            cdn: get("server.cdn_url").trim_end_matches('/').to_owned(),
            sri: get("security.asset_sri_checks_enabled") == "true",
            forms: get("security.form_action_additional_hosts").to_owned(),
            log: match (get("log.frontend.enabled"), get("log.frontend.custom_endpoint")) {
                ("true", "") => "/api/frontend-log".to_owned(),
                ("true", own) => own.to_owned(),
                _ => String::new(),
            },
            log_kinds: ["console", "csp", "performance", "tracing"]
                .into_iter()
                .filter(|kind| get(&format!("log.frontend.instrumentations_{kind}_enabled")) != "false")
                .chain(match get("log.frontend.track_resources") {
                    "true" => Some("all-resources"),
                    "false" => Some("no-resources"),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" "),
            log_key: match get("log.frontend.custom_endpoint") {
                "" => "",
                _ => get("log.frontend.api_key"),
            }
            .to_owned(),
        }
    }
}

impl Base {
    fn new(value: &str) -> Self {
        let value = value.trim().trim_end_matches('/');
        let plain = value.chars().all(|c| c.is_ascii_alphanumeric() || "/-_".contains(c));
        let valid = plain && (value.is_empty() || (value.starts_with('/') && !value.starts_with("//")));
        if !valid {
            tracing::warn!("ZENITH_BASE_PATH is not a plain path, ignoring it");
        }
        Self(if valid { value.into() } else { "".into() }, Arc::default())
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.0)
    }

    fn asset(&self, name: &str) -> String {
        let from = if self.1.cdn.is_empty() { &*self.0 } else { &self.1.cdn };
        format!("{from}/static/{name}?v={}", *VERSION)
    }

    /// The address browsers send errors to, when they should.
    fn log(&self) -> Option<String> {
        match self.1.log.as_str() {
            "" => None,
            path if path.starts_with('/') => Some(self.url(path)),
            other => Some(other.to_owned()),
        }
    }

    fn log_kinds(&self) -> &str {
        &self.1.log_kinds
    }

    fn log_key(&self) -> &str {
        &self.1.log_key
    }

    /// What the browser checks an asset against, when it should.
    fn integrity(&self, name: &str) -> Option<String> {
        let (_, _, body) = ASSETS.iter().find(|asset| asset.0 == name && self.1.sri)?;
        Some(format!("sha256-{}", STANDARD.encode(Sha256::digest(body.as_bytes()))))
    }

    /// Orbit serves its tools under this prefix and provides its own session bar there.
    fn in_orbit(&self) -> bool {
        self.0.starts_with("/tools/")
    }
}

pub fn router() -> Router<AppState> {
    let mut base = Base::new(&std::env::var("ZENITH_BASE_PATH").unwrap_or_default());
    // A wrong value has already stopped the server.
    let settings = crate::platform::read(|name| std::env::var(name).ok()).unwrap_or_default();
    base.1 = Arc::new(Web::read(&settings));
    routes(base).merge(image::router())
}

fn routes(base: Base) -> Router<AppState> {
    Router::new()
        .route("/", get(home))
        .route("/bootdata", get(crate::boot::bootdata))
        .route("/charts", get(charts))
        .route("/static/{name}", get(asset))
        .route("/dates.js", get(dates))
        .merge(dashboards::router())
        .merge(panels::actions::router())
        .merge(panels::tiles::router())
        .merge(settings::router())
        .merge(alerting::router())
        .merge(announcements::router())
        .merge(sources::router())
        .merge(admin::router())
        .merge(custom::router())
        .merge(library::router())
        .merge(public::router())
        .merge(source_pages::router())
        .merge(notebooks::router())
        .merge(saved_views::router())
        .merge(diagnostics::router())
        .merge(query_history::router())
        .merge(saved_queries::router())
        .merge(scopes::router())
        .merge(compat::router())
        .merge(logs::router())
        .merge(finder::router())
        .merge(explore::router())
        .merge(files::router())
        .merge(git_sync::router())
        .merge(secrets::router())
        .merge(folders::router())
        .merge(reports::router())
        .merge(shared_variables::router())
        .merge(bookmarks::router())
        .merge(browse::router())
        .fallback(not_found)
        .layer(middleware::from_fn(i18n::translate))
        .layer(middleware::from_fn_with_state(base.clone(), security))
        .layer(Extension(base))
}

/// What the layout around every page needs.
struct Shell {
    base: Base,
    section: &'static str,
    user: Option<User>,
    /// What `users.default_theme` says, for a browser that has not chosen.
    theme: Option<String>,
    /// The time range and variables of the page, which going to another dashboard keeps.
    carry: Vec<(String, String)>,
    /// Only the page itself, without the menu around it.
    kiosk: bool,
}

impl Shell {
    /// Takes the time range and variables out of the parameters of a page.
    fn keep(&mut self, pairs: &[(String, String)]) {
        let kept = |key: &str| key == "from" || key == "to" || key.starts_with("var-");
        self.carry = pairs.iter().filter(|(key, _)| kept(key)).cloned().collect();
    }

    /// What was kept as part of an address, after `before`, or nothing.
    fn carried(&self, before: &str) -> String {
        if self.carry.is_empty() {
            return String::new();
        }
        let pairs: Vec<String> = self
            .carry
            .iter()
            .map(|(key, value)| format!("{}={}", dashboards::encode(key), dashboards::encode(value)))
            .collect();
        format!("{before}{}", pairs.join("&"))
    }
}

struct User {
    email: String,
    org_id: i64,
    org_name: String,
    menu: Vec<bookmarks::Entry>,
    orgs: Vec<Membership>,
    /// Pinned pages as (address, name).
    pins: Vec<(String, String)>,
    banner: Option<announcements::Banner>,
}

#[derive(Template)]
#[template(path = "home.html")]
struct Home {
    shell: Shell,
    /// False while no rule runs, because then an empty list says nothing.
    watched: bool,
    /// The firing alerts as a piece of a page.
    alerts: String,
}

#[derive(Template)]
#[template(path = "charts.html")]
struct Charts {
    shell: Shell,
    charts: Vec<String>,
}

#[derive(Template)]
#[template(path = "error.html")]
struct Problem {
    shell: Shell,
    title: &'static str,
    detail: &'static str,
}

fn page(status: StatusCode, template: &impl Template) -> Response {
    match template.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(error) => failed(error),
    }
}

fn failed(error: askama::Error) -> Response {
    tracing::error!(%error, "template error");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

fn problem(base: Base, status: StatusCode) -> Response {
    let (title, detail) = match status {
        StatusCode::UNAUTHORIZED => (
            "Sign in through Orbit",
            "Zenith opens from Orbit. Sign in there, then open Zenith again.",
        ),
        StatusCode::FORBIDDEN => (
            "No access to this org",
            "Your role in it does not allow this, or you are not a member. Ask an admin of the org.",
        ),
        StatusCode::NOT_FOUND => ("Page not found", "Nothing lives at this address."),
        _ => (
            "Zenith could not load this page",
            "Its database did not answer. Reload in a moment, and check the server log if it keeps failing.",
        ),
    };
    let shell = Shell {
        base,
        section: "",
        user: None,
        theme: None,
        carry: Vec::new(),
        kiosk: false,
    };
    page(status, &Problem { shell, title, detail })
}

/// The shell of a signed-in page, or the error page that replaces it.
async fn open(
    base: &Base,
    pool: &PgPool,
    me: Result<Session, Error>,
    section: &'static str,
) -> Result<(Shell, Session), StatusCode> {
    let fail = |error: Error| error.into_response().status();
    let me = me.map_err(fail)?;
    let orgs = orgs::memberships(pool, me.account_id, me.is_admin)
        .await
        .map_err(fail)?;
    let org_name = orgs
        .iter()
        .find(|o| o.org_id == me.org_id)
        .map(|o| o.name.clone())
        .unwrap_or_default();
    let Json(chosen) = preferences::mine(me.clone(), State(pool.clone())).await.map_err(fail)?;
    let user = User {
        email: me.email.clone(),
        org_id: me.org_id,
        org_name,
        menu: bookmarks::menu(&chosen, me.org_role == "Admin"),
        orgs,
        pins: bookmarks::pins(&chosen),
        banner: announcements::banner(pool, &me)
            .await
            .map_err(|error| fail(error.into()))?,
    };
    let shell = Shell {
        base: base.clone(),
        section,
        user: Some(user),
        theme: crate::platform::stored(pool, "users.default_theme").await,
        carry: Vec::new(),
        kiosk: false,
    };
    Ok((shell, me))
}

async fn home(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    let (shell, me) = match open(&base, &pool, me, "now").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match start(&base, &pool, me, shell).await {
        Ok(response) => response,
        Err(error) => problem(base, error.status()),
    }
}

/// The dashboard chosen to start on, else `users.home_page`, else what fires now.
async fn start(base: &Base, pool: &PgPool, me: Session, shell: Shell) -> Result<Response, Error> {
    if let Some(url) = crate::dashboards::store::home_of(pool, &me).await? {
        return Ok(Redirect::to(&base.url(&url)).into_response());
    }
    if let Some(path) = crate::platform::stored(pool, "users.home_page").await {
        return Ok(Redirect::to(&base.url(&path)).into_response());
    }
    let watched = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM alert_rule WHERE org_id = $1 AND NOT is_paused)")
        .bind(me.org_id)
        .fetch_one(pool)
        .await?;
    let alerts = alerting::firing::now(&shell, me, pool.clone()).await?;
    let home = Home { shell, watched, alerts };
    Ok(page(StatusCode::OK, &home))
}

/// The `date_formats.*` patterns for static/app.js. Not cached, they change with the settings.
async fn dates(State(pool): State<PgPool>) -> Response {
    let found: Vec<(String, String)> =
        match sqlx::query_as("SELECT substr(key, 14), value FROM server_setting WHERE key LIKE 'date\\_formats.%'")
            .fetch_all(&pool)
            .await
        {
            Ok(found) => found,
            Err(error) => return Error::from(error).into_response(),
        };
    let formats: serde_json::Map<String, serde_json::Value> =
        found.into_iter().map(|(key, value)| (key, value.into())).collect();
    let script = format!("window.zenithDates = {};\n", serde_json::Value::Object(formats));
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        script,
    )
        .into_response()
}

/// A developer page to review the chart component. Not in the navigation, superadmin only.
async fn charts(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    let hidden = me.as_ref().is_ok_and(|me| !me.is_admin);
    let shell = match open(&base, &pool, me, "charts").await {
        Ok((shell, _)) => shell,
        Err(status) => return problem(base, status),
    };
    if hidden {
        return problem(base, StatusCode::NOT_FOUND);
    }
    match samples().iter().map(Chart::render).collect() {
        Ok(charts) => page(StatusCode::OK, &Charts { shell, charts }),
        Err(error) => failed(error),
    }
}

/// Made-up series that show each chart kind, including gaps.
fn samples() -> [Chart; 4] {
    // 2026-12-24 00:00:00 UTC.
    const START: i64 = 1_798_070_400;
    let series = |name: &str, values: &[f64]| Series {
        row_of: None,
        name: name.into(),
        // Zero stands for a missed reading in these samples.
        points: values
            .iter()
            .enumerate()
            .map(|(i, &v)| (START + 300 * i as i64, (v != 0.0).then_some(v)))
            .collect(),
    };
    let chart = |id: &str, title: &str, unit: &str, kind, series| Chart {
        id: id.into(),
        title: title.into(),
        unit: unit.into(),
        kind,
        series,
        options: Default::default(),
    };
    let api = [
        120.0, 132.0, 128.0, 190.0, 410.0, 388.0, 0.0, 0.0, 160.0, 141.0, 133.0, 127.0,
    ];
    let web = [80.0, 84.0, 79.0, 95.0, 140.0, 150.0, 120.0, 0.0, 92.0, 88.0, 86.0, 83.0];
    let errors = [2.0, 1.0, 3.0, 9.0, 24.0, 18.0, 0.0, 0.0, 6.0, 2.0, 1.0, 2.0];
    [
        chart(
            "latency",
            "Response time",
            "ms",
            Kind::Line,
            vec![series("api", &api), series("web", &web)],
        ),
        chart(
            "errors",
            "Failed requests",
            "requests",
            Kind::Bar,
            vec![series("api", &errors)],
        ),
        chart(
            "latest",
            "Latest response time",
            "ms",
            Kind::Stat,
            vec![series("api", &api), series("web", &web)],
        ),
        chart(
            "readings",
            "Readings",
            "ms",
            Kind::Table,
            vec![series("api", &api[..4]), series("web", &web[..4])],
        ),
    ]
}

async fn not_found(Extension(base): Extension<Base>, uri: Uri) -> Response {
    if uri.path().starts_with("/api/") || uri.path().starts_with("/apis/") {
        return Error::new(StatusCode::NOT_FOUND, "Not found").into_response();
    }
    problem(base, StatusCode::NOT_FOUND)
}

async fn asset(Path(name): Path<String>) -> Response {
    let Some((_, kind, body)) = ASSETS.iter().find(|a| a.0 == name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let cache = (header::CACHE_CONTROL, "public, max-age=31536000, immutable");
    ([(header::CONTENT_TYPE, *kind), cache], *body).into_response()
}

fn policy(base: &Base) -> String {
    let inline = if base.in_orbit() { " 'unsafe-inline'" } else { "" };
    let Web { cdn, forms, .. } = &*base.1;
    let cdn = if cdn.is_empty() {
        String::new()
    } else {
        format!(" {cdn}/")
    };
    let forms = if forms.is_empty() {
        String::new()
    } else {
        format!(" {forms}")
    };
    // Another server for browser errors has to be allowed by name.
    let connect = match base.1.log.starts_with("http") {
        true => format!(" connect-src 'self' {};", base.1.log),
        false => String::new(),
    };
    format!(
        "default-src 'self';{connect} img-src 'self' data:{cdn}; style-src 'self'{inline}{cdn}; script-src 'self'{cdn}; \
         object-src 'none'; frame-ancestors 'self'; base-uri 'none'; form-action 'self'{forms}"
    )
}

async fn security(State(base): State<Base>, request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    // 'unsafe-inline' is for styles only and only under Orbit: its session bar (/api/v1/orbit/session-bar.js)
    // styles itself inline. Zenith's own pages use no inline style, and script-src stays 'self' everywhere.
    let csp = policy(&base);
    let headers = response.headers_mut();
    if let Ok(csp) = HeaderValue::from_str(&csp) {
        // An uploaded file brings its own, which runs nothing.
        headers.entry(header::CONTENT_SECURITY_POLICY).or_insert(csp);
    }
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sso;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt as _;

    async fn send(
        pool: &PgPool,
        base: &str,
        method: &str,
        path: &str,
        role: Option<&str>,
    ) -> (u16, header::HeaderMap, String) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(role) = role {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let mut claims = sso::tests::claims(role, now + 60);
            claims["email"] = serde_json::json!(format!("{role}@example.com"));
            req = req.header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
        }
        let state = AppState {
            pool: pool.clone(),
            secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
        };
        let app = orgs::router().merge(routes(Base::new(base))).with_state(state);
        let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let (status, headers) = (res.status().as_u16(), res.headers().clone());
        let body = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    #[sqlx::test]
    async fn pages_link_everything_under_the_base_path(pool: PgPool) {
        for path in [
            "/",
            "/charts",
            "/dashboards",
            "/dashboard/new",
            "/alerting",
            "/alerting/new",
            "/alerting/firing",
            "/alerting/silences",
            "/alerting/contacts",
            "/alerting/templates",
            "/alerting/groups",
            "/alerting/history",
            "/alerting/export",
            "/alerting/policies",
            "/alerting/mute-timings",
        ] {
            let (status, _, html) = send(&pool, "/tools/zenith/", "GET", path, Some("superadmin")).await;
            assert_eq!(status, 200);
            for attribute in ["href=\"", "src=\"", "hx-post=\""] {
                for url in html.split(attribute).skip(1) {
                    let url = url.split('"').next().unwrap();
                    let ok = url.starts_with("/tools/zenith/") || url.starts_with('#');
                    assert!(ok || url == "/api/v1/orbit/session-bar.js", "{url} on {path}");
                }
            }
            assert!(html.contains("href=\"/tools/zenith/static/zenith-mark.svg?v="));
        }
        let (_, _, html) = send(&pool, "", "GET", "/", Some("user")).await;
        assert!(html.contains("href=\"/static/app.css?v=") && !html.contains("session-bar"));
    }

    #[sqlx::test]
    async fn home_says_nothing_is_watched_and_never_claims_health(pool: PgPool) {
        let (_, _, html) = send(&pool, "", "GET", "/", Some("user")).await;
        for part in [
            "Broken now",
            "Nothing in Main is being watched yet",
            "lang=\"en\"",
            "href=\"#content\"",
            "user@example.com",
        ] {
            assert!(html.contains(part), "missing {part}");
        }
    }

    #[sqlx::test]
    async fn the_switcher_lists_orgs_escaped_and_switches_through_the_api(pool: PgPool) {
        sqlx::query("INSERT INTO org (name) VALUES ('<b>Payments</b>')")
            .execute(&pool)
            .await
            .unwrap();
        let ops: i64 = sqlx::query_scalar("SELECT max(id) FROM org")
            .fetch_one(&pool)
            .await
            .unwrap();
        let (_, _, html) = send(&pool, "", "GET", "/", Some("superadmin")).await;
        assert!(html.contains(&format!("hx-post=\"/api/user/using/{ops}\"")));
        assert!(html.contains("Payments") && !html.contains("<b>Payments"));
        let (_, _, viewer) = send(&pool, "", "GET", "/", Some("user")).await;
        assert!(!viewer.contains("Payments"), "a non-member must not see the org");
    }

    #[sqlx::test]
    async fn errors_are_pages_for_people_and_json_for_the_api(pool: PgPool) {
        let (status, _, html) = send(&pool, "", "GET", "/", None).await;
        assert!(status == 401 && html.contains("Sign in through Orbit") && !html.contains("hx-post"));
        let (status, _, html) = send(&pool, "/tools/zenith", "GET", "/nowhere", None).await;
        assert!(status == 404 && html.contains("Page not found") && html.contains("href=\"/tools/zenith/\""));
        let (status, _, body) = send(&pool, "", "GET", "/api/nowhere", None).await;
        assert_eq!((status, body.as_str()), (404, r#"{"message":"Not found"}"#));
        send(&pool, "", "GET", "/", Some("user")).await;
        sqlx::query("DELETE FROM org_member").execute(&pool).await.unwrap();
        let (status, _, html) = send(&pool, "", "GET", "/", Some("user")).await;
        assert!(status == 403 && html.contains("No access to this org"));
    }

    #[sqlx::test]
    async fn every_page_has_a_strict_csp_and_no_inline_script_or_style(pool: PgPool) {
        for (path, role) in [("/", Some("user")), ("/charts", Some("superadmin")), ("/nowhere", None)] {
            let (_, headers, html) = send(&pool, "", "GET", path, role).await;
            let csp = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
            assert!(csp.contains("script-src 'self';") && !csp.contains("unsafe"), "{csp}");
            assert!(!html.contains("style=") && !html.contains("<style") && !html.contains(" onclick="));
            for tag in html.split("<script").skip(1) {
                assert!(
                    tag.split('>').next().unwrap().contains("src="),
                    "inline script on {path}"
                );
            }
        }
    }

    #[sqlx::test]
    async fn assets_are_public_typed_and_cached(pool: PgPool) {
        for (name, kind, _) in ASSETS {
            let (status, headers, body) = send(&pool, "", "GET", &format!("/static/{name}"), None).await;
            assert_eq!((status, headers[header::CONTENT_TYPE].to_str().unwrap()), (200, *kind));
            assert!(headers[header::CACHE_CONTROL].to_str().unwrap().contains("immutable") && !body.is_empty());
        }
        assert_eq!(send(&pool, "", "GET", "/static/nope.js", None).await.0, 404);
    }

    #[test]
    fn a_cdn_integrity_and_form_hosts_reach_pages_and_policy() {
        let mut base = Base::new("/z");
        assert_eq!(base.integrity("app.js"), None);
        assert!(base.asset("app.js").starts_with("/z/static/app.js?v="));
        assert!(policy(&base).ends_with("form-action 'self'"));
        let settings = vec![
            ("server.cdn_url", "https://cdn.test/a/".to_owned()),
            ("security.asset_sri_checks_enabled", "true".to_owned()),
            ("security.form_action_additional_hosts", "f.test".to_owned()),
        ];
        base.1 = Arc::new(Web::read(&settings));
        assert!(base.asset("app.js").starts_with("https://cdn.test/a/static/app.js?v="));
        assert!(base.integrity("app.js").unwrap().starts_with("sha256-"));
        let policy = policy(&base);
        assert!(policy.contains("script-src 'self' https://cdn.test/a/;"), "{policy}");
        assert!(policy.ends_with("form-action 'self' f.test"), "{policy}");
        assert_eq!(base.log(), None);
        let mut log = vec![("log.frontend.enabled", "true".to_owned())];
        base.1 = Arc::new(Web::read(&log));
        assert_eq!(base.log().as_deref(), Some("/z/api/frontend-log"));
        assert_eq!(base.log_kinds(), "console csp performance tracing");
        log.push(("log.frontend.custom_endpoint", "https://logs.test/in".to_owned()));
        log.push(("log.frontend.instrumentations_console_enabled", "false".to_owned()));
        base.1 = Arc::new(Web::read(&log));
        assert_eq!(
            (base.log().as_deref(), base.log_kinds()),
            (Some("https://logs.test/in"), "csp performance tracing")
        );
        assert!(super::policy(&base).contains("connect-src 'self' https://logs.test/in;"));
        assert_eq!(base.log_key(), "");
        log.push(("log.frontend.api_key", "k1".to_owned()));
        log.push(("log.frontend.track_resources", "false".to_owned()));
        base.1 = Arc::new(Web::read(&log));
        assert_eq!(
            (base.log_key(), base.log_kinds()),
            ("k1", "csp performance tracing no-resources")
        );
    }

    #[sqlx::test]
    async fn chart_samples_are_for_superadmins_and_not_in_the_navigation(pool: PgPool) {
        let (status, _, html) = send(&pool, "", "GET", "/charts", Some("user")).await;
        assert!(status == 404 && !html.contains("<figure"));
        let (status, _, html) = send(&pool, "", "GET", "/", Some("superadmin")).await;
        assert!(status == 200 && !html.contains("href=\"/charts\""));
    }

    #[sqlx::test]
    async fn only_styles_are_relaxed_under_orbit(pool: PgPool) {
        let (_, headers, _) = send(&pool, "/tools/zenith", "GET", "/", Some("user")).await;
        let csp = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(
            csp.contains("script-src 'self';") && csp.contains("style-src 'self' 'unsafe-inline';"),
            "{csp}"
        );
    }

    #[test]
    fn a_base_path_that_is_not_a_plain_path_is_ignored() {
        assert_eq!(&*Base::new("/tools/zenith/").0, "/tools/zenith");
        for bad in ["//evil.example", "https://evil.example", "tools", "/a\"><x"] {
            assert_eq!(&*Base::new(bad).0, "", "{bad}");
        }
    }
}
