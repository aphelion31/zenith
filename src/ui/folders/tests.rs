//! Folder and dashboard management pages through the full router.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    tests::call,
    ui::dashboards::tests::{save, send},
};

const ADMIN: Option<&str> = Some("superadmin");

async fn api(pool: &PgPool, path: &str) -> (u16, Value) {
    call(pool, "GET", path, ADMIN, None).await
}

#[sqlx::test]
async fn folders_are_made_renamed_moved_shared_and_deleted(pool: PgPool) {
    let (status, location, _) = send(&pool, "superadmin", "/dashboard/folder/new", Some("title=Ops&parent=")).await;
    assert_eq!(status, 303);
    let ops = location.rsplit('/').next().unwrap().to_owned();
    let body = json!({ "title": "Team", "uid": "team" });
    assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(body)).await.0, 200);
    let page = format!("/dashboard/folder/{ops}");

    let form = "action=rename&title=Operations&description=x&version=1";
    assert_eq!(send(&pool, "superadmin", &page, Some(form)).await.0, 303);
    // The same version again is stale.
    let (status, _, html) = send(&pool, "superadmin", &page, Some(form)).await;
    assert!(status >= 400 && html.contains("role=\"alert\""), "{status}");

    assert_eq!(
        send(&pool, "superadmin", &page, Some("action=move&parent=team"))
            .await
            .0,
        303
    );
    assert_eq!(api(&pool, &format!("/api/folders/{ops}")).await.1["parentUid"], "team");

    let form = "action=permissions&who250=role%3AViewer&level250=1&who1=role%3AEditor&level1=0";
    assert_eq!(send(&pool, "superadmin", &page, Some(form)).await.0, 303);
    let (_, list) = api(&pool, &format!("/api/folders/{ops}/permissions")).await;
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");

    assert_eq!(send(&pool, "user", &page, None).await.0, 403);
    assert_eq!(
        send(&pool, "user", &page, Some("action=delete&confirm=yes")).await.0,
        403
    );

    save(&pool, json!({ "uid": "inside", "title": "Inside" })).await;
    let manage = "/dashboard/manage/inside";
    let form = format!("action=move&version=1&folder={ops}");
    assert_eq!(send(&pool, "superadmin", manage, Some(&form)).await.0, 303);
    let (status, _, html) = send(&pool, "superadmin", &page, Some("action=delete&confirm=yes")).await;
    assert!(status >= 400, "{html}");
    assert_eq!(send(&pool, "superadmin", &page, Some("action=delete")).await.0, 400);
    let (status, location, _) = send(
        &pool,
        "superadmin",
        &page,
        Some("action=delete&confirm=yes&contents=yes"),
    )
    .await;
    assert_eq!((status, location.as_str()), (303, "/dashboards"));
    assert_eq!(api(&pool, "/api/dashboards/uid/inside").await.0, 404);
}

#[sqlx::test]
async fn a_dashboard_is_tagged_and_deleted(pool: PgPool) {
    save(&pool, json!({ "uid": "d", "title": "Disk <io>" })).await;
    let manage = "/dashboard/manage/d";
    let (status, _, html) = send(&pool, "superadmin", manage, None).await;
    assert!(
        status == 200 && html.contains("Disk &#60;io") && !html.contains("<io>"),
        "{html}"
    );
    let form = "action=tags&version=1&tags=edge%2C+disk%2C";
    assert_eq!(send(&pool, "superadmin", manage, Some(form)).await.0, 303);
    let (_, found) = api(&pool, "/api/dashboards/uid/d").await;
    assert_eq!(found["dashboard"]["tags"], json!(["edge", "disk"]));
    assert_eq!(
        send(&pool, "user", manage, Some("action=delete&confirm=yes")).await.0,
        403
    );
    assert_eq!(
        send(&pool, "superadmin", manage, Some("action=delete&confirm=yes"))
            .await
            .0,
        303
    );
    assert_eq!(api(&pool, "/api/dashboards/uid/d").await.0, 404);
}
