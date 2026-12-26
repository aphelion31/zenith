use axum::{body::Body, http::Request};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::tests::call;

/// `user` becomes an Editor of Main, `superadmin` works in another org.
pub(super) async fn setup(pool: &PgPool) {
    viewer(pool).await;
    set_role(pool, "Editor").await;
    let (_, org) = call(
        pool,
        "POST",
        "/api/orgs",
        Some("superadmin"),
        Some(json!({ "name": "Ops" })),
    )
    .await;
    let path = format!("/api/user/using/{}", org["orgId"]);
    assert_eq!(call(pool, "POST", &path, Some("superadmin"), None).await.0, 200);
}

pub(super) async fn viewer(pool: &PgPool) {
    assert_eq!(call(pool, "GET", "/api/user", Some("user"), None).await.0, 200);
}

pub(super) async fn set_role(pool: &PgPool, role: &str) {
    sqlx::query("UPDATE org_member SET role = $1 WHERE account_id = (SELECT id FROM account WHERE email = $2)")
        .bind(role)
        .bind("user@example.com")
        .execute(pool)
        .await
        .unwrap();
}

pub(super) async fn get(pool: &PgPool, path: &str) -> (u16, Value) {
    call(pool, "GET", path, Some("user"), None).await
}

pub(super) async fn send(pool: &PgPool, method: &str, path: &str, body: Value) -> (u16, Value) {
    call(pool, method, path, Some("user"), Some(body)).await
}

pub(super) async fn delete(pool: &PgPool, path: &str) -> u16 {
    call(pool, "DELETE", path, Some("user"), None).await.0
}

/// The same request from a member of the other org.
pub(super) async fn outsider(pool: &PgPool, method: &str, path: &str, body: Option<Value>) -> u16 {
    call(pool, method, path, Some("superadmin"), body).await.0
}

pub(super) async fn folder(pool: &PgPool, uid: &str, parent: Option<&str>) {
    let body = json!({ "uid": uid, "title": uid, "parentUid": parent });
    assert_eq!(send(pool, "POST", "/api/folders", body).await.0, 200);
}

pub(super) async fn dashboard(pool: &PgPool, uid: &str, folder: Option<&str>, tags: &[&str]) -> Value {
    let body = json!({ "dashboard": { "uid": uid, "title": uid, "tags": tags }, "folderUid": folder });
    let (status, saved) = send(pool, "POST", "/api/dashboards/db", body).await;
    assert_eq!(status, 200, "{saved}");
    saved
}

pub(super) fn uids(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item["uid"].as_str().unwrap())
        .collect()
}

#[sqlx::test]
async fn folders_nest_move_and_update_with_a_version_check(pool: PgPool) {
    setup(&pool).await;
    folder(&pool, "a", None).await;
    folder(&pool, "b", Some("a")).await;
    folder(&pool, "c", Some("b")).await;
    assert_eq!(uids(&get(&pool, "/api/folders").await.1), ["a"]);
    assert_eq!(uids(&get(&pool, "/api/folders?parentUid=a").await.1), ["b"]);
    let (_, c) = get(&pool, "/api/folders/c").await;
    assert_eq!(c["parentUid"], "b");
    assert_eq!(uids(&c["parents"]), ["a", "b"]);

    let taken = json!({ "uid": "a", "title": "again" });
    assert_eq!(send(&pool, "POST", "/api/folders", taken).await.0, 409);
    let blank = json!({ "title": " " });
    assert_eq!(send(&pool, "POST", "/api/folders", blank).await.0, 400);

    let rename = json!({ "title": "A2", "version": 1 });
    let (status, a) = send(&pool, "PUT", "/api/folders/a", rename.clone()).await;
    assert_eq!((status, &a["title"], &a["version"]), (200, &json!("A2"), &json!(2)));
    assert_eq!(send(&pool, "PUT", "/api/folders/a", rename).await.0, 412);

    let into_child = json!({ "parentUid": "c" });
    assert_eq!(send(&pool, "POST", "/api/folders/a/move", into_child).await.0, 400);
    assert_eq!(send(&pool, "POST", "/api/folders/c/move", json!({})).await.0, 200);
    assert_eq!(uids(&get(&pool, "/api/folders").await.1), ["a", "c"]);

    assert_eq!(outsider(&pool, "GET", "/api/folders/a", None).await, 404);
    assert_eq!(outsider(&pool, "GET", "/api/folders/a/counts", None).await, 404);
    assert_eq!(
        outsider(&pool, "PUT", "/api/folders/a", Some(json!({ "title": "x" }))).await,
        404
    );
    assert_eq!(
        outsider(&pool, "POST", "/api/folders/a/move", Some(json!({}))).await,
        404
    );
    assert_eq!(outsider(&pool, "DELETE", "/api/folders/a", None).await, 404);
    let theirs = json!({ "title": "x", "parentUid": "a" });
    assert_eq!(outsider(&pool, "POST", "/api/folders", Some(theirs)).await, 404);
    let (_, listed) = call(&pool, "GET", "/api/folders", Some("superadmin"), None).await;
    assert_eq!(listed, json!([]));

    set_role(&pool, "Viewer").await;
    assert_eq!(get(&pool, "/api/folders/a").await.0, 200);
    assert_eq!(
        send(&pool, "POST", "/api/folders", json!({ "title": "x" })).await.0,
        403
    );
    assert_eq!(delete(&pool, "/api/folders/a").await, 403);
}

#[sqlx::test]
async fn a_folder_with_dashboards_is_only_deleted_on_request(pool: PgPool) {
    setup(&pool).await;
    folder(&pool, "a", None).await;
    folder(&pool, "b", Some("a")).await;
    dashboard(&pool, "d1", Some("b"), &[]).await;
    let (_, counts) = get(&pool, "/api/folders/a/counts").await;
    assert_eq!((&counts["folder"], &counts["dashboard"]), (&json!(1), &json!(1)));
    assert_eq!(counts["alertrule"], 0);
    assert_eq!(get(&pool, "/api/folders/a").await.1["hasAcl"], false);
    set_role(&pool, "Viewer").await;
    assert_eq!(get(&pool, "/api/folders?permission=Edit").await.1, json!([]));
    set_role(&pool, "Editor").await;

    assert_eq!(delete(&pool, "/api/folders/a").await, 400);
    assert_eq!(get(&pool, "/api/dashboards/uid/d1").await.0, 200);
    assert_eq!(delete(&pool, "/api/folders/a?forceDeleteDashboards=true").await, 200);
    assert_eq!(get(&pool, "/api/dashboards/uid/d1").await.0, 404);
    assert_eq!(get(&pool, "/api/folders/b").await.0, 404);

    folder(&pool, "e", None).await;
    folder(&pool, "f", Some("e")).await;
    assert_eq!(delete(&pool, "/api/folders/e").await, 200);
}

#[sqlx::test]
async fn saving_a_dashboard_checks_the_version(pool: PgPool) {
    setup(&pool).await;
    folder(&pool, "a", None).await;
    let saved = dashboard(&pool, "d1", Some("a"), &["x"]).await;
    assert_eq!((&saved["version"], &saved["status"]), (&json!(1), &json!("success")));
    assert_eq!(saved["url"], "/d/d1/d1");

    let (_, full) = get(&pool, "/api/dashboards/uid/d1").await;
    assert_eq!(full["dashboard"]["id"], saved["id"]);
    assert_eq!(full["dashboard"]["version"], 1);
    assert_eq!(full["meta"]["folderUid"], "a");
    assert_eq!(full["meta"]["createdBy"], "user@example.com");

    let next = json!({ "dashboard": { "uid": "d1", "title": "Two", "version": 1 } });
    let (status, two) = send(&pool, "POST", "/api/dashboards/db", next.clone()).await;
    assert_eq!((status, &two["version"]), (200, &json!(2)));
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", next).await.0, 412);
    let forced = json!({ "dashboard": { "uid": "d1", "title": "Three" }, "overwrite": true });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", forced).await.1["version"], 3);

    let untitled = json!({ "dashboard": {} });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", untitled).await.0, 400);
    let nowhere = json!({ "dashboard": { "title": "x" }, "folderUid": "nope" });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", nowhere).await.0, 404);
    let generated = json!({ "dashboard": { "title": "No uid" } });
    let (_, made) = send(&pool, "POST", "/api/dashboards/db", generated).await;
    assert_eq!(made["uid"].as_str().unwrap().len(), 32);

    assert_eq!(outsider(&pool, "GET", "/api/dashboards/uid/d1", None).await, 404);
    assert_eq!(outsider(&pool, "DELETE", "/api/dashboards/uid/d1", None).await, 404);
    let theirs = json!({ "dashboard": { "title": "x" }, "folderUid": "a" });
    assert_eq!(outsider(&pool, "POST", "/api/dashboards/db", Some(theirs)).await, 404);

    set_role(&pool, "Viewer").await;
    let denied = json!({ "dashboard": { "title": "x" } });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", denied).await.0, 403);
    assert_eq!(delete(&pool, "/api/dashboards/uid/d1").await, 403);
    set_role(&pool, "Editor").await;
    assert_eq!(delete(&pool, "/api/dashboards/uid/d1").await, 200);
    assert_eq!(get(&pool, "/api/dashboards/uid/d1").await.0, 404);
}

#[sqlx::test]
async fn versions_are_listed_compared_and_restored(pool: PgPool) {
    setup(&pool).await;
    dashboard(&pool, "d1", None, &[]).await;
    let next = json!({ "dashboard": { "uid": "d1", "title": "Two", "tags": [], "version": 1 }, "message": "rename" });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", next).await.0, 200);

    let (_, list) = get(&pool, "/api/dashboards/uid/d1/versions").await;
    let versions = list["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(
        (&versions[0]["version"], &versions[0]["message"]),
        (&json!(2), &json!("rename"))
    );
    let (_, first) = get(&pool, "/api/dashboards/uid/d1/versions?limit=1").await;
    assert_eq!(first["continueToken"], "1", "{first}");
    let (_, rest) = get(&pool, "/api/dashboards/uid/d1/versions?limit=1&continueToken=1").await;
    assert_eq!(
        (&rest["versions"][0]["version"], &rest["continueToken"]),
        (&json!(1), &json!("")),
    );
    let meta = get(&pool, "/api/dashboards/uid/d1").await.1["meta"].clone();
    assert_eq!(
        (&meta["isStarred"], &meta["provisioned"], &meta["hasAcl"]),
        (&json!(false), &json!(false), &json!(false))
    );
    let (_, one) = get(&pool, "/api/dashboards/uid/d1/versions/1").await;
    assert_eq!(one["data"]["title"], "d1");

    let (_, diff) = get(&pool, "/api/dashboards/uid/d1/versions/1/diff/2").await;
    assert_eq!(
        diff["changes"],
        json!([{ "path": "/title", "from": "d1", "to": "Two" }])
    );

    let restore = json!({ "version": 1 });
    let (status, restored) = send(&pool, "POST", "/api/dashboards/uid/d1/restore", restore.clone()).await;
    assert_eq!((status, &restored["version"]), (200, &json!(3)));
    let (_, full) = get(&pool, "/api/dashboards/uid/d1").await;
    assert_eq!(full["dashboard"]["title"], "d1");
    let (_, three) = get(&pool, "/api/dashboards/uid/d1/versions/3").await;
    assert_eq!(three["restoredFrom"], 1);
    assert_eq!(get(&pool, "/api/dashboards/uid/d1/versions/9").await.0, 404);

    for path in ["versions", "versions/1", "versions/1/diff/2"] {
        let path = format!("/api/dashboards/uid/d1/{path}");
        assert_eq!(outsider(&pool, "GET", &path, None).await, 404, "{path}");
    }
    assert_eq!(
        outsider(&pool, "POST", "/api/dashboards/uid/d1/restore", Some(restore.clone())).await,
        404
    );
    set_role(&pool, "Viewer").await;
    assert_eq!(
        send(&pool, "POST", "/api/dashboards/uid/d1/restore", restore).await.0,
        403
    );
}

#[sqlx::test]
async fn import_fills_in_the_inputs(pool: PgPool) {
    setup(&pool).await;
    let body = json!({
        "dashboard": { "uid": "imp", "id": 99, "title": "Imported", "panels": [{ "datasource": "${DS}" }] },
        "inputs": [{ "name": "DS", "type": "datasource", "value": "prom" }],
    });
    let (status, done) = send(&pool, "POST", "/api/dashboards/import", body.clone()).await;
    assert_eq!(
        (status, &done["imported"], &done["uid"]),
        (200, &json!(true), &json!("imp"))
    );
    let (_, full) = get(&pool, "/api/dashboards/uid/imp").await;
    assert_eq!(full["dashboard"]["panels"][0]["datasource"], "prom");
    assert_eq!(send(&pool, "POST", "/api/dashboards/import", body).await.0, 412);
}

#[sqlx::test]
async fn search_filters_by_text_tag_folder_type_and_star(pool: PgPool) {
    setup(&pool).await;
    folder(&pool, "ops", None).await;
    dashboard(&pool, "cpu", Some("ops"), &["infra", "prod"]).await;
    dashboard(&pool, "disk", None, &["infra"]).await;

    let (_, all) = get(&pool, "/api/search").await;
    assert_eq!(uids(&all), ["cpu", "disk", "ops"]);
    assert_eq!(all[0]["type"], "dash-db");
    assert_eq!(all[0]["folderUid"], "ops");
    assert_eq!(all[2]["type"], "dash-folder");
    for (query, expected) in [
        ("query=CP", vec!["cpu"]),
        ("query=%25", vec![]),
        ("tag=infra", vec!["cpu", "disk"]),
        ("tag=infra&tag=prod", vec!["cpu"]),
        ("type=dash-folder", vec!["ops"]),
        ("folderUIDs=ops", vec!["cpu"]),
        ("folderUIDs=general&type=dash-db", vec!["disk"]),
        ("dashboardUIDs=disk", vec!["disk"]),
        ("sort=alpha-desc&type=dash-db", vec!["disk", "cpu"]),
        ("limit=1&page=2", vec!["disk"]),
        ("starred=true", vec![]),
    ] {
        let (status, found) = get(&pool, &format!("/api/search?{query}")).await;
        assert_eq!((status, uids(&found)), (200, expected), "{query}");
    }
    let (_, tags) = get(&pool, "/api/dashboards/tags").await;
    assert_eq!(
        tags,
        json!([{ "term": "infra", "count": 2 }, { "term": "prod", "count": 1 }])
    );
    assert_eq!(get(&pool, "/api/search?folderIds=999999").await.1, json!([]));
    assert_eq!(get(&pool, "/api/search?dashboardIds=999999").await.1, json!([]));
    assert_eq!(get(&pool, "/api/search?deleted=true").await.0, 403);
    let deleted = call(&pool, "GET", "/api/search?deleted=true", Some("superadmin"), None).await;
    assert_eq!(deleted, (200, json!([])));
    set_role(&pool, "Viewer").await;
    assert_eq!(get(&pool, "/api/search?permission=Edit").await.1, json!([]));
    set_role(&pool, "Editor").await;
    let (_, sorting) = get(&pool, "/api/search/sorting").await;
    assert_eq!(sorting["sortOptions"].as_array().unwrap().len(), 5);

    let star = "/api/user/stars/dashboard/uid/disk";
    assert_eq!(outsider(&pool, "POST", star, None).await, 404);
    set_role(&pool, "Viewer").await;
    assert_eq!(call(&pool, "POST", star, Some("user"), None).await.0, 200);
    assert_eq!(call(&pool, "POST", star, Some("user"), None).await.0, 200);
    let (_, starred) = get(&pool, "/api/search?starred=true").await;
    assert_eq!((uids(&starred), &starred[0]["isStarred"]), (vec!["disk"], &json!(true)));
    assert_eq!(outsider(&pool, "DELETE", star, None).await, 404);
    assert_eq!(delete(&pool, star).await, 200);
    assert_eq!(get(&pool, "/api/search?starred=true").await.1, json!([]));

    let (_, theirs) = call(&pool, "GET", "/api/search", Some("superadmin"), None).await;
    assert_eq!(theirs, json!([]));
    let (_, theirs) = call(&pool, "GET", "/api/dashboards/tags", Some("superadmin"), None).await;
    assert_eq!(theirs, json!([]));
}

#[sqlx::test]
async fn preferences_are_kept_per_user_and_org(pool: PgPool) {
    setup(&pool).await;
    dashboard(&pool, "home", None, &[]).await;
    assert_eq!(get(&pool, "/api/user/preferences").await.1, json!({}));
    let (_, home) = get(&pool, "/api/dashboards/home").await;
    assert!(home["dashboard"]["title"].is_string());

    let put = json!({ "theme": "dark", "timezone": "utc", "homeDashboardUID": "home" });
    assert_eq!(send(&pool, "PUT", "/api/user/preferences", put.clone()).await.0, 200);
    let patch = json!({ "theme": "light" });
    assert_eq!(send(&pool, "PATCH", "/api/user/preferences", patch).await.0, 200);
    let (_, mine) = get(&pool, "/api/user/preferences").await;
    assert_eq!(
        mine,
        json!({ "theme": "light", "timezone": "utc", "homeDashboardUID": "home" })
    );
    assert_eq!(
        get(&pool, "/api/dashboards/home").await.1["redirectUri"],
        "/d/home/home"
    );
    let bad = json!({ "theme": "neon" });
    assert_eq!(send(&pool, "PUT", "/api/user/preferences", bad).await.0, 400);
    let unknown = json!({ "homeDashboardUID": "nope" });
    assert_eq!(send(&pool, "PUT", "/api/user/preferences", unknown).await.0, 404);
    assert_eq!(
        outsider(&pool, "PUT", "/api/user/preferences", Some(put.clone())).await,
        404
    );

    assert_eq!(send(&pool, "PUT", "/api/org/preferences", put.clone()).await.0, 403);
    set_role(&pool, "Admin").await;
    assert_eq!(send(&pool, "PUT", "/api/org/preferences", put).await.0, 200);
    let patch = json!({ "weekStart": "monday" });
    assert_eq!(send(&pool, "PATCH", "/api/org/preferences", patch).await.0, 200);
    assert_eq!(get(&pool, "/api/org/preferences").await.1["weekStart"], "monday");
    for path in ["/api/org/preferences", "/api/user/preferences"] {
        let (_, theirs) = call(&pool, "GET", path, Some("superadmin"), None).await;
        assert_eq!(theirs, json!({}));
    }
}

#[sqlx::test]
async fn library_panels_are_versioned_and_protected_while_used(pool: PgPool) {
    setup(&pool).await;
    folder(&pool, "a", None).await;
    let new = json!({ "uid": "lp", "name": "CPU", "kind": 1, "folderUid": "a", "model": { "type": "stat" } });
    let (status, made) = send(&pool, "POST", "/api/library-elements", new.clone()).await;
    assert_eq!(status, 200, "{made}");
    assert_eq!(
        (&made["result"]["uid"], &made["result"]["version"]),
        (&json!("lp"), &json!(1))
    );
    assert_eq!(made["result"]["type"], "stat");
    assert_eq!(send(&pool, "POST", "/api/library-elements", new).await.0, 409);

    let (_, found) = get(&pool, "/api/library-elements?searchString=cp&kind=1").await;
    assert_eq!(found["result"]["totalCount"], 1);
    assert_eq!(uids(&found["result"]["elements"]), ["lp"]);
    let (_, named) = get(&pool, "/api/library-elements/name/CPU").await;
    assert_eq!(uids(&named["result"]), ["lp"]);

    let patch = json!({ "kind": 1, "version": 1, "name": "CPU 2" });
    let (status, patched) = send(&pool, "PATCH", "/api/library-elements/lp", patch.clone()).await;
    assert_eq!((status, &patched["result"]["version"]), (200, &json!(2)));
    assert_eq!(patched["result"]["folderUid"], "a");
    assert_eq!(
        send(&pool, "PATCH", "/api/library-elements/lp", patch.clone()).await.0,
        412
    );

    let uses = json!({ "dashboard": { "uid": "d1", "title": "d1", "panels": [{ "libraryPanel": { "uid": "lp" } }] } });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", uses).await.0, 200);
    let (_, one) = get(&pool, "/api/library-elements/lp").await;
    assert_eq!(one["result"]["meta"]["connectedDashboards"], 1);
    let (_, links) = get(&pool, "/api/library-elements/lp/connections/").await;
    assert_eq!(links["result"][0]["connectionUid"], "d1");
    assert_eq!(delete(&pool, "/api/library-elements/lp").await, 403);
    // The panel is used outside the folder, so even a forced folder delete keeps it.
    assert_eq!(delete(&pool, "/api/folders/a").await, 400);
    assert_eq!(delete(&pool, "/api/folders/a?forceDeleteDashboards=true").await, 400);

    for path in ["/api/library-elements/lp", "/api/library-elements/lp/connections/"] {
        assert_eq!(outsider(&pool, "GET", path, None).await, 404, "{path}");
    }
    assert_eq!(
        outsider(&pool, "GET", "/api/library-elements/name/CPU", None).await,
        404
    );
    assert_eq!(
        outsider(&pool, "PATCH", "/api/library-elements/lp", Some(patch)).await,
        404
    );
    assert_eq!(outsider(&pool, "DELETE", "/api/library-elements/lp", None).await, 404);
    set_role(&pool, "Viewer").await;
    assert_eq!(delete(&pool, "/api/library-elements/lp").await, 403);
    set_role(&pool, "Editor").await;
    assert_eq!(delete(&pool, "/api/dashboards/uid/d1").await, 200);
    assert_eq!(delete(&pool, "/api/folders/a").await, 400);
    assert_eq!(delete(&pool, "/api/library-elements/lp").await, 200);
    assert_eq!(delete(&pool, "/api/folders/a").await, 200);
}

#[sqlx::test]
async fn playlists_keep_their_items_in_order(pool: PgPool) {
    setup(&pool).await;
    let items = json!([
        { "type": "dashboard_by_uid", "value": "b", "order": 2 },
        { "type": "dashboard_by_tag", "value": "infra", "order": 1 },
    ]);
    let new = json!({ "name": "Wall", "interval": "30s", "items": items });
    let (status, made) = send(&pool, "POST", "/api/playlists", new.clone()).await;
    assert_eq!(status, 200, "{made}");
    let path = format!("/api/playlists/{}", made["uid"].as_str().unwrap());

    let (_, one) = get(&pool, &path).await;
    assert_eq!((&one["name"], &one["interval"]), (&json!("Wall"), &json!("30s")));
    assert_eq!(one["items"][0]["value"], "infra");
    assert_eq!(get(&pool, &format!("{path}/items")).await.1, one["items"]);
    assert_eq!(
        get(&pool, "/api/playlists?query=wa").await.1.as_array().unwrap().len(),
        1
    );

    let bad = json!({ "name": "Wall", "interval": "soon", "items": [] });
    assert_eq!(send(&pool, "POST", "/api/playlists", bad).await.0, 400);
    let change = json!({ "name": "Wall 2", "interval": "1m", "items": [] });
    let (status, changed) = send(&pool, "PUT", &path, change.clone()).await;
    assert_eq!(
        (status, &changed["name"], &changed["items"]),
        (200, &json!("Wall 2"), &json!([]))
    );

    assert_eq!(outsider(&pool, "GET", &path, None).await, 404);
    assert_eq!(outsider(&pool, "GET", &format!("{path}/items"), None).await, 404);
    assert_eq!(outsider(&pool, "PUT", &path, Some(change)).await, 404);
    assert_eq!(outsider(&pool, "DELETE", &path, None).await, 404);
    set_role(&pool, "Viewer").await;
    assert_eq!(send(&pool, "POST", "/api/playlists", new).await.0, 403);
    assert_eq!(delete(&pool, &path).await, 403);
    set_role(&pool, "Editor").await;
    assert_eq!(delete(&pool, &path).await, 200);
    assert_eq!(get(&pool, &path).await.0, 404);
}

#[sqlx::test]
async fn snapshots_are_read_by_key_and_expire(pool: PgPool) {
    setup(&pool).await;
    let new = json!({ "dashboard": { "title": "Then" }, "name": "incident", "expires": 3600 });
    let (status, made) = send(&pool, "POST", "/api/snapshots", new.clone()).await;
    assert_eq!(status, 200, "{made}");
    let path = format!("/api/snapshots/{}", made["key"].as_str().unwrap());
    let (_, one) = get(&pool, &path).await;
    assert_eq!(
        (&one["dashboard"]["title"], &one["meta"]["isSnapshot"]),
        (&json!("Then"), &json!(true))
    );
    let (_, listed) = get(&pool, "/api/dashboard/snapshots").await;
    assert_eq!(
        (&listed[0]["name"], &listed[0]["externalUrl"]),
        (&json!("incident"), &json!(""))
    );
    // A caller may choose the keys, once.
    let chosen = json!({ "dashboard": {}, "key": "mine", "deleteKey": "gone" });
    assert_eq!(
        send(&pool, "POST", "/api/snapshots", chosen.clone()).await.1["key"],
        "mine"
    );
    assert_eq!(send(&pool, "POST", "/api/snapshots", chosen).await.0, 400);
    assert_eq!(
        get(&pool, "/api/snapshots-delete/gone").await.1["id"]
            .as_i64()
            .map(|id| id > 0),
        Some(true)
    );
    assert_eq!(
        get(&pool, "/api/snapshot/shared-options").await.1["externalEnabled"],
        false
    );
    let external = json!({ "dashboard": {}, "external": true });
    assert_eq!(send(&pool, "POST", "/api/snapshots", external).await.0, 400);

    let by_delete_key = format!("/api/snapshots-delete/{}", made["deleteKey"].as_str().unwrap());
    assert_eq!(outsider(&pool, "GET", &path, None).await, 404);
    assert_eq!(outsider(&pool, "DELETE", &path, None).await, 404);
    assert_eq!(outsider(&pool, "GET", &by_delete_key, None).await, 404);
    let (_, theirs) = call(&pool, "GET", "/api/dashboard/snapshots", Some("superadmin"), None).await;
    assert_eq!(theirs, json!([]));
    set_role(&pool, "Viewer").await;
    assert_eq!(send(&pool, "POST", "/api/snapshots", new.clone()).await.0, 403);
    assert_eq!(delete(&pool, &path).await, 403);
    assert_eq!(get(&pool, &by_delete_key).await.0, 403);
    set_role(&pool, "Editor").await;
    assert_eq!(get(&pool, &by_delete_key).await.0, 200);
    assert_eq!(get(&pool, &path).await.0, 404);

    let (_, made) = send(&pool, "POST", "/api/snapshots", new).await;
    let path = format!("/api/snapshots/{}", made["key"].as_str().unwrap());
    sqlx::query("UPDATE snapshot SET expires_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(get(&pool, &path).await.0, 404);
    assert_eq!(get(&pool, "/api/dashboard/snapshots").await.1, json!([]));
}

#[sqlx::test]
async fn short_urls_redirect_inside_zenith_only(pool: PgPool) {
    setup(&pool).await;
    let new = json!({ "path": "d/cpu?from=now-1h" });
    let (status, made) = send(&pool, "POST", "/api/short-urls", new.clone()).await;
    assert_eq!(status, 200, "{made}");
    let uid = made["uid"].as_str().unwrap();
    assert_eq!(made["url"], format!("/goto/{uid}"));
    for path in ["https://evil.example", "//evil.example", "/d/x", "d\\x", "", "d/\nx"] {
        let body = json!({ "path": path });
        assert_eq!(send(&pool, "POST", "/api/short-urls", body).await.0, 400, "{path:?}");
    }

    let goto = format!("/goto/{uid}");
    let state = crate::AppState {
        pool: pool.clone(),
        secret: crate::sso::Secret::new(crate::sso::tests::SECRET).unwrap(),
    };
    let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let mut claims = crate::sso::tests::claims("user", now + 60);
    claims["email"] = json!("user@example.com");
    let ticket = crate::sso::tests::sign(crate::sso::tests::SECRET, &claims);
    let request = Request::get(&goto)
        .header(crate::sso::HEADER, ticket)
        .body(Body::empty())
        .unwrap();
    let response = crate::app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), 302);
    assert_eq!(response.headers()["location"], "../d/cpu?from=now-1h");
    // Existing unsafe rows must not become redirects, even if inserted outside the API.
    sqlx::query("UPDATE short_url SET path = $1 WHERE uid = $2")
        .bind("//evil.example")
        .bind(uid)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(send(&pool, "GET", &goto, Value::Null).await.0, 400);
    sqlx::query("UPDATE short_url SET path = $1 WHERE uid = $2")
        .bind("d/cpu?from=now-1h")
        .bind(uid)
        .execute(&pool)
        .await
        .unwrap();

    // A link that was followed stays, one that never was goes after the set number of days.
    let (_, unused) = send(&pool, "POST", "/api/short-urls", new.clone()).await;
    sqlx::query("UPDATE short_url SET created_at = now() - interval '8 days'")
        .execute(&pool)
        .await
        .unwrap();
    crate::dashboards::sharing::expire(&pool).await.unwrap();
    let count = async || -> Vec<String> {
        sqlx::query_scalar("SELECT uid FROM short_url")
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    assert_eq!(count().await.len(), 2);
    let days = vec![("short_links.expire_time", "7".to_owned())];
    crate::platform::store(&pool, &days).await.unwrap();
    crate::dashboards::sharing::expire(&pool).await.unwrap();
    assert_eq!(count().await, [uid.to_owned()]);
    assert_ne!(unused["uid"], uid);

    assert_eq!(outsider(&pool, "GET", &goto, None).await, 404);
    // Whoever may look at a page may also share where it is.
    set_role(&pool, "Viewer").await;
    assert_eq!(send(&pool, "POST", "/api/short-urls", new).await.0, 200);
}

#[sqlx::test]
async fn annotations_are_created_filtered_changed_and_deleted(pool: PgPool) {
    setup(&pool).await;
    dashboard(&pool, "d1", None, &[]).await;
    let new = json!({ "dashboardUID": "d1", "panelId": 2, "time": 1000, "timeEnd": 2000, "text": "deploy", "tags": ["release", "api"] });
    let (status, made) = send(&pool, "POST", "/api/annotations", new.clone()).await;
    assert_eq!(status, 200, "{made}");
    let path = format!("/api/annotations/{}", made["id"]);
    let graphite = json!({ "what": "outage", "when": 5, "tags": ["api"] });
    assert_eq!(send(&pool, "POST", "/api/annotations/graphite", graphite).await.0, 200);

    let count = |query: &'static str| {
        let pool = pool.clone();
        async move {
            let (status, list) = get(&pool, &format!("/api/annotations?{query}")).await;
            assert_eq!(status, 200, "{query}");
            list.as_array().unwrap().len()
        }
    };
    assert_eq!(count("").await, 2);
    assert_eq!(count("dashboardUID=d1").await, 1);
    assert_eq!(count("panelId=2").await, 1);
    assert_eq!(count("tags=release&tags=api").await, 1);
    assert_eq!(count("tags=release&tags=api&matchAny=true").await, 2);
    assert_eq!(count("from=1500&to=1600").await, 1);
    assert_eq!(count("limit=1").await, 1);
    let (_, tags) = get(&pool, "/api/annotations/tags").await;
    assert_eq!(
        tags["result"]["tags"],
        json!([{ "tag": "api", "count": 2 }, { "tag": "release", "count": 1 }])
    );

    let (_, one) = get(&pool, &path).await;
    assert_eq!((&one["dashboardUID"], &one["timeEnd"]), (&json!("d1"), &json!(2000)));
    assert_eq!(one["login"], "user@example.com");
    assert_eq!(send(&pool, "PATCH", &path, json!({ "text": "patched" })).await.0, 200);
    let (_, one) = get(&pool, &path).await;
    assert_eq!((&one["text"], &one["time"]), (&json!("patched"), &json!(1000)));
    let replace = json!({ "text": "replaced", "time": 3000 });
    assert_eq!(send(&pool, "PUT", &path, replace.clone()).await.0, 200);
    let (_, one) = get(&pool, &path).await;
    assert_eq!((&one["timeEnd"], &one["tags"]), (&json!(3000), &json!([])));

    assert_eq!(outsider(&pool, "GET", &path, None).await, 404);
    assert_eq!(outsider(&pool, "PUT", &path, Some(replace.clone())).await, 404);
    assert_eq!(outsider(&pool, "PATCH", &path, Some(replace)).await, 404);
    assert_eq!(outsider(&pool, "DELETE", &path, None).await, 404);
    assert_eq!(
        outsider(&pool, "POST", "/api/annotations", Some(new.clone())).await,
        404
    );
    let mass = json!({ "dashboardUID": "d1", "panelId": 2 });
    assert_eq!(
        outsider(&pool, "POST", "/api/annotations/mass-delete", Some(mass.clone())).await,
        404
    );
    for theirs in ["/api/annotations", "/api/annotations?dashboardUID=d1"] {
        let (_, list) = call(&pool, "GET", theirs, Some("superadmin"), None).await;
        assert_eq!(list, json!([]));
    }

    set_role(&pool, "Viewer").await;
    assert_eq!(send(&pool, "POST", "/api/annotations", new).await.0, 403);
    assert_eq!(delete(&pool, &path).await, 403);
    set_role(&pool, "Editor").await;
    assert_eq!(
        send(&pool, "POST", "/api/annotations/mass-delete", json!({})).await.0,
        400
    );
    assert_eq!(send(&pool, "POST", "/api/annotations/mass-delete", mass).await.0, 200);
    assert_eq!(get(&pool, &path).await.0, 404);
    assert_eq!(count("").await, 1);
}

#[sqlx::test]
async fn public_links_are_off_by_default_random_and_read_only(pool: PgPool) {
    setup(&pool).await;
    let body = json!({ "dashboard": {
        "uid": "d1", "title": "Public",
        "panels": [{ "id": 1, "targets": [{ "expr": "secret" }] }],
        "templating": { "list": [{ "query": "secret" }] },
    } });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", body).await.0, 200);
    set_role(&pool, "Admin").await;
    let base = "/api/dashboards/uid/d1/public-dashboards";
    assert_eq!(get(&pool, base).await.0, 404);
    let (status, link) = send(&pool, "POST", base, json!({ "accessToken": "guessable" })).await;
    assert_eq!(status, 200, "{link}");
    assert_eq!(link["isEnabled"], false);
    let token = link["accessToken"].as_str().unwrap().to_owned();
    assert_eq!(token.len(), 32);
    assert_eq!(send(&pool, "POST", base, json!({})).await.0, 409);
    assert_eq!(get(&pool, base).await.1["accessToken"], token);

    let public = format!("/api/public/dashboards/{token}");
    let anonymous = |path: String| {
        let pool = pool.clone();
        async move { call(&pool, "GET", &path, None, None).await }
    };
    assert_eq!(anonymous(public.clone()).await.0, 404);
    let one = format!("{base}/{}", link["uid"].as_str().unwrap());
    let enable = json!({ "isEnabled": true });
    assert_eq!(send(&pool, "PATCH", &one, enable.clone()).await.1["isEnabled"], true);
    let (status, seen) = anonymous(public.clone()).await;
    assert_eq!((status, &seen["dashboard"]["title"]), (200, &json!("Public")));
    assert!(!seen.to_string().contains("secret"), "{seen}");
    assert!(!seen.to_string().contains("example.com"), "{seen}");

    let note = json!({ "dashboardUID": "d1", "text": "note", "time": 1 });
    assert_eq!(send(&pool, "POST", "/api/annotations", note).await.0, 200);
    let notes = format!("{public}/annotations");
    assert_eq!(anonymous(notes.clone()).await.1, json!([]));
    let show = json!({ "annotationsEnabled": true });
    assert_eq!(send(&pool, "PATCH", &one, show).await.0, 200);
    assert_eq!(anonymous(notes).await.1[0]["text"], "note");

    let (_, none) = get(&pool, "/api/dashboards/public-dashboards?query=zzz").await;
    assert_eq!(none["totalCount"], 0, "{none}");
    let (_, past) = get(&pool, "/api/dashboards/public-dashboards?page=2&perpage=5").await;
    assert_eq!(past["publicDashboards"], json!([]), "{past}");
    let (_, listed) = get(&pool, "/api/dashboards/public-dashboards").await;
    assert_eq!(
        (&listed["totalCount"], &listed["publicDashboards"][0]["title"]),
        (&json!(1), &json!("Public"))
    );
    let (_, theirs) = call(
        &pool,
        "GET",
        "/api/dashboards/public-dashboards",
        Some("superadmin"),
        None,
    )
    .await;
    assert_eq!(theirs["totalCount"], 0);
    assert_eq!(outsider(&pool, "GET", base, None).await, 404);
    assert_eq!(outsider(&pool, "POST", base, Some(json!({}))).await, 404);
    assert_eq!(outsider(&pool, "PATCH", &one, Some(enable.clone())).await, 404);
    assert_eq!(outsider(&pool, "DELETE", &one, None).await, 404);

    set_role(&pool, "Viewer").await;
    assert_eq!(send(&pool, "PATCH", &one, enable).await.0, 403);
    assert_eq!(delete(&pool, &one).await, 403);
    set_role(&pool, "Editor").await;
    assert_eq!(delete(&pool, &one).await, 403);
    set_role(&pool, "Admin").await;
    assert_eq!(delete(&pool, &one).await, 200);
    assert_eq!(anonymous(public).await.0, 404);
}

#[sqlx::test]
async fn a_public_link_draws_library_panels_without_their_queries(pool: PgPool) {
    setup(&pool).await;
    let element = json!({ "uid": "lp", "name": "Note", "kind": 1,
        "model": { "type": "text", "title": "Shared", "targets": [{ "expr": "secret" }] } });
    assert_eq!(send(&pool, "POST", "/api/library-elements", element).await.0, 200);
    let body = json!({ "dashboard": { "uid": "p1", "title": "Public",
        "panels": [{ "id": 1, "libraryPanel": { "uid": "lp" } }] } });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", body).await.0, 200);
    set_role(&pool, "Admin").await;
    let base = "/api/dashboards/uid/p1/public-dashboards";
    let (status, link) = send(&pool, "POST", base, json!({ "isEnabled": true })).await;
    assert_eq!(status, 200, "{link}");
    let public = format!("/api/public/dashboards/{}", link["accessToken"].as_str().unwrap());
    let (status, found) = call(&pool, "GET", &public, None, None).await;
    assert_eq!(status, 200, "{found}");
    let panel = &found["dashboard"]["panels"][0];
    assert_eq!(panel["title"], "Shared", "{found}");
    assert!(panel.get("targets").is_none(), "{panel}");
}
