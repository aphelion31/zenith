//! The secret key kept encrypted by a key that never leaves HashiCorp Vault (transit), AWS KMS,
//! Azure Key Vault or Google Cloud KMS. `ZENITH_KEY_PROVIDER` names one and `ZENITH_KEY_WRAPPED`
//! holds what it gave back for the secret key, which is asked to open it once at start.
//! Dependencies: the guarded client, the AWS signature, the machine token of Google.
//! Main functions: unwrap, wrap. Side effects: calls the key service.
//!
//! Tried against HTTP stubs only, not against the services themselves.

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use chrono::Utc;
use reqwest::{RequestBuilder, Url};
use serde_json::{Value, json};

use super::{aws_signature, cloud, egress::Outgoing as _, http};

/// An environment variable that is set and not empty.
pub type Env<'a> = dyn Fn(&str) -> Option<String> + Sync + 'a;

#[derive(Clone, Copy)]
enum Turn {
    Wrap,
    Unwrap,
}

/// The secret key inside `ZENITH_KEY_WRAPPED`, `None` when no provider is named.
pub async fn unwrap(env: &Env<'_>) -> Result<Option<String>, String> {
    let Some(provider) = env("ZENITH_KEY_PROVIDER") else {
        return Ok(None);
    };
    let wrapped = need(env, "ZENITH_KEY_WRAPPED")?;
    ask(&provider, env, Turn::Unwrap, &wrapped).await.map(Some)
}

/// What to set `ZENITH_KEY_WRAPPED` to for a new secret key.
pub async fn wrap(env: &Env<'_>, key: &str) -> Result<String, String> {
    let provider = need(env, "ZENITH_KEY_PROVIDER")?;
    ask(&provider, env, Turn::Wrap, key).await
}

fn need(env: &Env<'_>, name: &str) -> Result<String, String> {
    env(name).ok_or_else(|| format!("{name} is not set"))
}

async fn client(url: &str) -> Result<reqwest::Client, String> {
    http::guarded_client(url).await
}

async fn answered(request: RequestBuilder) -> Result<Value, String> {
    let failed = |error: reqwest::Error| format!("The key service did not answer: {}", error.without_url());
    let response = request.send_cleaned().await.map_err(failed)?;
    // The body of a refusal may repeat what was sent.
    if !response.status().is_success() {
        return Err(format!("The key service answered {}", response.status()));
    }
    response.json().await.map_err(failed)
}

fn text(answer: &Value, pointer: &str) -> Result<String, String> {
    let found = answer.pointer(pointer).and_then(Value::as_str);
    found
        .map(str::to_owned)
        .ok_or_else(|| "The key service did not answer with a key".to_owned())
}

fn plain(encoded: &str, engine: &base64::engine::GeneralPurpose) -> Result<String, String> {
    let bytes = engine.decode(encoded).map_err(|_| "The key is not base64")?;
    String::from_utf8(bytes).map_err(|_| "The key is not text".into())
}

async fn ask(provider: &str, env: &Env<'_>, turn: Turn, given: &str) -> Result<String, String> {
    match provider {
        "vault" => vault(env, turn, given).await,
        "awskms" => aws(env, turn, given).await,
        "azurekv" => azure(env, turn, given).await,
        "gcpkms" => google(env, turn, given).await,
        _ => Err("ZENITH_KEY_PROVIDER is vault, awskms, azurekv or gcpkms".into()),
    }
}

/// `ZENITH_KEY_ID` is the name of a transit key.
async fn vault(env: &Env<'_>, turn: Turn, given: &str) -> Result<String, String> {
    let base = need(env, "ZENITH_KEY_ENDPOINT")?;
    let (action, field, body) = match turn {
        Turn::Wrap => (
            "encrypt",
            "/data/ciphertext",
            json!({ "plaintext": STANDARD.encode(given) }),
        ),
        Turn::Unwrap => ("decrypt", "/data/plaintext", json!({ "ciphertext": given })),
    };
    let url = format!(
        "{}/v1/transit/{action}/{}",
        base.trim_end_matches('/'),
        need(env, "ZENITH_KEY_ID")?
    );
    let request = client(&url)
        .await?
        .post(&url)
        .header("x-vault-token", need(env, "VAULT_TOKEN")?)
        .json(&body);
    let found = text(&answered(request).await?, field)?;
    match turn {
        Turn::Wrap => Ok(found),
        Turn::Unwrap => plain(&found, &STANDARD),
    }
}

/// `ZENITH_KEY_ID` is the id or ARN of a symmetric KMS key.
async fn aws(env: &Env<'_>, turn: Turn, given: &str) -> Result<String, String> {
    let region = need(env, "AWS_REGION")?;
    let key = need(env, "ZENITH_KEY_ID")?;
    let base = env("ZENITH_KEY_ENDPOINT").unwrap_or_else(|| format!("https://kms.{region}.amazonaws.com"));
    let url = Url::parse(&base).map_err(|_| "ZENITH_KEY_ENDPOINT is not an address")?;
    let host = url.host_str().unwrap_or_default();
    let host = url
        .port()
        .map_or_else(|| host.to_owned(), |port| format!("{host}:{port}"));
    let (target, field, body) = match turn {
        Turn::Wrap => (
            "TrentService.Encrypt",
            "/CiphertextBlob",
            json!({ "KeyId": key, "Plaintext": STANDARD.encode(given) }),
        ),
        Turn::Unwrap => (
            "TrentService.Decrypt",
            "/Plaintext",
            json!({ "KeyId": key, "CiphertextBlob": given }),
        ),
    };
    let body = body.to_string();
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let session = env("AWS_SESSION_TOKEN");
    // Signed in this order, which is the alphabetical one.
    let mut headers = vec![
        ("content-type", "application/x-amz-json-1.1"),
        ("host", host.as_str()),
        ("x-amz-date", stamp.as_str()),
    ];
    if let Some(session) = &session {
        headers.push(("x-amz-security-token", session));
    }
    headers.push(("x-amz-target", target));
    let (id, secret) = (need(env, "AWS_ACCESS_KEY_ID")?, need(env, "AWS_SECRET_ACCESS_KEY")?);
    let signed = aws_signature(
        (&id, &secret),
        (&region, "kms"),
        &stamp,
        ("POST", "/", ""),
        &headers,
        body.as_bytes(),
    );
    let address = format!("{}/", base.trim_end_matches('/'));
    let mut request = client(&address).await?.post(&address).header("authorization", signed);
    for (name, value) in headers.into_iter().filter(|h| h.0 != "host") {
        request = request.header(name, value);
    }
    let found = text(&answered(request.body(body)).await?, field)?;
    match turn {
        Turn::Wrap => Ok(found),
        Turn::Unwrap => plain(&found, &STANDARD),
    }
}

/// `ZENITH_KEY_ID` is the address of an RSA key with its version,
/// `https://<vault>.vault.azure.net/keys/<name>/<version>`.
async fn azure(env: &Env<'_>, turn: Turn, given: &str) -> Result<String, String> {
    let authority = env("AZURE_AUTHORITY_HOST").unwrap_or_else(|| "https://login.microsoftonline.com".into());
    let url = format!(
        "{}/{}/oauth2/v2.0/token",
        authority.trim_end_matches('/'),
        need(env, "AZURE_TENANT_ID")?
    );
    let form = [
        ("grant_type", "client_credentials".to_owned()),
        ("client_id", need(env, "AZURE_CLIENT_ID")?),
        ("client_secret", need(env, "AZURE_CLIENT_SECRET")?),
        ("scope", "https://vault.azure.net/.default".to_owned()),
    ];
    let token = answered(client(&url).await?.post(&url).form(&form)).await?;
    let token = text(&token, "/access_token")?;
    let (action, value) = match turn {
        Turn::Wrap => ("encrypt", URL_SAFE_NO_PAD.encode(given)),
        Turn::Unwrap => ("decrypt", given.to_owned()),
    };
    let key = need(env, "ZENITH_KEY_ID")?;
    let url = format!("{}/{action}?api-version=7.4", key.trim_end_matches('/'));
    let request = client(&url)
        .await?
        .post(&url)
        .bearer_auth(token)
        .json(&json!({ "alg": "RSA-OAEP-256", "value": value }));
    let found = text(&answered(request).await?, "/value")?;
    match turn {
        Turn::Wrap => Ok(found),
        Turn::Unwrap => plain(&found, &URL_SAFE_NO_PAD),
    }
}

/// `ZENITH_KEY_ID` is `projects/*/locations/*/keyRings/*/cryptoKeys/*`. Signs in with
/// `GOOGLE_ACCESS_TOKEN`, or else as the account of the machine.
async fn google(env: &Env<'_>, turn: Turn, given: &str) -> Result<String, String> {
    let token = match env("GOOGLE_ACCESS_TOKEN") {
        Some(token) => token,
        None => cloud::machine_token(&|name| env(name)).await?,
    };
    let base = env("ZENITH_KEY_ENDPOINT").unwrap_or_else(|| "https://cloudkms.googleapis.com".into());
    let (action, field, body) = match turn {
        Turn::Wrap => ("encrypt", "/ciphertext", json!({ "plaintext": STANDARD.encode(given) })),
        Turn::Unwrap => ("decrypt", "/plaintext", json!({ "ciphertext": given })),
    };
    let url = format!(
        "{}/v1/{}:{action}",
        base.trim_end_matches('/'),
        need(env, "ZENITH_KEY_ID")?
    );
    let request = client(&url).await?.post(&url).bearer_auth(token).json(&body);
    let found = text(&answered(request).await?, field)?;
    match turn {
        Turn::Wrap => Ok(found),
        Turn::Unwrap => plain(&found, &STANDARD),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use axum::{
        Router,
        http::{HeaderMap, Uri},
    };

    use super::*;

    const KEY: &str = "a-secret-key-of-at-least-32-bytes!!";

    /// A key service whose encryption is base64, which checks that the caller signed in.
    async fn stub() -> String {
        let app = Router::new().fallback(|uri: Uri, headers: HeaderMap, body: String| async move {
            let path = uri.path().to_owned();
            if path.ends_with("/token") {
                assert!(body.contains("client_secret=shh"), "{body}");
                return axum::Json(json!({ "access_token": "t" }));
            }
            let signed = |name: &str, start: &str| {
                let value = headers.get(name).and_then(|v| v.to_str().ok());
                value.is_some_and(|v| v.starts_with(start))
            };
            assert!(
                signed("x-vault-token", "vt")
                    || signed("authorization", "Bearer t")
                    || signed("authorization", "AWS4-"),
                "{path}"
            );
            let body: Value = serde_json::from_str(&body).unwrap();
            let target = headers.get("x-amz-target").and_then(|v| v.to_str().ok()).unwrap_or("");
            let sealed = |plain: &Value| format!("sealed:{}", plain.as_str().unwrap());
            let opened = |sealed: &Value| sealed.as_str().unwrap().strip_prefix("sealed:").unwrap().to_owned();
            axum::Json(if path.contains("transit/encrypt") {
                json!({ "data": { "ciphertext": sealed(&body["plaintext"]) } })
            } else if path.contains("transit/decrypt") {
                json!({ "data": { "plaintext": opened(&body["ciphertext"]) } })
            } else if target.ends_with("Encrypt") {
                json!({ "CiphertextBlob": sealed(&body["Plaintext"]) })
            } else if target.ends_with("Decrypt") {
                json!({ "Plaintext": opened(&body["CiphertextBlob"]) })
            } else if path.ends_with("/encrypt") {
                json!({ "value": sealed(&body["value"]) })
            } else if path.ends_with("/decrypt") {
                json!({ "value": opened(&body["value"]) })
            } else if path.ends_with(":encrypt") {
                json!({ "ciphertext": sealed(&body["plaintext"]) })
            } else {
                json!({ "plaintext": opened(&body["ciphertext"]) })
            })
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    #[tokio::test]
    async fn every_provider_opens_what_it_sealed() {
        let url = stub().await;
        for provider in ["vault", "awskms", "azurekv", "gcpkms"] {
            let id = match provider {
                "azurekv" => format!("{url}/keys/k/1"),
                _ => "k".to_owned(),
            };
            let mut set: HashMap<&str, String> = [
                ("ZENITH_KEY_PROVIDER", provider),
                ("VAULT_TOKEN", "vt"),
                ("AWS_REGION", "eu-west-1"),
                ("AWS_ACCESS_KEY_ID", "id"),
                ("AWS_SECRET_ACCESS_KEY", "shh"),
                ("AZURE_TENANT_ID", "tenant"),
                ("AZURE_CLIENT_ID", "id"),
                ("AZURE_CLIENT_SECRET", "shh"),
                ("GOOGLE_ACCESS_TOKEN", "t"),
            ]
            .into_iter()
            .map(|(name, value)| (name, value.to_owned()))
            .collect();
            set.extend([
                ("ZENITH_KEY_ID", id),
                ("ZENITH_KEY_ENDPOINT", url.clone()),
                ("AZURE_AUTHORITY_HOST", url.clone()),
            ]);
            let wrapped = wrap(&|name| set.get(name).cloned(), KEY).await.unwrap();
            assert!(!wrapped.contains(KEY), "{provider}");
            set.insert("ZENITH_KEY_WRAPPED", wrapped);
            let found = unwrap(&|name| set.get(name).cloned()).await;
            assert_eq!(found, Ok(Some(KEY.to_owned())), "{provider}");
        }
        assert_eq!(unwrap(&|_| None).await, Ok(None));
    }
}
