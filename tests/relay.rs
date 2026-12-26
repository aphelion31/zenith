//! Two Zenith processes share pushed metrics through a real Redis or NATS. Runs where the
//! variables name the servers, as CI does.
//! Dependencies: the built binary, PostgreSQL (`DATABASE_URL`). Side effects: makes a database.

use std::{
    process::{Child, Command},
    time::{Duration, SystemTime},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt as _, StreamExt as _};
use hmac::{Hmac, Mac as _};
use serde_json::{Value, json};
use sqlx::{Connection as _, PgConnection};
use tokio_tungstenite::{connect_async, tungstenite, tungstenite::client::IntoClientRequest as _};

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

async fn start(database: &str, engine: &str, engine_address: &str) -> Server {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap().to_string();
    drop(free);
    let process = Command::new(env!("CARGO_BIN_EXE_zenith"))
        .env("ZENITH_BIND", &address)
        .env("ZENITH_DATABASE_URL", database)
        .env("ZENITH_SSO_SECRET", SECRET)
        .env("ZENITH_SECRET_KEY", SECRET)
        .env("ZENITH_LIVE_HA_ENGINE", engine)
        .env("ZENITH_LIVE_HA_ENGINE_ADDRESS", engine_address)
        .env("ZENITH_LIVE_HA_ENGINE_PASSWORD", "zenith")
        .env("ZENITH_LIVE_HA_PREFIX", format!("{}-{engine}-", std::process::id()))
        .spawn()
        .unwrap();
    let server = Server { process, address };
    for _ in 0..600 {
        if reqwest::get(format!("http://{}/health", server.address)).await.is_ok() {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the server did not start");
}

async fn pushed_to_one_is_seen_on_the_other(engine: &str, variable: &str) {
    let Ok(engine_address) = std::env::var(variable) else {
        eprintln!("{variable} is not set, nothing was checked");
        return;
    };
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL names the test server");
    let name = format!("zenith_relay_{engine}_{}", std::process::id());
    let mut admin = PgConnection::connect(&url).await.unwrap();
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&mut admin)
        .await
        .unwrap();
    let database = format!("{}/{name}", url.rsplit_once('/').unwrap().0);
    let first = start(&database, engine, &engine_address).await;
    let second = start(&database, engine, &engine_address).await;

    let mut request = format!("ws://{}/api/live/ws", second.address)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert("x-orbit-sso", ticket().parse().unwrap());
    let mut socket = connect_async(request).await.unwrap().0;
    let opening = [
        json!({ "id": 1, "connect": {} }),
        json!({ "id": 2, "subscribe": { "channel": "default/stream/cpu/load" } }),
    ]
    .map(|command| command.to_string())
    .join("\n");
    socket.send(tungstenite::Message::text(opening)).await.unwrap();

    let client = reqwest::Client::new();
    // Until the subscription of the second server to the engine stands.
    for _ in 0..100 {
        let answer = client
            .post(format!("http://{}/api/live/push/cpu", first.address))
            .header("x-orbit-sso", ticket())
            .body("load one=0.5 1000000000")
            .send()
            .await
            .unwrap();
        assert!(answer.status().is_success(), "{}", answer.status());
        let wait = tokio::time::sleep(Duration::from_millis(100));
        tokio::pin!(wait);
        loop {
            tokio::select! {
                () = &mut wait => break,
                message = socket.next() => {
                    let tungstenite::Message::Text(text) = message.unwrap().unwrap() else { continue };
                    let message: Value = serde_json::from_str(&text).unwrap_or_default();
                    let values = &message["push"]["pub"]["data"]["data"]["values"];
                    if !values.is_null() {
                        assert_eq!(values, &json!([[""], [1000], [0.5]]));
                        return;
                    }
                }
            }
        }
    }
    panic!("nothing arrived at the second server");
}

#[tokio::test]
async fn two_servers_share_pushes_through_redis() {
    pushed_to_one_is_seen_on_the_other("redis", "ZENITH_TEST_REDIS").await;
}

#[tokio::test]
async fn two_servers_share_pushes_through_nats() {
    pushed_to_one_is_seen_on_the_other("nats", "ZENITH_TEST_NATS").await;
}
