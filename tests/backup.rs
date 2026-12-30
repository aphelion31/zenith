//! A backup of one server restored into another is the same server. Runs where
//! `ZENITH_TEST_PG_TOOLS` says pg_dump of the server's version is at hand, as in CI.
//! Dependencies: the built binary, the two scripts, PostgreSQL. Side effects: makes two databases.
//! Every table is counted on both sides, and a sealed password is used by the restored server.

use std::{
    path::Path,
    process::{Child, Command},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use axum::{Json, Router, http::HeaderMap};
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

    async fn send(&self, method: reqwest::Method, path: &str, body: Value) -> Value {
        let answer = reqwest::Client::new()
            .request(method, format!("http://{}{path}", self.address))
            .header("x-orbit-sso", ticket())
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = answer.status();
        let text = answer.text().await.unwrap();
        assert!(status.is_success(), "{path} {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }
}

/// A stand-in data source that remembers the `Authorization` it was last sent.
async fn source() -> (String, Arc<Mutex<String>>) {
    let seen = Arc::new(Mutex::new(String::new()));
    let kept = seen.clone();
    let app = Router::new().fallback(move |headers: HeaderMap| {
        let kept = kept.clone();
        async move {
            if let Some(value) = headers.get("authorization") {
                *kept.lock().unwrap() = value.to_str().unwrap().to_owned();
            }
            Json(json!({ "status": "success", "data": { "resultType": "scalar", "result": [1, "1"] } }))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, seen)
}

/// The rows of every table.
async fn counts(database: &str) -> Vec<(String, i64)> {
    let mut connection = PgConnection::connect(database).await.unwrap();
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables
         WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1",
    )
    .fetch_all(&mut connection)
    .await
    .unwrap();
    let mut found = Vec::new();
    for table in tables {
        let rows = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&mut connection)
            .await
            .unwrap();
        found.push((table, rows));
    }
    found
}

fn script(name: &str, folder: &Path, database: &str, files: &Path, options: &[&str]) -> bool {
    Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts").join(name))
        .arg(folder)
        .args(options)
        .env("ZENITH_DATABASE_URL", database)
        .env("ZENITH_PATHS_PROVISIONING", files)
        .env("ZENITH_SECRET_KEY", "test-secret-test-secret-test-secret")
        .env("ZENITH_SMTP_HOST", "smtp://mailer:hunter2@mail:25")
        .env_remove("ZENITH_EXTERNAL_IMAGE_STORAGE_LOCAL_PATH")
        .status()
        .unwrap()
        .success()
}

fn zenith(database: &str, args: &[&str]) {
    let status = Command::new(env!("CARGO_BIN_EXE_zenith"))
        .args(args)
        .env("ZENITH_DATABASE_URL", database)
        .status()
        .unwrap();
    assert!(status.success(), "zenith {args:?}");
}

#[tokio::test]
async fn a_restored_backup_holds_what_the_server_held() {
    if std::env::var_os("ZENITH_TEST_PG_TOOLS").is_none() {
        eprintln!("ZENITH_TEST_PG_TOOLS is not set, nothing was checked");
        return;
    }
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL names the test server");
    let mut admin = PgConnection::connect(&url).await.unwrap();
    let mut database = async |part: &str| {
        let name = format!("zenith_backup_{part}_{}", std::process::id());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&mut admin)
            .await
            .unwrap();
        format!("{}/{name}", url.rsplit_once('/').unwrap().0)
    };
    let (old, new) = (database("old").await, database("new").await);
    let dir = std::env::temp_dir().join(format!("zenith-backup-{}", std::process::id()));
    let (kept, files, restored) = (dir.join("kept"), dir.join("files"), dir.join("restored"));
    std::fs::create_dir_all(files.join("alerting")).unwrap();
    std::fs::write(files.join("alerting/a.yaml"), "apiVersion: 1\n").unwrap();
    zenith(&old, &["migrate"]);
    zenith(&old, &["create-org", "Kept"]);
    let (address, seen) = source().await;
    {
        let server = Server::start(&old).await;
        let body = json!({ "uid": "locked", "name": "Locked", "type": "prometheus", "access": "proxy",
            "url": address, "basicAuth": true, "basicAuthUser": "u",
            "secureJsonData": { "basicAuthPassword": "p4ss" } });
        server.send(reqwest::Method::POST, "/api/datasources", body).await;
    }

    assert!(script("backup.sh", &kept, &old, &files, &[]));
    let settings = std::fs::read_to_string(kept.join("settings.env")).unwrap();
    assert!(
        !settings.contains("test-secret") && !settings.contains("postgres://") && !settings.contains("hunter2"),
        "{settings}"
    );
    let named = std::fs::read_to_string(kept.join("secrets-to-keep.txt")).unwrap();
    assert!(
        named.contains("ZENITH_SECRET_KEY") && named.contains("ZENITH_SMTP_HOST"),
        "{named}"
    );

    // A database in use is left alone.
    assert!(!script("restore.sh", &kept, &old, &restored, &[]));
    assert!(script("restore.sh", &kept, &new, &restored, &[]));
    let held = counts(&old).await;
    assert!(
        held.iter()
            .any(|(table, rows)| table == "public.data_source" && *rows == 1),
        "{held:?}"
    );
    assert_eq!(counts(&new).await, held);
    assert_eq!(
        std::fs::read_to_string(restored.join("alerting/a.yaml")).unwrap(),
        "apiVersion: 1\n"
    );
    zenith(&new, &["migrate"]);
    let mut restored_to = PgConnection::connect(&new).await.unwrap();
    let found: i64 = sqlx::query_scalar("SELECT count(*) FROM org WHERE name = 'Kept'")
        .fetch_one(&mut restored_to)
        .await
        .unwrap();
    assert_eq!(found, 1);

    // The restored server opens the sealed password with the same key.
    {
        let server = Server::start(&new).await;
        let health = "/api/datasources/uid/locked/health";
        server.send(reqwest::Method::GET, health, Value::Null).await;
        assert_eq!(*seen.lock().unwrap(), "Basic dTpwNHNz");
    }

    // Asked for by name, a database in use is replaced.
    sqlx::query("DELETE FROM data_source")
        .execute(&mut restored_to)
        .await
        .unwrap();
    drop(restored_to);
    assert!(!script("restore.sh", &kept, &new, &restored, &[]));
    assert!(script("restore.sh", &kept, &new, &restored, &["--overwrite"]));
    assert_eq!(counts(&new).await, held);
    std::fs::remove_dir_all(dir).unwrap();
}
