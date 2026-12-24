//! Explore through the full router with the built-in test data source.

use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{AppState, sso, tests::call};

const ADMIN: Option<&str> = Some("superadmin");

/// GET, or POST of a form when `form` is given. Returns status, `location` and body.
async fn send(pool: &PgPool, role: &str, path: &str, form: Option<&str>) -> (u16, String, String) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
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

#[sqlx::test]
async fn a_query_runs_is_remembered_starred_and_added_to_a_dashboard(pool: PgPool) {
    let (status, _, html) = send(&pool, "superadmin", "/explore", None).await;
    assert!(status == 200 && html.contains("No source to ask yet"));
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let body = json!({ "dashboard": { "uid": "web", "title": "Web" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );

    let form = "source=demo&q=1%2C2%2C3&view=table&from=now-1h&to=now&action=run";
    let (status, location, _) = send(&pool, "superadmin", "/explore", Some(form)).await;
    assert_eq!(status, 303);
    let (_, _, html) = send(&pool, "superadmin", &location, None).await;
    assert!(html.contains("<table") && html.contains("1,2,3") && html.contains("Add to a dashboard"));

    let history = |html: &str| {
        let value = html.split("name=\"uid\" value=\"").nth(1).unwrap();
        value.split('"').next().unwrap().to_owned()
    };
    let form = format!("uid={}&action=star", history(&html));
    assert_eq!(send(&pool, "superadmin", "/explore", Some(&form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", "/explore?starred=1", None).await;
    assert!(html.contains("Starred<span"));

    let form = "source=demo&q=1%2C2%2C3&view=chart&dashboard=web&title=%3Cb%3ET&action=add";
    let (status, location, _) = send(&pool, "superadmin", "/explore", Some(form)).await;
    assert_eq!((status, location.as_str()), (303, "/d/web"));
    let saved = call(&pool, "GET", "/api/dashboards/uid/web", ADMIN, None).await.1;
    assert_eq!(saved["dashboard"]["panels"][0]["targets"][0]["stringInput"], "1,2,3");
}

#[sqlx::test]
async fn a_viewer_may_look_but_not_add_to_a_dashboard(pool: PgPool) {
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let body = json!({ "dashboard": { "uid": "web", "title": "Web" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );
    let (_, _, html) = send(&pool, "user", "/explore?source=demo&q=%3Ci%3E", None).await;
    assert!(!html.contains("Add to a dashboard") && !html.contains("<i>"));
    let form = "source=demo&q=1&dashboard=web&action=add";
    assert_eq!(send(&pool, "user", "/explore", Some(form)).await.0, 403);
    let saved: Value = call(&pool, "GET", "/api/dashboards/uid/web", ADMIN, None).await.1;
    assert!(saved["dashboard"]["panels"].as_array().is_none_or(Vec::is_empty));
}

#[sqlx::test]
async fn metric_names_of_a_source_link_into_explore(pool: PgPool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let names = axum::Router::new().fallback(|| async { r#"{"status":"success","data":["up","<b>x","go_info"]}"# });
    tokio::spawn(async move { axum::serve(listener, names).await });
    let body = json!({ "name": "P", "uid": "p", "type": "prometheus", "url": url });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);

    let (status, _, html) = send(&pool, "user", "/explore/metrics", None).await;
    assert!(
        status == 200 && html.contains("go_info") && !html.contains("<b>x"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "user", "/explore/metrics?source=p&filter=UP", None).await;
    assert!(html.contains("q=up") && !html.contains("go_info"), "{html}");
}

#[sqlx::test]
async fn only_a_superadmin_gets_the_support_bundle(pool: PgPool) {
    let path = "/admin/server/support-bundle";
    assert_eq!(send(&pool, "user", path, None).await.0, 403);
    let (status, _, body) = send(&pool, "superadmin", path, None).await;
    assert!(status == 200 && body.contains("\"statistics\""), "{body}");
}
