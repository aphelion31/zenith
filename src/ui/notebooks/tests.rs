//! Notebooks through the full router, forms posted without script.

use serde_json::json;
use sqlx::PgPool;

use crate::{tests::call, ui::dashboards::tests::send};

const ADMIN: Option<&str> = Some("superadmin");

#[sqlx::test]
async fn a_notebook_holds_text_and_queries_and_only_editors_change_it(pool: PgPool) {
    let source = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(
        call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await.0,
        200
    );
    assert_eq!(send(&pool, "user", "/notebooks", Some("title=No")).await.0, 403);
    let (status, to, _) = send(&pool, "superadmin", "/notebooks", Some("title=Incident")).await;
    assert_eq!(status, 303);
    let path = to.split('?').next().unwrap().to_owned();

    let form = "title=Incident&version=1&kind-0=text&text-0=%23+Notes%0A%3Cscript%3E\
                &kind-1=query&source-1=demo&view-1=table&text-1=4%2C5%2C6&action=done";
    assert_eq!(send(&pool, "user", &path, Some(form)).await.0, 403);
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "user", &path, None).await;
    assert!(html.contains("<h1>Notes</h1>") && !html.contains("<script>"), "{html}");
    assert!(html.contains("<table"), "{html}");
    // Cells are drawn in the order they were written.
    assert!(html.find("<h1>Notes</h1>") < html.find("<table"), "{html}");

    // The first version is gone, so the same form is refused and keeps what was typed.
    let (status, _, html) = send(&pool, "superadmin", &path, Some(form)).await;
    assert!(status == 412 && html.contains("4,5,6"), "{html}");
    let form = "title=Incident&version=2&kind-0=text&text-0=a&action=delete";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 400);
    let form = "action=delete&confirm=on";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    assert_eq!(send(&pool, "superadmin", &path, None).await.0, 404);
}
