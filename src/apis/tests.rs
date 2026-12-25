use serde_json::{Value, json};
use sqlx::PgPool;

use crate::tests::call;

const ME: Option<&str> = Some("superadmin");
const BOARDS: &str = "/apis/dashboard.grafana.app/v1/namespaces/default/dashboards";

async fn ok(pool: &PgPool, method: &str, path: &str, body: Value) -> Value {
    let body = (!body.is_null()).then_some(body);
    let (status, found) = call(pool, method, path, ME, body).await;
    assert!(status < 300, "{method} {path}: {status} {found}");
    found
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

    // The version read goes back in the spec, an older one is refused.
    dto["spec"]["title"] = json!("Load average");
    dto["spec"]["version"] = json!(1);
    let saved = ok(&pool, "PUT", &one, dto.clone()).await;
    assert_eq!(saved["metadata"]["generation"], 2);
    let (status, _) = call(&pool, "PUT", &one, ME, Some(dto)).await;
    assert_eq!(status, 412);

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
    assert_eq!(history["items"][0]["metadata"]["generation"], 3);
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
    let patch = json!({ "metadata": { "resourceVersion": read["metadata"]["resourceVersion"] },
                        "spec": { "data": { "a": null, "c": "3" } } });
    let after = ok(&pool, "PATCH", &mine, patch.clone()).await;
    assert_eq!(after["spec"]["data"], json!({ "b": "2", "c": "3" }));
    assert_eq!(call(&pool, "PATCH", &mine, ME, Some(patch)).await.0, 409);
    let other = format!("{base}/explore:999");
    assert_eq!(call(&pool, "GET", &other, ME, None).await.0, 404);

    let shown = format!("/apis/iam.grafana.app/v0alpha1/namespaces/default/display?key=user:{user}&key=user:999");
    let shown = ok(&pool, "GET", &shown, Value::Null).await;
    assert_eq!(shown["display"].as_array().unwrap().len(), 1, "{shown}");
}
