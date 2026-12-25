//! Browsing, use counts, public links, library uses and the catalogue through the full router.

use axum::{Router, routing::get};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{tests::call, ui::library::tests::send};

const ADMIN: Option<&str> = Some("superadmin");

async fn made(pool: &PgPool, path: &str, body: Value) -> Value {
    let (status, found) = call(pool, "POST", path, ADMIN, Some(body)).await;
    assert_eq!(status, 200, "{path}: {found}");
    found
}

async fn board(pool: &PgPool, uid: &str, title: &str, folder: &str, panels: Value) {
    let body = json!({ "folderUid": folder, "dashboard": { "uid": uid, "title": title, "panels": panels } });
    made(pool, "/api/dashboards/db", body).await;
}

async fn number(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[sqlx::test]
async fn what_is_shared_shows_and_many_move_or_go_at_once(pool: PgPool) {
    made(&pool, "/api/folders", json!({ "uid": "shut", "title": "Shut" })).await;
    made(&pool, "/api/folders", json!({ "uid": "ours", "title": "Ours" })).await;
    board(&pool, "lent", "Lent board", "shut", json!([])).await;
    board(&pool, "two", "Second", "", json!([])).await;
    let user = call(&pool, "GET", "/api/user", Some("user"), None).await.1["id"].clone();
    let team = made(&pool, "/api/teams", json!({ "name": "ops" })).await["teamId"].clone();
    made(&pool, &format!("/api/teams/{team}/members"), json!({ "userId": user })).await;
    let closed = json!({ "items": [{ "role": "Editor", "permission": 2 }] });
    made(&pool, "/api/folders/shut/permissions", closed).await;
    let ours = json!({ "items": [{ "teamId": team, "permission": 1 }] });
    made(&pool, "/api/folders/ours/permissions", ours).await;
    let lent = json!({ "items": [{ "userId": user, "permission": 1 }] });
    made(&pool, "/api/dashboards/uid/lent/permissions", lent).await;

    let (_, _, html) = send(&pool, "user", "/dashboards", None).await;
    assert!(html.contains("Shared with me") && html.contains("/d/lent"), "{html}");
    assert!(html.contains("Folders of my teams") && html.contains("/dashboards/f/ours"));
    assert!(!html.contains("id=\"bulk\""));
    let (_, _, html) = send(&pool, "superadmin", "/dashboards", None).await;
    assert!(html.contains("id=\"bulk\"") && html.contains("value=\"two/Second\""));

    let form = "action=move&to=ours&board=two%2FSecond&board=gone%2FGone";
    assert_eq!(send(&pool, "user", "/dashboards/bulk", Some(form)).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", "/dashboards/bulk", Some(form)).await;
    assert!(
        status == 200 && html.contains("Changed: 1") && html.contains("Gone"),
        "{html}"
    );
    let found = call(&pool, "GET", "/api/dashboards/uid/two", ADMIN, None).await.1;
    assert_eq!(found["meta"]["folderUid"], "ours");

    let form = "action=delete&board=two%2FSecond&folder=shut%2FShut";
    assert_eq!(send(&pool, "superadmin", "/dashboards/bulk", Some(form)).await.0, 400);
    // The folder still holds a dashboard, so only that one is refused.
    let form = format!("{form}&confirm=yes");
    let (status, _, html) = send(&pool, "superadmin", "/dashboards/bulk", Some(&form)).await;
    assert!(
        status == 200 && html.contains("Changed: 1") && html.contains("Shut"),
        "{html}"
    );
    let form = "action=delete&confirm=yes&board=lent%2FLent&folder=shut%2FShut";
    assert_eq!(send(&pool, "superadmin", "/dashboards/bulk", Some(form)).await.0, 303);
    assert_eq!(number(&pool, "SELECT count(*) FROM dashboard").await, 0);
}

#[sqlx::test]
async fn use_of_dashboards_and_data_sources_is_counted_and_shown(pool: PgPool) {
    let demo = json!({ "name": "Demo", "uid": "td", "type": "testdata" });
    made(&pool, "/api/datasources", demo).await;
    let dead = json!({ "name": "Dead", "uid": "dead", "type": "prometheus", "access": "proxy",
                       "url": "http://127.0.0.1:1" });
    made(&pool, "/api/datasources", dead).await;
    let query = |uid: &str| json!({ "queries": [{ "refId": "A", "datasource": { "uid": uid }, "expr": "up" }] });
    let _ = call(&pool, "POST", "/api/ds/query", ADMIN, Some(query("td"))).await;
    let _ = call(&pool, "POST", "/api/ds/query", ADMIN, Some(query("dead"))).await;
    let failed = "SELECT sum(errors)::bigint FROM data_source_usage WHERE source_uid = 'dead'";
    assert_eq!(number(&pool, failed).await, 1);
    let ran = "SELECT sum(queries)::bigint FROM data_source_usage WHERE source_uid = 'td'";
    assert_eq!(number(&pool, ran).await, 1);
    let (status, _, html) = send(&pool, "superadmin", "/datasource-usage", None).await;
    assert!(
        status == 200 && html.contains("Demo") && html.contains("Dead"),
        "{html}"
    );
    assert_eq!(send(&pool, "user", "/datasource-usage", None).await.0, 403);

    board(&pool, "one", "One", "", json!([])).await;
    let (_, _, html) = send(&pool, "superadmin", "/d/one", None).await;
    assert!(html.contains("/dashboard/insights/one"));
    let (status, _, html) = send(&pool, "superadmin", "/dashboard/insights/one", None).await;
    assert!(status == 200 && html.contains("Panels with errors"), "{html}");
    assert!(
        html.contains("Who looked lately") && html.contains("Looking now"),
        "{html}"
    );
    let (status, _, html) = send(&pool, "user", "/dashboard/insights/one", None).await;
    assert!(status == 200 && !html.contains("Who looked lately"), "{html}");

    let (status, found) = call(&pool, "GET", "/api/dashboards/uid/one/insights", ADMIN, None).await;
    assert_eq!(status, 200);
    assert!(found["people"][0]["now"].as_bool().unwrap(), "{found}");
    let (status, found) = call(&pool, "GET", "/api/datasources/uid/dead/usage", ADMIN, None).await;
    assert_eq!((status.as_u16(), found["errorsToday"].as_i64()), (200, Some(1)));
}

#[sqlx::test]
async fn invited_people_and_visits_are_listed_and_access_is_taken_back(pool: PgPool) {
    board(&pool, "one", "One", "", json!([])).await;
    let path = "/api/dashboards/uid/one/public-dashboards";
    let link = made(&pool, path, json!({ "isEnabled": true })).await;
    let (uid, token) = (link["uid"].as_str().unwrap(), link["accessToken"].as_str().unwrap());
    let open = format!("/public-dashboards/{token}");
    assert_eq!(send(&pool, "user", &open, None).await.0, 200);
    let settings = json!({ "share": "email", "recipients": ["a@example.com", "b@example.com"] });
    let change = format!("{path}/{uid}");
    assert_eq!(call(&pool, "PATCH", &change, ADMIN, Some(settings)).await.0, 200);
    sqlx::query(
        "INSERT INTO public_dashboard_key (hash, org_id, link_uid, email, session, expires_at)
         SELECT $1, org_id, uid, 'a@example.com', true, now() + interval '1 day' FROM public_dashboard",
    )
    .bind(crate::session::token_hash("k"))
    .execute(&pool)
    .await
    .unwrap();
    super::seen(&pool, token, "k").await;

    let (_, _, html) = send(&pool, "superadmin", "/dashboards/shared", None).await;
    assert!(html.contains("Visits in 30 days: 2"), "{html}");
    assert!(
        html.contains("a@example.com") && html.contains("Has not opened it"),
        "{html}"
    );
    assert_eq!(
        number(&pool, "SELECT count(last_seen_at) FROM public_dashboard_email").await,
        1
    );

    let form = |action: &str, email: &str| format!("dashboard=one&uid={uid}&email={email}&action={action}");
    let post = |role: &'static str, form: String| {
        let pool = pool.clone();
        async move { send(&pool, role, "/dashboards/shared", Some(&form)).await.0 }
    };
    assert_eq!(post("superadmin", form("again", "b%40example.com")).await, 303);
    assert_eq!(post("superadmin", form("again", "c%40example.com")).await, 404);
    assert_eq!(post("user", form("revoke", "a%40example.com")).await, 403);
    assert_eq!(post("superadmin", form("revoke", "a%40example.com")).await, 303);
    assert_eq!(number(&pool, "SELECT count(*) FROM public_dashboard_email").await, 1);
    let sessions = "SELECT count(*) FROM public_dashboard_key WHERE session";
    assert_eq!(number(&pool, sessions).await, 0);
}

#[sqlx::test]
async fn a_library_panel_shows_where_it_is_used(pool: PgPool) {
    let element = json!({ "uid": "lp", "name": "Shared one", "kind": 1, "model": { "type": "text" } });
    made(&pool, "/api/library-elements", element).await;
    let panels = json!([{ "id": 1, "libraryPanel": { "uid": "lp", "name": "Shared one" } }]);
    board(&pool, "one", "Uses it", "", panels).await;
    let (_, _, html) = send(&pool, "user", "/library-panels/lp", None).await;
    assert!(html.contains("Shared one") && html.contains("Uses it"), "{html}");
    let (_, _, html) = send(&pool, "user", "/library-panels", None).await;
    assert!(html.contains("/library-panels/lp"));
    assert_eq!(send(&pool, "user", "/library-panels/none", None).await.0, 404);
}

async fn setting(pool: &PgPool, key: &str, value: &str) {
    sqlx::query(
        "INSERT INTO server_setting (key, value) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test]
async fn a_dashboard_comes_from_the_catalogue_only_when_asked_and_allowed(pool: PgPool) {
    let catalogue = Router::new().route(
        "/api/dashboards/7/revisions/latest/download",
        get(|| async { r#"{"title":"From afar","panels":[]}"# }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, catalogue).await });
    setting(&pool, "dashboards.catalogue_url", &address).await;

    let path = "/dashboard/import/catalogue";
    let form = "catalogue=https%3A%2F%2Fexample.com%2Fdashboards%2F7-some-name";
    let (status, _, html) = send(&pool, "superadmin", path, Some(form)).await;
    assert!(status == 200 && html.contains("From afar"), "{html}");
    assert_eq!(send(&pool, "user", path, Some("catalogue=7")).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", path, Some("catalogue=seven")).await;
    assert!(status == 400 && html.contains("Give the number"), "{html}");
    setting(&pool, "dashboards.catalogue_url", "http://127.0.0.1:1").await;
    let (_, _, html) = send(&pool, "superadmin", path, Some("catalogue=7")).await;
    assert!(html.contains("could not be reached"), "{html}");
    setting(&pool, "dashboards.catalogue_import", "false").await;
    let (_, _, html) = send(&pool, "superadmin", path, Some("catalogue=7")).await;
    assert!(html.contains("switched off"), "{html}");
}

#[test]
fn a_catalogue_number_is_read_from_a_number_or_an_address() {
    assert_eq!(super::catalogue_id(" 1860 "), Some(1860));
    assert_eq!(
        super::catalogue_id("https://example.com/grafana/dashboards/1860-node/"),
        Some(1860)
    );
    assert_eq!(super::catalogue_id("1860abc"), None);
    assert_eq!(super::catalogue_id("node"), None);
}
