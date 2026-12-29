//! The checks the advisor page read, through the full router.

use serde_json::json;
use sqlx::PgPool;

use crate::tests::call;

const ADMIN: Option<&str> = Some("superadmin");

#[sqlx::test]
async fn the_advisor_finds_what_is_broken_and_links_to_it(pool: PgPool) {
    let api = async |path: &str, body: serde_json::Value| {
        let (status, reply) = call(&pool, "POST", path, ADMIN, Some(body)).await;
        assert!(status < 300, "{path} {reply}");
        reply
    };
    let source = json!({ "name": "Good", "uid": "good", "type": "testdata" });
    api("/api/datasources", source).await;

    let source = json!({ "name": "Gone <b>", "uid": "gone", "type": "prometheus", "url": "http://127.0.0.1:1" });
    api("/api/datasources", source).await;
    let panel = |source: &str| json!({ "type": "stat", "datasource": { "uid": source } });
    let row = json!({ "type": "row", "panels": [panel("lost"), panel("${ds}"), panel("-- Mixed --"), panel("good")] });
    let board = json!({ "uid": "b", "title": "Board", "panels": [row] });
    api("/api/dashboards/db", json!({ "dashboard": board })).await;
    let account = api("/api/serviceaccounts", json!({ "name": "robot", "role": "Viewer" })).await["id"].clone();
    api(
        &format!("/api/serviceaccounts/{account}/tokens"),
        json!({ "name": "old" }),
    )
    .await;
    sqlx::query("UPDATE service_token SET created_at = now() - interval '91 days'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error) VALUES
         (1, now() - interval '2 hours', 'Mended', 'email', 'firing', '[]', 'refused'),
         (1, now(), 'Mended', 'email', 'firing', '[]', ''), (1, now(), 'Chat', 'slack', 'firing', '[]', 'no_team')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let (status, found) = call(&pool, "GET", "/api/advisor/checks", ADMIN, None).await;
    assert_eq!(status, 200, "{found}");
    let of = |id: &str| {
        let check = found.as_array().unwrap().iter().find(|c| c["id"] == id).unwrap();
        check["findings"].clone()
    };
    assert_eq!(of("datasources").as_array().unwrap().len(), 1, "{found}");
    assert_eq!(of("datasources")[0]["link"], "/sources/edit/gone");
    assert_eq!(of("dashboards")[0]["why"], "Data source lost does not exist");
    assert_eq!(of("contacts").as_array().unwrap().len(), 1, "{found}");
    assert_eq!(of("contacts")[0]["why"], "no_team");
    assert_eq!(of("tokens")[0]["what"], "robot: old");
    assert_eq!(of("rules"), json!([]));

    assert_eq!(
        call(&pool, "GET", "/api/advisor/checks", Some("user"), None).await.0,
        403
    );
}
