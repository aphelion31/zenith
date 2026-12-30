use serde_json::{Value, json};
use sqlx::PgPool;

use crate::tests::call;

const ME: Option<&str> = Some("superadmin");
const BOARDS: &str = "/apis/dashboard.grafana.app/v1/namespaces/default/dashboards";
const VARIABLES: &str = "/apis/dashboard.grafana.app/v2beta1/namespaces/default/variables";

#[sqlx::test]
async fn shared_variables_are_resources_and_global_writes_require_admin(pool: PgPool) {
    let input = json!({"apiVersion":"dashboard.grafana.app/v2beta1", "kind":"Variable",
        "metadata":{}, "spec":{"kind":"CustomVariable","spec":{"name":"env","query":"dev,prod"}}});
    assert_eq!(call(&pool, "POST", VARIABLES, None, Some(input.clone())).await.0, 401);
    assert_eq!(
        call(&pool, "POST", VARIABLES, Some("user"), Some(input.clone()))
            .await
            .0,
        403
    );
    let made = ok(&pool, "POST", VARIABLES, input).await;
    assert_eq!(made["metadata"]["name"], "env");
    assert_eq!(made["spec"]["kind"], "CustomVariable");
    let listed = call(&pool, "GET", VARIABLES, Some("user"), None).await;
    assert_eq!(listed.0, 200);
    assert_eq!(listed.1["items"][0]["spec"]["spec"]["query"], "dev,prod");
    assert_eq!(
        call(&pool, "GET", &format!("{VARIABLES}/env"), Some("user"), None)
            .await
            .0,
        200
    );
    assert_eq!(
        call(&pool, "DELETE", &format!("{VARIABLES}/env"), Some("user"), None)
            .await
            .0,
        403
    );
    sqlx::query("UPDATE org_member SET role = $1 WHERE account_id = (SELECT id FROM account WHERE NOT is_admin)")
        .bind("Editor")
        .execute(&pool)
        .await
        .unwrap();
    let patch = json!({"spec":{"kind":"CustomVariable","spec":{"name":"env","query":"prod"}}});
    assert_eq!(
        call(
            &pool,
            "PATCH",
            &format!("{VARIABLES}/env"),
            Some("user"),
            Some(patch.clone())
        )
        .await
        .0,
        403
    );
    sqlx::query("UPDATE org_member SET role = $1 WHERE account_id = (SELECT id FROM account WHERE NOT is_admin)")
        .bind("Admin")
        .execute(&pool)
        .await
        .unwrap();
    let changed = call(&pool, "PATCH", &format!("{VARIABLES}/env"), Some("user"), Some(patch)).await;
    assert_eq!(changed.0, 200);
    assert_eq!(changed.1["spec"]["spec"]["query"], "prod");
    let duplicate = json!({"metadata":{},"spec":{"kind":"ConstantVariable","spec":{"name":"env"}}});
    assert_eq!(
        call(&pool, "POST", VARIABLES, Some("user"), Some(duplicate)).await.0,
        409
    );
    let invalid = json!({"metadata":{},"spec":{"kind":"ConstantVariable","spec":{"name":"bad-name"}}});
    assert_eq!(call(&pool, "POST", VARIABLES, Some("user"), Some(invalid)).await.0, 400);
    assert_eq!(
        call(&pool, "DELETE", &format!("{VARIABLES}/env"), Some("user"), None)
            .await
            .0,
        200
    );
    assert_eq!(
        call(&pool, "GET", &VARIABLES.replace("/default/", "/org-9/"), ME, None)
            .await
            .0,
        403
    );
}

#[sqlx::test]
async fn shared_folder_variables_follow_folder_access(pool: PgPool) {
    ok(
        &pool,
        "POST",
        "/api/folders",
        json!({"uid":"vars", "title":"Variables"}),
    )
    .await;
    let input = json!({"metadata":{"annotations":{"grafana.app/folder":"vars"}},
        "spec":{"kind":"ConstantVariable","spec":{"name":"region","query":"west"}}});
    let created = ok(&pool, "POST", VARIABLES, input.clone()).await;
    assert_eq!(created["metadata"]["name"], "region--vars");
    assert_eq!(created["metadata"]["labels"]["grafana.app/folder"], "vars");
    let global = ok(
        &pool,
        "GET",
        &format!("{VARIABLES}?labelSelector=%21grafana.app%2Ffolder"),
        Value::Null,
    )
    .await;
    assert_eq!(global["items"], json!([]));
    let scoped = ok(
        &pool,
        "GET",
        &format!("{VARIABLES}?labelSelector=grafana.app%2Ffolder%3Dvars"),
        Value::Null,
    )
    .await;
    assert_eq!(scoped["items"].as_array().unwrap().len(), 1);
    ok(&pool, "POST", "/api/folders/vars/permissions", json!({"items":[]})).await;
    assert_eq!(
        call(&pool, "GET", &format!("{VARIABLES}/region--vars"), Some("user"), None)
            .await
            .0,
        404
    );
    let listed = call(&pool, "GET", VARIABLES, Some("user"), None).await.1;
    assert_eq!(listed["items"], json!([]));
    sqlx::query("UPDATE org_member SET role = $1 WHERE account_id = (SELECT id FROM account WHERE NOT is_admin)")
        .bind("Editor")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(call(&pool, "POST", VARIABLES, Some("user"), Some(input)).await.0, 404);
}

async fn ok(pool: &PgPool, method: &str, path: &str, body: Value) -> Value {
    let body = (!body.is_null()).then_some(body);
    let (status, found) = call(pool, method, path, ME, body).await;
    assert!(status < 300, "{method} {path}: {status} {found}");
    found
}

#[sqlx::test]
async fn short_url_resource_uses_existing_safe_storage(pool: PgPool) {
    let url = "/apis/shorturl.grafana.app/v1beta1/namespaces/default/shorturls";
    let path = "d/cpu?viewPanel=2&from=1700000000000&to=1700003600000&theme=light";
    let body =
        json!({"apiVersion":"shorturl.grafana.app/v1beta1","kind":"ShortURL","metadata":{},"spec":{"path":path}});
    let (status, made) = call(&pool, "POST", url, ME, Some(body.clone())).await;
    assert_eq!(status, 201, "{made}");
    assert_eq!(made["spec"]["path"], path);
    let uid = made["metadata"]["name"].as_str().unwrap();
    let stored: String = sqlx::query_scalar("SELECT path FROM short_url WHERE uid = $1")
        .bind(uid)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, path);
    for bad in [
        "https://evil.example",
        "//evil.example",
        "/d/x",
        "d/../admin",
        "d\\\\x",
        "javascript:alert(1)",
    ] {
        let mut input = body.clone();
        input["spec"]["path"] = json!(bad);
        assert_eq!(call(&pool, "POST", url, ME, Some(input)).await.0, 400, "{bad}");
    }
    assert_eq!(
        call(&pool, "POST", &url.replace("/default/", "/org-9/"), ME, Some(body))
            .await
            .0,
        403
    );
    assert_eq!(call(&pool, "POST", url, None, None).await.0, 401);
}

#[sqlx::test]
async fn groups_and_their_versions_are_told(pool: PgPool) {
    let all = ok(&pool, "GET", "/apis", Value::Null).await;
    assert_eq!(all["groups"][0]["name"], "dashboard.grafana.app");
    let one = ok(&pool, "GET", "/apis/dashboard.grafana.app/", Value::Null).await;
    assert_eq!(one["preferredVersion"]["version"], "v1");
    assert_eq!(one["versions"][1]["version"], "v2");
    let (status, _) = call(&pool, "GET", "/apis/nothing.test", ME, None).await;
    assert_eq!(status, 404);
    let (status, _) = call(&pool, "GET", "/apis", None, None).await;
    assert_eq!(status, 401);
}

#[sqlx::test]
async fn a_dashboard_is_made_read_changed_and_deleted_as_a_resource(pool: PgPool) {
    let new = json!({ "metadata": { "generateName": "a" },
        "spec": { "title": "Load", "uid": "", "panels": [{ "id": 1, "type": "text", "title": "Note" }] } });
    let made = ok(&pool, "POST", BOARDS, new).await;
    let name = made["metadata"]["name"].as_str().unwrap().to_owned();
    assert_eq!(made["metadata"]["generation"], 1);
    let one = format!("{BOARDS}/{name}");
    let mut dto = ok(&pool, "GET", &format!("{one}/dto"), Value::Null).await;
    assert_eq!(dto["kind"], "DashboardWithAccessInfo");
    assert_eq!(dto["access"]["canSave"], true);
    assert_eq!(dto["spec"]["title"], "Load");

    // The frontend sends no resource version, so the last write wins.
    dto["spec"]["title"] = json!("Load average");
    dto["spec"]["version"] = json!(1);
    dto["metadata"]["resourceVersion"] = json!("");
    let saved = ok(&pool, "PUT", &one, dto.clone()).await;
    assert_eq!(saved["metadata"]["generation"], 2);
    ok(&pool, "PUT", &one, dto.clone()).await;
    // A client that names an old resource version is told so.
    dto["metadata"]["resourceVersion"] = json!("1");
    let (status, refused) = call(&pool, "PUT", &one, ME, Some(dto)).await;
    assert_eq!(status, 409);
    assert_eq!(refused["kind"], "Status");
    assert_eq!(refused["reason"], "Conflict");
    let taken = json!({ "metadata": { "name": name }, "spec": { "title": "Again" } });
    assert_eq!(
        call(&pool, "POST", BOARDS, ME, Some(taken)).await.1["reason"],
        "AlreadyExists"
    );

    let two = one.replace("/v1/", "/v2/");
    let mut found = ok(&pool, "GET", &format!("{two}/dto"), Value::Null).await;
    assert_eq!(found["spec"]["elements"].as_object().unwrap().len(), 1, "{found}");
    found["spec"]["title"] = json!("From version two");
    ok(&pool, "PUT", &two, found).await;
    let found = ok(&pool, "GET", &one, Value::Null).await;
    assert_eq!(found["spec"]["title"], "From version two");
    assert_eq!(found["spec"]["panels"][0]["title"], "Note");

    let history =
        format!("{BOARDS}?labelSelector=grafana.app%2Fget-history%3Dtrue&fieldSelector=metadata.name%3D{name}&limit=2");
    let history = ok(&pool, "GET", &history, Value::Null).await;
    assert_eq!(history["items"][0]["metadata"]["generation"], 4);
    assert_eq!(history["items"].as_array().unwrap().len(), 2);
    assert_ne!(history["metadata"]["continue"], "");

    let elsewhere = one.replace("/default/", "/org-9/");
    assert_eq!(call(&pool, "GET", &elsewhere, ME, None).await.0, 403);
    assert_eq!(ok(&pool, "DELETE", &one, Value::Null).await["status"], "Success");
    assert_eq!(call(&pool, "GET", &one, ME, None).await.0, 404);
}

#[sqlx::test]
async fn preferences_are_patched_and_merged(pool: PgPool) {
    let base = "/apis/preferences.grafana.app/v1/namespaces/default/preferences";
    let mine = ok(
        &pool,
        "GET",
        &format!("{base}?fieldSelector=metadata.name%3Dnamespace"),
        Value::Null,
    )
    .await;
    assert_eq!(mine["items"][0]["metadata"]["name"], "namespace");
    let org = json!({ "spec": { "theme": "light", "timezone": "utc" } });
    ok(&pool, "PATCH", &format!("{base}/namespace"), org).await;
    let list = ok(&pool, "GET", base, Value::Null).await;
    let user = list["items"][1]["metadata"]["name"].as_str().unwrap().to_owned();
    ok(
        &pool,
        "PATCH",
        &format!("{base}/{user}"),
        json!({ "spec": { "theme": "dark" } }),
    )
    .await;
    let merged = ok(&pool, "GET", &format!("{base}/merged"), Value::Null).await;
    assert_eq!(merged["spec"], json!({ "theme": "dark", "timezone": "utc" }));
    assert_eq!(call(&pool, "GET", &format!("{base}/user-999"), ME, None).await.0, 404);
}

#[sqlx::test]
async fn a_rule_search_is_saved_for_later_by_its_owner(pool: PgPool) {
    let list = ok(
        &pool,
        "GET",
        "/apis/preferences.grafana.app/v1/namespaces/default/preferences",
        Value::Null,
    )
    .await;
    let user = list["items"][1]["metadata"]["name"]
        .as_str()
        .unwrap()
        .replace("user-", "");
    // The rule list keeps its saved searches as one JSON text under `alerting:<user>`.
    let base = "/apis/userstorage.grafana.app/v0alpha1/namespaces/default/user-storage";
    let mine = format!("{base}/alerting:{user}");
    let saved =
        |name: &str| json!([{ "id": "1", "name": name, "query": "state:firing", "isDefault": true }]).to_string();
    let new = json!({ "metadata": { "name": format!("alerting:{user}"), "labels": { "user": user, "service": "alerting" } },
        "spec": { "data": { "savedSearches": saved("Firing") } } });
    ok(&pool, "POST", &format!("{base}/"), new).await;
    ok(
        &pool,
        "PATCH",
        &mine,
        json!({ "spec": { "data": { "savedSearches": saved("Now") } } }),
    )
    .await;
    let read = ok(&pool, "GET", &mine, Value::Null).await;
    assert_eq!(read["spec"]["data"]["savedSearches"], saved("Now"));
    assert_eq!(call(&pool, "GET", &mine, Some("user"), None).await.0, 404);
}

#[sqlx::test]
async fn user_storage_and_names_belong_to_the_caller(pool: PgPool) {
    let list = ok(
        &pool,
        "GET",
        "/apis/preferences.grafana.app/v1/namespaces/default/preferences",
        Value::Null,
    )
    .await;
    let user = list["items"][1]["metadata"]["name"]
        .as_str()
        .unwrap()
        .replace("user-", "");
    let base = "/apis/userstorage.grafana.app/v0alpha1/namespaces/default/user-storage";
    let mine = format!("{base}/explore:{user}");
    assert_eq!(call(&pool, "GET", &mine, ME, None).await.0, 404);
    let new = json!({ "metadata": { "name": format!("explore:{user}") }, "spec": { "data": { "a": "1", "b": "2" } } });
    ok(&pool, "POST", &format!("{base}/"), new.clone()).await;
    assert_eq!(call(&pool, "POST", base, ME, Some(new)).await.0, 409);
    let read = ok(&pool, "GET", &mine, Value::Null).await;
    let original_version = read["metadata"]["resourceVersion"].clone();
    let changed = ok(&pool, "PATCH", &mine, json!({"spec":{"data":{"a":"temporary"}}})).await;
    let restored = ok(&pool, "PATCH", &mine, json!({"spec":{"data":{"a":"1"}}})).await;
    assert_ne!(
        changed["metadata"]["resourceVersion"],
        restored["metadata"]["resourceVersion"]
    );
    assert_ne!(original_version, restored["metadata"]["resourceVersion"]);
    assert_eq!(
        call(
            &pool,
            "PATCH",
            &mine,
            ME,
            Some(json!({"metadata":{"resourceVersion":original_version},"spec":{"data":{"a":"stale"}}}))
        )
        .await
        .0,
        409
    );
    let read = restored;
    assert_eq!(
        call(
            &pool,
            "PUT",
            "/api/user/storage/explore",
            ME,
            Some(json!({"data":{"a":"1","b":"2"}}))
        )
        .await
        .0,
        200
    );
    assert_eq!(call(&pool, "PUT", &mine, ME, Some(json!({"metadata":{"name":format!("explore:{user}"),"resourceVersion":read["metadata"]["resourceVersion"]},"spec":{"data":{"a":"stale"}}}))).await.0, 409);
    let read = ok(&pool, "GET", &mine, Value::Null).await;
    let replacement = json!({ "metadata": { "name": format!("explore:{user}"), "resourceVersion": read["metadata"]["resourceVersion"] }, "spec": { "data": { "only": "new" } } });
    let replaced = call(&pool, "PUT", &mine, ME, Some(replacement.clone())).await;
    assert_eq!(replaced.0, 200);
    assert_eq!(replaced.1["spec"]["data"], json!({"only":"new"}));
    assert_eq!(call(&pool, "PUT", &mine, ME, Some(replacement.clone())).await.0, 409);
    assert_eq!(call(&pool, "PUT", &mine, Some("user"), Some(replacement)).await.0, 404);
    assert_eq!(
        call(&pool, "GET", &mine, ME, None).await.1["spec"]["data"],
        json!({"only":"new"})
    );
    let read = ok(&pool, "GET", &mine, Value::Null).await;
    let patch = json!({ "metadata": { "resourceVersion": read["metadata"]["resourceVersion"] },
                        "spec": { "data": { "a": null, "c": "3" } } });
    let after = ok(&pool, "PATCH", &mine, patch.clone()).await;
    assert_eq!(after["spec"]["data"], json!({ "only": "new", "c": "3" }));
    assert_eq!(call(&pool, "PATCH", &mine, ME, Some(patch)).await.0, 409);
    let other = format!("{base}/explore:999");
    assert_eq!(call(&pool, "GET", &other, ME, None).await.0, 404);

    // Both signed-in users store the same service independently.
    call(&pool, "GET", "/api/user", Some("user"), None).await;
    let user_id: i64 = sqlx::query_scalar("SELECT id FROM account WHERE NOT is_admin LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    let theirs = format!("{base}/explore:{user_id}");
    assert_eq!(call(&pool, "GET", &theirs, Some("user"), None).await.0, 404);
    let input = json!({ "metadata": { "name": format!("explore:{user_id}") }, "spec": { "data": { "b": "private" } } });
    assert_eq!(call(&pool, "POST", base, Some("user"), Some(input)).await.0, 201);
    assert_eq!(
        call(&pool, "GET", &theirs, Some("user"), None).await.1["spec"]["data"],
        json!({"b": "private"})
    );
    assert_eq!(call(&pool, "GET", &mine, Some("user"), None).await.0, 404);
    assert_eq!(call(&pool, "GET", &theirs, ME, None).await.0, 404);
    assert_eq!(
        call(&pool, "GET", &mine, ME, None).await.1["spec"]["data"],
        json!({"only": "new", "c": "3"})
    );

    let shown = format!("/apis/iam.grafana.app/v0alpha1/namespaces/default/display?key=user:{user}&key=user:999");
    let shown = ok(&pool, "GET", &shown, Value::Null).await;
    assert_eq!(shown["display"].as_array().unwrap().len(), 1, "{shown}");
}

#[sqlx::test]
async fn alert_saved_searches_persist_per_user_with_versioned_updates(pool: PgPool) {
    let list = ok(
        &pool,
        "GET",
        "/apis/preferences.grafana.app/v1/namespaces/default/preferences",
        Value::Null,
    )
    .await;
    let user = list["items"][1]["metadata"]["name"]
        .as_str()
        .unwrap()
        .replace("user-", "");
    let base = "/apis/userstorage.grafana.app/v0alpha1/namespaces/default/user-storage";
    let name = format!("alerting:{user}");
    let item = format!("{base}/{name}");
    let saved =
        json!([{"id":"id-1","name":"Critical","query":"state:firing","isDefault":true,"createdAt":1}]).to_string();
    let input = json!({"metadata":{"name":name,"labels":{"user":user,"service":"alerting"}},"spec":{"data":{"savedSearches":saved}}});
    assert_eq!(call(&pool, "POST", base, ME, Some(input)).await.0, 201);
    let (code, read) = call(&pool, "GET", &item, ME, None).await;
    assert_eq!(code, 200, "{read}");
    assert_eq!(read["spec"]["data"]["savedSearches"], saved);
    let version = read["metadata"]["resourceVersion"].clone();
    let patch = json!({"metadata":{"resourceVersion":version},"spec":{"data":{"savedSearches":"[]"}}});
    assert_eq!(call(&pool, "PATCH", &item, ME, Some(patch.clone())).await.0, 200);
    assert_eq!(call(&pool, "PATCH", &item, ME, Some(patch)).await.0, 409);
    assert_eq!(call(&pool, "GET", &item, Some("user"), None).await.0, 404);
    assert_eq!(
        call(&pool, "GET", &item, ME, None).await.1["spec"]["data"]["savedSearches"],
        "[]"
    );
}

#[sqlx::test]
async fn concurrent_storage_creates_and_patches_do_not_lose_data(pool: PgPool) {
    let list = ok(
        &pool,
        "GET",
        "/apis/preferences.grafana.app/v1/namespaces/default/preferences",
        Value::Null,
    )
    .await;
    let user = list["items"][1]["metadata"]["name"]
        .as_str()
        .unwrap()
        .replace("user-", "");
    let base = "/apis/userstorage.grafana.app/v0alpha1/namespaces/default/user-storage";
    let name = format!("parallel:{user}");
    let body = json!({"metadata":{"name":name},"spec":{"data":{}}});
    let (a, b) = tokio::join!(
        call(&pool, "POST", base, ME, Some(body.clone())),
        call(&pool, "POST", base, ME, Some(body))
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(statuses, [201, 409]);
    let path = format!("{base}/{name}");
    let (a, b) = tokio::join!(
        call(&pool, "PATCH", &path, ME, Some(json!({"spec":{"data":{"a":"1"}}}))),
        call(&pool, "PATCH", &path, ME, Some(json!({"spec":{"data":{"b":"2"}}})))
    );
    assert_eq!((a.0, b.0), (200, 200));
    assert_eq!(
        ok(&pool, "GET", &path, Value::Null).await["spec"]["data"],
        json!({"a":"1","b":"2"})
    );
}

const TWO: &str = "/apis/dashboard.grafana.app/v2/namespaces/default/dashboards";

/// Every version 2 example of the upstream source, taken from its conversion test data.
const EXAMPLES: &str = include_str!("testdata/v2-specs.jsonl");

#[sqlx::test]
async fn a_version_two_dashboard_reads_back_as_it_was_saved(pool: PgPool) {
    let mut wrong = Vec::new();
    for (number, line) in EXAMPLES.lines().enumerate() {
        let example: Value = serde_json::from_str(line).unwrap();
        let (file, mut spec) = (example["file"].as_str().unwrap(), example["spec"].clone());
        if spec["title"].as_str().is_none_or(str::is_empty) {
            spec["title"] = json!(format!("Example {number}"));
        }
        let new = json!({ "metadata": { "name": format!("example-{number}") }, "spec": spec });
        let (status, made) = call(&pool, "POST", TWO, ME, Some(new)).await;
        if status != 201 {
            wrong.push(format!("{file}: {status} {made}"));
            continue;
        }
        let found = ok(&pool, "GET", &format!("{TWO}/example-{number}/dto"), Value::Null).await;
        if found["spec"] != spec || made["spec"] != spec {
            wrong.push(format!("{file}: read back another document"));
        }
    }
    assert!(EXAMPLES.lines().count() > 60);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn two(title: &str) -> Value {
    let example: Value = serde_json::from_str(EXAMPLES.lines().next().unwrap()).unwrap();
    let mut spec = example["spec"].clone();
    spec["title"] = json!(title);
    spec
}

#[sqlx::test]
async fn versions_and_the_classic_model_stay_beside_the_document(pool: PgPool) {
    let first = two("First");
    let new = json!({ "metadata": { "name": "kept" }, "spec": first });
    ok(&pool, "POST", TWO, new).await;
    let one = format!("{TWO}/kept");
    ok(&pool, "PUT", &one, json!({ "spec": two("Second") })).await;

    let history = format!("{TWO}?labelSelector=grafana.app%2Fget-history%3Dtrue&fieldSelector=metadata.name%3Dkept");
    let history = ok(&pool, "GET", &history, Value::Null).await;
    assert_eq!(history["items"][1]["spec"], first);

    // Restoring a version brings its document back.
    let restore = json!({ "version": 1 });
    ok(&pool, "POST", "/api/dashboards/uid/kept/restore", restore).await;
    assert_eq!(ok(&pool, "GET", &one, Value::Null).await["spec"], first);

    // A write of the classic model replaces the document with what that model holds.
    let mut classic = ok(&pool, "GET", &format!("{BOARDS}/kept"), Value::Null).await;
    classic["spec"]["title"] = json!("Classic");
    classic["spec"].as_object_mut().unwrap().remove("version");
    ok(&pool, "PUT", &format!("{BOARDS}/kept"), classic).await;
    let found = ok(&pool, "GET", &one, Value::Null).await;
    assert_eq!(found["spec"]["title"], "Classic");
}

#[sqlx::test]
async fn a_deleted_dashboard_is_searched_read_and_restored(pool: PgPool) {
    let spec = two("Gone away");
    ok(
        &pool,
        "POST",
        TWO,
        json!({ "metadata": { "name": "gone" }, "spec": spec }),
    )
    .await;
    let other = json!({ "metadata": { "name": "other" }, "spec": two("Something else") });
    ok(&pool, "POST", TWO, other).await;
    ok(&pool, "DELETE", &format!("{TWO}/gone"), Value::Null).await;
    ok(&pool, "DELETE", &format!("{TWO}/other"), Value::Null).await;

    let search = format!("{TWO}/trash");
    let all = ok(&pool, "POST", &search, json!({ "limit": 1 })).await;
    assert_eq!(all["metadata"]["totalHits"], 2);
    assert_eq!(all["items"][0]["resource"]["name"], "other");
    let next = json!({ "limit": 1, "continue": all["metadata"]["continue"] });
    assert_eq!(
        ok(&pool, "POST", &search, next).await["items"][0]["resource"]["name"],
        "gone"
    );
    let wanted = json!({ "where": { "text": { "value": "gone", "fields": ["title"] } } });
    let found = ok(&pool, "POST", &search, wanted).await;
    assert_eq!(found["items"].as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found["items"][0]["fields"]["title"], "Gone away");
    assert!(found["items"][0]["fields"]["deletion_time"].is_i64());

    let one = format!("{TWO}?labelSelector=grafana.app%2Fget-trash%3Dtrue&fieldSelector=metadata.name%3Dgone");
    let mut back = ok(&pool, "GET", &one, Value::Null).await["items"][0].take();
    assert_eq!(back["spec"], spec);
    back["metadata"]["resourceVersion"] = json!("");
    let made = ok(&pool, "POST", TWO, back).await;
    assert_eq!(made["spec"], spec);

    let history = format!("{TWO}?labelSelector=grafana.app%2Fget-history%3Dtrue&fieldSelector=metadata.name%3Dgone");
    assert_eq!(ok(&pool, "GET", &history, Value::Null).await["items"][0]["spec"], spec);
    assert_eq!(ok(&pool, "POST", &search, json!({})).await["metadata"]["totalHits"], 1);
}

#[sqlx::test]
async fn folders_are_resources_and_search_lists_them_with_dashboards(pool: PgPool) {
    let base = "/apis/folder.grafana.app/v1beta1/namespaces/default/folders";
    let new = json!({ "metadata": { "name": "outer" }, "spec": { "title": "Outer" } });
    ok(&pool, "POST", base, new).await;
    let new = json!({ "metadata": { "generateName": "f", "annotations": { "grafana.app/folder": "outer" } },
                      "spec": { "title": "Inner" } });
    let inner = ok(&pool, "POST", base, new).await;
    let name = inner["metadata"]["name"].as_str().unwrap().to_owned();
    assert_eq!(inner["metadata"]["annotations"]["grafana.app/folder"], "outer");

    let parents = ok(&pool, "GET", &format!("{base}/{name}/parents"), Value::Null).await;
    assert_eq!(parents["items"][0]["name"], "outer");
    assert_eq!(parents["items"][1]["parent"], "outer");
    let access = ok(&pool, "GET", &format!("{base}/general/access"), Value::Null).await;
    assert_eq!(access["accessControl"]["folders:create"], true);
    // The rule editor asks the folder before it shows its form.
    assert_eq!(access["accessControl"]["alert.rules:write"], true);
    let counts = ok(&pool, "GET", &format!("{base}/outer/counts"), Value::Null).await;
    assert_eq!(counts["counts"][0]["count"], 1);

    let board = json!({ "metadata": { "name": "held", "annotations": { "grafana.app/folder": name } },
                        "spec": { "title": "Held", "tags": ["a"], "panels": [] } });
    ok(&pool, "POST", BOARDS, board).await;
    let search = "/apis/dashboard.grafana.app/v0alpha1/namespaces/default/search";
    let top = ok(
        &pool,
        "GET",
        &format!("{search}?folder=general&type=folder&query=*"),
        Value::Null,
    )
    .await;
    assert_eq!(top["totalHits"], 1, "{top}");
    assert_eq!(top["hits"][0]["resource"], "folders");
    let held = ok(
        &pool,
        "GET",
        &format!("{search}?query=hel&type=dashboard&facet=tags"),
        Value::Null,
    )
    .await;
    assert_eq!(held["hits"][0]["folder"], name.as_str());
    assert_eq!(held["facets"]["tags"]["terms"][0]["term"], "a");

    // Panel titles and use count when asked.
    let board = json!({ "metadata": { "name": "used" }, "spec": { "title": "Other", "panels": [
        { "id": 1, "type": "text", "title": "Latency" }] } });
    ok(&pool, "POST", BOARDS, board).await;
    sqlx::query("INSERT INTO dashboard_usage (dashboard_id, day, views) SELECT id, current_date, 7 FROM dashboard WHERE uid = 'used'")
        .execute(&pool)
        .await
        .unwrap();
    let panels = format!("{search}?query=laten&type=dashboard");
    assert_eq!(ok(&pool, "GET", &panels, Value::Null).await["totalHits"], 0);
    let panels = format!("{panels}&panelTitleSearch=true");
    assert_eq!(ok(&pool, "GET", &panels, Value::Null).await["hits"][0]["name"], "used");
    let most = format!("{search}?type=dashboard&sort=-views_last_30_days&field=views_last_30_days");
    let most = ok(&pool, "GET", &most, Value::Null).await;
    assert_eq!(most["hits"][0]["name"], "used");
    assert_eq!(most["hits"][0]["field"]["views_last_30_days"], 7);
    assert_eq!(most["hits"][1]["field"]["views_last_30_days"], 0);
    let least = format!("{search}?type=dashboard&sort=views_total");
    assert_eq!(ok(&pool, "GET", &least, Value::Null).await["hits"][0]["name"], "held");

    let patch = json!({ "spec": { "title": "Renamed" }, "metadata": { "annotations": { "grafana.app/folder": "" } } });
    let moved = ok(&pool, "PATCH", &format!("{base}/{name}"), patch).await;
    assert_eq!(moved["spec"]["title"], "Renamed");
    assert!(moved["metadata"]["annotations"]["grafana.app/folder"].is_null());
    ok(&pool, "DELETE", &format!("{base}/{name}"), Value::Null).await;
    assert_eq!(call(&pool, "GET", &format!("{BOARDS}/held"), ME, None).await.0, 404);
}

#[sqlx::test]
async fn every_page_finds_what_it_asks_for_on_the_side(pool: PgPool) {
    let asked = json!({ "context": { "targetingKey": "default", "namespace": "default" } });
    let flags = ok(&pool, "POST", "/ofrep/v1/evaluate/flags", asked).await;
    let flags = flags["flags"].as_array().unwrap();
    let defaults = crate::boot::feature_toggles();
    assert_eq!(flags.len(), defaults.as_object().unwrap().len());
    for flag in flags {
        assert_eq!(flag["value"], defaults[flag["key"].as_str().unwrap()]);
    }
    let found = ok(&pool, "GET", "/apis/discovery/v1alpha2/manifests", Value::Null).await;
    assert_eq!(found["items"], json!([]));
    let settings = "/apis/provisioning.grafana.app/v0alpha1/namespaces/default/settings";
    assert_eq!(ok(&pool, "GET", settings, Value::Null).await["items"], json!([]));
    let usage =
        "/apis/quotas.grafana.app/v0alpha1/namespaces/default/usage?group=dashboard.grafana.app&resource=dashboards";
    assert_eq!(ok(&pool, "GET", usage, Value::Null).await["limit"], -1);
    let general = "/apis/folder.grafana.app/v1beta1/namespaces/default/folders/general/access";
    ok(&pool, "GET", general, Value::Null).await;

    let new = json!({ "metadata": { "name": "seen" }, "spec": { "title": "Seen" } });
    ok(&pool, "POST", BOARDS, new).await;
    let stars = "/apis/collections.grafana.app/v1alpha1/namespaces/default/stars";
    let mine = format!("{stars}?fieldSelector=metadata.name%3Duser-1");
    assert_eq!(ok(&pool, "GET", &mine, Value::Null).await["items"], json!([]));
    let one = format!("{stars}/user-1/update/dashboard.grafana.app/Dashboard/seen");
    ok(&pool, "PUT", &one, Value::Null).await;
    let found = ok(&pool, "GET", &mine, Value::Null).await;
    assert_eq!(found["items"][0]["metadata"]["name"], "user-1");
    assert_eq!(found["items"][0]["spec"]["resource"][0]["names"], json!(["seen"]));
    ok(&pool, "DELETE", &one, Value::Null).await;
    assert_eq!(ok(&pool, "GET", &mine, Value::Null).await["items"], json!([]));
    let folder = format!("{stars}/user-1/update/folder.grafana.app/Folder/seen");
    assert_eq!(call(&pool, "PUT", &folder, ME, None).await.0, 400);
}

#[sqlx::test]
async fn a_playlist_is_made_read_changed_and_deleted_as_a_resource(pool: PgPool) {
    let base = "/apis/playlist.grafana.app/v1/namespaces/default/playlists";
    let mut spec = json!({ "title": "Wall", "interval": "5m",
        "items": [{ "type": "dashboard_by_uid", "value": "a" }] });
    let body = json!({ "metadata": { "generateName": "su" }, "spec": spec });
    let made = ok(&pool, "POST", base, body).await;
    let one = format!("{base}/{}", made["metadata"]["name"].as_str().unwrap());
    spec["title"] = json!("Hall");
    ok(&pool, "PUT", &one, json!({ "spec": spec })).await;
    let all = ok(&pool, "GET", base, Value::Null).await;
    assert_eq!(all["items"][0]["spec"], spec, "{all}");
    let elsewhere = base.replace("/default/", "/org-9/");
    assert_eq!(call(&pool, "GET", &elsewhere, ME, None).await.0, 403);
    ok(&pool, "DELETE", &one, Value::Null).await;
    assert_eq!(call(&pool, "GET", &one, ME, None).await.0, 404);
}

#[sqlx::test]
async fn a_team_folder_is_made_found_and_given_away(pool: PgPool) {
    let mut teams = Vec::new();
    for name in ["web", "ops"] {
        let (status, made) = call(&pool, "POST", "/api/teams", ME, Some(json!({ "name": name }))).await;
        assert_eq!(status, 200, "{made}");
        teams.push(made["uid"].as_str().unwrap().to_owned());
    }
    let owner =
        |team: &str| json!({ "apiVersion": "iam.grafana.app/v0alpha1", "kind": "Team", "name": team, "uid": team });
    let folders = "/apis/folder.grafana.app/v1beta1/namespaces/default/folders";
    let new = json!({ "metadata": { "ownerReferences": [owner(&teams[0])] }, "spec": { "title": "Web" } });
    let (status, made) = call(&pool, "POST", folders, ME, Some(new)).await;
    assert_eq!(status, 201, "{made}");
    let one = format!("{folders}/{}", made["metadata"]["name"].as_str().unwrap());
    let found = |team: &str| {
        format!(
            "/apis/dashboard.grafana.app/v0alpha1/namespaces/default/search?type=folder&ownerReference=iam.grafana.app/Team/{team}"
        )
    };
    let hits = call(&pool, "GET", &found(&teams[0]), ME, None).await.1;
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1, "{hits}");

    let give = json!([{ "op": "replace", "path": "/metadata/ownerReferences", "value": [owner(&teams[1])] }]);
    assert_eq!(
        call(&pool, "PATCH", &one, Some("user"), Some(give.clone())).await.0,
        403
    );
    let (status, now) = call(&pool, "PATCH", &one, ME, Some(give)).await;
    assert_eq!(status, 200, "{now}");
    assert_eq!(now["metadata"]["ownerReferences"][0]["uid"], json!(teams[1]));
    let take = json!([{ "op": "remove", "path": "/metadata/ownerReferences" }]);
    let (status, now) = call(&pool, "PATCH", &one, ME, Some(take)).await;
    assert_eq!(status, 200, "{now}");
    assert_eq!(now["metadata"].get("ownerReferences"), None, "{now}");
    let hits = call(&pool, "GET", &found(&teams[1]), ME, None).await.1;
    assert_eq!(hits["hits"], json!([]));
}

#[sqlx::test]
async fn a_viewer_is_not_told_they_may_write_rules(pool: PgPool) {
    let folders = "/apis/folder.grafana.app/v1beta1/namespaces/default/folders";
    let made = ok(&pool, "POST", folders, json!({ "spec": { "title": "Read" } })).await;
    let access = format!("{folders}/{}/access", made["metadata"]["name"].as_str().unwrap());
    let (status, found) = call(&pool, "GET", &access, Some("user"), None).await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(found["accessControl"]["alert.rules:read"], true, "{found}");
    for action in ["alert.rules:create", "alert.rules:write", "alert.rules:delete"] {
        assert_eq!(found["accessControl"].get(action), None, "{action}: {found}");
    }
}
