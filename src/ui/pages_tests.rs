//! The pages upstream has under its own addresses that Zenith lacked: permissions and cache of a
//! data source, the pages of one repository, a notebook for printing, lists on public pages.

use serde_json::json;
use sqlx::PgPool;

use super::dashboards::tests::send;
use crate::{access::testing::root, tests::call};

async fn source(pool: &PgPool) {
    let body = json!({ "name": "Test data", "uid": "test", "type": "testdata" });
    root(pool, "POST", "/api/datasources", body).await;
}

#[sqlx::test]
async fn who_may_use_a_source_is_set_on_a_page(pool: PgPool) {
    source(&pool).await;
    let page = "/sources/edit/test/permissions";
    assert_eq!(send(&pool, "user", page, None).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", page, None).await;
    assert!(status == 200 && html.contains("Who has access"), "{html}");
    let form = "action=permissions&who0=role%3AViewer&level0=0&who_new=role%3AEditor&level_new=2";
    assert_eq!(send(&pool, "superadmin", page, Some(form)).await.0, 303);
    let found = root(&pool, "GET", "/api/access-control/datasources/test", json!(null)).await;
    let held: Vec<(&str, &str)> = found
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|g| Some((g["builtInRole"].as_str()?, g["permission"].as_str()?)))
        .collect();
    assert_eq!(held, [("Editor", "Edit")], "{found}");
}

#[sqlx::test]
async fn the_cache_of_a_source_is_switched_on_a_page(pool: PgPool) {
    source(&pool).await;
    let page = "/sources/edit/test/cache";
    assert_eq!(send(&pool, "user", page, None).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", page, None).await;
    assert!(status == 200 && html.contains("name=\"enabled\""), "{html}");
    let form = "action=save&enabled=on&queries=60&resources=120";
    assert_eq!(send(&pool, "superadmin", page, Some(form)).await.0, 303);
    let found = root(&pool, "GET", "/api/datasources/test/cache", json!(null)).await;
    assert_eq!(
        (&found["enabled"], &found["useDefaultTTL"], &found["ttlQueriesMs"]),
        (&json!(true), &json!(false), &json!(60_000))
    );
    assert_eq!(send(&pool, "superadmin", page, Some("action=clean")).await.0, 303);
}

#[sqlx::test]
async fn a_repository_has_pages_for_itself_and_its_files(pool: PgPool) {
    let folder = std::env::temp_dir().join(format!("zenith-pages-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("a.json");
    std::fs::write(&file, r#"{"uid":"from-file","title":"From a file","panels":[]}"#).unwrap();
    let real = std::fs::canonicalize(&folder).unwrap();
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('paths.permitted_provisioning_paths', $1)")
        .bind(real.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let add = format!(
        "kind=local&url={}&minutes=5",
        real.to_str().unwrap().replace('/', "%2F")
    );
    assert_eq!(send(&pool, "superadmin", "/admin/git-sync", Some(&add)).await.0, 303);

    let page = "/admin/git-sync/1";
    assert_eq!(send(&pool, "user", page, None).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", page, None).await;
    assert!(status == 200 && html.contains("a.json"), "{html}");
    assert_eq!(send(&pool, "superadmin", "/admin/git-sync/9", None).await.0, 404);

    let edit = "/admin/git-sync/1/edit";
    assert_eq!(
        send(
            &pool,
            "superadmin",
            edit,
            Some("minutes=0&path=&folder=&branch=&token=")
        )
        .await
        .0,
        400
    );
    assert_eq!(
        send(
            &pool,
            "superadmin",
            edit,
            Some("minutes=15&path=&folder=&branch=&token=")
        )
        .await
        .0,
        303
    );
    let (_, _, html) = send(&pool, "superadmin", edit, None).await;
    assert!(html.contains("value=\"15\""), "{html}");

    let shown = "/admin/git-sync/1/file?path=a.json";
    let (status, _, html) = send(&pool, "superadmin", shown, None).await;
    assert!(status == 200 && html.contains("From a file"), "{html}");
    let outside = "/admin/git-sync/1/file?path=..%2Fsecret.json";
    assert_eq!(send(&pool, "superadmin", outside, None).await.0, 404);
    let (status, _, html) = send(&pool, "superadmin", "/admin/git-sync/1/preview?path=a.json", None).await;
    assert!(
        status == 200 && html.contains("From a file") && html.contains("Preview"),
        "{html}"
    );
    // Nothing is saved by looking.
    assert_eq!(
        call(&pool, "GET", "/api/dashboards/uid/from-file", Some("superadmin"), None)
            .await
            .0,
        404
    );
    let (status, _, html) = send(&pool, "superadmin", "/admin/git-sync/1/history?path=a.json", None).await;
    assert!(status == 200 && html.contains("GitHub"), "{html}");

    assert_eq!(
        send(&pool, "superadmin", shown, Some("content=%7B&message=")).await.0,
        400
    );
    let content = "content=%7B%22uid%22%3A%22from-file%22%2C%22title%22%3A%22Renamed%22%7D&message=";
    assert_eq!(send(&pool, "superadmin", shown, Some(content)).await.0, 303);
    assert!(std::fs::read_to_string(&file).unwrap().contains("Renamed"));
    std::fs::remove_dir_all(folder).unwrap();
}

#[sqlx::test]
async fn a_notebook_can_be_shown_for_printing(pool: PgPool) {
    let body = json!({ "title": "Incident", "cells": [{ "text": "What happened" }] });
    let made = root(&pool, "POST", "/api/notebooks", body).await;
    let page = format!("/notebooks/{}/render", made["uid"].as_str().unwrap());
    let (status, _, html) = send(&pool, "superadmin", &page, None).await;
    assert!(status == 200 && html.contains("What happened"), "{html}");
    assert!(!html.contains("<nav") && !html.contains("Comments ("), "{html}");
}

#[sqlx::test]
async fn a_public_page_lists_only_what_its_link_shares(pool: PgPool) {
    let notes =
        json!({ "id": 1, "type": "annolist", "title": "Changes", "gridPos": { "x": 0, "y": 0, "w": 12, "h": 8 } });
    for (uid, title) in [("d1", "Shared"), ("d2", "Private")] {
        let board = json!({ "dashboard": { "uid": uid, "title": title, "panels": [notes.clone()] } });
        root(&pool, "POST", "/api/dashboards/db", board).await;
        let note = json!({ "dashboardUID": uid, "text": format!("note on {title}") });
        root(&pool, "POST", "/api/annotations", note).await;
    }
    let path = "/api/dashboards/uid/d1/public-dashboards";
    let link = root(
        &pool,
        "POST",
        path,
        json!({ "isEnabled": true, "annotationsEnabled": true }),
    )
    .await;
    let page = format!("/public-dashboards/{}", link["accessToken"].as_str().unwrap());
    let (status, _, html) = send(&pool, "user", &page, None).await;
    assert!(status == 200 && html.contains("note on Shared"), "{html}");
    assert!(!html.contains("note on Private"), "{html}");
}
