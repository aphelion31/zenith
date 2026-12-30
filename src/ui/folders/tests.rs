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

#[sqlx::test]
async fn folders_to_pick_show_their_path_and_the_ones_that_are_only_viewed(pool: PgPool) {
    for body in [
        json!({ "title": "Ops", "uid": "ops" }),
        json!({ "title": "Mail", "uid": "mail", "parentUid": "ops" }),
        json!({ "title": "Night", "uid": "night", "parentUid": "mail" }),
    ] {
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(body)).await.0, 200);
    }
    let page = "/dashboard/folder/new?parent=night";
    let (_, _, html) = send(&pool, "superadmin", page, None).await;
    assert!(
        html.contains("<option value=\"night\" selected>Ops / Mail / Night</option>"),
        "{html}"
    );

    // One a person may not see is not named in the path of another.
    let admin = &crate::provision::system(&pool, 1).await.unwrap();
    let mut editor = admin.clone();
    editor.account_id = 0;
    editor.org_role = "Editor".into();
    let grant = async |uid: &str, items: Value| {
        let path = format!("/api/folders/{uid}/permissions");
        let code = call(&pool, "POST", &path, ADMIN, Some(json!({ "items": items })))
            .await
            .0;
        assert_eq!(code, 200);
    };
    grant("mail", json!([])).await;
    grant("night", json!([{ "role": "Editor", "permission": 1 }])).await;
    let found = super::choices(&pool, &editor).await.unwrap();
    let found: Vec<(&str, bool)> = found.iter().map(|f| (f.path.as_str(), f.editable)).collect();
    assert_eq!(found, [("Night", false), ("Ops", true)]);
}

#[sqlx::test]
async fn a_dashboard_gets_a_short_link_and_an_annotation_from_its_page(pool: PgPool) {
    save(&pool, json!({ "uid": "s", "title": "Share me", "panels": [] })).await;
    let here = "/dashboard/manage/s";
    let (status, location, _) = send(&pool, "superadmin", here, Some("action=shorten")).await;
    assert!(status == 303 && location.contains("?short="), "{status} {location}");
    let code = location.rsplit('=').next().unwrap();
    let (_, _, html) = send(&pool, "superadmin", &format!("{here}?short={code}"), None).await;
    assert!(html.contains(&format!("/goto/{code}")), "{html}");
    let form = "action=annotate&text=Deploy&tags=release%2C+api&time=2026-01-02T03%3A04";
    assert_eq!(send(&pool, "superadmin", here, Some(form)).await.0, 303);
    let (_, notes) = api(&pool, "/api/annotations?dashboardUID=s").await;
    assert_eq!(notes[0]["text"], "Deploy", "{notes}");
    assert_eq!(notes[0]["time"], 1_767_323_040_000_i64, "{notes}");
    let id = notes[0]["id"].as_i64().unwrap();
    let form = format!("action=note-save&note={id}&text=Rollback");
    assert_eq!(send(&pool, "superadmin", here, Some(&form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", here, None).await;
    assert!(html.contains("value=\"Rollback\""), "{html}");
    let form = format!("action=note-delete&note={id}");
    assert_eq!(send(&pool, "superadmin", here, Some(&form)).await.0, 303);
    assert_eq!(api(&pool, "/api/annotations?dashboardUID=s").await.1, json!([]));
    let (_, _, html) = send(
        &pool,
        "superadmin",
        "/d/s/panel/new",
        Some("title=R&type=row&action=save&version=1&has_collapsed=1&collapsed=on"),
    )
    .await;
    let (_, found) = api(&pool, "/api/dashboards/uid/s").await;
    let row = &found["dashboard"]["panels"][0];
    assert!(
        row["type"] == "row" && row["collapsed"] == true && row["gridPos"]["w"] == 24,
        "{found} {html}"
    );
}
