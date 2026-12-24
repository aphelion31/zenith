//! The shared variable pages through the full router, forms posted without script.

use serde_json::json;
use sqlx::PgPool;

use crate::{tests::call, ui::dashboards::tests::send};

const ADMIN: Option<&str> = Some("superadmin");

#[sqlx::test]
async fn a_shared_variable_is_made_changed_and_deleted_without_script(pool: PgPool) {
    let list = "/dashboards/variables";
    let (status, _, html) = send(&pool, "user", list, None).await;
    assert!(status == 200 && html.contains("No shared variables yet"));
    let new = "/dashboards/variables/new";
    assert_eq!(send(&pool, "user", new, None).await.0, 403);
    let form = "name=env&type=custom&query=prod%2Ctest&multi=on";
    assert_eq!(send(&pool, "user", new, Some(form)).await.0, 403);
    assert_eq!(send(&pool, "superadmin", new, Some(form)).await.0, 303);
    let body = json!({ "uid": "ops", "title": "Ops" });
    assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(body)).await.0, 200);
    let inside = "name=region&type=custom&query=eu&folder=ops";
    assert_eq!(send(&pool, "superadmin", new, Some(inside)).await.0, 303);
    let (_, _, html) = send(&pool, "user", "/dashboards/variables?folder=ops", None).await;
    assert!(html.contains("region") && !html.contains(">env<"), "{html}");
    let (_, _, html) = send(&pool, "user", "/dashboards/f/ops", None).await;
    assert!(html.contains("/dashboards/variables?folder=ops"), "{html}");
    let (status, _, html) = send(&pool, "superadmin", new, Some("name=a+b&type=custom")).await;
    assert!(status == 400 && html.contains("value=\"a b\""), "{html}");

    let found = call(&pool, "GET", "/api/library-elements?kind=2", ADMIN, None).await.1;
    let elements = found["result"]["elements"].as_array().unwrap();
    let element = elements.iter().find(|e| e["name"] == "env").unwrap();
    assert_eq!(element["model"]["query"], "prod,test");
    let path = format!("/dashboards/variables/edit/{}", element["uid"].as_str().unwrap());
    let form = "name=env&type=custom&query=prod&version=1";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(html.contains(">prod</textarea>"), "{html}");
    assert_eq!(send(&pool, "superadmin", &path, Some("action=delete")).await.0, 400);
    let form = "action=delete&confirm=on";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
}
