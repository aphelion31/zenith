//! Service account tokens that turned up in public. When `secretscan.enabled` is set, the hashes of
//! the tokens in use are sent every `secretscan.interval` to the scanning service at
//! `secretscan.base_url`. A token it names is revoked, unless `secretscan.revoke` is `false`, and
//! told to the webhook at `secretscan.oncall_url`. Only hashes ever leave the server.
//! Dependencies: data (the guarded client), table service_token. Main functions: start, check.
//! Side effects: calls both addresses and deletes tokens.

use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;

use crate::{
    data::{egress::Outgoing as _, http},
    platform::{self, Settings},
};

const EVERY: Duration = Duration::from_secs(300);
/// Hashes in one request, the most the scanning service takes.
const BATCH: usize = 100;

/// Only an address nobody can listen in on: https, or this machine itself.
pub fn private_address(value: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(value) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    url.scheme() == "https"
        || url.scheme() == "http"
            && (host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

#[derive(Clone)]
pub struct Scan {
    pub url: String,
    pub webhook: Option<String>,
    pub revoke: bool,
}

/// One token the scanning service found.
#[derive(Deserialize)]
struct Found {
    /// The SHA-256 of the token in hex, as it was sent.
    hash: String,
    #[serde(default)]
    url: String,
}

/// Checks now and then, when the operator asked for it and named a service.
pub fn start(pool: &PgPool, settings: &Settings) {
    let get = |name| platform::value(settings, name);
    let Some(url) = get("secretscan.base_url").filter(|_| get("secretscan.enabled") == Some("true")) else {
        return;
    };
    let scan = Scan {
        url: url.to_owned(),
        webhook: get("secretscan.oncall_url").map(str::to_owned),
        revoke: get("secretscan.revoke") != Some("false"),
    };
    let every = get("secretscan.interval")
        .and_then(crate::data::query::duration)
        .filter(|every| !every.is_zero())
        .unwrap_or(EVERY);
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut clock = tokio::time::interval(every);
        loop {
            clock.tick().await;
            if let Err(error) = check(&pool, &scan).await {
                tracing::warn!(error, "exposed tokens were not checked for");
            }
        }
    });
}

async fn post(url: &str, body: serde_json::Value) -> Result<reqwest::Response, String> {
    let request = http::guarded_client(url).await?.post(url).json(&body);
    let failed = |error: reqwest::Error| error.without_url().to_string();
    let answer = request.send_cleaned().await.map_err(failed)?;
    answer.error_for_status().map_err(failed)
}

/// One round. Returns how many exposed tokens there were.
pub async fn check(pool: &PgPool, scan: &Scan) -> Result<usize, String> {
    let read = |error: sqlx::Error| error.to_string();
    let tokens: Vec<(i64, String, Vec<u8>)> =
        sqlx::query_as("SELECT id, name, token_hash FROM service_token WHERE expires_at IS NULL OR expires_at > now()")
            .fetch_all(pool)
            .await
            .map_err(read)?;
    if tokens.is_empty() {
        return Ok(0);
    }
    let hashes: Vec<String> = tokens.iter().map(|(_, _, hash)| hex::encode(hash)).collect();
    let url = format!("{}/tokens", scan.url.trim_end_matches('/'));
    let mut found: Vec<Found> = Vec::new();
    for batch in hashes.chunks(BATCH) {
        let answer = post(&url, json!({ "hashes": batch })).await?;
        let listed: Vec<Found> = answer
            .json()
            .await
            .map_err(|_| "the scanning service did not answer with a list")?;
        found.extend(listed);
    }
    let mut exposed = 0;
    for leak in found {
        // Only what was asked about can be revoked.
        let Some(place) = hashes.iter().position(|hash| *hash == leak.hash) else {
            continue;
        };
        let (id, name, _) = &tokens[place];
        exposed += 1;
        if scan.revoke {
            sqlx::query("DELETE FROM service_token WHERE id = $1")
                .bind(id)
                .execute(pool)
                .await
                .map_err(read)?;
        }
        tracing::warn!(token = %name, revoked = scan.revoke, "a service account token is public");
        if let Some(webhook) = &scan.webhook {
            let done = if scan.revoke {
                "It was revoked."
            } else {
                "Revoke it now."
            };
            let message = format!("The service account token \"{name}\" is public at {}. {done}", leak.url);
            let mut uid = [0_u8; 16];
            getrandom::fill(&mut uid).map_err(|error| error.to_string())?;
            let body = json!({ "alert_uid": hex::encode(uid), "title": "Exposed service account token",
                "state": "alerting", "link_to_upstream_details": leak.url, "message": message });
            // The other tokens still get their turn.
            if let Err(error) = post(webhook, body).await {
                tracing::warn!(error, "the webhook for exposed tokens was not reached");
            }
        }
    }
    Ok(exposed)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Json, Router, routing::post};
    use serde_json::Value;

    use super::*;
    use crate::access::testing::*;

    #[sqlx::test]
    async fn an_exposed_token_is_revoked_and_told(pool: PgPool) {
        let body = json!({ "name": "CI bot", "role": "Viewer" });
        let id = root(&pool, "POST", "/api/serviceaccounts", body).await["id"]
            .as_i64()
            .unwrap();
        let path = format!("/api/serviceaccounts/{id}/tokens");
        let leaked = root(&pool, "POST", &path, json!({ "name": "leaked" })).await;
        let leaked = leaked["key"].as_str().unwrap().to_owned();
        root(&pool, "POST", &path, json!({ "name": "kept" })).await;
        let hash = hex::encode(crate::session::token_hash(&leaked));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (asked, told, named) = (seen.clone(), seen.clone(), hash.clone());
        let app = Router::new()
            .route(
                "/scan/tokens",
                post(move |Json(body): Json<Value>| async move {
                    asked.lock().unwrap().push(body.to_string());
                    Json(json!([{ "hash": named, "url": "https://paste.example/1" }, { "hash": "00" }]))
                }),
            )
            .route(
                "/hook",
                post(move |body: String| async move {
                    told.lock().unwrap().push(body);
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let scan = Scan {
            url: format!("{url}/scan"),
            webhook: Some(format!("{url}/hook")),
            revoke: true,
        };
        assert_eq!(check(&pool, &scan).await, Ok(1));
        let left: Vec<String> = sqlx::query_scalar("SELECT name FROM service_token")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, ["kept"]);
        let seen = seen.lock().unwrap().join("\n");
        assert!(seen.contains(&hash) && !seen.contains(&leaked), "{seen}");
        assert!(seen.contains("leaked") && seen.contains("revoked"), "{seen}");
    }

    #[test]
    fn only_https_or_this_machine_is_accepted() {
        for good in [
            "https://scan.example",
            "http://127.0.0.1:9/x",
            "http://localhost",
            "http://[::1]:80",
        ] {
            assert!(private_address(good), "{good}");
        }
        for bad in [
            "http://scan.example",
            "http://10.0.0.1",
            "http://localhost.example",
            "ftp://127.0.0.1",
            "x",
        ] {
            assert!(!private_address(bad), "{bad}");
        }
    }

    #[sqlx::test]
    async fn hashes_go_out_a_hundred_at_a_time(pool: PgPool) {
        let body = json!({ "name": "CI bot", "role": "Viewer" });
        let id = root(&pool, "POST", "/api/serviceaccounts", body).await["id"]
            .as_i64()
            .unwrap();
        sqlx::query(
            "INSERT INTO service_token (org_id, account_id, name, token_hash)
             SELECT 1, $1, 't' || n, sha256(n::text::bytea) FROM generate_series(1, 150) n",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let seen = sizes.clone();
        let app = Router::new().route(
            "/tokens",
            post(move |Json(body): Json<Value>| async move {
                seen.lock().unwrap().push(body["hashes"].as_array().map_or(0, Vec::len));
                Json(json!([]))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let scan = Scan {
            url,
            webhook: None,
            revoke: true,
        };
        assert_eq!(check(&pool, &scan).await, Ok(0));
        assert_eq!(*sizes.lock().unwrap(), [100, 50]);
    }
}
