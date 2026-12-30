//! The page of a public dashboard: read only, without a ticket, menu or links into Zenith.
//! Dependencies: dashboards::public and invites, the panel drawing of `dashboards`. Main: router.
//! Side effects: Runs the panels' queries, sends invite mail, sets the visitor's cookie.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    Base,
    chart::{Event, clock},
    dashboards::{AUTO, PanelView, draw_marked, encode, named, now_ms, placing, quick_ranges, when},
    layout, page, panels, problem, table,
};
use crate::{
    AppState,
    dashboards::{invites, public},
    data::query::Range,
    error::Error,
};

const COOKIE: &str = "zenith_link";
/// The longest range a visitor can have queried, as in the API.
const MAX_RANGE_MS: i64 = 31 * 86_400_000;
const MAX_PANELS: usize = 50;

pub(super) fn router() -> Router<AppState> {
    Router::new().route("/public-dashboards/{token}", get(show).post(ask))
}

/// One page for every state: a message, the address form or the dashboard.
#[derive(Template, Default)]
#[template(path = "public_dashboard.html")]
struct PublicPage {
    base: Option<Base>,
    title: String,
    message: &'static str,
    /// The form that asks for a link by mail.
    form: bool,
    /// (label, address, current)
    quick: Vec<(String, String, bool)>,
    poll: String,
    every: &'static str,
    updated: i64,
    updated_text: String,
    sheet: String,
    auto: bool,
    panels: Vec<PanelView>,
}

/// The notes of the shared dashboard, for a panel that lists them.
#[derive(Template)]
#[template(
    source = "<ul>{% for e in events %}<li><span translate=\"no\">{{ e.text }}</span> <span class=\"muted\" data-t=\"{{ e.from }}\" data-full></span></li>{% else %}<li>No notes in this time range.</li>{% endfor %}</ul>",
    ext = "html"
)]
struct Notes {
    events: Vec<Event>,
}

/// Neither kept by caches nor listed by search engines.
fn private(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
    response
}

fn note(base: Base, status: StatusCode, title: &str, message: &'static str, form: bool) -> Response {
    let note = PublicPage {
        base: Some(base),
        title: title.into(),
        message,
        form,
        ..PublicPage::default()
    };
    private(page(status, &note))
}

fn missing(base: Base) -> Response {
    let message = "This public link does not exist. It may have been removed.";
    note(base, StatusCode::NOT_FOUND, "Not found", message, false)
}

fn refused(base: Base, error: &Error) -> Response {
    match error.status() {
        StatusCode::NOT_FOUND => missing(base),
        status => private(problem(base, status)),
    }
}

/// The session key the visitor's browser holds for this link.
fn cookie(headers: &HeaderMap) -> String {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='))
        .unwrap_or_default()
        .to_owned()
}

/// Swaps the single use key of a mailed link for a cookie and leaves a clean address.
async fn enter(base: Base, pool: &PgPool, token: &str, key: &str) -> Response {
    let session = match invites::redeem(pool, token, key).await {
        Ok(session) => session,
        Err(error) if error.status() == StatusCode::NOT_FOUND => {
            return note(base, StatusCode::NOT_FOUND, "Ask for a new link", invites::SPENT, true);
        }
        Err(error) => return refused(base, &error),
    };
    let path = base.url(&format!("/public-dashboards/{}", encode(token)));
    let secure = crate::platform::stored(pool, "server.root_url")
        .await
        .is_some_and(|url| url.starts_with("https:"));
    let secure = if secure { "; Secure" } else { "" };
    let cookie = format!("{COOKIE}={session}; Path={path}; Max-Age=86400; HttpOnly; SameSite=Lax{secure}");
    private(([(header::SET_COOKIE, cookie)], Redirect::to(&path)).into_response())
}

async fn show(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    Path(token): Path<String>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = public::spare(&token) {
        return refused(base, &error);
    }
    if let Some(key) = asked.get("key") {
        return enter(base, &pool, &token, key).await;
    }
    let found = match public::shared(&pool, &token).await {
        Ok(Some(found)) => found,
        Ok(None) => return missing(base),
        Err(error) => return refused(base, &error),
    };
    if !found.enabled {
        let message = "Sharing of this dashboard is paused. Ask the person who sent you the link.";
        return note(base, StatusCode::FORBIDDEN, "Paused", message, false);
    }
    let visitor = invites::Visitor { key: cookie(&headers) };
    match invites::admit(&pool, &token, &visitor).await {
        Ok(()) => {}
        Err(error) if found.share == "email" && error.status() == StatusCode::FORBIDDEN => {
            let message = "This dashboard is shared by invitation. Enter your address to get a link by mail.";
            return note(base, StatusCode::OK, "Invitation needed", message, true);
        }
        Err(error) => return refused(base, &error),
    }
    super::browse::seen(&pool, &token, &visitor.key).await;
    match draw(base.clone(), &pool, &token, found, &asked).await {
        Ok(shown) => private(page(StatusCode::OK, &shown)),
        Err(error) => refused(base, &error),
    }
}

#[derive(serde::Deserialize)]
struct Ask {
    email: String,
}

async fn ask(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    Path(token): Path<String>,
    Form(asked): Form<Ask>,
) -> Response {
    match invites::request(pool, token, asked.email).await {
        Ok(()) => note(base, StatusCode::OK, "Check your mail", invites::ASKED, false),
        Err(error) => refused(base, &error),
    }
}

/// Takes out what leads elsewhere: data links and actions, in the options and in overrides.
fn unlink(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in ["links", "dataLinks", "actions"] {
                map.remove(key);
            }
            map.values_mut().for_each(unlink);
        }
        Value::Array(items) => {
            items.retain(|item| item["id"] != "links" && item["id"] != "actions");
            items.iter_mut().for_each(unlink);
        }
        _ => {}
    }
}

async fn draw(
    base: Base,
    pool: &PgPool,
    token: &str,
    found: public::Shared,
    asked: &HashMap<String, String>,
) -> Result<PublicPage, Error> {
    let board = &found.data;
    let now = now_ms();
    // A visitor chooses the range only if the link allows it, and nothing else.
    let mut chosen = asked.clone();
    chosen.retain(|key, _| found.time_selection && (key == "from" || key == "to"));
    let zone = board["timezone"].as_str().and_then(named);
    let mut when = when(&chosen, board, now, zone);
    let range = Range {
        from: when.range.from.max(when.range.to.saturating_sub(MAX_RANGE_MS)),
        to: when.range.to,
    };
    let events = match found.annotations {
        true => events(pool, &found, range).await?,
        false => Vec::new(),
    };
    let mut running = tokio::task::JoinSet::new();
    let nothing = table::Page::default();
    let nothing = std::sync::Arc::new(nothing);
    for (i, panel) in super::dashboards::panels(board)
        .into_iter()
        .take(MAX_PANELS)
        .enumerate()
    {
        let mut panel = panel.clone();
        unlink(&mut panel);
        let id = panel["id"].as_i64();
        let marks: Vec<Event> = events.iter().filter(|e| e.shows_on(id)).cloned().collect();
        let (pool, org_id, nothing) = (pool.clone(), found.org_id, nothing.clone());
        // These lists read other things of the org, which the link does not share. News only
        // reads the feed the panel names, and notes are the ones shared with the dashboard.
        let kind = panel["type"].as_str().unwrap_or_default();
        let listed = kind != "news" && panels::LISTS.contains(&kind);
        let notes = match (kind == "annolist", found.annotations) {
            (true, true) => Notes { events: marks.clone() }.render().ok(),
            _ => None,
        };
        if listed {
            panel["type"] = json!("text");
            panel["options"] = json!({ "content": "" });
        }
        running.spawn(crate::data::inherit(async move {
            // Anyone with the link gets what a Viewer may query.
            let account = (0, "Viewer".to_owned());
            let shown = (marks.as_slice(), nothing.as_ref());
            let mut view = draw_marked(pool, org_id, account, panel, range, format!("p{i}"), shown).await;
            // Errors and notes can name servers and quote queries.
            view.notes.clear();
            if !view.errors.is_empty() {
                view.errors = vec!["This panel could not be read.".into()];
            }
            match notes {
                Some(html) => view.html = html,
                None if listed => view.notes.push("This panel is not shown on public dashboards.".into()),
                None => {}
            }
            (i, view)
        }));
    }
    let mut drawn = running.join_all().await;
    drawn.sort_by_key(|(i, _)| *i);
    let panels: Vec<PanelView> = drawn.into_iter().map(|(_, view)| view).collect();
    let auto = layout::auto(board);
    let sheet = match &auto {
        Some(auto) => base.url(&format!("/grid.css?auto={}", auto.spec())),
        None => placing(&base, &panels),
    };
    let path = base.url(&format!("/public-dashboards/{}", encode(token)));
    let quick = match found.time_selection {
        true => quick_ranges(pool)
            .await
            .into_iter()
            .map(|(from, to, label)| {
                let current = when.from == from && when.to == to;
                let url = format!("{path}?from={}&to={}", encode(&from), encode(&to));
                (label, url, current)
            })
            .collect(),
        false => Vec::new(),
    };
    let fastest = crate::platform::stored(pool, "dashboards.min_refresh_interval").await;
    let fastest = fastest.and_then(|v| crate::alerting::duration(&v)).unwrap_or(5);
    if when.refresh == AUTO {
        when.refresh = "1m";
    }
    let often_enough = crate::alerting::duration(when.refresh).is_some_and(|s| s >= fastest);
    Ok(PublicPage {
        title: board["title"].as_str().unwrap_or_default().to_owned(),
        poll: format!("{path}?from={}&to={}", encode(&when.from), encode(&when.to)),
        every: if often_enough { when.refresh } else { "" },
        updated: now / 1000,
        updated_text: format!("{} UTC", clock(now / 1000, true)),
        auto: auto.is_some(),
        base: Some(base),
        sheet,
        quick,
        panels,
        ..PublicPage::default()
    })
}

/// The notes written on the dashboard that fall in the range.
async fn events(pool: &PgPool, found: &public::Shared, range: Range) -> Result<Vec<Event>, Error> {
    let rows: Vec<(i64, i64, String, i64)> = sqlx::query_as(
        "SELECT time, time_end, text, coalesce(panel_id, 0)::bigint FROM annotation
         WHERE org_id = $1 AND dashboard_id = $2 AND time_end >= $3 AND time <= $4 ORDER BY time, id LIMIT 1000",
    )
    .bind(found.org_id)
    .bind(found.dashboard_id)
    .bind(range.from)
    .bind(range.to)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(time, end, text, panel)| Event {
            from: time / 1000,
            to: (end > time).then_some(end / 1000),
            text,
            panel,
            level: "",
            filter: None,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{HeaderMap, Request, header},
    };
    use serde_json::{Value, json};
    use sqlx::PgPool;
    use tower::ServiceExt as _;

    use crate::{AppState, access::testing::root, sso};

    async fn visit(pool: &PgPool, path: &str, form: Option<&str>, cookie: &str) -> (u16, HeaderMap, String) {
        let state = AppState {
            pool: pool.clone(),
            secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
        };
        let mut req = Request::builder().uri(path).header(header::COOKIE, cookie);
        if form.is_some() {
            req = req
                .method("POST")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        let req = req.body(Body::from(form.unwrap_or_default().to_owned())).unwrap();
        let res = crate::app(state).oneshot(req).await.unwrap();
        let (status, headers) = (res.status().as_u16(), res.headers().clone());
        let body = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    async fn publish(pool: &PgPool, settings: Value) -> Value {
        let panel = json!({ "id": 1, "type": "timeseries", "title": "Requests",
            "gridPos": { "x": 0, "y": 0, "w": 12, "h": 8 },
            "datasource": { "uid": "hidden-source" },
            "targets": [{ "refId": "A", "expr": "hidden_query_text" }],
            "links": [{ "title": "Inside", "url": "/d/other" }] });
        let board = json!({ "dashboard": { "uid": "d1", "title": "Wall board", "panels": [panel] } });
        root(pool, "POST", "/api/dashboards/db", board).await;
        root(pool, "POST", "/api/dashboards/uid/d1/public-dashboards", settings).await
    }

    #[sqlx::test]
    async fn the_page_shows_a_shared_dashboard_and_nothing_about_its_sources(pool: PgPool) {
        let link = publish(&pool, json!({ "isEnabled": true })).await;
        let path = format!("/public-dashboards/{}", link["accessToken"].as_str().unwrap());
        let (status, headers, html) = visit(&pool, &path, None, "").await;
        assert_eq!(status, 200, "{html}");
        assert!(html.contains("Wall board") && html.contains("Requests"), "{html}");
        for secret in ["hidden-source", "hidden_query_text", "/d/", "<nav", "Time range"] {
            assert!(!html.contains(secret), "{secret} in {html}");
        }
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers["x-robots-tag"], "noindex, nofollow");

        let one = format!(
            "/api/dashboards/uid/d1/public-dashboards/{}",
            link["uid"].as_str().unwrap()
        );
        root(&pool, "PATCH", &one, json!({ "timeSelectionEnabled": true })).await;
        let (_, _, html) = visit(&pool, &path, None, "").await;
        assert!(html.contains("Time range"), "{html}");

        root(&pool, "PATCH", &one, json!({ "isEnabled": false })).await;
        let (status, _, html) = visit(&pool, &path, None, "").await;
        assert!(
            status == 403 && html.contains("paused") && !html.contains("Wall board"),
            "{status} {html}"
        );
        let (status, _, html) = visit(&pool, "/public-dashboards/nothing", None, "").await;
        assert!(status == 404 && html.contains("does not exist"), "{status} {html}");
    }

    #[sqlx::test]
    async fn an_invited_visitor_gets_in_through_the_mailed_link(pool: PgPool) {
        let settings = json!({ "isEnabled": true, "share": "email", "recipients": ["a@example.com"] });
        let link = publish(&pool, settings).await;
        let token = link["accessToken"].as_str().unwrap();
        let path = format!("/public-dashboards/{token}");
        let (status, _, html) = visit(&pool, &path, None, "").await;
        assert!(
            status == 200 && html.contains("name=\"email\"") && !html.contains("Wall board"),
            "{html}"
        );
        let first = visit(&pool, &path, Some("email=a%40example.com"), "").await;
        let second = visit(&pool, &path, Some("email=b%40example.com"), "").await;
        assert_eq!((first.0, &first.2), (second.0, &second.2));
        assert_eq!(first.0, 200);

        let key = crate::session::new_token().unwrap();
        sqlx::query(
            "INSERT INTO public_dashboard_key (hash, org_id, link_uid, email, session, expires_at)
             SELECT $1, org_id, link_uid, email, false, now() + interval '1 minute' FROM public_dashboard_email",
        )
        .bind(crate::session::token_hash(&key))
        .execute(&pool)
        .await
        .unwrap();
        let mailed = format!("{path}?key={key}");
        let (status, headers, _) = visit(&pool, &mailed, None, "").await;
        assert_eq!(status, 303);
        assert_eq!(headers[header::LOCATION], path.as_str());
        let cookie = headers[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.contains("HttpOnly") && cookie.contains(&path), "{cookie}");
        let cookie = cookie.split(';').next().unwrap();
        let (status, _, html) = visit(&pool, &path, None, cookie).await;
        assert!(status == 200 && html.contains("Wall board"), "{html}");
        let (status, _, html) = visit(&pool, &mailed, None, "").await;
        assert!(status == 404 && html.contains("was used"), "{status} {html}");
    }
}
