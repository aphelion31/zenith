//! Scopes through the full router, against a Prometheus that writes down its queries.

use std::sync::{Arc, Mutex};

use serde_json::json;
use sqlx::PgPool;

use crate::{
    tests::call,
    ui::dashboards::tests::{save, send},
};

const ADMIN: Option<&str> = Some("superadmin");

#[sqlx::test]
async fn a_scope_narrows_dashboards_and_explore(pool: PgPool) {
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = asked.clone();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: String| {
        log.lock().unwrap().push(format!("{uri} {body}"));
        async { r#"{"status":"success","data":{"resultType":"matrix","result":[]}}"# }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let source = json!({ "name": "P", "uid": "p", "type": "prometheus", "url": url });
    assert_eq!(
        call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await.0,
        200
    );
    let panel = json!({ "id": 1, "type": "timeseries", "datasource": { "uid": "p" },
        "targets": [{ "refId": "A", "expr": "sum(up)" }] });
    save(&pool, json!({ "uid": "b", "title": "Board", "panels": [panel] })).await;
    let (_, _, html) = send(&pool, "user", "/d/b", None).await;
    assert!(!html.contains("Scopes"), "nothing to choose before there is a scope");

    let form = "title=Jakarta&section=Region&filters=region%3Djkt%0D%0A&dashboard=b";
    assert_eq!(send(&pool, "user", "/scopes", Some(form)).await.0, 403);
    let wrong = "title=Jakarta&filters=region";
    let (status, _, html) = send(&pool, "superadmin", "/scopes", Some(wrong)).await;
    assert!(status == 400 && html.contains("label=value"), "{html}");
    let (status, page, _) = send(&pool, "superadmin", "/scopes", Some(form)).await;
    assert_eq!(status, 303);
    let uid = page.rsplit('/').next().unwrap().to_owned();

    let (_, _, html) = send(&pool, "user", &page, None).await;
    let link = format!("var-scopes={uid}\"");
    assert!(html.contains(&link) && !html.contains("Change this scope"), "{html}");
    let within = async |path: String| {
        asked.lock().unwrap().clear();
        let (status, _, html) = send(&pool, "user", &path, None).await;
        assert_eq!(status, 200, "{html}");
        let asked = asked.lock().unwrap().join("\n");
        // Whichever way the query travels, in the address or in a form.
        (
            html,
            asked.contains("region%3D%22jkt%22") || asked.contains("region=%22jkt%22"),
        )
    };
    let (html, narrowed) = within(format!("/d/b?var-scopes={uid}")).await;
    assert!(narrowed && html.contains("Region: Jakarta"), "{html}");
    assert!(!within("/d/b".into()).await.1);
    let (html, narrowed) = within(format!("/explore?source=p&q=up&scope={uid}")).await;
    assert!(narrowed && html.contains(">up</textarea>"), "{html}");

    assert!(within(format!("/explore/metrics?source=p&scope={uid}")).await.1);

    let change = format!("{form}&default=on&links=Runbook+%7C+https%3A%2F%2Fexample.com%2Frun");
    assert_eq!(send(&pool, "superadmin", &page, Some(&change)).await.0, 303);
    assert!(within("/d/b".into()).await.1, "the default applies where nobody chose");
    let (_, _, html) = send(&pool, "user", &page, None).await;
    assert!(html.contains(r#"href="https://example.com/run""#), "{html}");
    let script = format!("{form}&links=javascript%3Aalert(1)");
    assert_eq!(send(&pool, "superadmin", &page, Some(&script)).await.0, 400);

    let (_, found) = call(&pool, "GET", "/api/scopes", Some("user"), None).await;
    assert_eq!(found[0]["filters"], json!(["region=jkt"]));
    let path = format!("/api/scopes/{uid}");
    let new = json!({ "title": "Java", "filters": ["region=~jkt|sub"] });
    assert_eq!(call(&pool, "PUT", &path, Some("user"), Some(new.clone())).await.0, 403);
    assert_eq!(call(&pool, "PUT", &path, ADMIN, Some(new)).await.1["title"], "Java");
    let double = json!({ "uid": uid, "title": "Again" });
    assert_eq!(call(&pool, "POST", "/api/scopes", ADMIN, Some(double)).await.0, 409);
    assert_eq!(
        send(&pool, "superadmin", &page, Some("action=delete&confirm=on"))
            .await
            .0,
        303
    );
    assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 404);
}
