use std::sync::{Arc, Mutex};

use axum::{body::Body, extract::Request, middleware::Next};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{AppState, access::testing::*, data::Key, sso, tests::call};

const PATH: &str = "/apis/secret.grafana.app/v1beta1/namespaces/default/securevalues";
const SECRET: &str = "very-secret-value";

fn body(name: &str, value: &str) -> Value {
    json!({ "metadata": { "name": name }, "spec": { "description": "Database", "value": value } })
}

/// The value as it is stored, opened.
async fn kept(pool: &PgPool, name: &str) -> String {
    let sealed: Vec<u8> = sqlx::query_scalar("SELECT value FROM secure_value WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&sealed).contains(SECRET));
    let mut opened = Key::from_env().open(&format!("secure:1:{name}"), &sealed).unwrap();
    opened.remove("value").unwrap()
}

#[derive(Clone, Default)]
struct Logged(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logged {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[sqlx::test]
async fn a_value_is_written_and_never_read_back(pool: PgPool) {
    let logged = Logged::default();
    let sink = logged.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || sink.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::info!("the log is captured");
    let one = format!("{PATH}/db");

    let (status, made) = call(&pool, "POST", PATH, ROOT, Some(body("db", SECRET))).await;
    assert_eq!(status, 201, "{made}");
    assert_eq!(
        made,
        json!({ "apiVersion": "secret.grafana.app/v1beta1", "kind": "SecureValue",
            "metadata": { "name": "db", "namespace": "default" },
            "spec": { "description": "Database" }, "status": { "version": 1, "keeper": "system" } })
    );
    assert_eq!(kept(&pool, "db").await, SECRET);
    let (status, taken) = call(&pool, "POST", PATH, ROOT, Some(body("db", SECRET))).await;
    assert_eq!(status, 409, "{taken}");
    let found = root(&pool, "GET", &one, Value::Null).await;
    assert_eq!(found, made);
    let listed = root(&pool, "GET", PATH, Value::Null).await;
    assert_eq!(listed["items"], json!([made]));

    // A description alone leaves the value.
    let changed = root(&pool, "PUT", &one, json!({ "spec": { "description": "Other" } })).await;
    assert_eq!(changed["spec"]["description"], "Other");
    assert_eq!(changed["status"]["version"], 1);
    assert_eq!(kept(&pool, "db").await, SECRET);
    let next = format!("{SECRET}-2");
    let replaced = root(&pool, "PUT", &one, json!({ "spec": { "value": next } })).await;
    assert_eq!(replaced["status"]["version"], 2);
    assert_eq!(kept(&pool, "db").await, next);

    // Refusals do not quote what was sent either.
    let mut answers = format!("{made}{taken}{found}{listed}{changed}{replaced}");
    for bad in [
        json!({ "metadata": { "name": "Bad_Name" }, "spec": { "description": "d", "value": SECRET } }),
        json!({ "metadata": { "name": "no-description" }, "spec": { "value": SECRET } }),
        json!({ "metadata": { "name": "long" }, "spec": { "description": "d".repeat(26), "value": SECRET } }),
        json!({ "metadata": { "name": "list" }, "spec": { "description": "d", "value": [SECRET] } }),
        json!({ "metadata": { "name": "ref" }, "spec": { "description": "d", "ref": SECRET } }),
        json!({ "metadata": { "name": "dec" },
            "spec": { "description": "d", "value": SECRET, "decrypters": ["a"] } }),
        json!(SECRET),
    ] {
        let (status, said) = call(&pool, "POST", PATH, ROOT, Some(bad.clone())).await;
        assert_eq!(status, 400, "{bad}: {said}");
        answers.push_str(&said.to_string());
    }
    let gone = root(&pool, "DELETE", &one, Value::Null).await;
    answers.push_str(&gone.to_string());
    assert!(!answers.contains(SECRET), "{answers}");
    assert_eq!(status(&pool, "GET", &one, ROOT, Value::Null).await, 404);
    assert_eq!(status(&pool, "PUT", &one, ROOT, body("db", SECRET)).await, 404);

    let log = String::from_utf8_lossy(&logged.0.lock().unwrap()).into_owned();
    assert!(log.contains("the log is captured"));
    assert!(!log.contains(SECRET), "{log}");
}

#[sqlx::test]
async fn the_audit_record_has_no_value(pool: PgPool) {
    let (send, mut records) = tokio::sync::mpsc::channel(10);
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let app = crate::app(state).layer(axum::middleware::from_fn(move |request: Request, next: Next| {
        let send = send.clone();
        async move { crate::audit::audit(&send, request, next).await }
    }));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ticket = sso::tests::sign(sso::tests::SECRET, &sso::tests::claims("superadmin", now + 60));
    let request = Request::builder()
        .method("POST")
        .uri(PATH)
        .header(sso::HEADER, ticket)
        .header("content-type", "application/json")
        .body(Body::from(body("db", SECRET).to_string()))
        .unwrap();
    assert_eq!(app.oneshot(request).await.unwrap().status(), 201);
    let record = records.try_recv().unwrap();
    assert_eq!(record["method"], "POST");
    assert!(!record.to_string().contains(SECRET), "{record}");
}

/// The status of each way to call, in the order create, list, read, replace, delete.
async fn every_call(pool: &PgPool, who: Option<&str>) -> [u16; 5] {
    let one = format!("{PATH}/db");
    [
        status(pool, "POST", PATH, who, body("new", "v")).await,
        status(pool, "GET", PATH, who, Value::Null).await,
        status(pool, "GET", &one, who, Value::Null).await,
        status(pool, "PUT", &one, who, body("db", "v")).await,
        status(pool, "DELETE", &one, who, Value::Null).await,
    ]
}

async fn set_role(pool: &PgPool, id: i64, role: &str) {
    sqlx::query("UPDATE org_member SET role = $2 WHERE account_id = $1")
        .bind(id)
        .bind(role)
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test]
async fn only_those_with_the_action_may_call(pool: PgPool) {
    let id = viewer(&pool).await;
    assert_eq!(call(&pool, "POST", PATH, ROOT, Some(body("db", "v"))).await.0, 201);
    assert_eq!(every_call(&pool, None).await, [401; 5]);
    for role in ["Viewer", "Editor"] {
        set_role(&pool, id, role).await;
        assert_eq!(every_call(&pool, USER).await, [403; 5], "{role}");
    }
    let elsewhere = PATH.replace("default", "org-2");
    assert_eq!(status(&pool, "GET", &elsewhere, ROOT, Value::Null).await, 403);

    // A custom role gives one action.
    let reader = json!({ "name": "secret-reader", "uid": "reader",
        "permissions": [{ "action": "secret.securevalues:read", "scope": "secret.securevalues:*" }] });
    root(&pool, "POST", "/api/access-control/roles", reader).await;
    let roles = format!("/api/access-control/users/{id}/roles");
    root(&pool, "POST", &roles, json!({ "roleUid": "reader" })).await;
    assert_eq!(every_call(&pool, USER).await, [403, 200, 200, 403, 403]);
    root(&pool, "DELETE", &format!("{roles}/reader"), Value::Null).await;

    // An org Admin may do all of it, less what was taken from the role.
    set_role(&pool, id, "Admin").await;
    sqlx::query("INSERT INTO basic_role_removed VALUES (1, 'Admin', 'secret.securevalues:delete')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(every_call(&pool, USER).await, [201, 200, 200, 200, 403]);
}
