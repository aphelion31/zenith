//! Notebooks through the full router, forms posted without script.

use serde_json::json;
use sqlx::PgPool;

use crate::{
    tests::call,
    ui::dashboards::tests::{save, send},
};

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

#[sqlx::test]
async fn the_api_keeps_code_cells_and_folded_ones(pool: PgPool) {
    let cells = json!([
        { "language": "sql", "text": "select <1>" },
        { "text": "# Folded note\nbody", "collapsed": true },
    ]);
    let new = json!({ "title": "Api", "cells": cells });
    let (status, out) = call(&pool, "POST", "/api/notebooks", ADMIN, Some(new)).await;
    assert_eq!(status, 200, "{out}");
    let path = format!("/api/notebooks/{}", out["uid"].as_str().unwrap());
    let (_, found) = call(&pool, "GET", &path, ADMIN, None).await;
    assert_eq!(
        (found["cells"][0]["language"].as_str(), found["version"].as_i64()),
        (Some("sql"), Some(1))
    );

    let page = path.strip_prefix("/api").unwrap();
    let (_, _, html) = send(&pool, "user", page, None).await;
    assert!(html.contains("<code>select &#60;1&#62;</code>"), "{html}");
    assert!(html.contains("<summary>Folded note</summary>"), "{html}");

    let stale = json!({ "title": "Api", "cells": [], "version": 9 });
    assert_eq!(call(&pool, "PUT", &path, ADMIN, Some(stale)).await.0, 412);
    let many = json!({ "title": "Api", "cells": vec![json!({}); 51], "version": 1 });
    assert_eq!(call(&pool, "PUT", &path, ADMIN, Some(many)).await.0, 400);
    assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 200);
    assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 404);
}

#[sqlx::test]
async fn a_panel_goes_into_a_notebook_and_cells_take_comments(pool: PgPool) {
    let new = json!({ "title": "Case", "cells": [] });
    let (status, out) = call(&pool, "POST", "/api/notebooks", ADMIN, Some(new)).await;
    assert_eq!(status, 200, "{out}");
    let uid = out["uid"].as_str().unwrap().to_owned();
    let panel = json!({ "id": 1, "type": "table", "title": "Load", "datasource": { "uid": "x" },
        "targets": [{ "expr": "up" }] });
    save(&pool, json!({ "uid": "d", "title": "D", "panels": [panel] })).await;
    let form = format!("panel=1&notebook={uid}");
    assert_eq!(send(&pool, "superadmin", "/d/d/notebook", Some(&form)).await.0, 303);
    let path = format!("/api/notebooks/{uid}");
    let (_, found) = call(&pool, "GET", &path, ADMIN, None).await;
    assert_eq!(found["cells"][1]["text"], "up", "{found}");

    let cell = found["cells"][0]["id"].as_str().unwrap();
    let page = format!("/notebooks/{uid}");
    let form = format!("cell={cell}&text=Looked+at+this");
    assert_eq!(
        send(&pool, "user", &format!("{page}/comments"), Some(&form)).await.0,
        303
    );
    let (_, _, html) = send(&pool, "user", &page, None).await;
    assert!(
        html.contains("Looked at this") && html.contains("Comments (1)"),
        "{html}"
    );
}
