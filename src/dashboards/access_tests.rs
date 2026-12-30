use serde_json::{Value, json};
use sqlx::PgPool;

use super::tests::{dashboard, delete, folder, get, outsider, send, set_role, setup, uids};
use crate::tests::call;

/// Runs one write as an org Admin, then makes `user` an Editor again.
async fn as_admin(pool: &PgPool, method: &str, path: &str, body: Value) -> Value {
    set_role(pool, "Admin").await;
    let (status, reply) = send(pool, method, path, body).await;
    assert_eq!(status, 200, "{method} {path}: {reply}");
    set_role(pool, "Editor").await;
    reply
}

async fn restrict(pool: &PgPool, path: &str, items: Value) {
    as_admin(pool, "POST", path, json!({ "items": items })).await;
}

async fn user_id(pool: &PgPool) -> Value {
    get(pool, "/api/user").await.1["id"].clone()
}

async fn team(pool: &PgPool, name: &str) -> i64 {
    let made = as_admin(pool, "POST", "/api/teams", json!({ "name": name })).await;
    made["teamId"].as_i64().unwrap()
}

/// A folder `secret` with a subfolder `inner` holding dashboard `hidden`, a library panel and an
/// annotation, plus the open dashboard `open`. Returns (annotation path, public token).
async fn secret_world(pool: &PgPool) -> (String, String) {
    setup(pool).await;
    folder(pool, "secret", None).await;
    folder(pool, "inner", Some("secret")).await;
    dashboard(pool, "hidden", Some("inner"), &["classified"]).await;
    dashboard(pool, "open", None, &["plain"]).await;
    let panel = json!({ "uid": "lp", "name": "Secret panel", "kind": 1, "folderUid": "secret", "model": {} });
    assert_eq!(send(pool, "POST", "/api/library-elements", panel).await.0, 200);
    let note =
        json!({ "dashboardUID": "hidden", "panelId": 1, "text": "classified", "time": 5, "tags": ["classified"] });
    let (status, made) = send(pool, "POST", "/api/annotations", note).await;
    assert_eq!(status, 200);
    let link = json!({ "isEnabled": true, "annotationsEnabled": true });
    let link = as_admin(pool, "POST", "/api/dashboards/uid/hidden/public-dashboards", link).await;
    let copy = json!({ "dashboard": { "uid": "hidden", "title": "classified" }, "name": "classified copy" });
    assert_eq!(send(pool, "POST", "/api/snapshots", copy).await.0, 200);
    let star = "/api/user/stars/dashboard/uid/hidden";
    assert_eq!(send(pool, "POST", star, Value::Null).await.0, 200);
    let home = json!({ "homeDashboardUID": "hidden" });
    assert_eq!(send(pool, "PUT", "/api/user/preferences", home).await.0, 200);
    (
        format!("/api/annotations/{}", made["id"]),
        link["accessToken"].as_str().unwrap().to_owned(),
    )
}

#[sqlx::test]
async fn a_restricted_folder_leaks_nothing(pool: PgPool) {
    let (note, token) = secret_world(&pool).await;
    let public = format!("/api/public/dashboards/{token}");
    assert_eq!(call(&pool, "GET", &public, None, None).await.0, 200);
    restrict(&pool, "/api/folders/secret/permissions", json!([])).await;

    for path in [
        "/api/folders/secret",
        "/api/folders/inner",
        "/api/folders/secret/counts",
        "/api/folders/secret/permissions",
        "/api/dashboards/uid/hidden",
        "/api/dashboards/uid/hidden/permissions",
        "/api/dashboards/uid/hidden/versions",
        "/api/dashboards/uid/hidden/versions/1",
        "/api/dashboards/uid/hidden/versions/1/diff/1",
        "/api/dashboards/uid/hidden/public-dashboards",
        "/api/library-elements/lp",
        "/api/library-elements/lp/connections/",
        "/api/library-elements/name/Secret%20panel",
        note.as_str(),
    ] {
        assert_eq!(get(&pool, path).await.0, 404, "{path}");
    }
    for path in [
        "/api/search",
        "/api/search?query=hidden",
        "/api/search?starred=true",
        "/api/search?folderUIDs=inner",
        "/api/search?tag=classified",
        "/api/folders",
        "/api/folders?parentUid=secret",
        "/api/dashboards/tags",
        "/api/annotations",
        "/api/annotations?dashboardUID=hidden",
        "/api/annotations/tags",
        "/api/dashboard/snapshots",
        "/api/library-elements",
        "/api/dashboards/public-dashboards",
        "/api/dashboards/home",
    ] {
        let (status, body) = get(&pool, path).await;
        let text = body.to_string();
        assert_eq!(status, 200, "{path}");
        for word in ["hidden", "classified", "secret", "Secret", "inner"] {
            assert!(!text.contains(word), "{path} leaks {word}: {text}");
        }
    }
    for path in [public.clone(), format!("{public}/annotations")] {
        assert_eq!(call(&pool, "GET", &path, None, None).await.0, 404, "{path}");
    }

    let star = "/api/user/stars/dashboard/uid/hidden";
    for (method, path, body) in [
        (
            "POST",
            "/api/dashboards/db",
            json!({ "dashboard": { "uid": "hidden", "title": "x" }, "overwrite": true }),
        ),
        (
            "POST",
            "/api/dashboards/db",
            json!({ "dashboard": { "title": "x" }, "folderUid": "inner" }),
        ),
        ("POST", "/api/dashboards/uid/hidden/restore", json!({ "version": 1 })),
        ("DELETE", "/api/dashboards/uid/hidden", Value::Null),
        ("POST", "/api/folders", json!({ "title": "x", "parentUid": "secret" })),
        ("PUT", "/api/folders/secret", json!({ "title": "x", "overwrite": true })),
        ("POST", "/api/folders/inner/move", json!({})),
        ("DELETE", "/api/folders/secret?forceDeleteDashboards=true", Value::Null),
        ("POST", star, Value::Null),
        ("PUT", "/api/user/preferences", json!({ "homeDashboardUID": "hidden" })),
        (
            "POST",
            "/api/annotations",
            json!({ "dashboardUID": "hidden", "text": "x" }),
        ),
        (
            "POST",
            "/api/annotations/mass-delete",
            json!({ "dashboardUID": "hidden", "panelId": 1 }),
        ),
        ("PATCH", note.as_str(), json!({ "text": "x" })),
        ("DELETE", note.as_str(), Value::Null),
        (
            "PATCH",
            "/api/library-elements/lp",
            json!({ "version": 1, "name": "x" }),
        ),
        ("DELETE", "/api/library-elements/lp", Value::Null),
        (
            "POST",
            "/api/library-elements",
            json!({ "name": "x", "kind": 1, "model": {}, "folderUid": "secret" }),
        ),
    ] {
        assert_eq!(send(&pool, method, path, body).await.0, 404, "{method} {path}");
    }

    // Publishing is an Admin's.
    let publish = "/api/dashboards/uid/hidden/public-dashboards";
    assert_eq!(send(&pool, "POST", publish, json!({})).await.0, 403);

    // An org Admin still sees everything, but cannot publish what is restricted.
    set_role(&pool, "Admin").await;
    assert_eq!(get(&pool, "/api/dashboards/uid/hidden").await.0, 200);
    let (_, links) = get(&pool, "/api/dashboards/uid/hidden/public-dashboards").await;
    let one = format!(
        "/api/dashboards/uid/hidden/public-dashboards/{}",
        links["uid"].as_str().unwrap()
    );
    assert_eq!(send(&pool, "PATCH", &one, json!({ "isEnabled": true })).await.0, 400);
    assert_eq!(call(&pool, "GET", &public, None, None).await.0, 404);
}

#[sqlx::test]
async fn grants_for_users_teams_and_roles_are_inherited(pool: PgPool) {
    secret_world(&pool).await;
    let me = user_id(&pool).await;
    let folder_acl = "/api/folders/secret/permissions";
    let dashboard_acl = "/api/dashboards/uid/hidden/permissions";

    // A grant on the dashboard alone shows it, without naming its hidden folder.
    restrict(&pool, folder_acl, json!([])).await;
    restrict(&pool, dashboard_acl, json!([{ "userId": me, "permission": 1 }])).await;
    let (status, full) = get(&pool, "/api/dashboards/uid/hidden").await;
    assert_eq!((status, &full["meta"]["canSave"]), (200, &json!(false)));
    assert_eq!(full["meta"]["folderUid"], Value::Null);
    let (_, found) = get(&pool, "/api/search?query=hidden").await;
    assert_eq!((uids(&found), &found[0]["folderTitle"]), (vec!["hidden"], &Value::Null));
    assert_eq!(delete(&pool, "/api/dashboards/uid/hidden").await, 403);
    let save = json!({ "dashboard": { "uid": "hidden", "title": "x" }, "folderUid": "inner", "overwrite": true });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", save.clone()).await.0, 403);

    // A team grant on the parent folder reaches the dashboard below.
    let id = team(&pool, "ops").await;
    as_admin(
        &pool,
        "POST",
        &format!("/api/teams/{id}/members"),
        json!({ "userId": me }),
    )
    .await;
    restrict(&pool, folder_acl, json!([{ "teamId": id, "permission": 2 }])).await;
    assert_eq!(get(&pool, "/api/folders/inner").await.1["canSave"], true);
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", save).await.0, 200);
    assert_eq!(get(&pool, "/api/library-elements/lp").await.0, 200);
    set_role(&pool, "Viewer").await;
    assert_eq!(get(&pool, "/api/folders/inner").await.0, 200);
    assert_eq!(delete(&pool, "/api/dashboards/uid/hidden").await, 403);
    set_role(&pool, "Editor").await;
    assert_eq!(send(&pool, "POST", folder_acl, json!({ "items": [] })).await.0, 403);

    let (_, listed) = get(&pool, "/api/search?folderUIDs=inner").await;
    assert_eq!(uids(&listed), ["hidden"]);
    set_role(&pool, "Admin").await;
    let (_, acl) = get(&pool, dashboard_acl).await;
    let inherited: Vec<_> = acl
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["inherited"].as_bool().unwrap())
        .collect();
    assert_eq!(inherited.len(), 2);
    assert!(inherited.contains(&true) && inherited.contains(&false));
    for bad in [
        json!([{ "permission": 1 }]),
        json!([{ "role": "Viewer", "userId": me, "permission": 1 }]),
        json!([{ "role": "Viewer", "permission": 3 }]),
        json!([{ "role": "Boss", "permission": 1 }]),
    ] {
        let (status, _) = send(&pool, "POST", folder_acl, json!({ "items": bad })).await;
        assert_eq!(status, 400, "{bad}");
    }
    for unknown in [
        json!([{ "userId": 999_999, "permission": 1 }]),
        json!([{ "teamId": 999_999, "permission": 1 }]),
    ] {
        let (status, _) = send(&pool, "POST", folder_acl, json!({ "items": unknown })).await;
        assert_eq!(status, 404, "{unknown}");
    }
    set_role(&pool, "Editor").await;

    restrict(&pool, folder_acl, json!([{ "role": "Viewer", "permission": 1 }])).await;
    assert_eq!(get(&pool, "/api/folders/secret").await.0, 200);

    for path in [folder_acl, dashboard_acl] {
        assert_eq!(outsider(&pool, "GET", path, None).await, 404, "{path}");
        assert_eq!(outsider(&pool, "POST", path, Some(json!({ "items": [] }))).await, 404);
    }
    // Without a custom list the role defaults are shown.
    set_role(&pool, "Admin").await;
    folder(&pool, "plain", None).await;
    let (_, defaults) = get(&pool, "/api/folders/plain/permissions").await;
    assert_eq!(defaults.as_array().unwrap().len(), 2);
}

#[sqlx::test]
async fn team_preferences_belong_to_the_team(pool: PgPool) {
    setup(&pool).await;
    dashboard(&pool, "home", None, &[]).await;
    let me = user_id(&pool).await;
    let id = team(&pool, "ops").await;
    let path = format!("/api/teams/{id}/preferences");
    let prefs = json!({ "theme": "dark", "homeDashboardUID": "home" });
    assert_eq!(get(&pool, &path).await.0, 403);
    assert_eq!(send(&pool, "PUT", &path, prefs.clone()).await.0, 403);
    as_admin(
        &pool,
        "POST",
        &format!("/api/teams/{id}/members"),
        json!({ "userId": me }),
    )
    .await;
    assert_eq!(get(&pool, &path).await, (200, json!({})));
    assert_eq!(send(&pool, "PUT", &path, prefs.clone()).await.0, 403);
    as_admin(
        &pool,
        "PUT",
        &format!("/api/teams/{id}/members/{me}"),
        json!({ "permission": 4 }),
    )
    .await;
    assert_eq!(send(&pool, "PUT", &path, prefs.clone()).await.0, 200);
    assert_eq!(get(&pool, &path).await.1["theme"], "dark");
    assert_eq!(
        get(&pool, "/api/dashboards/home").await.1["redirectUri"],
        "/d/home/home"
    );
    assert_eq!(outsider(&pool, "GET", &path, None).await, 404);
    assert_eq!(outsider(&pool, "PUT", &path, Some(prefs)).await, 404);
}

fn with_variable(uid: &str) -> Value {
    json!({ "dashboard": { "uid": uid, "title": uid, "templating": { "list": [
        { "name": "env", "type": "custom", "query": "prod,dev", "current": { "value": uid } },
    ] } } })
}

#[sqlx::test]
async fn identical_variables_are_found_and_shared(pool: PgPool) {
    setup(&pool).await;
    for uid in ["a", "b"] {
        assert_eq!(
            send(&pool, "POST", "/api/dashboards/db", with_variable(uid)).await.0,
            200
        );
    }
    let base = "/api/dashboards/variables/shared-clusters";
    let (status, found) = get(&pool, base).await;
    assert_eq!((status, &found["totalClusters"]), (200, &json!(1)));
    let cluster = &found["clusters"][0];
    assert_eq!((&cluster["name"], &cluster["count"]), (&json!("env"), &json!(2)));
    let id = cluster["id"].as_str().unwrap().to_owned();
    let (_, seen) = get(&pool, &format!("{base}/occurrences?id={id}")).await;
    assert_eq!(seen["occurrences"].as_array().unwrap().len(), 2);
    assert_eq!(send(&pool, "POST", &format!("{base}/rescan"), Value::Null).await.0, 200);

    let (_, theirs) = call(&pool, "GET", base, Some("superadmin"), None).await;
    assert_eq!(theirs["totalClusters"], 0);
    let occurrences = format!("{base}/occurrences?id={id}");
    assert_eq!(outsider(&pool, "GET", &occurrences, None).await, 404);
    let promote = json!({ "clusterId": id });
    let path = "/api/dashboards/variables/promote";
    assert_eq!(outsider(&pool, "POST", path, Some(promote.clone())).await, 404);
    set_role(&pool, "Viewer").await;
    assert_eq!(send(&pool, "POST", path, promote.clone()).await.0, 403);
    set_role(&pool, "Editor").await;

    // A variable of the whole org is an Admin's.
    assert_eq!(send(&pool, "POST", path, promote.clone()).await.0, 403);
    let done = as_admin(&pool, "POST", path, promote).await;
    assert_eq!((&done["variableName"], &done["remaining"]), (&json!("env"), &json!(0)));
    assert_eq!(done["results"][0]["status"], "updated");
    let (_, elements) = get(&pool, "/api/library-elements?kind=2").await;
    let shared = elements["result"]["elements"][0]["uid"].as_str().unwrap().to_owned();
    assert_eq!(elements["result"]["elements"][0]["meta"]["connectedDashboards"], 2);
    let element = format!("/api/library-elements/{shared}");
    assert_eq!(delete(&pool, &element).await, 403);

    let change = json!({ "kind": 2, "version": 1, "model": { "name": "env", "type": "custom", "query": "qa" } });
    assert_eq!(send(&pool, "PATCH", &element, change).await.0, 200);
    let (_, full) = get(&pool, "/api/dashboards/uid/a").await;
    let entry = &full["dashboard"]["templating"]["list"][0];
    assert_eq!(
        (&entry["query"], &entry["libraryVariable"]["uid"]),
        (&json!("qa"), &json!(shared))
    );
}

#[sqlx::test]
async fn interpolate_fills_inputs_without_saving(pool: PgPool) {
    setup(&pool).await;
    let body = json!({
        "dashboard": { "uid": "tmp", "title": "${NAME}" },
        "inputs": [{ "name": "NAME", "value": "Filled" }],
    });
    let (status, done) = send(&pool, "POST", "/api/dashboards/interpolate", body).await;
    assert_eq!((status, &done["title"]), (200, &json!("Filled")));
    assert_eq!(get(&pool, "/api/dashboards/uid/tmp").await.0, 404);
}

#[sqlx::test]
async fn only_the_newest_versions_are_kept(pool: PgPool) {
    setup(&pool).await;
    for _ in 0..23 {
        let body = json!({ "dashboard": { "uid": "d", "title": "d" }, "overwrite": true });
        assert_eq!(send(&pool, "POST", "/api/dashboards/db", body).await.0, 200);
    }
    let (_, list) = get(&pool, "/api/dashboards/uid/d/versions").await;
    let versions = list["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 20);
    assert_eq!(versions[19]["version"], 4);
    assert_eq!(super::store::versions_to_keep(None), 20);
    assert_eq!(super::store::versions_to_keep(Some("5")), 5);
    assert_eq!(super::store::versions_to_keep(Some("0")), 1);
    assert_eq!(super::store::versions_to_keep(Some("many")), 20);
}

#[sqlx::test]
async fn a_public_panel_runs_the_stored_query_only(pool: PgPool) {
    setup(&pool).await;
    let source = json!({ "name": "T", "type": "testdata", "uid": "t1" });
    as_admin(&pool, "POST", "/api/datasources", source).await;
    let target = |id: &str, scenario: &str, hide: bool| json!({ "refId": id, "datasource": { "uid": "t1" }, "scenarioId": scenario, "stringInput": "1,2,3", "hide": hide });
    let body = json!({ "dashboard": {
        "uid": "d", "title": "d", "time": { "from": "1000000", "to": "2000000" },
        "panels": [{ "id": 1, "type": "row", "panels": [{ "id": 2, "targets": [
            target("A", "csv_metric_values", false),
            target("B", "csv_metric_values", true),
            target("C", "no-such-scenario", false),
        ] }] }],
    } });
    assert_eq!(send(&pool, "POST", "/api/dashboards/db", body).await.0, 200);
    set_role(&pool, "Admin").await;
    let base = "/api/dashboards/uid/d/public-dashboards";
    let (_, link) = send(&pool, "POST", base, json!({})).await;
    let token = link["accessToken"].as_str().unwrap().to_owned();
    let one = format!("{base}/{}", link["uid"].as_str().unwrap());
    let path = format!("/api/public/dashboards/{token}/panels/2/query");
    let visit = |path: String, body: Value| {
        let pool = pool.clone();
        async move { call(&pool, "POST", &path, None, Some(body)).await }
    };
    let forged = json!({ "from": "0", "to": "3000000000", "queries": [{ "refId": "Z", "scenarioId": "random_walk" }] });
    assert_eq!(visit(path.clone(), forged.clone()).await.0, 404);
    assert_eq!(send(&pool, "PATCH", &one, json!({ "isEnabled": true })).await.0, 200);

    let (status, reply) = visit(path.clone(), forged.clone()).await;
    assert_eq!(status, 400, "{reply}");
    let results = reply["results"].as_object().unwrap();
    assert_eq!(results.keys().collect::<Vec<_>>(), ["A", "C"]);
    let values = &results["A"]["frames"][0]["data"]["values"];
    assert_eq!(values[0], json!([1_000_000, 1_500_000, 2_000_000]));
    assert_eq!(values[1], json!([1.0, 2.0, 3.0]));
    assert_eq!(results["C"]["error"], "The query failed");
    assert!(!reply.to_string().contains("no-such-scenario"), "{reply}");

    let choose = json!({ "timeSelectionEnabled": true });
    assert_eq!(send(&pool, "PATCH", &one, choose).await.0, 200);
    let (_, reply) = visit(path.clone(), forged.clone()).await;
    // 31 days before `to`, not the whole range that was asked for.
    assert_eq!(reply["results"]["A"]["frames"][0]["data"]["values"][0][0], 321_600_000);

    let missing = format!("/api/public/dashboards/{token}/panels/9/query");
    assert_eq!(visit(missing, json!({})).await.0, 404);
    restrict(&pool, "/api/dashboards/uid/d/permissions", json!([])).await;
    assert_eq!(visit(path, json!({})).await.0, 404);
}

#[sqlx::test]
async fn a_dashboard_file_is_the_home_of_those_who_chose_none(pool: PgPool) {
    let path = std::env::temp_dir().join(format!("zenith-home-{}.json", std::process::id()));
    std::fs::write(&path, r#"{ "title": "Start here", "panels": [] }"#).unwrap();
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('dashboards.default_home_dashboard_path', $1)")
        .bind(path.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        let found = crate::tests::call(&pool, "GET", "/api/dashboards/home", Some("superadmin"), None)
            .await
            .1;
        assert_eq!(found["redirectUri"], "/d/default-home/start-here", "{found}");
    }
    let versions: i64 = sqlx::query_scalar("SELECT count(*) FROM dashboard_version")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(versions, 1);
    std::fs::remove_file(path).unwrap();
}

#[sqlx::test]
async fn public_mode_lets_anyone_keep_a_snapshot(pool: PgPool) {
    crate::tests::call(&pool, "GET", "/api/user", Some("superadmin"), None).await;
    let body = json!({ "dashboard": { "title": "T" } });
    let denied = crate::tests::call(&pool, "POST", "/api/snapshots", None, Some(body.clone())).await;
    assert_eq!(denied.0, 401);
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('snapshots.public_mode', 'true')")
        .execute(&pool)
        .await
        .unwrap();
    let made = crate::tests::call(&pool, "POST", "/api/snapshots", None, Some(body)).await;
    assert_eq!(made.0, 200, "{}", made.1);
    let delete = made.1["deleteUrl"].as_str().unwrap().to_owned();
    assert_eq!(crate::tests::call(&pool, "GET", &delete, None, None).await.0, 200);
}
