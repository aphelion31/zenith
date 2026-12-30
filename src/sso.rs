//! Orbit SSO: verify the signed ticket Orbit attaches to every session request.
//!
//! Header `x-orbit-sso: <base64url(JSON)>.<hex HMAC-SHA256 over the base64url text>`. Zenith sets
//! no cookies of its own, so state-changing requests are also checked for a same-origin caller.

use std::{sync::Arc, time::SystemTime};

use axum::{
    extract::{FromRef, FromRequestParts},
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac as _};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::error::Error;

pub const HEADER: &str = "x-orbit-sso";
const MIN_SECRET_BYTES: usize = 32;
const MAX_LIFETIME_SECS: u64 = 120;

#[derive(Clone)]
pub struct Secret(Arc<[u8]>);

impl Secret {
    pub fn new(value: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            value.len() >= MIN_SECRET_BYTES,
            "ZENITH_SSO_SECRET must be at least {MIN_SECRET_BYTES} bytes"
        );
        Ok(Self(value.as_bytes().into()))
    }

    /// A keyed hash, to notice a change without storing something a password can be guessed from.
    pub fn tag(&self, data: &[u8]) -> Vec<u8> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes a key of any length");
        mac.update(b"zenith-tag\0");
        mac.update(data);
        mac.finalize().into_bytes().to_vec()
    }

    fn verify(&self, ticket: &str, now: u64) -> Option<Identity> {
        let (payload, signature) = ticket.split_once('.')?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).ok()?;
        mac.update(payload.as_bytes());
        mac.verify_slice(&hex::decode(signature).ok()?).ok()?;
        let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
        let live = claims.exp > now && claims.exp <= now + MAX_LIFETIME_SECS;
        (live && !claims.identity.email.trim().is_empty()).then_some(claims.identity)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Superadmin,
    User,
}

/// The Orbit user behind a request.
#[derive(Debug, Deserialize, Serialize)]
pub struct Identity {
    pub email: String,
    pub name: String,
    pub role: Role,
}

#[derive(Deserialize)]
struct Claims {
    #[serde(flatten)]
    identity: Identity,
    exp: u64,
}

impl<S: Send + Sync> FromRequestParts<S> for Identity
where
    Secret: FromRef<S>,
{
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Error> {
        let safe = matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS)
            && !parts.headers.contains_key(header::UPGRADE);
        if !safe && !same_origin(&parts.headers) {
            return Err(Error::new(StatusCode::FORBIDDEN, "Cross-origin request refused"));
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "System clock is not set"))?
            .as_secs();
        text(&parts.headers, HEADER)
            .and_then(|ticket| Secret::from_ref(state).verify(ticket, now))
            .ok_or(Error::new(StatusCode::UNAUTHORIZED, "Sign in through Orbit"))
    }
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// Orbit overwrites `X-Forwarded-Host`, so a browser on another site cannot choose it.
fn same_origin(headers: &HeaderMap) -> bool {
    match text(headers, "origin").and_then(|origin| origin.split_once("://")) {
        Some((_, host)) => text(headers, "x-forwarded-host") == Some(host),
        None => {
            !headers.contains_key("origin") && matches!(text(headers, "sec-fetch-site"), None | Some("same-origin"))
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use axum::http::HeaderValue;

    pub const SECRET: &str = "test-secret-test-secret-test-secret";
    const NOW: u64 = 1_800_000_000;

    pub fn sign(secret: &str, claims: &serde_json::Value) -> String {
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(payload.as_bytes());
        format!("{payload}.{}", hex::encode(mac.finalize().into_bytes()))
    }

    pub fn claims(role: &str, exp: u64) -> serde_json::Value {
        serde_json::json!({ "email": "ops@example.com", "name": "Ops", "role": role, "exp": exp, "nonce": "00" })
    }

    fn verify(ticket: &str) -> Option<Identity> {
        Secret::new(SECRET).unwrap().verify(ticket, NOW)
    }

    #[test]
    fn accepts_a_fresh_ticket_and_reads_the_role() {
        let user = verify(&sign(SECRET, &claims("user", NOW + 60))).unwrap();
        assert_eq!((user.email.as_str(), user.role), ("ops@example.com", Role::User));
        let admin = verify(&sign(SECRET, &claims("superadmin", NOW + 60))).unwrap();
        assert_eq!(admin.role, Role::Superadmin);
    }

    #[test]
    fn rejects_expired_far_future_and_wrongly_signed_tickets() {
        assert!(verify(&sign(SECRET, &claims("user", NOW))).is_none());
        assert!(verify(&sign(SECRET, &claims("user", NOW + 3600))).is_none());
        assert!(verify(&sign("another-secret-another-secret-123", &claims("user", NOW + 60))).is_none());
        assert!(verify(&sign(SECRET, &claims("owner", NOW + 60))).is_none());
        assert!(verify("").is_none());
        assert!(verify("payload-only").is_none());
    }

    #[test]
    fn rejects_a_payload_swapped_under_a_valid_signature() {
        let user = sign(SECRET, &claims("user", NOW + 60));
        let admin = sign("another-secret-another-secret-123", &claims("superadmin", NOW + 60));
        let forged = format!(
            "{}.{}",
            admin.split_once('.').unwrap().0,
            user.split_once('.').unwrap().1
        );
        assert!(verify(&forged).is_none());
    }

    #[test]
    fn short_secrets_are_refused() {
        assert!(Secret::new("").is_err());
        assert!(Secret::new("too-short").is_err());
    }

    #[test]
    fn same_origin_compares_origin_with_the_forwarded_host() {
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, HeaderValue::from_static(value));
            }
            map
        };
        let host = ("x-forwarded-host", "orbit.example");
        assert!(same_origin(&headers(&[host, ("origin", "https://orbit.example")])));
        assert!(!same_origin(&headers(&[host, ("origin", "https://evil.example")])));
        assert!(!same_origin(&headers(&[host, ("origin", "null")])));
        assert!(!same_origin(&headers(&[("origin", "https://orbit.example")])));
        assert!(!same_origin(&headers(&[host, ("sec-fetch-site", "cross-site")])));
        assert!(same_origin(&headers(&[host])));
    }
}
