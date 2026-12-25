//! Custom API pages through the full router.

use serde_json::json;
use sqlx::PgPool;

use crate::{tests::call, ui::dashboards::tests::send};

const ADMIN: Option<&str> = Some("superadmin");

#[sqlx::test]
async fn apis_and_kinds_are_declared_changed_and_removed_with_plain_forms(pool: PgPool) {
    assert_eq!(send(&pool, "user", "/admin/custom", None).await.0, 403);
    let (_, _, html) = send(&pool, "superadmin", "/admin/custom", None).await;
    assert!(html.contains("No custom API yet"), "{html}");

    let new = "name=ops&title=%3Cb%3E&description=";
    assert_eq!(send(&pool, "user", "/admin/custom", Some(new)).await.0, 403);
    let (status, location, html) = send(&pool, "superadmin", "/admin/custom", Some(new)).await;
    assert_eq!((status, location.as_str()), (303, "/admin/custom/ops"), "{html}");
    let (status, _, html) = send(&pool, "superadmin", "/admin/custom", Some(new)).await;
    assert!(status == 409 && html.contains("There is an API of that name") && !html.contains("<b>"));

    let save = "action=save&title=Operations&description=Runbooks";
    assert_eq!(send(&pool, "superadmin", "/admin/custom/ops", Some(save)).await.0, 303);
    let (_, found) = call(&pool, "GET", "/api/custom/apis", ADMIN, None).await;
    assert_eq!(found[0]["title"], "Operations", "{found}");

    let broken = "action=kind&kind=Runbook&resource=runbooks&schema=%7B";
    let (status, _, html) = send(&pool, "superadmin", "/admin/custom/ops", Some(broken)).await;
    assert!(status == 400 && html.contains("The schema is not JSON") && html.contains("value=\"runbooks\""));
    let kind = "action=kind&kind=Runbook&resource=runbooks&schema=%7B%22type%22%3A%22object%22%7D";
    assert_eq!(send(&pool, "superadmin", "/admin/custom/ops", Some(kind)).await.0, 303);

    let path = "/admin/custom/ops/runbooks";
    let (_, _, html) = send(&pool, "superadmin", path, None).await;
    assert!(
        html.contains("value=\"Runbook\"") && html.contains("&#34;object&#34;"),
        "{html}"
    );
    let save = "action=save&kind=Book&schema=%7B%22required%22%3A%5B%22url%22%5D%7D";
    assert_eq!(send(&pool, "superadmin", path, Some(save)).await.0, 303);
    let (_, found) = call(&pool, "GET", "/api/custom/apis/ops/kinds", ADMIN, None).await;
    assert_eq!(
        found[0],
        json!({ "kind": "Book", "resource": "runbooks", "schema": { "required": ["url"] } })
    );

    // An API with kinds stays, and a removal needs its box.
    let delete = "action=delete&confirm=on";
    assert_eq!(
        send(&pool, "superadmin", "/admin/custom/ops", Some(delete)).await.0,
        409
    );
    assert_eq!(send(&pool, "superadmin", path, Some("action=delete")).await.0, 400);
    assert_eq!(send(&pool, "superadmin", path, Some(delete)).await.0, 303);
    let (status, location, _) = send(&pool, "superadmin", "/admin/custom/ops", Some(delete)).await;
    assert_eq!((status, location.as_str()), (303, "/admin/custom"));
    assert_eq!(call(&pool, "GET", "/api/custom/apis", ADMIN, None).await.1, json!([]));
}
