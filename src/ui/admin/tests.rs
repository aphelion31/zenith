//! Org administration pages through the full router, forms posted without script.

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
async fn people_are_added_given_roles_and_removed(pool: PgPool) {
    send(&pool, "user", "/", None).await;
    let (status, _, html) = send(&pool, "superadmin", "/admin/users", None).await;
    assert!(status == 200 && html.contains("user@example.com") && html.contains("value=\"add\""));
    let id = call(&pool, "GET", "/api/org/users?query=user%40", ADMIN, None).await.1[0]["userId"].clone();
    let form = format!("id={id}&role=Editor&action=role");
    assert_eq!(send(&pool, "superadmin", "/admin/users", Some(&form)).await.0, 303);
    let found = call(&pool, "GET", "/api/org/users?query=user%40", ADMIN, None).await.1;
    assert_eq!(found[0]["role"], "Editor");
    let form = format!("id={id}&action=remove");
    assert_eq!(send(&pool, "superadmin", "/admin/users", Some(&form)).await.0, 303);
    let form = "email=user%40example.com&role=Viewer&action=add";
    assert_eq!(send(&pool, "superadmin", "/admin/users", Some(form)).await.0, 303);
    let form = "email=nobody%40example.com&role=Viewer&action=add";
    let (status, _, html) = send(&pool, "superadmin", "/admin/users", Some(form)).await;
    assert!(status == 404 && html.contains("User not found"));
}

#[sqlx::test]
async fn viewers_reach_no_admin_page_and_change_nothing(pool: PgPool) {
    let (_, _, html) = send(&pool, "user", "/", None).await;
    assert!(!html.contains("href=\"/admin\""));
    let (_, _, html) = send(&pool, "superadmin", "/", None).await;
    assert!(html.contains("href=\"/admin\""));
    for path in [
        "/admin",
        "/admin/users",
        "/admin/teams",
        "/admin/service-accounts",
        "/admin/org",
    ] {
        assert_eq!(send(&pool, "user", path, None).await.0, 403, "{path}");
    }
    for (path, form) in [
        ("/admin/users", "email=user%40example.com&role=Admin&action=add"),
        ("/admin/teams", "name=Mine"),
        ("/admin/service-accounts", "name=Mine&role=Admin"),
        ("/admin/org", "name=Mine&action=name"),
    ] {
        let status = send(&pool, "user", path, Some(form)).await.0;
        assert_eq!(status, 403, "{path}");
    }
}

#[sqlx::test]
async fn a_team_gets_members_and_is_deleted_only_when_confirmed(pool: PgPool) {
    send(&pool, "user", "/", None).await;
    let (status, _, _) = send(&pool, "superadmin", "/admin/teams", Some("name=%3Cb%3EOps&email=")).await;
    assert_eq!(status, 303);
    let found = call(&pool, "GET", "/api/teams/search", ADMIN, None).await.1;
    let team = format!("/admin/teams/{}", found["teams"][0]["id"]);
    let user = call(&pool, "GET", "/api/org/users?query=user%40", ADMIN, None).await.1[0]["userId"].clone();
    let form = format!("user={user}&action=add");
    assert_eq!(send(&pool, "superadmin", &team, Some(&form)).await.0, 303);
    let form = format!("user={user}&permission=4&action=permission");
    assert_eq!(send(&pool, "superadmin", &team, Some(&form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", &team, None).await;
    assert!(html.contains("Team admin") && !html.contains("<b>Ops"));
    assert_eq!(send(&pool, "superadmin", &team, Some("action=delete")).await.0, 400);
    let (status, location, _) = send(&pool, "superadmin", &team, Some("action=delete&confirm=on")).await;
    assert_eq!((status, location.as_str()), (303, "/admin/teams"));
}

#[sqlx::test]
async fn a_token_is_shown_once_and_can_be_revoked(pool: PgPool) {
    let form = "name=ci&role=Viewer";
    let (status, account, _) = send(&pool, "superadmin", "/admin/service-accounts", Some(form)).await;
    assert_eq!(status, 303);
    let form = "name=deploy&lifetime=0&action=token";
    let (status, _, html) = send(&pool, "superadmin", &account, Some(form)).await;
    assert!(status == 200 && html.contains("cannot show it again"));
    let key = html
        .split("id=\"key\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    assert!(key.len() > 20);
    let (_, _, later) = send(&pool, "superadmin", &account, None).await;
    assert!(later.contains("deploy") && !later.contains(key));
    let id = later
        .split("name=\"token\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let form = format!("token={id}&action=revoke");
    assert_eq!(send(&pool, "superadmin", &account, Some(&form)).await.0, 303);
    assert!(send(&pool, "superadmin", &account, None).await.2.contains("No tokens"));
}

#[sqlx::test]
async fn org_name_address_and_defaults_are_saved(pool: PgPool) {
    for form in [
        "name=Ops&action=name",
        "city=%3Ci%3EBandung&action=address",
        "theme=dark&timezone=utc&weekStart=monday&home=&action=preferences",
    ] {
        let (status, _, html) = send(&pool, "superadmin", "/admin/org", Some(form)).await;
        assert_eq!(status, 303, "{html}");
    }
    let (_, _, html) = send(&pool, "superadmin", "/admin/org", None).await;
    assert!(html.contains("value=\"Ops\"") && html.contains("Bandung") && !html.contains("<i>Bandung"));
    assert!(html.contains("<option value=\"dark\" selected"));
}

#[sqlx::test]
async fn server_pages_are_for_the_superadmin_only(pool: PgPool) {
    // An org admin who is not the superadmin.
    send(&pool, "user", "/", None).await;
    sqlx::query("UPDATE org_member SET role = 'Admin'")
        .execute(&pool)
        .await
        .unwrap();
    for page in ["accounts", "orgs", "stats", "settings"] {
        let path = format!("/admin/server/{page}");
        assert_eq!(send(&pool, "superadmin", &path, None).await.0, 200, "{path}");
        assert_eq!(send(&pool, "user", &path, None).await.0, 403, "{path}");
    }
    assert_eq!(
        send(&pool, "user", "/admin/server/orgs", Some("name=Mine")).await.0,
        403
    );
    let (_, _, html) = send(&pool, "user", "/admin", None).await;
    assert!(html.contains("/admin/users") && !html.contains("/admin/server"));
}

#[sqlx::test]
async fn an_account_and_an_org_are_managed(pool: PgPool) {
    let form = "email=new%40example.com&name=%3Cb%3ENew";
    let (status, account, _) = send(&pool, "superadmin", "/admin/server/accounts", Some(form)).await;
    assert_eq!(status, 303);
    let (status, _, _) = send(&pool, "superadmin", &account, Some("action=disable")).await;
    assert_eq!(status, 303);
    let (_, _, html) = send(&pool, "superadmin", &account, None).await;
    assert!(html.contains("Enable account") && !html.contains("<b>New"));

    let (status, org, _) = send(&pool, "superadmin", "/admin/server/orgs", Some("name=Payments")).await;
    assert_eq!(status, 303);
    let form = "action=quota&target=team&limit=3";
    assert_eq!(send(&pool, "superadmin", &org, Some(form)).await.0, 303);
    let form = "action=add&email=new%40example.com&role=Editor";
    assert_eq!(send(&pool, "superadmin", &org, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", &org, None).await;
    assert!(html.contains("value=\"3\"") && html.contains("new@example.com"));
    assert_eq!(send(&pool, "superadmin", &org, Some("action=delete")).await.0, 400);
    assert_eq!(
        send(&pool, "superadmin", &org, Some("action=delete&confirm=on"))
            .await
            .0,
        303
    );
}

#[sqlx::test]
async fn a_custom_role_is_created_assigned_and_deleted(pool: PgPool) {
    send(&pool, "user", "/", None).await;
    let form = "name=readers&displayName=&description=d&permissions=teams%3Aread%0D%0Aorg.users%3Aread";
    let (status, role, _) = send(&pool, "superadmin", "/admin/roles", Some(form)).await;
    assert_eq!(status, 303);
    assert_eq!(send(&pool, "user", "/admin/teams", None).await.0, 403);
    let user = call(&pool, "GET", "/api/org/users?query=user%40", ADMIN, None).await.1[0]["userId"].clone();
    let form = format!("user_{user}=on&action=assign");
    assert_eq!(send(&pool, "superadmin", &role, Some(&form)).await.0, 303);
    assert_eq!(send(&pool, "user", "/admin/teams", None).await.0, 200);
    let (_, _, html) = send(&pool, "superadmin", &role, None).await;
    assert!(html.contains("teams:read") && html.contains("org.users:read") && html.contains("checked"));
    assert_eq!(
        send(&pool, "superadmin", &role, Some("action=delete&confirm=on"))
            .await
            .0,
        303
    );
    assert_eq!(send(&pool, "user", "/admin/teams", None).await.0, 403);
}
