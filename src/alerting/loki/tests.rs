use std::sync::{Arc, Mutex};

use axum::{Router, body::Bytes, http::Uri, routing::get, routing::post};

use super::*;
use crate::tests::call;

const ADMIN: Option<&str> = Some("superadmin");
const HISTORY: &str = "/api/v1/rules/history";

/// Keeps what is pushed and answers queries with it.
async fn loki() -> (String, Arc<Mutex<Vec<Value>>>, Arc<Mutex<Vec<String>>>) {
    let kept = Arc::new(Mutex::new(Vec::<Value>::new()));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (store, list, log) = (kept.clone(), kept.clone(), asked.clone());
    let app = Router::new()
        .route(
            "/loki/api/v1/push",
            post(move |body: Bytes| {
                let body: Value = serde_json::from_slice(&body).unwrap();
                store
                    .lock()
                    .unwrap()
                    .extend(body["streams"].as_array().unwrap().clone());
                async { axum::http::StatusCode::NO_CONTENT }
            }),
        )
        .route(
            "/loki/api/v1/query_range",
            get(move |uri: Uri| {
                log.lock().unwrap().push(uri.to_string());
                let reply = json!({ "data": { "result": list.lock().unwrap().clone() } });
                async move { axum::Json(reply) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, kept, asked)
}

#[sqlx::test]
async fn changes_of_state_go_to_loki_and_are_read_from_the_primary(pool: PgPool) {
    let (url, kept, asked) = loki().await;
    for (key, value) in [
        ("backend", "multiple"),
        ("primary", "loki"),
        ("loki_remote_url", url.as_str()),
    ] {
        sqlx::query("INSERT INTO server_setting VALUES ($1, $2)")
            .bind(format!("unified_alerting.state_history.{key}"))
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
    }
    let folder = json!({ "uid": "infra", "title": "Infra" });
    assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
    let source = json!({ "name": "Test", "type": "testdata", "access": "proxy" });
    let source = call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await.1;
    let rule = json!({ "uid": "r", "title": "Disk full", "folderUID": "infra", "ruleGroup": "g", "condition": "B",
        "for": "0", "noDataState": "OK", "execErrState": "Error",
        "data": [{ "refId": "A", "datasourceUid": source["datasource"]["uid"],
            "model": { "scenarioId": "csv_metric_values", "stringInput": "5" } },
            { "refId": "B", "datasourceUid": "__expr__", "model": { "type": "reduce", "expression": "A", "reducer": "last" } }] });
    let rules = "/api/v1/provisioning/alert-rules";
    assert_eq!(call(&pool, "POST", rules, ADMIN, Some(rule)).await.0, 201);
    super::super::evaluator::tick(&pool, Utc::now()).await.unwrap();

    {
        let kept = kept.lock().unwrap();
        assert_eq!(kept[0]["stream"]["ruleUID"], "r");
        let line: Value = serde_json::from_str(kept[0]["values"][0][1].as_str().unwrap()).unwrap();
        assert_eq!(
            (&line["previous"], &line["current"], &line["ruleTitle"]),
            (&json!("Normal"), &json!("Alerting"), &json!("Disk full"))
        );
    }
    // Only Loki holds it now, so finding it proves where it was read.
    sqlx::query("DELETE FROM alert_history").execute(&pool).await.unwrap();
    let found = async |query: &str, who| {
        let (status, body) = call(&pool, "GET", &format!("{HISTORY}?{query}"), who, None).await;
        assert_eq!(status, 200, "{body}");
        body["data"]["values"][0].as_array().unwrap().len()
    };
    assert_eq!(found("", ADMIN).await, 1);
    assert_eq!(found("current=Alerting&ruleUID=r", ADMIN).await, 1);
    assert_eq!(found("current=Normal", ADMIN).await, 0);
    assert!(asked.lock().unwrap()[1].contains("ruleUID%3D%22r%22"), "{asked:?}");
    let hidden = json!({ "items": [{ "role": "Editor", "permission": 2 }] });
    let permissions = "/api/folders/infra/permissions";
    assert_eq!(call(&pool, "POST", permissions, ADMIN, Some(hidden)).await.0, 200);
    assert_eq!(found("", Some("user")).await, 0);
}
