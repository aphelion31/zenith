//! The menu of an account: which entries it shows, and the pages linked under it. Chosen on /bookmarks.
//! Dependencies: dashboards::preferences. Main: router, menu, pins. Side effects: Writes the account's preferences.

use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{AppState, dashboards::preferences, error::Error, session::Session};

const MOST: usize = 20;
/// The header as (address, name, section). Only an org Admin gets the last one.
const MENU: [(&str, &str, &str); 6] = [
    ("/", "Now", "now"),
    ("/dashboards", "Dashboards", "dashboards"),
    ("/alerting", "Alerts", "alerts"),
    ("/explore", "Explore", "explore"),
    ("/sources", "Sources", "sources"),
    ("/admin", "Admin", "admin"),
];
pub(super) const PAGES: [(&str, &str); 23] = [
    ("/dashboards", "Dashboards"),
    ("/dashboards/shared", "Shared dashboards"),
    ("/dashboards/variables", "Shared variables"),
    ("/dashboard/snapshots", "Snapshots"),
    ("/dashboard/recently-deleted", "Deleted dashboards"),
    ("/dashboards/check", "Check a dashboard"),
    ("/scopes", "Scopes"),
    ("/library-panels", "Library panels"),
    ("/playlists", "Playlists"),
    ("/reports", "Reports"),
    ("/notebooks", "Notebooks"),
    ("/explore", "Explore"),
    ("/explore/metrics", "Metrics"),
    ("/explore/logs", "Logs"),
    ("/explore/saved", "Saved queries"),
    ("/alerting", "Alert rules"),
    ("/alerting/firing", "Firing alerts"),
    ("/alerting/silences", "Silences"),
    ("/alerting/contacts", "Contact points"),
    ("/alerting/policies", "Notification policies"),
    ("/alerting/history", "Alert history"),
    ("/sources", "Sources"),
    ("/sources/correlations", "Correlations"),
];

pub(super) fn router() -> Router<AppState> {
    Router::new().route("/bookmarks", get(show).post(save))
}

/// One entry of the header.
pub(super) struct Entry {
    pub url: &'static str,
    pub name: &'static str,
    pub section: &'static str,
    pub hidden: bool,
}

impl Entry {
    /// The keys that open it from anywhere.
    pub fn keys(&self) -> Option<&'static str> {
        Some(match self.section {
            "now" => "g h",
            "dashboards" => "g d",
            "alerts" => "g a",
            "explore" => "g e",
            _ => return None,
        })
    }
}

pub(super) fn menu(preferences: &Value, is_admin: bool) -> Vec<Entry> {
    let hidden = preferences["navbar"]["hiddenUrls"].as_array();
    let entries = MENU.into_iter().filter(|entry| is_admin || entry.0 != "/admin");
    let entry = |(url, name, section)| Entry {
        url,
        name,
        section,
        hidden: hidden.is_some_and(|hidden| hidden.iter().any(|h| h == url)),
    };
    entries.map(entry).collect()
}

/// The pinned pages as (address, name). The API stores any text, so only addresses inside Zenith count.
pub(super) fn pins(preferences: &Value) -> Vec<(String, String)> {
    let urls = preferences["navbar"]["bookmarkUrls"].as_array().into_iter().flatten();
    urls.filter_map(Value::as_str)
        .filter(|url| url.starts_with('/') && !url.starts_with("//") && !url.contains('\\'))
        .take(MOST)
        .map(|url| {
            let known = PAGES.iter().find(|page| page.0 == url);
            (url.to_owned(), known.map_or(url, |page| page.1).to_owned())
        })
        .collect()
}

#[derive(Template)]
#[template(path = "bookmarks.html")]
struct Bookmarks {
    shell: Shell,
    /// (address, name, is pinned)
    choices: Vec<(String, String, bool)>,
    error: String,
}

fn shown(shell: Shell, refused: Option<&Error>) -> Response {
    let pinned = shell.user.as_ref().map(|user| user.pins.clone()).unwrap_or_default();
    let others = PAGES
        .iter()
        .filter(|page| pinned.iter().all(|pin| pin.0 != page.0))
        .map(|page| (page.0.to_owned(), page.1.to_owned(), false));
    let choices = pinned.iter().map(|pin| (pin.0.clone(), pin.1.clone(), true));
    let view = Bookmarks {
        choices: choices.chain(others).collect(),
        shell,
        error: refused.map(ToString::to_string).unwrap_or_default(),
    };
    page(refused.map_or(StatusCode::OK, Error::status), &view)
}

async fn show(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    match open(&base, &pool, me, "bookmarks").await {
        Ok((shell, _)) => shown(shell, None),
        Err(status) => problem(base, status),
    }
}

async fn save(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "bookmarks").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let chosen = |name: &str| -> Vec<&str> { form.iter().filter(|f| f.0 == name).map(|f| f.1.as_str()).collect() };
    let navbar = json!({ "bookmarkUrls": chosen("page"), "hiddenUrls": chosen("hide") });
    let saved = async {
        let new = serde_json::from_value(json!({ "navbar": navbar }))
            .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The form is not complete"))?;
        preferences::patch_mine(me, State(pool), axum::Json(new)).await
    };
    match saved.await {
        Ok(_) => Redirect::to(&base.url("/bookmarks")).into_response(),
        Err(error) => shown(shell, Some(&error)),
    }
}
