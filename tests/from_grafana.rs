//! A real Grafana is filled, copied with scripts/from-grafana.py and looked for in Zenith. Runs
//! where `ZENITH_TEST_GRAFANA` names a Grafana with the user admin/admin, as CI does.
//! Dependencies: the built binary, python3, PostgreSQL, Grafana. Side effects: makes a database.

use std::{
    process::{Child, Command},
    time::{Duration, SystemTime},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac as _};
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};
use sqlx::{Connection as _, PgConnection};

const SECRET: &str = "test-secret-test-secret-test-secret";

fn ticket() -> String {
    ticket_of("ops@example.com", "superadmin")
}

fn ticket_of(email: &str, role: &str) -> String {
    let now = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let claims = json!({ "email": email, "name": "Ops", "role": role,
                         "exp": now + 60, "nonce": "00" });
    let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(payload.as_bytes());
    format!("{payload}.{}", hex::encode(mac.finalize().into_bytes()))
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn answer(request: RequestBuilder) -> Value {
    let answer = request.send().await.unwrap();
    let (status, url) = (answer.status(), answer.url().clone());
    let text = answer.text().await.unwrap();
    assert!(status.is_success(), "{url} {status} {text}");
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

#[tokio::test]
async fn the_content_of_a_grafana_arrives() {
    let Ok(grafana) = std::env::var("ZENITH_TEST_GRAFANA") else {
        eprintln!("ZENITH_TEST_GRAFANA is not set, nothing was checked");
        return;
    };
    let client = reqwest::Client::new();
    for _ in 0..600 {
        if client
            .get(format!("{grafana}/api/health"))
            .send()
            .await
            .is_ok_and(|a| a.status().is_success())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let old = |method: Method, path: &str| {
        client
            .request(method, format!("{grafana}{path}"))
            .basic_auth("admin", Some("admin"))
            .header("x-disable-provenance", "true")
    };
    let make = async |path: &str, body: Value| answer(old(Method::POST, path).json(&body)).await;
    make("/api/folders", json!({ "uid": "ops", "title": "Operations" })).await;
    // One person Zenith knows and one it does not, both in a team that edits the folder.
    let team = make("/api/teams", json!({ "name": "Night shift" })).await["teamId"].clone();
    for email in ["ops@example.com", "gone@example.com"] {
        let user = json!({ "name": email, "email": email, "login": email, "password": "password-1" });
        let id = make("/api/admin/users", user).await["id"].clone();
        make(&format!("/api/teams/{team}/members"), json!({ "userId": id })).await;
    }
    let grants = json!({ "items": [{ "teamId": team, "permission": 2 }] });
    make("/api/folders/ops/permissions", grants).await;
    // Closed to all but admins.
    make("/api/folders", json!({ "uid": "secret", "title": "Secret" })).await;
    make("/api/folders/secret/permissions", json!({ "items": [] })).await;
    make(
        "/api/datasources",
        json!({ "uid": "made", "name": "Made up", "type": "grafana-testdata-datasource", "access": "proxy" }),
    )
    .await;
    let board = json!({ "uid": "cpu", "title": "CPU", "panels": [] });
    make("/api/dashboards/db", json!({ "dashboard": board, "folderUid": "ops" })).await;
    let point = json!({ "name": "hook", "type": "webhook", "settings": { "url": "http://127.0.0.1:1/x" } });
    make("/api/v1/provisioning/contact-points", point).await;
    let group = json!({ "interval": 60, "rules": [{ "uid": "r1", "title": "Always", "condition": "A", "for": "1m",
        "orgID": 1, "folderUID": "ops", "ruleGroup": "every", "noDataState": "NoData", "execErrState": "Error",
        "data": [{ "refId": "A", "datasourceUid": "__expr__", "relativeTimeRange": { "from": 0, "to": 0 },
            "model": { "refId": "A", "type": "math", "expression": "1 > 0" } }] }] });
    let path = "/api/v1/provisioning/folder/ops/rule-groups/every";
    answer(old(Method::PUT, path).json(&group)).await;

    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL names the test server");
    let name = format!("zenith_from_grafana_{}", std::process::id());
    let mut admin = PgConnection::connect(&url).await.unwrap();
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&mut admin)
        .await
        .unwrap();
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap().to_string();
    drop(free);
    let _server = Server(
        Command::new(env!("CARGO_BIN_EXE_zenith"))
            .env("ZENITH_BIND", &address)
            .env(
                "ZENITH_DATABASE_URL",
                format!("{}/{name}", url.rsplit_once('/').unwrap().0),
            )
            .env("ZENITH_SSO_SECRET", SECRET)
            .env("ZENITH_SECRET_KEY", SECRET)
            .spawn()
            .unwrap(),
    );
    let zenith = format!("http://{address}");
    for _ in 0..600 {
        if client.get(format!("{zenith}/health")).send().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let new = |method: Method, path: &str| {
        client
            .request(method, format!("{zenith}{path}"))
            .header("x-orbit-sso", ticket())
    };
    let account =
        answer(new(Method::POST, "/api/serviceaccounts").json(&json!({ "name": "copy", "role": "Admin" }))).await;
    let tokens = format!("/api/serviceaccounts/{}/tokens", account["id"]);
    let token = answer(new(Method::POST, &tokens).json(&json!({ "name": "copy" }))).await["key"]
        .as_str()
        .unwrap()
        .to_owned();

    let copy = || {
        Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/from-grafana.py"))
            .args([&grafana, &zenith])
            .env_remove("GRAFANA_TOKEN")
            .env("GRAFANA_USER", "admin")
            .env("GRAFANA_PASSWORD", "admin")
            .env("ZENITH_TOKEN", &token)
            .status()
            .unwrap()
            .success()
    };
    assert!(copy());
    let found = answer(new(Method::GET, "/api/dashboards/uid/cpu")).await;
    assert_eq!(found["meta"]["folderTitle"], "Operations");
    answer(new(Method::GET, "/api/datasources/uid/made")).await;
    let rules = answer(new(Method::GET, path)).await;
    assert_eq!(rules["rules"][0]["title"], "Always");
    let points = answer(new(Method::GET, "/api/v1/provisioning/contact-points")).await;
    assert!(
        points.as_array().unwrap().iter().any(|point| point["name"] == "hook"),
        "{points}"
    );
    let teams = answer(new(Method::GET, "/api/teams/search?name=Night%20shift")).await;
    assert_eq!(teams["teams"][0]["memberCount"], 1, "{teams}");
    let grants = answer(new(Method::GET, "/api/folders/ops/permissions")).await;
    assert_eq!(grants.as_array().unwrap().len(), 1, "{grants}");
    assert_eq!(
        (&grants[0]["team"], &grants[0]["permission"]),
        (&json!("Night shift"), &json!(2))
    );
    let viewer = async |path: &str| {
        let asked = client
            .get(format!("{zenith}{path}"))
            .header("x-orbit-sso", ticket_of("viewer@example.com", "user"));
        asked.send().await.unwrap().status().as_u16()
    };
    // The first request makes the account.
    assert_eq!(viewer("/api/org").await, 200);
    let mut copied = PgConnection::connect(&format!("{}/{name}", url.rsplit_once('/').unwrap().0))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE org_member SET role = 'Viewer' WHERE account_id = (SELECT id FROM account WHERE email = 'viewer@example.com')",
    )
    .execute(&mut copied)
    .await
    .unwrap();
    let status = viewer("/api/folders/secret").await;
    assert!(matches!(status, 403 | 404), "a viewer sees the closed folder: {status}");
    // What is changed in Zenith afterwards survives another run.
    let mut group = answer(new(Method::GET, path)).await;
    group["rules"][0]["title"] = "Changed here".into();
    let put = new(Method::PUT, path)
        .header("x-disable-provenance", "true")
        .json(&group);
    answer(put).await;
    let policies = "/api/v1/provisioning/policies";
    let mut tree = answer(new(Method::GET, policies)).await;
    assert_eq!(tree["receiver"], "email receiver", "{tree}");
    tree["group_by"] = json!(["alertname"]);
    let put = new(Method::PUT, policies)
        .header("x-disable-provenance", "true")
        .json(&tree);
    answer(put).await;
    assert!(copy());
    assert_eq!(
        answer(new(Method::GET, path)).await["rules"][0]["title"],
        "Changed here"
    );
    assert_eq!(
        answer(new(Method::GET, policies)).await["group_by"],
        json!(["alertname"])
    );
}
