//! Content pages through the full router, forms posted without script.

use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{AppState, sso, tests::call};

/// GET, or POST of a form when `form` is given. Returns status, `location` and body.
pub(crate) async fn send(pool: &PgPool, role: &str, path: &str, form: Option<&str>) -> (u16, String, String) {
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

async fn board(pool: &PgPool, uid: &str, title: &str) {
    let body = json!({ "dashboard": { "uid": uid, "title": title, "tags": ["wall"] } });
    assert_eq!(call(pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0, 200);
}

#[sqlx::test]
async fn profile_saves_preferences_and_switches_org_without_script(pool: PgPool) {
    let (status, _, html) = send(&pool, "superadmin", "/profile", None).await;
    assert!(status == 200 && html.contains("superadmin@example.com"));
    let form = "theme=dark&timezone=utc&weekStart=&home=&homeTab=starred";
    assert_eq!(send(&pool, "superadmin", "/profile", Some(form)).await.0, 303);
    let source = json!({ "name": "Demo", "type": "testdata" });
    assert_eq!(
        call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await.0,
        200
    );
    let (_, _, explore) = send(&pool, "superadmin", "/explore", None).await;
    assert!(explore.contains("Nothing starred yet"));
    let (_, _, explore) = send(&pool, "superadmin", "/explore?starred=0", None).await;
    assert!(explore.contains("Queries you run appear here"));
    let made = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
        .await
        .1;
    let form = format!("org={}&action=org", made["orgId"]);
    assert_eq!(send(&pool, "superadmin", "/profile", Some(&form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", "/profile", None).await;
    assert!(html.contains("Switch<span class=\"sr-only\"> to Main"), "{html}");
    let (status, _, _) = send(&pool, "user", "/profile", Some(&form)).await;
    assert_eq!(status, 404);
}

#[sqlx::test]
async fn a_playlist_is_made_played_and_deleted(pool: PgPool) {
    board(&pool, "one", "<b>One").await;
    board(&pool, "two", "Two").await;
    let form = "name=Wall&interval=30s&items=one%0D%0Atag%3Awall";
    assert_eq!(send(&pool, "superadmin", "/playlists", Some(form)).await.0, 303);
    let found = call(&pool, "GET", "/api/playlists", ADMIN, None).await.1;
    let path = format!("/playlists/{}", found[0]["uid"].as_str().unwrap());
    let (_, _, html) = send(&pool, "user", &format!("{path}/play?at=1"), None).await;
    assert!(html.contains("content=\"30;url=") && html.contains("?at=2") && !html.contains("<b>"));
    // The choices go along, a frame has no menu of its own, and a pause stops the clock.
    let (_, _, html) = send(&pool, "user", &format!("{path}/play?kiosk=1&fit=1&paused=1"), None).await;
    let html = html.replace("&#38;", "&");
    for part in [
        "src=\"/d/one?kiosk=1&fit=1&_dash.hideTimePicker=1&_dash.hideVariables=1&_dash.hideLinks=1\"",
        "/play?at=0&kiosk=1&fit=1\" data-key=\"space\"",
        "href=\"/d/one\" data-key=\"esc\"",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    assert!(
        !html.contains("http-equiv=\"refresh\"") && !html.contains("class=\"top\""),
        "{html}"
    );
    let form = "action=save&name=Wall&interval=30s&items=one%3B%2090s%0D%0Atwo";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "user", &format!("{path}/play?at=0"), None).await;
    assert!(
        html.contains("content=\"90;url=") && html.contains("src=\"/d/one?kiosk=1\""),
        "{html}"
    );
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(html.contains(">one; 90s\ntwo</textarea>"), "{html}");
    let wrong = "action=save&name=Wall&interval=30s&items=one%3B%20soon";
    assert_eq!(send(&pool, "superadmin", &path, Some(wrong)).await.0, 400);
    let form = "name=Wall&interval=30s&items=one%0D%0Atag%3Awall";
    assert_eq!(
        send(&pool, "user", &path, Some("action=delete&confirm=on")).await.0,
        403
    );
    assert_eq!(send(&pool, "user", "/playlists", Some(form)).await.0, 403);
    // A custom role gives a Viewer this one playlist, then all of them.
    let user = call(&pool, "GET", "/api/user", Some("user"), None).await.1["id"].clone();
    let uid = found[0]["uid"].as_str().unwrap();
    for (name, scope, all) in [
        ("one", format!("playlists:uid:{uid}"), 403),
        ("all", "playlists:*".to_owned(), 303),
    ] {
        let role =
            json!({ "name": name, "uid": name, "permissions": [{ "action": "playlists:write", "scope": scope }] });
        assert_eq!(
            call(&pool, "POST", "/api/access-control/roles", ADMIN, Some(role))
                .await
                .0,
            200
        );
        let roles = format!("/api/access-control/users/{user}/roles");
        assert_eq!(
            call(&pool, "POST", &roles, ADMIN, Some(json!({ "roleUid": name })))
                .await
                .0,
            200
        );
        let change = "name=Hall&interval=1m&items=two&action=save";
        assert_eq!(send(&pool, "user", &path, Some(change)).await.0, 303);
        assert!(send(&pool, "user", &path, None).await.2.contains("value=\"save\""));
        assert_eq!(send(&pool, "user", "/playlists", Some(form)).await.0, all);
    }
    assert_eq!(
        send(&pool, "superadmin", &path, Some("action=delete&confirm=on"))
            .await
            .0,
        303
    );
}

#[sqlx::test]
async fn a_dashboard_is_imported_and_made_public(pool: PgPool) {
    assert_eq!(send(&pool, "user", "/dashboard/import", None).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", "/dashboard/import", Some("json=nope")).await;
    assert!(status == 400 && html.contains("not a dashboard"));
    let (status, location, _) = send(
        &pool,
        "superadmin",
        "/dashboard/import",
        Some("json=%7B%22uid%22%3A%22imp%22%2C%22title%22%3A%22In%22%7D"),
    )
    .await;
    assert_eq!((status, location.as_str()), (303, "/d/imp"));

    let form = "dashboard=imp&action=add";
    assert_eq!(send(&pool, "user", "/dashboards/shared", Some(form)).await.0, 403);
    assert_eq!(send(&pool, "superadmin", "/dashboards/shared", Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", "/dashboards/shared", None).await;
    assert!(html.contains("Open to anyone") && html.contains("value=\"disable\""));
    // Deleting a link asks first.
    let link = call(&pool, "GET", "/api/dashboards/uid/imp/public-dashboards", ADMIN, None)
        .await
        .1;
    let form = format!("dashboard=imp&action=delete&uid={}", link["uid"].as_str().unwrap());
    let (status, _, html) = send(&pool, "superadmin", "/dashboards/shared", Some(&form)).await;
    assert!(status == 400 && html.contains("Tick the box"), "{html}");
    let form = format!("{form}&confirm=on");
    assert_eq!(
        send(&pool, "superadmin", "/dashboards/shared", Some(&form)).await.0,
        303
    );
}

#[sqlx::test]
async fn a_deleted_dashboard_is_listed_and_restored_without_script(pool: PgPool) {
    board(&pool, "one", "<i>One").await;
    assert_eq!(
        call(&pool, "DELETE", "/api/dashboards/uid/one", ADMIN, None).await.0,
        200
    );
    let path = "/dashboard/recently-deleted";
    assert_eq!(send(&pool, "user", path, None).await.0, 403);
    let (_, _, html) = send(&pool, "superadmin", path, None).await;
    assert!(html.contains("value=\"restore\"") && !html.contains("<i>"));
    let form = "uid=one&action=delete";
    assert_eq!(send(&pool, "superadmin", path, Some(form)).await.0, 400);
    let (status, to, _) = send(&pool, "superadmin", path, Some("uid=one&action=restore")).await;
    assert!(status == 303 && to.ends_with("/d/one"), "{to}");
    let (_, _, html) = send(&pool, "superadmin", path, None).await;
    assert!(html.contains("Nothing here"));
}

#[sqlx::test]
async fn snapshots_and_library_panels_are_listed_and_deleted(pool: PgPool) {
    let (_, _, html) = send(&pool, "user", "/dashboard/snapshots", None).await;
    assert!(html.contains("No snapshots yet"));
    let body = json!({ "name": "<i>Then", "dashboard": { "title": "Then" } });
    let made = call(&pool, "POST", "/api/snapshots", ADMIN, Some(body)).await.1;
    let path = format!("/dashboard/snapshot/{}", made["key"].as_str().unwrap());
    let (_, _, html) = send(&pool, "user", "/dashboard/snapshots", None).await;
    assert!(html.contains(&path) && !html.contains("<i>"));
    assert_eq!(send(&pool, "user", &path, Some("confirm=on")).await.0, 403);
    assert_eq!(send(&pool, "superadmin", &path, Some("confirm=on")).await.0, 303);

    let body = json!({ "name": "Shared", "kind": 1, "uid": "lib", "model": {} });
    assert_eq!(
        call(&pool, "POST", "/api/library-elements", ADMIN, Some(body)).await.0,
        200
    );
    let form = "uid=lib&version=1&name=Renamed&action=save";
    assert_eq!(send(&pool, "superadmin", "/library-panels", Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "user", "/library-panels", None).await;
    assert!(html.contains("Renamed") && !html.contains("name=\"uid\""));
    let (_, _, html) = send(&pool, "user", "/library-panels?folder=elsewhere", None).await;
    assert!(!html.contains("Renamed"));
    let form = "uid=lib&action=delete&confirm=on";
    assert_eq!(send(&pool, "superadmin", "/library-panels", Some(form)).await.0, 303);
}

#[sqlx::test]
async fn a_person_sees_only_the_mail_sent_to_them(pool: PgPool) {
    send(&pool, "user", "/profile", None).await;
    sqlx::query(
        "INSERT INTO contact_point (org_id, uid, name, kind, settings, secrets, disable_resolve) VALUES
            (1, 'mine', 'ops', 'email', '{\"addresses\": \"x@example.com; User@example.com\"}', '', false),
            (1, 'other', 'db', 'email', '{\"addresses\": \"superuser@example.com\"}', '', false)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error) VALUES
            (1, now(), 'ops', 'mine', 'firing', '[{\"labels\": {\"alertname\": \"Disk full\"}}]', ''),
            (1, now(), 'db', 'other', 'firing', '[{\"labels\": {\"alertname\": \"Replica late\"}}]', '')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (status, _, html) = send(&pool, "user", "/profile/notifications", None).await;
    assert!(status == 200 && html.contains("Disk full"), "{html}");
    assert!(!html.contains("Replica late"), "{html}");
}

#[sqlx::test]
async fn the_public_links_list_points_to_the_page(pool: PgPool) {
    board(&pool, "d1", "Wall").await;
    let path = "/api/dashboards/uid/d1/public-dashboards";
    let link = call(&pool, "POST", path, ADMIN, Some(json!({ "isEnabled": true })))
        .await
        .1;
    let (_, _, html) = send(&pool, "superadmin", "/dashboards/shared", None).await;
    let page = format!("href=\"/public-dashboards/{}\"", link["accessToken"].as_str().unwrap());
    assert!(html.contains(&page), "{html}");
}
