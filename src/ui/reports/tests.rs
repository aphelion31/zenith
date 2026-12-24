//! The report pages through the full router, forms posted without script.

use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{AppState, sso, tests::call};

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

const ADMIN: Option<&str> = Some("superadmin");

#[sqlx::test]
async fn a_report_is_made_scheduled_changed_and_deleted_without_script(pool: PgPool) {
    let body = json!({ "dashboard": { "uid": "one", "title": "One" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );
    assert_eq!(send(&pool, "user", "/reports", None).await.0, 403);

    let form = "name=%3Cb%3EWeekly&dashboard=one&recipients=ops%40example.com&format=csv\
                &frequency=daily&start=2030-01-02T08%3A00&time_zone=Asia%2FJakarta";
    assert_eq!(send(&pool, "superadmin", "/reports", Some(form)).await.0, 303);
    let found = call(&pool, "GET", "/api/reports", ADMIN, None).await.1;
    assert_eq!(found[0]["schedule"]["startDate"], "2030-01-02T01:00:00Z");
    let path = format!("/reports/{}", found[0]["id"]);
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(
        html.contains("value=\"2030-01-02T08:00\"") && !html.contains("<b>"),
        "{html}"
    );

    let (status, _, html) = send(&pool, "superadmin", "/reports", Some("name=Empty")).await;
    assert!(status == 400 && html.contains("value=\"Empty\""));
    let form = "name=Renamed&dashboard=one&paused=on";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", "/reports", None).await;
    assert!(html.contains("Renamed") && html.contains("Paused"));
    // No mail server is set up here, so sending is refused and said so.
    let (status, _, html) = send(&pool, "superadmin", &path, Some("action=send")).await;
    assert!(status >= 400 && html.contains("role=\"alert\""));
    let form = "action=delete&confirm=on";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
}

#[sqlx::test]
async fn editing_keeps_what_the_form_does_not_show(pool: PgPool) {
    let body = json!({ "dashboard": { "uid": "one", "title": "One" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );
    let range = json!({ "from": "now-1h", "to": "now" });
    let body = json!({ "name": "Weekly", "formats": ["image"],
        "dashboards": [{ "dashboard": { "uid": "one" }, "timeRange": range }] });
    let made = call(&pool, "POST", "/api/reports", ADMIN, Some(body)).await.1;
    let api = format!("/api/reports/{}", made["id"]);
    let path = format!("/reports/{}", made["id"]);

    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(
        html.contains("value=\"image\" checked") && !html.contains("value=\"pdf\" checked"),
        "{html}"
    );
    let form = "name=Renamed&dashboard=one";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let found = call(&pool, "GET", &api, ADMIN, None).await.1;
    assert_eq!(found["dashboards"][0]["timeRange"], range);

    let form = "name=Renamed&dashboard=one&vars-one=var-env%3Dprod%26env%3Da%2526b";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let found = call(&pool, "GET", &api, ADMIN, None).await.1;
    assert_eq!(
        found["dashboards"][0]["reportVariables"],
        json!({ "env": ["prod", "a&b"] })
    );
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(
        html.contains("value=\"env=prod&") && html.contains("env=a%26b\""),
        "{html}"
    );

    // A refused edit shows what was typed, not what is stored.
    let (status, _, html) = send(&pool, "superadmin", &path, Some("name=Typed&start=2030-01-02T08%3A00")).await;
    assert!(status == 400 && html.contains("value=\"Typed\""), "{html}");
    let form = "name=Typed&dashboard=one&time_zone=Mars";
    let (status, _, html) = send(&pool, "superadmin", &path, Some(form)).await;
    assert!(status == 400 && html.contains("value=\"Mars\""), "{html}");

    // A stored dashboard that is gone stays ticked, so saving cannot drop it unseen.
    assert_eq!(
        call(&pool, "DELETE", "/api/dashboards/uid/one", ADMIN, None).await.0,
        200
    );
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(html.contains("value=\"one\" checked"), "{html}");
}
