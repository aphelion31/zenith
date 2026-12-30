//! Signing in as a GitHub App installation: a short token signed with the key of the app is
//! traded for a token of the installation.
//! Dependencies: data (guarded client).
//! Main functions: installation_token. Side effects: calls the GitHub API.

use crate::data::egress::Outgoing as _;
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ring::{rand::SystemRandom, signature};
use serde_json::{Value, json};

use super::hosts;
use crate::data::http;

/// The API of the host a connection address is on.
pub(super) fn api(url: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(url).map_err(|_| "That is not an address")?;
    let any = format!("{}/owner/name", url.origin().ascii_serialization());
    hosts::slug(&any)
        .map(|(api, _)| api)
        .ok_or_else(|| "That is not an address".into())
}

/// A key as GitHub hands it out (PKCS#1) or converted to PKCS#8.
fn key(pem: &str) -> Result<signature::RsaKeyPair, String> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = STANDARD.decode(body).map_err(|_| "The private key is not PEM")?;
    signature::RsaKeyPair::from_der(&der)
        .or_else(|_| signature::RsaKeyPair::from_pkcs8(&der))
        .map_err(|_| "The private key is not an RSA key".into())
}

/// What proves to be the app itself, for ten minutes at most.
fn assertion(app_id: &str, pem: &str, now: i64) -> Result<String, String> {
    let key = key(pem)?;
    let part = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
    // A minute back, for clocks that differ.
    let signed = format!(
        "{}.{}",
        part(json!({ "alg": "RS256", "typ": "JWT" })),
        part(json!({ "iat": now - 60, "exp": now + 540, "iss": app_id }))
    );
    let mut tag = vec![0; key.public().modulus_len()];
    key.sign(
        &signature::RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut tag,
    )
    .map_err(|_| "The private key cannot sign")?;
    Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(tag)))
}

pub(super) async fn installation_token(
    url: &str,
    app_id: &str,
    installation: &str,
    pem: &str,
) -> Result<String, String> {
    if installation.is_empty() || !installation.bytes().all(|b| b.is_ascii_digit()) {
        return Err("The installation id is a number".into());
    }
    let proof = assertion(app_id, pem, chrono::Utc::now().timestamp())?;
    let api = api(url)?;
    let answer = http::guarded_client(&api)
        .await?
        .post(format!("{api}/app/installations/{installation}/access_tokens"))
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "zenith")
        .bearer_auth(proof)
        .send_cleaned()
        .await
        .map_err(|_| "The repository host was not reached")?;
    if !answer.status().is_success() {
        return Err(format!("The repository host answered {}", answer.status().as_u16()));
    }
    let answer: Value = answer.json().await.map_err(|_| "The repository host sent no JSON")?;
    answer["token"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "The repository host gave no token".into())
}
