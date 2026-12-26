//! Two servers on one database: when one dies, the other keeps every alert rule evaluated and
//! keeps answering.
//! Dependencies: the built binary, PostgreSQL (`DATABASE_URL`). Side effects: makes a database.

use std::{
    process::{Child, Command},
    time::{Duration, SystemTime},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac as _};
use serde_json::{Value, json};
use sqlx::{Connection as _, PgConnection};

const SECRET: &str = "test-secret-test-secret-test-secret";

fn ticket() -> String {
    let now = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let claims = json!({ "email": "ops@example.com", "name": "Ops", "role": "superadmin",
                         "exp": now + 60, "nonce": "00" });
    let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(payload.as_bytes());
    format!("{payload}.{}", hex::encode(mac.finalize().into_bytes()))
}

struct Server {
    process: Child,
    address: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Server {
    async fn start(database: &str) -> Self {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = free.local_addr().unwrap().to_string();
        drop(free);
        let process = Command::new(env!("CARGO_BIN_EXE_zenith"))
            .env("ZENITH_BIND", &address)
            .env("ZENITH_DATABASE_URL", database)
            .env("ZENITH_SSO_SECRET", SECRET)
            .env("ZENITH_SECRET_KEY", SECRET)
            .spawn()
            .unwrap();
        let server = Self { process, address };
        for _ in 0..600 {
            if reqwest::get(format!("http://{}/health", server.address)).await.is_ok() {
                return server;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the server did not start");
    }

    async fn send(&self, method: reqwest::Method, path: &str, body: Value) {
        let answer = reqwest::Client::new()
            .request(method, format!("http://{}{path}", self.address))
            .header("x-orbit-sso", ticket())
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = answer.status();
        assert!(status.is_success(), "{path} {status} {}", answer.text().await.unwrap());
    }
}

/// Waits until every rule was last evaluated after `since`, on the clock of the database.
async fn all_evaluated_after(database: &mut PgConnection, since: &str) {
    // A rule the dead server had claimed stays claimed until that runs out, about 4.5 minutes.
    for _ in 0..4000 {
        let behind: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM alert_rule WHERE evaluated_at IS NULL OR evaluated_at <= $1::timestamptz",
        )
        .bind(since)
        .fetch_one(&mut *database)
        .await
        .unwrap();
        if behind == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("rules were not evaluated after {since}");
}

async fn now(database: &mut PgConnection) -> String {
    sqlx::query_scalar("SELECT now()::text")
        .fetch_one(database)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_other_server_takes_over_when_one_dies() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL names the test server");
    let name = format!("zenith_failover_{}", std::process::id());
    let mut admin = PgConnection::connect(&url).await.unwrap();
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&mut admin)
        .await
        .unwrap();
    let database = format!("{}/{name}", url.rsplit_once('/').unwrap().0);
    let first = Server::start(&database).await;
    let second = Server::start(&database).await;

    let folder = json!({ "uid": "ha", "title": "HA" });
    first.send(reqwest::Method::POST, "/api/folders", folder).await;
    let rules: Vec<Value> = (0..6)
        .map(|n| {
            json!({ "uid": format!("r{n}"), "title": format!("Rule {n}"), "condition": "A", "for": "0s",
                "data": [{ "refId": "A", "datasourceUid": "__expr__",
                    "model": { "type": "math", "expression": "1 > 0" } }] })
        })
        .collect();
    let group = json!({ "interval": 10, "rules": rules });
    let path = "/api/v1/provisioning/folder/ha/rule-groups/every";
    first.send(reqwest::Method::PUT, path, group).await;

    let mut watch = PgConnection::connect(&database).await.unwrap();
    let started = now(&mut watch).await;
    all_evaluated_after(&mut watch, &started).await;

    // Killed, not asked to stop: it gives nothing back.
    drop(first);
    let died = now(&mut watch).await;
    all_evaluated_after(&mut watch, &died).await;
    second.send(reqwest::Method::GET, "/api/folders/ha", Value::Null).await;
}
