//! Dashboard pages through the full router, with the built-in test data source.

use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::HashMap;
use tower::ServiceExt as _;

use super::*;
use crate::access::testing::root;
use crate::frame::Field;
use crate::{sso, tests::call};

const ADMIN: Option<&str> = Some("superadmin");
const VIEWER: Option<&str> = Some("user");

/// GET, or POST of a form when `form` is given. Returns status, `location` and body.
pub(in crate::ui) async fn send(pool: &PgPool, role: &str, path: &str, form: Option<&str>) -> (u16, String, String) {
    let now = now_ms() as u64 / 1000;
    let mut claims = sso::tests::claims(role, now + 60);
    claims["email"] = json!(format!("{role}@example.com"));
    let mut req = Request::builder()
        .uri(path)
        .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
    if form.is_some() {
        req = req
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let req = req.body(Body::from(form.unwrap_or_default().to_owned())).unwrap();
    let res = crate::app(state).oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let location = res
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned());
    let body = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
    (
        status,
        location.unwrap_or_default(),
        String::from_utf8_lossy(&body).into_owned(),
    )
}

pub(super) async fn source(pool: &PgPool) {
    let body = json!({ "name": "Test data", "uid": "test", "type": "testdata", "isDefault": true });
    let (status, out) = call(pool, "POST", "/api/datasources", ADMIN, Some(body)).await;
    assert_eq!(status, 200, "{out}");
}

pub(crate) async fn save(pool: &PgPool, dashboard: Value) {
    let body = json!({ "dashboard": dashboard });
    let (status, out) = call(pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await;
    assert_eq!(status, 200, "{out}");
}

async fn stored(pool: &PgPool, uid: &str) -> Value {
    let path = format!("/api/dashboards/uid/{uid}");
    call(pool, "GET", &path, ADMIN, None).await.1["dashboard"].clone()
}

fn panel(id: u64, kind: &str, title: &str, numbers: &str) -> Value {
    json!({ "id": id, "type": kind, "title": title, "gridPos": { "x": 0, "y": id, "w": 12, "h": 8 },
            "targets": [{ "refId": "A", "scenarioId": "csv_metric_values", "stringInput": numbers }] })
}

#[sqlx::test]
async fn list_searches_tags_and_hides_editing_from_viewers(pool: PgPool) {
    let (_, _, html) = send(&pool, "user", "/dashboards", None).await;
    assert!(html.contains("No dashboards here yet") && !html.contains("/dashboard/new"));
    save(
        &pool,
        json!({ "uid": "web", "title": "Web <traffic>", "tags": ["edge"] }),
    )
    .await;
    save(&pool, json!({ "uid": "db", "title": "Database" })).await;

    let (status, _, html) = send(&pool, "superadmin", "/dashboards", None).await;
    assert_eq!(status, 200);
    assert!(html.contains("href=\"/d/db/database\"") && html.contains("Database"));
    assert!(!html.contains("<traffic>") && html.contains("href=\"/dashboard/new\""));
    assert!(html.contains("hx-post=\"/api/user/stars/dashboard/uid/web\""));

    let (_, _, html) = send(&pool, "user", "/dashboards?query=traf", None).await;
    assert!(html.contains("/d/web/") && !html.contains("/d/db/"));
    let (_, _, html) = send(&pool, "user", "/dashboards?tag=edge", None).await;
    assert!(html.contains("/d/web/") && !html.contains("/d/db/"));
    let (_, _, html) = send(&pool, "user", "/dashboards?query=nothing", None).await;
    assert!(html.contains("No dashboard matches"));
}

#[sqlx::test]
async fn the_list_finds_panel_titles_and_starts_with_what_was_opened_last(pool: PgPool) {
    let inside = json!([{ "id": 2, "type": "stat", "title": "Queue <depth>" }]);
    let panels = json!([
        { "id": 1, "type": "row", "title": "Mail", "collapsed": true, "panels": inside },
        { "id": 3, "type": "stat", "title": "Load" }
    ]);
    save(&pool, json!({ "uid": "b0", "title": "Board 0", "panels": panels })).await;
    let (_, _, html) = send(&pool, "user", "/dashboards?query=DEPTH", None).await;
    assert!(
        html.contains("/d/b0/") && html.contains("With the panel Queue &#60;depth&#62;"),
        "{html}"
    );
    // The search API keeps to the titles of dashboards unless asked.
    let api = async |more: &str| {
        call(&pool, "GET", &format!("/api/search?query=load{more}"), ADMIN, None)
            .await
            .1
    };
    assert_eq!(api("").await, json!([]));
    assert_eq!(api("&panels=true").await[0]["panels"], json!(["Load"]));

    for n in 1..6 {
        save(&pool, json!({ "uid": format!("b{n}"), "title": format!("Board {n}") })).await;
    }
    let (_, _, html) = send(&pool, "user", "/dashboards", None).await;
    assert!(!html.contains("Recently viewed"));
    for uid in ["b4", "b2"] {
        assert_eq!(send(&pool, "user", &format!("/d/{uid}"), None).await.0, 200);
    }
    let (_, _, html) = send(&pool, "user", "/dashboards", None).await;
    let recent = html.split("Recently viewed").nth(1).unwrap();
    let recent = recent.split("All dashboards").next().unwrap();
    assert!(recent.find("/d/b2/") < recent.find("/d/b4/"), "{recent}");
    assert!(recent.contains("/d/b4/") && !recent.contains("/d/b1/"), "{recent}");
    let (_, _, html) = send(&pool, "user", "/dashboards?query=board", None).await;
    assert!(!html.contains("Recently viewed"));
}

#[sqlx::test]
async fn a_folder_page_lists_only_its_dashboards_and_an_unknown_one_is_404(pool: PgPool) {
    let folder = json!({ "uid": "ops", "title": "Operations" });
    assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
    let body = json!({ "dashboard": { "uid": "in", "title": "Inside" }, "folderUid": "ops" });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );
    save(&pool, json!({ "uid": "out", "title": "Outside" })).await;
    let (_, _, html) = send(&pool, "user", "/dashboards/f/ops", None).await;
    assert!(html.contains("Operations") && html.contains("/d/in/") && !html.contains("/d/out/"));
    assert_eq!(send(&pool, "user", "/dashboards/f/none", None).await.0, 404);
}

#[sqlx::test]
async fn view_draws_every_panel_type_from_query_results(pool: PgPool) {
    source(&pool).await;
    save(
        &pool,
        json!({ "uid": "all", "title": "All kinds", "panels": [
            panel(1, "timeseries", "Over time", "10,null,30"),
            panel(2, "barchart", "Per step", "1,2,3"),
            panel(3, "stat", "Latest", "4,5,6789"),
            panel(4, "table", "Readings", "11,12"),
            { "id": 5, "type": "text", "title": "Notes", "gridPos": { "y": 5 }, "options": { "content": "<b>hi</b>" } },
            panel(6, "someplugin", "Map", "1"),
            { "id": 7, "type": "timeseries", "title": "Broken", "gridPos": { "y": 7 },
              "targets": [{ "refId": "A", "datasource": { "uid": "gone" } }] },
        ]}),
    )
    .await;

    let (status, _, html) = send(&pool, "user", "/d/all/all-kinds", None).await;
    assert_eq!(status, 200);
    for part in [
        "Over time, line chart",
        "1 gap without data",
        "Per step, bar chart",
        "6789",
        ">11</td>",
        "&lt;b&gt;hi",
        "Zenith cannot draw someplugin panels yet",
        "Data source not found",
        "panel w12 at0",
        "href=\"/grid.css?p=0.0.12.8-",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    assert!(!html.contains("<b>hi") && !html.contains("style="));
    let (status, _, css) = send(&pool, "user", "/grid.css?p=0.0.12.8-12.0.12.4", None).await;
    assert!(status == 200 && css.contains("grid-column: 13 / span 12"), "{css}");
    assert_eq!(send(&pool, "user", "/grid.css?p=body", None).await.0, 400);
    assert!(!html.contains("/d/all/panel/"), "a viewer gets no edit links");
    let (_, _, html) = send(&pool, "superadmin", "/d/all", None).await;
    assert!(html.contains("href=\"/d/all/panel/1\"") && html.contains("href=\"/d/all/panel/new\""));
}

#[sqlx::test]
async fn panels_and_rows_repeat_and_rows_fold(pool: PgPool) {
    source(&pool).await;
    let mut each = panel(2, "stat", "Load on $host", "1");
    each["repeat"] = json!("host");
    save(
        &pool,
        json!({ "uid": "r", "title": "Repeats",
            "templating": { "list": [{ "name": "host", "type": "custom", "query": "web,db", "multi": true,
                                        "includeAll": true, "current": { "value": "$__all" } }] },
            "panels": [
                each,
                { "id": 3, "type": "row", "title": "Folded", "collapsed": true, "gridPos": { "y": 3 },
                  "panels": [panel(4, "stat", "Hidden away", "1")] },
                { "id": 5, "type": "row", "title": "About $host", "repeat": "host", "gridPos": { "y": 5 } },
                panel(6, "stat", "Inside $host", "1"),
            ] }),
    )
    .await;

    let (status, _, html) = send(&pool, "user", "/d/r", None).await;
    assert_eq!(status, 200, "{html}");
    for part in [
        "Load on web",
        "Load on db",
        "panel w12",
        "About web",
        "About db",
        "Inside web",
        "Inside db",
        "href=\"/d/r?row-1-0=open\" aria-expanded=\"false\"",
        "href=\"/d/r?row-2-1=closed\" aria-expanded=\"true\"",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    assert!(!html.contains("Hidden away"));

    let (_, _, html) = send(&pool, "user", "/d/r?var-host=db&row-1-0=open&row-2-0=closed", None).await;
    assert!(html.contains("Hidden away") && html.contains("Load on db") && !html.contains("Load on web"));
    assert!(!html.contains("Inside db"), "{html}");
    assert!(
        html.contains("from=now-1h&#38;to=now&#38;var-host=db&#38;row-1-0=open"),
        "{html}"
    );
}

#[sqlx::test]
async fn dashboard_and_panel_links_are_shown_and_checked(pool: PgPool) {
    source(&pool).await;
    save(
        &pool,
        json!({ "uid": "other", "title": "Other board", "tags": ["team"] }),
    )
    .await;
    let mut linked = panel(1, "stat", "Latest", "1");
    linked["links"] = json!([{ "title": "Runbook", "url": "https://example.com/run", "targetBlank": true },
                             { "title": "Sneaky", "url": "javascript:alert(1)" }]);
    save(
        &pool,
        json!({ "uid": "l", "title": "Linked", "tags": ["team"], "panels": [linked], "links": [
            { "type": "link", "title": "Detail", "url": "/d/other", "keepTime": true },
            { "type": "dashboards", "title": "Team", "tags": ["team"], "asDropdown": true },
        ] }),
    )
    .await;
    let (status, _, html) = send(&pool, "user", "/d/l?from=now-1h&to=now", None).await;
    assert_eq!(status, 200, "{html}");
    for part in [
        "href=\"/d/other?from=now-1h&#38;to=now\"",
        "<summary translate=\"no\">Team</summary>",
        "Other board",
        "href=\"https://example.com/run\" target=\"_blank\" rel=\"noopener noreferrer\"",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    assert!(!html.contains("javascript:") && !html.contains("Sneaky"));
}

#[sqlx::test]
async fn annotations_are_drawn_and_can_be_switched_off(pool: PgPool) {
    source(&pool).await;
    save(
        &pool,
        json!({ "uid": "n", "title": "Noted", "panels": [panel(1, "timeseries", "Load", "1,2,3"),
                                                          panel(2, "timeseries", "Other", "1,2,3")] }),
    )
    .await;
    let now = now_ms();
    for (text, id) in [("Deploy <b>", 0), ("Only on one", 1)] {
        let note = json!({ "dashboardUID": "n", "panelId": id, "time": now - 3_600_000, "text": text });
        let (status, out) = call(&pool, "POST", "/api/annotations", ADMIN, Some(note)).await;
        assert_eq!(status, 200, "{out}");
    }
    let (status, _, html) = send(&pool, "user", "/d/n", None).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("class=\"event\""), "{html}");
    assert!(
        html.contains("Annotations (2)") && html.contains("Annotations (1)"),
        "{html}"
    );
    assert!(!html.contains("Deploy <b>"));
    assert!(html.contains("href=\"/d/n?ann-0=off\""), "{html}");
    let (_, _, html) = send(&pool, "user", "/d/n?ann-0=off", None).await;
    assert!(!html.contains("Only on one") && html.contains("Notes: off"), "{html}");
}

#[sqlx::test]
async fn annotation_queries_take_variables_filters_and_colours(pool: PgPool) {
    source(&pool).await;
    let query = |name: &str, numbers: &str, more: Value| {
        let mut entry = json!({ "name": name, "datasource": { "uid": "$src" }, "enable": true,
                                "target": { "scenarioId": "csv_metric_values", "stringInput": numbers } });
        entry.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        entry
    };
    save(
        &pool,
        json!({ "uid": "q", "title": "Queries",
            "templating": { "list": [{ "name": "src", "type": "constant", "query": "test" },
                                     { "name": "n", "type": "constant", "query": "1,2,3" }] },
            "annotations": { "list": [
                query("Only one", "$n", json!({ "filter": { "ids": [1] }, "iconColor": "red" })),
                query("All but one", "1", json!({ "filter": { "ids": [1], "exclude": true } })),
            ] },
            "panels": [panel(1, "timeseries", "First", "1,2,3"), panel(2, "timeseries", "Second", "1,2,3")] }),
    )
    .await;
    let (status, _, html) = send(&pool, "user", "/d/q", None).await;
    assert_eq!(status, 200, "{html}");
    // Three events from the filled variable on panel 1, one from the second query on panel 2.
    let (first, second) = html.split_once(">Second<").unwrap();
    assert!(first.contains("Annotations (3)"), "{html}");
    assert!(second.contains("Annotations (1)") && !second.contains("class=\"event level-bad\""));
    assert!(first.contains("class=\"event level-bad\""));
    assert!(html.find("Only one: on").unwrap() < html.find("All but one: on").unwrap());
}

#[sqlx::test]
async fn one_panel_can_be_shown_alone_framed_and_the_board_exported(pool: PgPool) {
    source(&pool).await;
    save(
        &pool,
        json!({ "uid": "v", "title": "Shared \"><b>", "panels": [panel(1, "stat", "First", "1"), panel(2, "stat", "Second", "2")] }),
    )
    .await;
    let (_, _, html) = send(&pool, "user", "/d/v?sort-p1=0", None).await;
    assert!(
        html.contains("href=\"/d/v?viewPanel=2\"") && html.contains("href=\"/dashboard/export/v\""),
        "{html}"
    );

    let (status, _, html) = send(&pool, "user", "/d/v?viewPanel=2", None).await;
    assert_eq!(status, 200);
    assert!(html.contains("Second") && !html.contains(">First<"), "{html}");
    assert!(html.contains("/d-solo/v?from=") && html.contains("panelId=2"), "{html}");
    // The embed code holds the title as text, also after it is pasted.
    assert!(html.contains("Shared &#38;quot;&#38;gt;&#38;lt;b"), "{html}");

    let (status, _, html) = send(&pool, "superadmin", "/d-solo/v/shared?panelId=1", None).await;
    assert_eq!(status, 200);
    assert!(
        html.contains("First") && !html.contains("<header") && !html.contains(">Second<"),
        "{html}"
    );
    assert!(!html.contains("Edit panel"));
    assert_eq!(send(&pool, "user", "/d-solo/v", None).await.0, 404);
    assert_eq!(send(&pool, "user", "/d-solo/v?panelId=9", None).await.0, 404);

    let (status, _, body) = send(&pool, "user", "/dashboard/export/v", None).await;
    let board: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((status, &board["uid"], board.get("id")), (200, &json!("v"), None));
    assert_eq!(send(&pool, "user", "/dashboard/export/none", None).await.0, 404);
}

#[sqlx::test]
async fn today_starts_at_midnight_of_the_named_zone(pool: PgPool) {
    source(&pool).await;
    save(
        &pool,
        json!({ "uid": "z", "title": "Zoned", "panels": [panel(1, "timeseries", "Load", "1,2,3")] }),
    )
    .await;
    // Nothing on the dashboard, so the org's preference decides.
    let body = json!({ "timezone": "Asia/Jakarta" });
    let (status, out) = call(&pool, "PATCH", "/api/org/preferences", ADMIN, Some(body)).await;
    assert_eq!(status, 200, "{out}");
    let (_, _, html) = send(&pool, "user", "/d/z?from=now/d&to=now/d", None).await;
    // The link to share, not one of the steps beside the picker.
    let link = html.split("\">Link to this time range").next();
    let link = link.and_then(|before| before.rsplit("/d/z?from=").next());
    let from: i64 = link.unwrap().split('&').next().unwrap().parse().unwrap();
    assert_eq!(from.rem_euclid(86_400_000), 17 * 3_600_000, "{html}");
    assert!(html.contains("From, Asia/Jakarta"), "{html}");
    // The picture counts the day the same way.
    let to = from + 86_400_000 - 1;
    let picture = |query: String| {
        let pool = pool.clone();
        async move { send(&pool, "user", &format!("/render/d/z/zoned?{query}"), None).await }
    };
    let (status, _, by_name) = picture("from=now/d&to=now/d".into()).await;
    assert_eq!(status, 200, "{by_name}");
    let (_, _, by_time) = picture(format!("from={from}&to={to}")).await;
    assert!(by_name == by_time);
}

#[sqlx::test]
async fn time_range_and_refresh_come_from_the_address_then_the_dashboard(pool: PgPool) {
    save(
        &pool,
        json!({ "uid": "t", "title": "Times", "time": { "from": "now-24h", "to": "now" }, "refresh": "1m" }),
    )
    .await;
    let (_, _, html) = send(&pool, "user", "/d/t", None).await;
    assert!(
        html.contains("href=\"/d/t?from=now-24h&#38;to=now&#38;refresh=1m\" aria-current"),
        "{html}"
    );
    assert!(html.contains("hx-trigger=\"every 1m\""));

    let (_, _, html) = send(&pool, "user", "/d/t?from=now-1h&to=now&refresh=", None).await;
    assert!(html.contains("from=now-1h&#38;to=now\" aria-current") && !html.contains("hx-trigger"));
    let (_, _, html) = send(&pool, "user", "/d/t?from=yesterday&refresh=1ms", None).await;
    assert!(html.contains("not valid") && !html.contains("hx-trigger"));
    assert_eq!(send(&pool, "user", "/d/none", None).await.0, 404);
}

#[test]
fn rounded_times_follow_the_week_and_fiscal_year_of_the_dashboard() {
    // Thursday 2026-12-24 09:00 UTC.
    let now = 1_798_102_800_000;
    let day = |ms: i64| DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339();
    let at = |board: Value, value: &str, end| day(Calendar::of(&board, Tz::UTC).instant(value, now, end).unwrap());
    let jakarta = Calendar::of(&json!({}), Tz::Asia__Jakarta);
    assert_eq!(
        day(jakarta.instant("now/d", now, false).unwrap()),
        "2026-12-23T17:00:00+00:00"
    );
    assert_eq!(
        day(jakarta.instant("2026-12-24T07:00", now, false).unwrap()),
        "2026-12-24T00:00:00+00:00"
    );
    assert!(at(json!({}), "now/w", false).starts_with("2026-12-21T00:00:00"));
    assert!(at(json!({ "weekStart": "sunday" }), "now/w", false).starts_with("2026-12-20"));
    assert!(at(json!({ "weekStart": "sunday" }), "now/w", true).starts_with("2026-12-26T23:59:59"));
    assert!(at(json!({ "fiscalYearStartMonth": 3 }), "now/fy", false).starts_with("2026-04-01"));
    assert!(at(json!({ "fiscalYearStartMonth": 3 }), "now/fQ", true).starts_with("2026-12-31"));
    assert!(at(json!({}), "now/M", true).starts_with("2026-12-31T23:59:59"));
    assert_eq!(jakarta.instant("now/x", now, false), None);
}

#[test]
fn instants_read_relative_epoch_and_dates() {
    assert_eq!(instant("now-1h", 4_000_000), Some(400_000));
    assert_eq!(instant("123", 0), Some(123));
    assert_eq!(instant("2026-12-24T00:00", 0), Some(1_798_070_400_000));
    assert_eq!(instant("2024-02-29T12:30:00.000Z", 0), Some(1_709_209_800_000));
    assert_eq!(instant("2026-12-24T07:00:00+07:00", 0), Some(1_798_070_400_000));
    for bad in [
        "",
        "now/d",
        "now-",
        "2026-13-01T00:00",
        "2026-02-31T00:00",
        "é026-12-24T00:00",
    ] {
        assert_eq!(instant(bad, 0), None, "{bad}");
    }
}

#[sqlx::test]
async fn times_carry_their_instant_for_the_browser_zone(pool: PgPool) {
    source(&pool).await;
    save(
        &pool,
        json!({ "uid": "z", "title": "Zones", "panels": [panel(1, "timeseries", "T", "1,2")] }),
    )
    .await;
    let (_, _, html) = send(&pool, "user", "/d/z?from=1798070400000&to=1798074000000", None).await;
    assert!(html.contains("data-t=\"1798070400\"") && html.contains("data-zone"));
    let (_, _, script) = send(&pool, "user", "/static/app.js", None).await;
    assert!(script.contains("resolvedOptions().timeZone") && script.contains("datetime-local"));
}

#[sqlx::test]
async fn a_new_dashboard_is_created_from_the_form(pool: PgPool) {
    assert_eq!(send(&pool, "user", "/dashboard/new", None).await.0, 403);
    assert_eq!(send(&pool, "user", "/dashboard/new", Some("title=No")).await.0, 403);
    let (status, location, _) = send(&pool, "superadmin", "/dashboard/new", Some("title=Fresh+one")).await;
    assert_eq!(status, 303);
    let uid = location.strip_prefix("/d/").unwrap();
    assert_eq!(stored(&pool, uid).await["title"], "Fresh one");
    assert_eq!(send(&pool, "superadmin", "/dashboard/new", Some("title=")).await.0, 400);
}

#[sqlx::test]
async fn the_editor_adds_previews_changes_and_removes_a_panel(pool: PgPool) {
    source(&pool).await;
    save(&pool, json!({ "uid": "e", "title": "Edit me", "custom": 1 })).await;
    assert_eq!(send(&pool, "user", "/d/e/panel/new", None).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", "/d/e/panel/new", None).await;
    assert!(status == 200 && html.contains("name=\"query0\"") && html.contains("Test data"));

    let form = "version=1&title=CPU&type=timeseries&width=24&unit=percent&source=test&query0=1%2C2%2C3";
    let (status, _, html) = send(
        &pool,
        "superadmin",
        "/d/e/panel/new",
        Some(&format!("{form}&action=preview")),
    )
    .await;
    assert!(status == 200 && html.contains("CPU, line chart"), "{html}");
    assert!(stored(&pool, "e").await["panels"].is_null(), "a preview saves nothing");

    let (status, location, _) = send(
        &pool,
        "superadmin",
        "/d/e/panel/new",
        Some(&format!("{form}&action=save")),
    )
    .await;
    assert_eq!((status, location.as_str()), (303, "/d/e"));
    let board = stored(&pool, "e").await;
    assert_eq!(board["custom"], 1, "unknown fields survive");
    let saved = &board["panels"][0];
    assert_eq!(saved["gridPos"]["w"], 24);
    assert_eq!(saved["targets"][0]["stringInput"], "1,2,3");
    assert_eq!(saved["datasource"], json!({ "type": "testdata", "uid": "test" }));

    // The form was loaded before that save, so it must not overwrite it.
    let (status, _, html) = send(
        &pool,
        "superadmin",
        "/d/e/panel/1",
        Some(&format!("{form}&action=save")),
    )
    .await;
    assert!(status == 412 && html.contains("changed by someone else"), "{status}");

    let remove = form.replace("version=1", "version=2") + "&action=delete";
    assert_eq!(send(&pool, "superadmin", "/d/e/panel/1", Some(&remove)).await.0, 303);
    assert_eq!(stored(&pool, "e").await["panels"], json!([]));
    assert_eq!(send(&pool, "superadmin", "/d/e/panel/99", None).await.0, 404);
}

#[sqlx::test]
async fn panels_have_a_menu_and_the_editor_previews_each_change(pool: PgPool) {
    source(&pool).await;
    let note = json!({ "id": 2, "type": "text", "title": "Note", "gridPos": { "y": 9 },
                       "targets": [{ "refId": "A", "stringInput": "7,8" }] });
    save(
        &pool,
        json!({ "uid": "c", "title": "Cards", "panels": [panel(1, "stat", "Load", "1"), note] }),
    )
    .await;
    let (_, _, html) = send(&pool, "superadmin", "/d/c?from=now-1h&to=now", None).await;
    for part in [
        "popovertarget=\"panel-menu-0\"",
        "id=\"panel-menu-0\" popover",
        "Menu of Load",
        "Time range: </span>1 hour</button>",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    // A range without a name shows its times.
    let (_, _, html) = send(&pool, "user", "/d/c?from=1798070400000&to=1798074000000", None).await;
    assert!(
        html.contains("Time range: </span><span data-t=\"1798070400\" data-full>"),
        "{html}"
    );

    let (_, _, html) = send(&pool, "superadmin", "/d/c/panel/1", None).await;
    assert!(
        html.contains("hx-trigger=\"load, change delay:400ms\"") && html.contains("id=\"preview\""),
        "{html}"
    );
    // A text panel hides its queries but still sends them, so another kind finds them again.
    let (_, _, html) = send(&pool, "superadmin", "/d/c/panel/2", None).await;
    let (before, after) = html.split_once("id=\"queries-h\"").unwrap();
    assert!(before.trim_end_matches(|c| c != '>').contains("<div hidden>"), "{html}");
    assert!(after.contains("7,8"), "{html}");
}

#[sqlx::test]
async fn a_panel_is_moved_and_resized_with_plain_fields(pool: PgPool) {
    let text = json!({ "id": 1, "type": "text", "gridPos": { "x": 0, "y": 0, "w": 12, "h": 8 } });
    save(&pool, json!({ "uid": "m", "title": "Move me", "panels": [text] })).await;
    let form = "version=1&title=Note&type=text&width=10&height=5&column=20&row=3&action=save";
    assert_eq!(send(&pool, "superadmin", "/d/m/panel/1", Some(form)).await.0, 303);
    // Column 20 leaves no room for 10 columns, so the panel ends at the edge.
    let grid = stored(&pool, "m").await["panels"][0]["gridPos"].clone();
    assert_eq!(grid, json!({ "x": 14, "y": 2, "w": 10, "h": 5 }));
    let (_, _, html) = send(&pool, "superadmin", "/d/m/panel/1", None).await;
    let column = "name=\"column\" type=\"number\" min=\"1\" max=\"24\" value=\"15\"";
    assert!(html.contains(column), "{html}");
    // On the page it floats to the top, and alone it takes the whole width.
    let (_, _, html) = send(&pool, "user", "/d/m", None).await;
    assert!(html.contains("/grid.css?p=14.0.10.5\""), "{html}");
    let (_, _, html) = send(&pool, "user", "/d/m?viewPanel=1", None).await;
    assert!(!html.contains("/grid.css"), "{html}");
}

#[sqlx::test]
async fn tabs_are_links_and_an_auto_grid_wraps_its_panels(pool: PgPool) {
    let text = |id: u64, tab: &str| {
        json!({ "id": id, "type": "text", "title": format!("Box {id}"), "tab": tab,
                "gridPos": { "y": id, "w": 12 } })
    };
    save(
        &pool,
        json!({ "uid": "t", "title": "Tabbed", "panels": [text(1, "Load"), text(2, "Disks & more"), text(3, "")] }),
    )
    .await;
    let (status, _, html) = send(&pool, "user", "/d/t", None).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("aria-label=\"Tabs\""), "{html}");
    assert!(
        html.contains("Box 1") && html.contains("Box 3") && !html.contains("Box 2"),
        "{html}"
    );
    assert!(html.contains("href=\"/d/t?dtab=Disks%20%26%20more\""), "{html}");
    let (_, _, html) = send(&pool, "user", "/d/t?dtab=Disks%20%26%20more", None).await;
    assert!(
        html.contains("Box 2") && html.contains("Box 3") && !html.contains("Box 1"),
        "{html}"
    );

    // A new dashboard lays its panels out as equal boxes, and the settings can turn that off.
    let (_, location, _) = send(&pool, "superadmin", "/dashboard/new", Some("title=Boxes")).await;
    let uid = location.strip_prefix("/d/").unwrap().to_owned();
    assert_eq!(stored(&pool, &uid).await["layout"]["kind"], "AutoGridLayout");
    let (_, _, html) = send(&pool, "user", &location, None).await;
    assert!(
        html.contains("grid-panels auto") && html.contains("/grid.css?auto=3.448.320"),
        "{html}"
    );
    let (status, _, css) = send(&pool, "user", "/grid.css?auto=3.448.320", None).await;
    assert!(status == 200 && css.contains("height: 320px"), "{css}");
}

#[sqlx::test]
async fn rules_hide_panels_rows_and_tabs_and_a_panel_keeps_its_own_time(pool: PgPool) {
    let rule = |visibility: &str, kind: &str, spec: Value| {
        json!({ "kind": "ConditionalRenderingGroup", "spec": { "visibility": visibility, "condition": "and",
                "items": [{ "kind": kind, "spec": spec }] } })
    };
    let env = json!({ "variable": "env", "operator": "equals", "value": "prod" });
    let text = |id: u64, title: &str| json!({ "id": id, "type": "text", "title": title, "gridPos": { "y": id } });
    let mut only_prod = text(1, "Only prod");
    only_prod["conditionalRendering"] = rule("show", "ConditionalRenderingVariable", env.clone());
    let mut short = text(2, "Short ranges");
    short["conditionalRendering"] = rule("show", "ConditionalRenderingTimeRangeSize", json!({ "value": "1h" }));
    let mut later = text(3, "Later");
    later["timeShift"] = json!("1d");
    let mut tabbed = text(4, "Secret tab box");
    tabbed["tab"] = json!("Secret");
    let board = json!({
        "uid": "c", "title": "Conditional",
        "templating": { "list": [{ "name": "env", "type": "custom", "query": "dev,prod" }] },
        "tabRules": { "Secret": rule("show", "ConditionalRenderingVariable", env) },
        "panels": [only_prod, short, later, tabbed],
    });
    save(&pool, board).await;

    let (status, _, html) = send(&pool, "user", "/d/c", None).await;
    assert_eq!(status, 200, "{html}");
    assert!(!html.contains("Only prod") && !html.contains("Short ranges"), "{html}");
    assert!(
        !html.contains("Secret") && html.contains("Shifted 1d earlier"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "user", "/d/c?var-env=prod&from=now-30m&to=now", None).await;
    for shown in ["Only prod", "Short ranges", "Secret"] {
        assert!(html.contains(shown), "{shown}: {html}");
    }
    // An editor still reaches what is hidden, and so does the panel's own address.
    let (_, _, html) = send(&pool, "superadmin", "/d/c", None).await;
    assert!(
        html.contains("Hidden by their rules:") && html.contains("/d/c/panel/1"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "user", "/d/c?viewPanel=1", None).await;
    assert!(html.contains("Only prod"), "{html}");

    // The editor writes the same shape, and reads it back.
    let form = "version=1&title=Later&type=text&width=12&action=save&time_from=2h&time_shift=&visibility=hide\
                &condition=or&rule_variable=env&rule_operator=matches&rule_value=%5Ep&rule_range=&rule_data=no";
    assert_eq!(send(&pool, "superadmin", "/d/c/panel/3", Some(form)).await.0, 303);
    let saved = stored(&pool, "c").await;
    let panel = saved["panels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == 3)
        .unwrap();
    assert_eq!(panel["timeFrom"], "2h");
    assert!(panel.get("timeShift").is_none(), "{panel}");
    assert_eq!(
        panel["conditionalRendering"]["spec"]["items"][1]["spec"]["value"],
        false
    );
    let (_, _, html) = send(&pool, "superadmin", "/d/c/panel/3", None).await;
    assert!(html.contains("value=\"^p\"") && html.contains("value=\"2h\""), "{html}");

    // A data rule waits for the queries: test data always answers, so "only when empty" hides.
    source(&pool).await;
    let graph = |id: u64, title: &str, wanted: bool| {
        json!({ "id": id, "type": "timeseries", "title": title, "gridPos": { "x": 0, "y": id * 8, "w": 12, "h": 8 }, "targets": [{}],
                "conditionalRendering": rule("show", "ConditionalRenderingData", json!({ "value": wanted })) })
    };
    let panels = [graph(1, "When empty", false), graph(2, "When full", true)];
    save(&pool, json!({ "uid": "data", "title": "Data", "panels": panels })).await;
    let (_, _, html) = send(&pool, "user", "/d/data", None).await;
    assert!(!html.contains("When empty") && html.contains("When full"), "{html}");
    // It floats into the place of the hidden one.
    assert!(html.contains("/grid.css?p=0.0.12.8\""), "{html}");
}

#[sqlx::test]
async fn switches_group_by_and_folder_wide_variables(pool: PgPool) {
    let element = json!({ "name": "region", "kind": 2,
        "model": { "name": "region", "type": "custom", "query": "eu,us", "global": true } });
    let (status, out) = call(&pool, "POST", "/api/library-elements", ADMIN, Some(element)).await;
    assert_eq!(status, 200, "{out}");
    let text = json!({ "id": 1, "type": "text", "gridPos": {},
        "options": { "content": "debug=$debug by ($by) in $region" } });
    let list = json!([
        { "name": "debug", "type": "switch", "query": "on,off" },
        { "name": "by", "type": "groupby", "query": "host,job,path" },
    ]);
    save(
        &pool,
        json!({ "uid": "v", "title": "Kinds", "templating": { "list": list }, "panels": [text] }),
    )
    .await;

    let (status, _, html) = send(&pool, "user", "/d/v", None).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("debug=off by (host) in eu"), "{html}");
    assert!(html.contains("type=\"checkbox\" id=\"var-debug\""), "{html}");
    // A ticked box sends both values and the first one counts.
    let address = "/d/v?var-debug=on&var-debug=off&var-by=host&var-by=job&var-region=us";
    let (_, _, html) = send(&pool, "user", address, None).await;
    assert!(html.contains("debug=on by (host + job) in us"), "{html}");
}

#[sqlx::test]
async fn a_linked_panel_is_drawn_from_its_library_panel(pool: PgPool) {
    let element = json!({ "uid": "shared", "name": "Notice", "kind": 1,
        "model": { "type": "text", "title": "Shared notice", "options": { "content": "From the library" } } });
    let (status, out) = call(&pool, "POST", "/api/library-elements", ADMIN, Some(element)).await;
    assert_eq!(status, 200, "{out}");
    let linked = json!({ "id": 1, "title": "Stale", "gridPos": { "x": 0, "y": 0, "w": 8, "h": 4 },
        "libraryPanel": { "uid": "shared" } });
    save(&pool, json!({ "uid": "l", "title": "Linked", "panels": [linked] })).await;
    let (status, _, html) = send(&pool, "user", "/d/l", None).await;
    assert_eq!(status, 200, "{html}");
    assert!(
        html.contains("From the library") && html.contains("Shared notice"),
        "{html}"
    );
    assert!(
        !html.contains("Stale") && html.contains("/grid.css?p=0.0.8.4\""),
        "{html}"
    );
}

#[sqlx::test]
async fn a_version_two_dashboard_is_imported_and_drawn(pool: PgPool) {
    let note = json!({ "kind": "Panel", "spec": { "id": 1, "title": "Note", "vizConfig": {
        "group": "text", "spec": { "options": { "content": "Written the new way" } } } } });
    let item = json!({ "spec": { "x": 0, "y": 0, "width": 8, "height": 4, "element": { "name": "n" } } });
    let dashboard = json!({ "apiVersion": "dashboard.grafana.app/v2", "metadata": { "name": "two" }, "spec": {
        "title": "Second schema", "elements": { "n": note },
        "layout": { "kind": "GridLayout", "spec": { "items": [item] } } } });
    let body = json!({ "dashboard": dashboard });
    let (status, out) = call(&pool, "POST", "/api/dashboards/import", ADMIN, Some(body)).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(
        (out["uid"].as_str(), out["title"].as_str()),
        (Some("two"), Some("Second schema"))
    );
    let (_, _, html) = send(&pool, "user", "/d/two", None).await;
    assert!(
        html.contains("Written the new way") && html.contains("/grid.css?p=0.0.8.4\""),
        "{html}"
    );
}

#[sqlx::test]
async fn views_are_counted_and_a_dashboard_exports_as_version_two(pool: PgPool) {
    let text = json!({ "id": 1, "type": "text", "gridPos": { "x": 0, "y": 0, "w": 8, "h": 4 } });
    save(&pool, json!({ "uid": "a", "title": "A quiet one", "panels": [] })).await;
    save(&pool, json!({ "uid": "b", "title": "B read one", "panels": [text] })).await;
    assert_eq!(send(&pool, "user", "/d/b", None).await.0, 200);
    let (_, found) = call(&pool, "GET", "/api/search?sort=views-desc&usage=true", ADMIN, None).await;
    assert_eq!(found[0]["uid"], "b", "{found}");
    assert_eq!(found[0]["usage"]["views_total"], 1, "{found}");
    let (status, _, file) = send(&pool, "user", "/dashboard/export/b?schema=v2", None).await;
    assert_eq!(status, 200, "{file}");
    let file: Value = serde_json::from_str(&file).unwrap();
    assert_eq!(file["spec"]["layout"]["kind"], "GridLayout");
    assert_eq!(
        file["spec"]["elements"]["panel-1"]["spec"]["vizConfig"]["group"],
        "text"
    );
}

#[sqlx::test]
async fn views_are_saved_and_a_draft_stays_out_of_search(pool: PgPool) {
    let (status, to, _) = send(&pool, "superadmin", "/dashboard/new", Some("title=Unready&draft=on")).await;
    assert_eq!(status, 303);
    let (_, found) = call(&pool, "GET", "/api/search?query=Unready", ADMIN, None).await;
    assert_eq!(found.as_array().unwrap().len(), 1, "its maker finds it");
    let (_, _, html) = send(&pool, "user", "/dashboards", None).await;
    assert!(!html.contains("Unready"), "{html}");
    let form = "name=Night&query=from%3Dnow-12h%26to%3Dnow";
    let views = format!("{to}/views");
    assert_eq!(send(&pool, "superadmin", &views, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", &to, None).await;
    assert!(
        html.contains("?from=now-12h&#38;to=now\">Night</a>") || html.contains(">Night</a>"),
        "{html}"
    );
    let form = "name=Bad&query=next%3Dhttps%3A%2F%2Fexample.org";
    assert_eq!(send(&pool, "superadmin", &views, Some(form)).await.0, 400);
    assert_eq!(
        send(&pool, "superadmin", &format!("{to}/publish"), Some("")).await.0,
        303
    );
    let (_, _, html) = send(&pool, "user", "/dashboards", None).await;
    assert!(html.contains("Unready"), "{html}");
}

#[sqlx::test]
async fn a_ready_made_dashboard_is_offered_for_its_source(pool: PgPool) {
    let body = json!({ "name": "Metrics", "uid": "prom", "type": "prometheus", "url": "http://127.0.0.1:1" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let (_, _, html) = send(&pool, "superadmin", "/dashboard/new-with-ds/prom", None).await;
    assert!(html.contains("value=\"node:prom\""), "{html}");
    let (status, to, _) = send(&pool, "superadmin", "/dashboard/new", Some("starter=node%3Aprom")).await;
    assert_eq!(status, 303);
    let saved = stored(&pool, to.strip_prefix("/d/").unwrap()).await;
    assert_eq!(saved["title"], "Server overview");
    assert_eq!(saved["panels"][1]["targets"][0]["datasource"]["uid"], "prom");
}

#[sqlx::test]
async fn defaults_fill_new_dashboards_and_a_filter_that_misses_says_so(pool: PgPool) {
    let spec = json!({ "dashboard": { "time": { "from": "now-2d", "to": "now" } } });
    let (status, out) = call(&pool, "PUT", "/api/dashboard-defaults/org", ADMIN, Some(spec)).await;
    assert_eq!(status, 200, "{out}");
    let odd = json!({ "dashboard": { "title": "no" } });
    assert_eq!(
        call(&pool, "PUT", "/api/dashboard-defaults/user", ADMIN, Some(odd))
            .await
            .0,
        400
    );
    let (status, to, _) = send(&pool, "superadmin", "/dashboard/new", Some("title=Filled")).await;
    assert_eq!(status, 303);
    let uid = to.strip_prefix("/d/").unwrap();
    assert_eq!(stored(&pool, uid).await["time"]["from"], "now-2d");

    let prom = json!({ "name": "Metrics", "uid": "prom", "type": "prometheus", "url": "http://127.0.0.1:1" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(prom)).await.0, 200);
    source(&pool).await;
    let filters = json!({ "name": "f", "type": "adhoc", "datasource": { "uid": "prom" } });
    let panel = json!({ "id": 1, "type": "timeseries", "autoHeight": true, "gridPos": {},
        "targets": [{ "datasource": { "uid": "test" } }] });
    save(
        &pool,
        json!({ "uid": "f", "title": "Filtered", "templating": { "list": [filters] }, "panels": [panel] }),
    )
    .await;
    let (_, _, html) = send(&pool, "user", "/d/f?var-f=job%3Dapi", None).await;
    assert!(
        html.contains("does not apply to this panel") && html.contains(" grows\""),
        "{html}"
    );
}

#[sqlx::test]
async fn one_panel_is_shown_another_way_and_its_queries_downloaded(pool: PgPool) {
    source(&pool).await;
    let panel = json!({ "id": 1, "type": "timeseries", "title": "Walk", "gridPos": {}, "targets": [{}] });
    save(&pool, json!({ "uid": "p", "title": "Pane", "panels": [panel] })).await;
    let (status, _, html) = send(&pool, "user", "/d/p?viewPanel=1&show-type=table", None).await;
    assert_eq!(status, 200, "{html}");
    assert!(
        html.contains("<table") && html.contains("How this panel is shown"),
        "{html}"
    );
    let (status, _, file) = send(&pool, "superadmin", "/d/p/diagnostics?panel=1", None).await;
    assert_eq!(status, 200, "{file}");
    let file: Value = serde_json::from_str(&file).unwrap();
    assert!(file["panels"][0]["results"][0]["rows"].as_u64() > Some(0), "{file}");
    assert_eq!(send(&pool, "user", "/d/p/diagnostics", None).await.0, 403);
}

#[sqlx::test]
async fn a_sql_expression_is_written_in_the_panel_editor(pool: PgPool) {
    source(&pool).await;
    let panel = json!({ "id": 1, "type": "table", "title": "T", "gridPos": {}, "targets": [{ "refId": "A" }] });
    save(&pool, json!({ "uid": "q", "title": "Q", "panels": [panel] })).await;
    let form = "version=1&title=T&type=table&width=12&source=test&query0=1&sqlnew=select+*+from+A";
    assert_eq!(send(&pool, "superadmin", "/d/q/panel/1", Some(form)).await.0, 303);
    let (status, _, html) = send(&pool, "superadmin", "/d/q/panel/1", None).await;
    assert_eq!(status, 200, "{html}");
    assert!(
        html.contains("SQL expression 2") && html.contains(">select * from A</textarea>"),
        "{html}"
    );
    assert!(html.contains("data-sql=\"/api/ds/query\""), "{html}");
    let (_, _, app) = send(&pool, "user", "/static/app.js", None).await;
    assert!(app.contains("textarea[data-sql]"));
}

#[sqlx::test]
async fn another_org_cannot_see_or_edit_a_dashboard(pool: PgPool) {
    save(&pool, json!({ "uid": "mine", "title": "Mine" })).await;
    let (_, org) = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Other" }))).await;
    let path = format!("/api/user/using/{}", org["orgId"]);
    assert_eq!(call(&pool, "POST", &path, ADMIN, None).await.0, 200);
    assert_eq!(send(&pool, "superadmin", "/d/mine", None).await.0, 404);
    assert_eq!(send(&pool, "superadmin", "/d/mine/panel/new", None).await.0, 404);
    assert_eq!(call(&pool, "GET", "/api/user", VIEWER, None).await.0, 200);
    assert!(
        !send(&pool, "superadmin", "/dashboards", None)
            .await
            .2
            .contains("/d/mine/")
    );
}

#[sqlx::test]
async fn a_restricted_folder_does_not_leak_its_title(pool: PgPool) {
    let folder = json!({ "uid": "secret", "title": "Payroll" });
    assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
    let (_, _, html) = send(&pool, "user", "/dashboards/f/secret", None).await;
    assert!(html.contains("Payroll"));
    let nobody = json!({ "items": [] });
    assert_eq!(
        call(&pool, "POST", "/api/folders/secret/permissions", ADMIN, Some(nobody))
            .await
            .0,
        200
    );
    let (status, _, html) = send(&pool, "user", "/dashboards/f/secret", None).await;
    assert!(status == 404 && !html.contains("Payroll"), "{status}");
    assert!(!send(&pool, "user", "/dashboards", None).await.2.contains("Payroll"));
    assert_eq!(send(&pool, "superadmin", "/dashboards/f/secret", None).await.0, 200);
}

#[sqlx::test]
async fn variables_fill_titles_queries_and_text_and_follow_the_links(pool: PgPool) {
    source(&pool).await;
    let variables = json!([
        { "name": "env", "label": "Environment", "type": "custom", "query": "prod,staging" },
        { "name": "n", "type": "textbox", "query": "7" },
        { "name": "step", "type": "interval", "query": "1m,5m" },
        { "name": "fixed", "type": "constant", "query": "k" },
    ]);
    save(
        &pool,
        json!({ "uid": "v", "title": "Board $env", "templating": { "list": variables }, "panels": [
            panel(1, "stat", "Value in ${env}", "$n"),
            { "id": 2, "type": "text", "gridPos": { "y": 9 }, "options": { "content": "every $step, $fixed" } },
        ]}),
    )
    .await;
    let (status, _, html) = send(&pool, "user", "/d/v", None).await;
    assert_eq!(status, 200);
    for part in [
        "Board prod",
        "Value in prod",
        ">7</strong>",
        "every 1m, k",
        "Environment",
        "name=\"var-n\" value=\"7\"",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    assert!(!html.contains("var-fixed"));
    let (_, _, html) = send(&pool, "user", "/d/v?var-env=staging&var-n=41&var-step=5m", None).await;
    assert!(html.contains("Value in staging") && html.contains(">41</strong>") && html.contains("every 5m"));
    assert!(
        html.contains("from=now-1h&#38;to=now&#38;var-env=staging&#38;var-n=41"),
        "{html}"
    );
    // `__from` and `__to` keep the range of the dashboard, whatever a panel asks for itself.
    let text = json!({ "id": 3, "type": "text", "timeFrom": "6h",
        "options": { "content": "span ${__from} to ${__to}" } });
    save(&pool, json!({ "uid": "t", "title": "Times", "panels": [text] })).await;
    let (_, _, html) = send(&pool, "user", "/d/t?from=1000000000000&to=1000000060000", None).await;
    assert!(html.contains("span 1000000000000 to 1000000060000"), "{html}");
    // A value that is not an option is ignored.
    let (_, _, html) = send(&pool, "user", "/d/v?var-env=%27drop", None).await;
    assert!(html.contains("Value in prod") && !html.contains("Value in &#39;drop"));
}

#[sqlx::test]
async fn query_variables_read_label_values_from_the_data_source(pool: PgPool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stub = axum::Router::new().fallback(|uri: axum::http::Uri| async move {
        let data = if uri.path() == "/api/v1/label/instance/values" {
            json!(["a:1", "b:2"])
        } else {
            json!([])
        };
        axum::Json(json!({ "status": "success", "data": data }))
    });
    tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    let body = json!({ "name": "P", "uid": "prom", "type": "prometheus", "url": url, "isDefault": true });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let variables = json!([
        { "name": "host", "type": "query", "query": "label_values(up, instance)", "includeAll": true, "multi": true },
        { "name": "bad", "type": "query", "query": "query_result(up)" },
        { "name": "ds", "type": "datasource", "query": "prometheus" },
    ]);
    save(
        &pool,
        json!({ "uid": "q", "title": "Q", "templating": { "list": variables } }),
    )
    .await;
    let (_, _, html) = send(&pool, "user", "/d/q?var-host=a%3A1&var-host=b%3A2", None).await;
    for part in [
        "<option value=\"a:1\" selected translate=\"no\">",
        "<option value=\"b:2\" selected translate=\"no\">",
        ">All</option>",
        "label_values(...)",
        ">P</option>",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    // A closed data source gives nothing away through the options of a variable.
    let only_admins = json!({ "permissions": [
        { "builtInRole": "Viewer", "permission": "" }, { "builtInRole": "Editor", "permission": "" }
    ] });
    let path = "/api/access-control/datasources/prom";
    assert_eq!(call(&pool, "POST", path, ADMIN, Some(only_admins)).await.0, 200);
    let (_, _, html) = send(&pool, "user", "/d/q", None).await;
    assert!(!html.contains("a:1") && html.contains("was not found"), "{html}");
}

#[sqlx::test]
async fn further_panel_types_draw_from_query_results(pool: PgPool) {
    source(&pool).await;
    let kinds = [
        "gauge",
        "bargauge",
        "piechart",
        "histogram",
        "heatmap",
        "state-timeline",
        "logs",
    ];
    let panels: Vec<Value> = kinds
        .iter()
        .enumerate()
        .map(|(i, k)| panel(i as u64 + 1, k, k, "3,9,27"))
        .collect();
    save(&pool, json!({ "uid": "more", "title": "More", "panels": panels })).await;
    let (status, _, html) = send(&pool, "superadmin", "/d/more", None).await;
    assert_eq!(status, 200);
    assert!(!html.contains("cannot draw") && !html.contains("style="), "{html}");
    for part in [
        "class=\"meter\"",
        "Slices run clockwise",
        "bar chart",
        "class=\"heat\"",
        "class=\"track-bar\"",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    let (_, _, editor) = send(&pool, "superadmin", "/d/more/panel/1", None).await;
    assert!(editor.contains("value=\"gauge\" selected"));
}

#[sqlx::test]
async fn table_cells_follow_mappings_and_thresholds(pool: PgPool) {
    source(&pool).await;
    let mut table = panel(1, "table", "T", "1,90");
    table["fieldConfig"] = json!({ "defaults": {
        "mappings": [{ "type": "value", "options": { "1": { "text": "Up" } } }],
        "thresholds": { "steps": [{ "color": "green", "value": null }, { "color": "red", "value": 80 }] } } });
    save(&pool, json!({ "uid": "tm", "title": "TM", "panels": [table] })).await;
    let (_, _, html) = send(&pool, "user", "/d/tm", None).await;
    assert!(
        html.contains(">Up</td>") && html.contains(" level-bad\" data-num>90</td>"),
        "{html}"
    );
}

#[sqlx::test]
async fn transformations_are_edited_and_applied(pool: PgPool) {
    source(&pool).await;
    save(
        &pool,
        json!({ "uid": "t", "title": "Shaped", "panels": [panel(1, "table", "Rows", "11,22,33")] }),
    )
    .await;
    let (_, _, before) = send(&pool, "superadmin", "/d/t", None).await;
    assert!(before.contains(">33<"), "{before}");

    let base = "version=1&title=Rows&type=table&width=12&transform0=limit";
    // Options that are not an object are refused and kept in the box.
    let bad = format!("{base}&action=save&transform_options0=oops");
    let (status, _, html) = send(&pool, "superadmin", "/d/t/panel/1", Some(&bad)).await;
    assert_eq!(status, 400, "{html}");
    assert!(
        html.contains("must be a JSON object") && html.contains(">oops</textarea>"),
        "{html}"
    );

    let good = format!("{base}&action=save&transform_options0=%7B%22limitField%22%3A2%7D");
    let (status, _, html) = send(&pool, "superadmin", "/d/t/panel/1", Some(&good)).await;
    assert_eq!(status, 303, "{html}");
    let (_, _, after) = send(&pool, "superadmin", "/d/t", None).await;
    assert!(after.contains(">22<") && !after.contains(">33<"), "{after}");
    let (_, _, form) = send(&pool, "superadmin", "/d/t/panel/1", None).await;
    assert!(
        form.contains("limitField") && form.contains("Add a transformation"),
        "{form}"
    );
}

#[sqlx::test]
async fn ad_hoc_filters_have_a_box_each(pool: PgPool) {
    source(&pool).await;
    let filters = json!([{ "name": "f", "type": "adhoc", "label": "Filters" }]);
    save(
        &pool,
        json!({ "uid": "h", "title": "Filtered", "templating": { "list": filters }, "panels": [] }),
    )
    .await;
    let (status, _, html) = send(&pool, "user", "/d/h?var-f=env%3Ddev&var-f=oops", None).await;
    assert_eq!(status, 200, "{html}");
    assert!(
        html.contains(r#"value="env=dev""#) && html.contains(r#"placeholder="label=value""#),
        "{html}"
    );
    assert!(html.contains("Filters work on Prometheus and Loki"), "{html}");
}

#[sqlx::test]
async fn settings_bound_refresh_series_and_the_explore_range(pool: PgPool) {
    let source = json!({ "name": "t", "uid": "t", "type": "testdata" });
    root(&pool, "POST", "/api/datasources", source).await;
    let panel = json!({ "id": 1, "type": "timeseries", "title": "Load", "datasource": { "uid": "t" },
        "targets": [{ "refId": "A", "scenarioId": "random_walk" }, { "refId": "B", "scenarioId": "random_walk" },
            { "refId": "C", "scenarioId": "random_walk" }] });
    let board = json!({ "dashboard": { "uid": "d1", "title": "Board", "refresh": "5s", "panels": [panel] } });
    root(&pool, "POST", "/api/dashboards/db", board).await;
    for (key, value) in [
        ("dashboards.min_refresh_interval", "1m"),
        ("dashboards.panel_series_limit", "2"),
        ("explore.defaultTimeOffset", "3h"),
    ] {
        sqlx::query("INSERT INTO server_setting (key, value) VALUES ($1, $2)")
            .bind(key)
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
    }
    let (_, _, html) = send(&pool, "superadmin", "/d/d1", None).await;
    assert!(html.contains("Showing 2 of 3 series."), "{html}");
    assert!(
        !html.contains("value=\"5s\"") && !html.contains("value=\"10s\""),
        "{html}"
    );
    let (_, _, html) = send(&pool, "superadmin", "/explore", None).await;
    assert!(html.contains("now-3h"), "{html}");
}

#[sqlx::test]
async fn the_server_names_the_zone_nobody_chose(pool: PgPool) {
    let board = json!({ "dashboard": { "uid": "d1", "title": "Board" } });
    root(&pool, "POST", "/api/dashboards/db", board).await;
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('date_formats.default_timezone', 'Asia/Jakarta')")
        .execute(&pool)
        .await
        .unwrap();
    let (_, _, html) = send(&pool, "superadmin", "/d/d1", None).await;
    assert!(html.contains("Asia/Jakarta") || html.contains("WIB"), "{html}");
}

#[sqlx::test]
async fn a_text_panel_can_hold_html(pool: PgPool) {
    save(&pool, json!({ "uid": "tx", "title": "Words", "panels": [] })).await;
    let text = "version=1&title=Note&type=text&width=12&action=save&text_mode=html&content=";
    let form = format!("{text}%3Cb%3Ebold%3C%2Fb%3E%3Cscript%3Ebad%28%29%3C%2Fscript%3E");
    let (status, _, html) = send(&pool, "superadmin", "/d/tx/panel/new", Some(&form)).await;
    assert_eq!(status, 303, "{html}");
    let (_, _, html) = send(&pool, "user", "/d/tx", None).await;
    assert!(html.contains("<b>bold</b>") && !html.contains("bad()"), "{html}");
}

#[sqlx::test]
async fn the_start_page_is_the_chosen_dashboard(pool: PgPool) {
    save(&pool, json!({ "uid": "first", "title": "First", "panels": [] })).await;
    let home = Some(json!({ "homeDashboardUID": "first" }));
    let saved = call(&pool, "PUT", "/api/user/preferences", Some("superadmin"), home).await;
    assert_eq!(saved.0, 200);
    let (status, to, _) = send(&pool, "superadmin", "/", None).await;
    assert_eq!((status, to.as_str()), (303, "/d/first/first"));
    assert_eq!(send(&pool, "user", "/", None).await.0, 200);
}

#[sqlx::test]
async fn a_new_dashboard_starts_on_the_named_source(pool: PgPool) {
    source(&pool).await;
    root(
        &pool,
        "POST",
        "/api/datasources",
        json!({ "name": "Other", "uid": "other", "type": "testdata" }),
    )
    .await;
    let page = "/dashboard/new-with-ds/other";
    assert_eq!(send(&pool, "user", page, None).await.0, 403);
    let (status, to, _) = send(&pool, "superadmin", page, Some("title=From+a+source")).await;
    assert!(status == 303 && to.ends_with("/panel/new?source=other"), "{to}");
    let (_, _, html) = send(&pool, "superadmin", &to, None).await;
    assert!(html.contains("<option value=\"other\" selected"), "{html}");
}

#[sqlx::test]
async fn a_person_leaves_entries_out_of_their_own_menu(pool: PgPool) {
    let menu = |html: &str| {
        let after = html.split("aria-label=\"Main\"").nth(1).unwrap();
        after.split("</nav>").next().unwrap().to_owned()
    };
    let (_, _, html) = send(&pool, "superadmin", "/profile", None).await;
    assert_eq!(menu(&html).matches("<a ").count(), 6, "{html}");
    let form = "hide=%2Falerting&hide=%2Fadmin&page=%2Fexplore";
    assert_eq!(send(&pool, "superadmin", "/bookmarks", Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", "/bookmarks", None).await;
    let left = menu(&html);
    assert_eq!(left.matches("<a ").count(), 4, "{left}");
    assert!(!left.contains("/alerting") && !left.contains("/admin"), "{left}");
    assert!(html.contains("value=\"/alerting\" checked"), "{html}");
    assert_eq!(send(&pool, "superadmin", "/alerting/groups", None).await.0, 200);
    let (_, _, html) = send(&pool, "user", "/bookmarks", None).await;
    assert!(
        menu(&html).contains("/alerting") && !html.contains("value=\"/admin\""),
        "{html}"
    );
}

#[sqlx::test]
async fn bookmarks_are_linked_on_every_page_and_stay_inside_zenith(pool: PgPool) {
    let (status, _, html) = send(&pool, "user", "/bookmarks", None).await;
    assert!(status == 200 && !html.contains("aria-label=\"Bookmarks\""), "{html}");
    let (status, to, _) = send(&pool, "user", "/bookmarks", Some("page=%2Fexplore&page=%2Fsources")).await;
    assert_eq!((status, to.as_str()), (303, "/bookmarks"));
    let (_, _, html) = send(&pool, "user", "/profile", None).await;
    let pins = html
        .split("aria-label=\"Bookmarks\"")
        .nth(1)
        .unwrap()
        .split("</nav>")
        .next()
        .unwrap();
    assert_eq!(pins.matches("<a ").count(), 2, "{pins}");
    let bad =
        json!({ "navbar": { "bookmarkUrls": ["https://example.com", "//example.com", "javascript:x()", "/d/a"] } });
    assert_eq!(
        call(&pool, "PATCH", "/api/user/preferences", Some("user"), Some(bad))
            .await
            .0,
        200
    );
    let (_, _, html) = send(&pool, "user", "/profile", None).await;
    assert!(
        html.contains("href=\"/d/a\"") && !html.contains("example.com\"") && !html.contains("javascript:"),
        "{html}"
    );
}

#[sqlx::test]
async fn the_date_patterns_reach_the_browser(pool: PgPool) {
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('date_formats.full_date', 'DD/MM/YYYY HH:mm')")
        .execute(&pool)
        .await
        .unwrap();
    let (status, _, script) = send(&pool, "user", "/dates.js", None).await;
    assert_eq!(status, 200);
    assert_eq!(script, "window.zenithDates = {\"full_date\":\"DD/MM/YYYY HH:mm\"};\n");
    let (_, _, app) = send(&pool, "user", "/static/app.js", None).await;
    assert!(app.contains("window.zenithDates"));
}

#[sqlx::test]
async fn a_panel_action_runs_only_as_saved_and_confirmed(pool: PgPool) {
    let action = json!({ "title": "Silence", "type": "fetch", "confirmation": "Really?",
        "fetch": { "method": "POST", "url": "/api/org" } });
    let board = json!({ "uid": "act", "title": "Act", "panels": [
        { "id": 1, "type": "text", "fieldConfig": { "defaults": { "actions": [action] } } }] });
    root(&pool, "POST", "/api/dashboards/db", json!({ "dashboard": board })).await;
    let (_, _, shown) = send(&pool, "user", "/d/act", None).await;
    assert!(
        shown.contains("/d/act/action/1/0?") && shown.contains("Really?"),
        "{shown}"
    );
    let (status, _, said) = send(&pool, "user", "/d/act/action/1/0", Some("")).await;
    assert_eq!(status, 400, "{said}");
    let (status, _, said) = send(&pool, "user", "/d/act/action/1/0", Some("confirm=on")).await;
    assert!(status == 502 && said.contains("actions_allow_post_url"), "{said}");
    assert_eq!(
        send(&pool, "user", "/d/act/action/1/1", Some("confirm=on")).await.0,
        404
    );
}

#[sqlx::test]
async fn a_panel_on_a_variable_source_keeps_its_queries(pool: PgPool) {
    let targets = json!([{ "refId": "A", "expr": "up", "datasource": { "uid": "${ds}" } }]);
    let panel = json!({ "id": 1, "type": "timeseries", "datasource": { "type": "prometheus", "uid": "${ds}" },
                        "targets": targets.clone() });
    save(&pool, json!({ "uid": "v", "title": "By variable", "panels": [panel] })).await;
    let (_, _, html) = send(&pool, "superadmin", "/d/v/panel/1", None).await;
    assert!(
        html.contains("<option value=\"${ds}\" selected>${ds} (kept as it is)"),
        "{html}"
    );
    let form = "version=1&title=T&type=timeseries&source=%24%7Bds%7D&action=save";
    assert_eq!(send(&pool, "superadmin", "/d/v/panel/1", Some(form)).await.0, 303);
    assert_eq!(stored(&pool, "v").await["panels"][0]["targets"], targets);
}

#[sqlx::test]
async fn a_mixed_panel_gives_each_query_its_source(pool: PgPool) {
    for (uid, kind) in [("prom", "prometheus"), ("logs", "loki")] {
        let body = json!({ "name": uid, "uid": uid, "type": kind, "url": "http://s.test:9090" });
        assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    }
    let panel = json!({ "id": 1, "type": "timeseries" });
    save(&pool, json!({ "uid": "x", "title": "Mixed", "panels": [panel] })).await;
    let head = "version=1&title=T&type=timeseries&source=--+Mixed+--&action=save";
    let form = format!("{head}&query0=up&ds0=prom");
    assert_eq!(send(&pool, "superadmin", "/d/x/panel/1", Some(&form)).await.0, 303);
    let saved = stored(&pool, "x").await["panels"][0].clone();
    assert_eq!(
        saved["datasource"],
        json!({ "type": "datasource", "uid": "-- Mixed --" })
    );
    assert_eq!(saved["targets"][0]["datasource"]["uid"], "prom");

    let (_, _, html) = send(&pool, "superadmin", "/d/x/panel/1", None).await;
    for name in [
        "name=\"ds0\"",
        "name=\"ds1\"",
        "name=\"base0\"",
        "name=\"ref0\"",
        "name=\"remove0\"",
    ] {
        assert!(html.contains(name), "{name}: {html}");
    }

    // Add one on the other source, copy the first, rename, hide and move it last.
    let base = saved["targets"][0].to_string();
    let base: String = base.bytes().map(|b| format!("%{b:02X}")).collect();
    let head = head.replace("version=1", "version=2");
    let form = format!(
        "{head}&base0={base}&query0=up&ds0=prom&ref0=Main&order0=9&has_hide0=1&hide0=on&copy0=on&query1=%7Bapp%3D%22a%22%7D&ds1=logs"
    );
    assert_eq!(send(&pool, "superadmin", "/d/x/panel/1", Some(&form)).await.0, 303);
    let targets = stored(&pool, "x").await["panels"][0]["targets"].clone();
    let names: Vec<&str> = targets
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["refId"].as_str())
        .collect();
    assert_eq!(names.len(), 3, "{targets}");
    assert_eq!(targets[0]["refId"], "Main", "{targets}");
    assert!(
        targets[0]["hide"] == true && targets[2]["datasource"]["uid"] == "logs",
        "{targets}"
    );
}

#[sqlx::test]
async fn a_panel_borrows_another_or_asks_the_built_in_source(pool: PgPool) {
    let first = json!({ "id": 1, "type": "timeseries", "title": "Lender" });
    let second = json!({ "id": 2, "type": "timeseries" });
    save(
        &pool,
        json!({ "uid": "b", "title": "Borrow", "panels": [first, second] }),
    )
    .await;
    let head = "title=T&type=timeseries&action=save";
    let form = format!("{head}&version=1&source=--+Grafana+--&query0=&q0.queryType=randomWalk");
    assert_eq!(send(&pool, "superadmin", "/d/b/panel/1", Some(&form)).await.0, 303);
    let target = stored(&pool, "b").await["panels"][0]["targets"][0].clone();
    assert_eq!(
        (&target["queryType"], &target["datasource"]["uid"]),
        (&json!("randomWalk"), &json!("-- Grafana --"))
    );

    let form = format!("{head}&version=2&source=--+Dashboard+--&borrow=1&has_borrow_transforms=1&borrow_transforms=on");
    assert_eq!(send(&pool, "superadmin", "/d/b/panel/2", Some(&form)).await.0, 303);
    let saved = stored(&pool, "b").await["panels"][1].clone();
    assert_eq!(saved["targets"][0]["panelId"], 1, "{saved}");
    assert_eq!(saved["targets"][0]["withTransforms"], true, "{saved}");
    let (_, _, html) = send(&pool, "superadmin", "/d/b/panel/2", None).await;
    assert!(
        html.contains("<option value=\"1\" selected translate=\"no\">T</option>"),
        "{html}"
    );
}

#[sqlx::test]
async fn a_snapshot_keeps_what_was_drawn_without_queries(pool: PgPool) {
    source(&pool).await;
    let panel = json!({ "id": 1, "type": "table", "title": "Numbers",
                        "targets": [{ "refId": "A", "scenarioId": "csv_metric_values", "stringInput": "41,42" }] });
    save(&pool, json!({ "uid": "n", "title": "Now", "panels": [panel] })).await;
    let (_, _, html) = send(&pool, "superadmin", "/d/n/snapshot?from=now-1h&to=now", None).await;
    assert!(html.contains("name=\"from\" value=\"now-1h\""), "{html}");
    assert_eq!(send(&pool, "user", "/d/n/snapshot", None).await.0, 403);
    let form = "from=now-1h&to=now&title=Before+the+fix&expires=3600";
    let (status, _, html) = send(&pool, "superadmin", "/d/n/snapshot", Some(form)).await;
    assert!(
        status == 200 && html.contains("/api/snapshots-delete/"),
        "{status} {html}"
    );
    let key: String = sqlx::query_scalar("SELECT key FROM snapshot WHERE expires_at IS NOT NULL")
        .fetch_one(&pool)
        .await
        .unwrap();
    let data: Value = sqlx::query_scalar("SELECT data FROM snapshot")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!data.to_string().contains("stringInput"), "{data}");
    let (_, _, html) = send(&pool, "superadmin", &format!("/dashboard/snapshot/{key}"), None).await;
    assert!(
        html.contains("Before the fix") && html.contains("Numbers") && html.contains("42"),
        "{html}"
    );
}

#[sqlx::test]
async fn a_panel_goes_to_the_library_and_comes_back(pool: PgPool) {
    let panel = json!({ "id": 1, "type": "text", "title": "Rules" });
    save(&pool, json!({ "uid": "p", "title": "Lib", "panels": [panel] })).await;
    let form = "version=1&title=Rules&type=text&content=Be+kind&action=library";
    assert_eq!(send(&pool, "superadmin", "/d/p/panel/1", Some(form)).await.0, 303);
    let link = stored(&pool, "p").await["panels"][0]["libraryPanel"].clone();
    let uid = link["uid"].as_str().unwrap().to_owned();
    let (_, _, html) = send(&pool, "superadmin", "/d/p/panel/new", None).await;
    assert!(
        html.contains(&format!("<option value=\"{uid}\" translate=\"no\">Rules</option>")),
        "{html}"
    );
    let form = "version=2&action=unlink";
    assert_eq!(send(&pool, "superadmin", "/d/p/panel/1", Some(form)).await.0, 303);
    let saved = stored(&pool, "p").await["panels"][0].clone();
    assert!(
        saved["libraryPanel"].is_null() && saved["options"]["content"] == "Be kind",
        "{saved}"
    );
}

#[test]
fn a_table_without_times_gives_a_value_per_row() {
    let text = Values::Text(vec![Some("Books".to_owned()), None]);
    let number = |name: &str| crate::frame::Field::new(name, Values::Number(vec![Some(12.0), Some(3.0)]));
    let of = |fields, each| {
        let frames = [("A".to_owned(), Frame::new("shop", fields))];
        let series = series_of(&frames, 60_000, false, each);
        series.into_iter().map(|s| (s.name, s.points)).collect::<Vec<_>>()
    };
    let names = || crate::frame::Field::new("category", text.clone());
    assert_eq!(
        of(vec![names(), number("sales")], true),
        [
            ("Books".to_owned(), vec![(60, Some(12.0))]),
            ("sales 2".to_owned(), vec![(60, Some(3.0))])
        ]
    );
    assert_eq!(
        of(vec![names(), number("sales"), number("lost")], true)[2].0,
        "Books lost"
    );
    // Without that option the column is one series over all its rows, for the panel to reduce.
    assert_eq!(
        of(vec![names(), number("sales")], false),
        [("sales".to_owned(), vec![(59, Some(12.0)), (60, Some(3.0))])]
    );
}

#[test]
fn a_dashboard_can_delay_now_and_offer_its_own_ranges() {
    let board = json!({ "time": { "from": "now-1h", "to": "now" }, "timepicker": { "nowDelay": "1m" } });
    let when = super::when(&HashMap::new(), &board, 10_000_000, None);
    assert_eq!(when.range.to, 9_940_000);
    let listed = json!([{ "from": "now-2d", "to": "now", "display": "Two days" }, { "from": "now-1h" }]);
    let found = super::own_ranges(&listed).unwrap();
    assert_eq!(found, [("now-2d".into(), "now".into(), "Two days".into())]);
    assert!(super::own_ranges(&json!([])).is_none());
}
#[path = "fixtures_tests.rs"]
mod fixtures;

#[test]
fn a_panel_may_set_cache_time_and_compare_with_the_past() {
    let panel = json!({ "queryCachingTTL": 5000, "timeCompare": "1d", "targets": [{ "datasource": { "uid": "a" } }] });
    let (queries, _) = super::queries(&panel, None, Range { from: 0, to: 1000 });
    assert_eq!(queries[0]["queryCachingTTL"], 5000);
    assert_eq!(super::compared(&panel), Some(("1d".into(), 86_400_000)));
    let mut field = Field::new("Value", Values::Number(vec![Some(1.0)]));
    let time = Field::new("time", Values::Time(vec![Some(10)]));
    let frame = super::moved_forward(Frame::new("up", vec![time.clone(), field.clone()]), 100, "1d");
    assert!(matches!(&frame.fields[0].values, Values::Time(t) if t[0] == Some(110)));
    assert_eq!(frame.fields[1].name, "up (1d earlier)");
    field.labels.insert("job".into(), "api".into());
    let frame = super::moved_forward(Frame::new("", vec![time, field]), 100, "1d");
    assert_eq!(frame.fields[1].labels["earlier"], "1d");
}

#[sqlx::test]
async fn custom_values_are_taken_when_the_variable_says_so(pool: PgPool) {
    source(&pool).await;
    let variable = |name: &str, custom: bool| json!({ "name": name, "type": "custom", "query": "a,b", "allowCustomValue": custom });
    save(
        &pool,
        json!({ "uid": "cv", "title": "CV",
        "templating": { "list": [variable("open", true), variable("shut", false)] },
        "panels": [{ "id": 1, "type": "text", "options": { "content": "open=$open shut=$shut zone=$__timezone" } }] }),
    )
    .await;
    let (_, _, html) = send(&pool, "user", "/d/cv?var-open=zzz&var-shut=zzz", None).await;
    assert!(
        html.contains("open=zzz") && html.contains("shut=a") && html.contains("zone=browser"),
        "{html}"
    );
}

#[test]
fn a_time_takes_several_steps_and_dates_can_be_typed() {
    // Thursday 2026-12-24 09:00 UTC, 16:00 in Jakarta.
    let now = 1_798_102_800_000;
    let at = |zone, value, end| {
        let ms = Calendar::of(&json!({}), zone).instant(value, now, end).unwrap();
        DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339()
    };
    assert_eq!(at(Tz::Asia__Jakarta, "now/d+8h", false), "2026-12-24T01:00:00+00:00");
    assert_eq!(at(Tz::UTC, "now-1M/M", false), "2026-11-01T00:00:00+00:00");
    assert_eq!(at(Tz::UTC, "now-1d/d+90m", false), "2026-12-23T01:30:00+00:00");
    assert_eq!(at(Tz::UTC, "2026-12-24 07:00:30", false), "2026-12-24T07:00:30+00:00");
    assert_eq!(at(Tz::UTC, "2026-12-24", false), "2026-12-24T00:00:00+00:00");
    assert_eq!(at(Tz::UTC, "2026-12-24", true), "2026-12-24T23:59:59.999+00:00");
    let shown = |pairs: &[(&str, &str)]| {
        let params = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        when(&params, &json!({}), now, None)
    };
    assert_eq!(shown(&[("from", "13h")]).from, "now-13h");
    let around = shown(&[("time", "1000000"), ("time.window", "2000")]).range;
    assert_eq!((around.from, around.to), (999_000, 1_001_000));
}

#[sqlx::test]
async fn the_address_chooses_how_a_dashboard_is_looked_at(pool: PgPool) {
    source(&pool).await;
    save(
        &pool,
        json!({ "uid": "k", "title": "Looks", "hideControlsInKiosk": false, "panels": [
            { "id": 2, "type": "row", "title": "More", "collapsed": false, "gridPos": { "x": 0, "y": 0, "w": 24, "h": 1 } },
            panel(1, "timeseries", "Load", "1,2,3") ] }),
    )
    .await;
    let page = async |query: &str| {
        let (status, _, html) = send(&pool, "user", &format!("/d/k{query}"), None).await;
        assert_eq!(status, 200, "{html}");
        html.replace("&#38;", "&")
    };
    let html = page("").await;
    for part in [
        "data-key=\"t left\"",
        "data-key=\"t -\"",
        "data-key=\"d r\"",
        "data-key=\"d k\"",
        "data-key=\"d e\"",
        "data-key=\"d c\"",
        "data-key=\"v\"",
        "data-time-copy",
        // A drag over a chart needs both.
        "data-zoom",
        "data-span=",
        "theme=light",
        "theme=dark",
        "class=\"top\"",
        "/static/board.js",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    let html = page("?kiosk=1&fit=1").await;
    assert!(
        html.contains("class=\"fit\"") && html.contains("class=\"toolbar\""),
        "{html}"
    );
    assert!(!html.contains("class=\"top\""), "{html}");
    let html = page("?_dash.hideTimePicker=1").await;
    assert!(!html.contains("popovertarget=\"time-menu\"") && !html.contains("data-key=\"d r\""));
    let html = page("?from=1798070400000&to=1798074000000&timezone=Asia/Jakarta").await;
    assert!(html.contains("From, Asia/Jakarta"), "{html}");
    let html = page("?time=1798070400000&time.window=3600000").await;
    assert!(html.contains("data-t=\"1798068600\""), "{html}");
    let html = page("?from=now-6h&to=now&refresh=auto").await;
    assert!(
        html.contains("Refresh: automatic") && html.contains("hx-trigger=\"every "),
        "{html}"
    );

    let mut board = stored(&pool, "k").await;
    board["hideControlsInKiosk"] = json!(true);
    let exported = crate::dashboards::schema_v2::version_two(&board).to_string();
    assert!(exported.contains("\"hideControlsInKiosk\":true"), "{exported}");
    save(&pool, board).await;
    let html = page("?kiosk=1").await;
    assert!(
        html.contains("class=\"leave\"") && !html.contains("class=\"toolbar\""),
        "{html}"
    );
}

#[sqlx::test]
async fn query_variables_name_their_columns_and_parts(pool: PgPool) {
    source(&pool).await;
    let rows = json!({ "scenarioId": "csv_content", "csvContent": "name,id,zone\nWeb,w1,eu\n" }).to_string();
    save(
        &pool,
        json!({ "uid": "q", "title": "Q",
        "templating": { "list": [{ "name": "v", "type": "query", "datasource": { "uid": "test" },
            "query": { "query": rows, "meta": { "textField": "name", "valueField": "id" } } }] },
        "panels": [{ "id": 1, "type": "text", "options": { "content":
            "got=${v:raw} text=${v:text} first=${v.0} zone=${v.zone} ms=$__rate_interval_ms ns=$__namespace" } }] }),
    )
    .await;
    let (_, _, html) = send(&pool, "user", "/d/q?from=now-5m&to=now", None).await;
    assert!(
        html.contains("got=w1 text=Web first=w1 zone=eu ms=60000 ns=default"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "superadmin", "/dashboard/settings/q?tab=variables&item=0", None).await;
    assert!(
        html.contains("Where it is used") && html.contains("<li translate=\"no\">(no name)</li>"),
        "{html}"
    );
}

#[sqlx::test]
async fn a_dashboard_is_written_and_read_as_code(pool: PgPool) {
    save(&pool, json!({ "uid": "code", "title": "As code", "panels": [] })).await;
    for (schema, version) in [("v1", "v1"), ("v2", "v2")] {
        let path = format!("/dashboard/export/code?schema={schema}&format=yaml");
        let (status, _, file) = send(&pool, "superadmin", &path, None).await;
        assert_eq!(status, 200, "{file}");
        assert!(
            file.contains(&format!("apiVersion: dashboard.grafana.app/{version}")),
            "{file}"
        );
        // What was exported goes back in, as YAML.
        let form = format!("overwrite=on&json={}", encode(&file));
        let (status, to, html) = send(&pool, "superadmin", "/dashboard/import", Some(&form)).await;
        assert_eq!((status, to.as_str()), (303, "/d/code"), "{html}");

        let path = format!("/dashboard/settings/code?tab=json&schema={schema}");
        let (_, _, html) = send(&pool, "superadmin", &path, None).await;
        assert!(html.contains(&format!("dashboard.grafana.app/{version}")), "{html}");
    }
    // A file from elsewhere pasted over this dashboard does not rename it.
    let file = json!({ "apiVersion": "dashboard.grafana.app/v1", "metadata": { "name": "other" },
                       "spec": { "title": "Renamed", "panels": [] } });
    let board = stored(&pool, "code").await;
    let form = format!(
        "tab=json&version={}&json={}",
        board["version"],
        encode(&file.to_string())
    );
    let (status, _, html) = send(&pool, "superadmin", "/dashboard/settings/code", Some(&form)).await;
    assert_eq!(status, 303, "{html}");
    assert_eq!(stored(&pool, "code").await["title"], "Renamed");
}

#[sqlx::test]
async fn explore_copies_and_pastes_a_time_range_by_keys(pool: PgPool) {
    source(&pool).await;
    let (_, _, html) = send(&pool, "superadmin", "/explore", None).await;
    assert!(html.contains("data-time-copy data-key=\"t c\"") && html.contains("data-time-paste data-key=\"t v\""));
    let (_, _, script) = send(&pool, "user", "/static/board.js", None).await;
    assert!(script.contains("requestSubmit") && script.contains("data-time-paste"));
}

#[sqlx::test]
async fn a_panel_is_inspected_with_its_data(pool: PgPool) {
    source(&pool).await;
    let mut shown = panel(1, "timeseries", "Inspected", "1,2500,3");
    shown["targets"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "refId": "B", "scenarioId": "csv_metric_values", "stringInput": "7,8,9" }));
    shown["transformations"] = json!([{ "id": "limit", "options": { "limitField": 1 } }]);
    save(&pool, json!({ "uid": "in", "title": "Inspect", "panels": [shown] })).await;

    let at = "/d/in/panel/1/inspect?from=1700000000000&to=1700000600000";
    let (status, _, html) = send(&pool, "superadmin", at, None).await;
    assert_eq!(status, 200, "{html}");
    for part in [
        "Inspect a panel",
        "Time of <span translate=\"no\">A</span>",
        "Time of <span translate=\"no\">B</span>",
        "data-copy=\"raw-request\"",
        "data-copy=\"raw-answer\"",
        "file=csv",
        "excel=1",
        "Join series by time",
        "Show values as stored",
        "Show one frame",
        "through=1",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    // As the queries answered, then after the step.
    assert!(html.contains("<td>2500</td>") || html.contains("<td>2.5"), "{html}");
    let (_, _, limited) = send(&pool, "superadmin", &format!("{at}&through=1"), None).await;
    assert!(!limited.contains("<td>9</td>"), "{limited}");
    let (_, _, one) = send(&pool, "superadmin", &format!("{at}&show=1"), None).await;
    assert_eq!(one.matches("<table class=\"table\">").count(), 1, "{one}");
    let (_, _, csv) = send(
        &pool,
        "superadmin",
        &format!("{at}&file=csv&frame=joined&raw=1&excel=1"),
        None,
    )
    .await;
    assert!(csv.starts_with('\u{feff}') && csv.contains("2500"), "{csv}");
    assert_eq!(send(&pool, "user", at, None).await.0, 403);
    assert_eq!(send(&pool, "superadmin", "/d/in/panel/9/inspect", None).await.0, 404);
    let (_, _, file) = send(&pool, "superadmin", "/d/in/diagnostics?panel=1", None).await;
    let file: Value = serde_json::from_str(&file).unwrap();
    assert_eq!(file["panels"][0]["panel"]["title"], "Inspected");
    assert_eq!(file["panels"][0]["queries"][0]["refId"], "A");
}

#[sqlx::test]
async fn a_panel_query_is_saved_and_put_into_another_panel(pool: PgPool) {
    source(&pool).await;
    let first = panel(1, "timeseries", "First", "41,42");
    let second = panel(2, "timeseries", "Second", "1,2");
    save(
        &pool,
        json!({ "uid": "sq", "title": "Saved", "panels": [first, second] }),
    )
    .await;
    let keep =
        "version=1&action=save_query&source=test&type=timeseries&title=First&save_from=0&save_title=Kept%20query";
    let keep = format!("{keep}&query0=41%2C42&ref0=A&base0=A");
    let (status, _, html) = send(&pool, "superadmin", "/d/sq/panel/1", Some(&keep)).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("Kept query"), "{html}");
    let (uid,): (String,) = sqlx::query_as("SELECT uid FROM saved_query WHERE title = 'Kept query'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let insert = format!("version=1&action=insert_saved&source=test&type=timeseries&title=Second&saved={uid}");
    let (status, _, html) = send(&pool, "superadmin", "/d/sq/panel/2", Some(&insert)).await;
    assert_eq!(status, 200, "{html}");
    assert!(html.contains("name=\"ref1\""), "{html}");
    let gone = "version=1&action=insert_saved&source=test&type=timeseries&title=Second&saved=nope";
    assert_eq!(send(&pool, "superadmin", "/d/sq/panel/2", Some(gone)).await.0, 400);
}

#[sqlx::test]
async fn the_editor_previews_tables_and_styles_and_the_board_has_its_keys(pool: PgPool) {
    source(&pool).await;
    let mut first = panel(1, "timeseries", "First", "41,42");
    first["fieldConfig"] = json!({ "defaults": { "custom": { "drawStyle": "bars" } } });
    let second = panel(2, "timeseries", "Second", "1,2");
    save(
        &pool,
        json!({ "uid": "pv", "title": "Preview", "panels": [first, second] }),
    )
    .await;
    let base = "version=1&source=test&type=timeseries&title=Second&query0=1%2C2&ref0=A&base0=A";
    let post = |extra: &str| {
        let (pool, form) = (pool.clone(), format!("{base}&{extra}"));
        async move { send(&pool, "superadmin", "/d/pv/panel/2", Some(&form)).await }
    };
    let (status, _, html) = post("action=preview&preview_table=on&preview_from=now-5m&preview_to=now").await;
    assert_eq!(status, 200, "{html}");
    let preview = html
        .split("id=\"preview\"")
        .nth(1)
        .unwrap()
        .split("id=\"queries-h\"")
        .next()
        .unwrap();
    assert!(
        preview.contains("<table") && !preview.contains("line chart"),
        "{preview}"
    );
    let (_, _, html) = post("action=recommend").await;
    assert!(
        html.contains("value=\"use_stat\"") && html.contains("value=\"use_table\""),
        "{html}"
    );
    let (_, _, html) = post("action=use_table").await;
    assert!(html.contains("<option value=\"table\" selected>"), "{html}");
    for action in ["action=apply_style&preset=points", "action=copy_style&style_from=1"] {
        let (status, _, html) = post(action).await;
        assert_eq!(status, 200, "{action}: {html}");
        assert!(html.contains("Apply style") && html.contains("Copy style"), "{html}");
    }
    let (_, _, html) = send(&pool, "superadmin", "/d/pv", None).await;
    for key in ["data-key=\"e\"", "data-key=\"p e\"", "data-key=\"i\""] {
        assert!(html.contains(key), "missing {key}");
    }
    // Scripts, so their parts are looked for by name.
    assert!(include_str!("../../../static/board.js").contains("const panning = event.shiftKey"));
    let script = include_str!("../../../static/app.js");
    assert!(script.contains("const isolate = ") && script.contains("const sortLegend = "));
}
