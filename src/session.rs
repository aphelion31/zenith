//! The signed-in account behind a request and the org it works in: a person with an Orbit ticket,
//! or a service account with a bearer token.

use axum::{
    extract::{FromRef, FromRequestParts},
    http::{HeaderMap, StatusCode, header, request::Parts},
};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use crate::{
    access::basic,
    error::Error,
    sso::{self, Identity, Role, Secret},
};

#[derive(Clone)]
pub struct Session {
    pub account_id: i64,
    pub email: String,
    pub name: String,
    pub is_admin: bool,
    pub org_id: i64,
    pub org_role: String,
}

impl Session {
    pub fn require_admin(&self) -> Result<(), Error> {
        if self.is_admin {
            return Ok(());
        }
        Err(Error::new(StatusCode::FORBIDDEN, "Only a superadmin can do this"))
    }

    pub fn require_org_admin(&self) -> Result<(), Error> {
        if self.org_role == "Admin" {
            return Ok(());
        }
        Err(Error::new(StatusCode::FORBIDDEN, "This needs the Admin role"))
    }

    /// Editors and Admins may change org content. A superadmin always carries the Admin role.
    pub fn require_editor(&self) -> Result<(), Error> {
        if matches!(self.org_role.as_str(), "Editor" | "Admin") {
            return Ok(());
        }
        Err(Error::new(StatusCode::FORBIDDEN, "This needs the Editor or Admin role"))
    }

    /// Creates the account on first sight, as a Viewer of the first org unless the server settings
    /// say otherwise. A member removed later is not added again.
    // ponytail: one small write per request, throttle last_seen_at if it shows up in a profile.
    async fn open(pool: &PgPool, who: Identity) -> Result<(Self, Vec<String>), Error> {
        let is_admin = who.role == Role::Superadmin;
        let email = who.email.trim().to_lowercase();
        let mut tx = pool.begin().await?;
        let (account_id, mut org_id, created): (i64, i64, bool) = sqlx::query_as(
            "INSERT INTO account (email, name, is_admin, current_org_id)
             VALUES ($1, $2, $3, coalesce(
               (SELECT o.id FROM org o JOIN server_setting s ON s.value = o.id::text
                WHERE s.key = 'users.auto_assign_org_id'),
               (SELECT min(id) FROM org)))
             ON CONFLICT (email) DO UPDATE
             SET name = excluded.name, is_admin = excluded.is_admin, last_seen_at = CASE
               WHEN account.last_seen_at > now() - coalesce(
                 (SELECT value::interval FROM server_setting WHERE key = 'users.last_seen_update_interval'),
                 interval '0') THEN account.last_seen_at ELSE now() END
             WHERE NOT account.is_disabled AND NOT account.is_service
             RETURNING id, current_org_id, xmax = 0",
        )
        .bind(&email)
        .bind(&who.name)
        .bind(is_admin)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::new(StatusCode::FORBIDDEN, "This account is disabled"))?;
        if created {
            sqlx::query(
                "INSERT INTO org_member (org_id, account_id, role) SELECT $1, $2, coalesce(
                 (SELECT value FROM server_setting WHERE key = 'users.auto_assign_org_role'), 'Viewer')
                 WHERE NOT EXISTS
                 (SELECT 1 FROM server_setting WHERE key = 'users.auto_assign_org' AND value = 'false')",
            )
            .bind(org_id)
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
            // What they were invited to replaces the role of a first sign-in.
            let invited: Option<i64> = sqlx::query_scalar(
                "WITH taken AS (DELETE FROM org_invite WHERE email = $2 RETURNING org_id, role),
                 joined AS (INSERT INTO org_member (org_id, account_id, role) SELECT org_id, $1, role FROM taken
                     ON CONFLICT (org_id, account_id) DO UPDATE SET role = excluded.role RETURNING org_id)
                 SELECT min(org_id) FROM joined",
            )
            .bind(account_id)
            .bind(&email)
            .fetch_one(&mut *tx)
            .await?;
            if let Some(invited) = invited {
                sqlx::query("UPDATE account SET current_org_id = $2 WHERE id = $1")
                    .bind(account_id)
                    .bind(invited)
                    .execute(&mut *tx)
                    .await?;
                org_id = invited;
            }
        }
        // With the role comes what the org took from it. Nothing is taken from a superadmin.
        let found: Option<(String, Vec<String>)> = sqlx::query_as(
            "SELECT m.role, ARRAY(SELECT r.action FROM basic_role_removed r
                 WHERE r.org_id = m.org_id AND r.role = m.role)
             FROM org_member m WHERE m.org_id = $1 AND m.account_id = $2",
        )
        .bind(org_id)
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let (org_role, removed) = match found {
            _ if is_admin => (Some("Admin".into()), Vec::new()),
            Some((role, removed)) => (Some(role), removed),
            None => (None, Vec::new()),
        };
        let session = Self {
            account_id,
            email,
            name: who.name,
            is_admin,
            org_id,
            org_role: org_role.ok_or(Error::new(StatusCode::FORBIDDEN, "You are not a member of this org"))?,
        };
        Ok((session, removed))
    }

    /// A service account, in the one org its token was made for.
    async fn from_token(pool: &PgPool, token: &str) -> Result<(Self, Vec<String>), Error> {
        let (account_id, email, name, org_id, org_role, removed) = sqlx::query_as(
            "UPDATE service_token t SET last_used_at = now() FROM account a, org_member m
             WHERE t.token_hash = $1 AND (t.expires_at IS NULL OR t.expires_at > now())
             AND a.id = t.account_id AND a.is_service AND NOT a.is_disabled
             AND m.org_id = t.org_id AND m.account_id = t.account_id
             RETURNING a.id, a.email, a.name, t.org_id, m.role,
             ARRAY(SELECT r.action FROM basic_role_removed r WHERE r.org_id = t.org_id AND r.role = m.role)",
        )
        .bind(token_hash(token))
        .fetch_optional(pool)
        .await?
        .ok_or(Error::new(StatusCode::UNAUTHORIZED, "Invalid token"))?;
        let session = Self {
            account_id,
            email,
            name,
            is_admin: false,
            org_id,
            org_role,
        };
        Ok((session, removed))
    }
}

/// Tokens are looked up and stored by this digest only.
pub fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token).to_vec()
}

/// `zth_` and 32 random bytes in hex.
pub fn new_token() -> Result<String, Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "No random source"))?;
    Ok(format!("zth_{}", hex::encode(bytes)))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers.get(header::AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

impl<S: Send + Sync> FromRequestParts<S> for Session
where
    Secret: FromRef<S>,
    PgPool: FromRef<S>,
{
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Error> {
        // A token is not sent by a browser on its own, so it needs no same-origin check.
        if let Some(token) = bearer(&parts.headers) {
            if parts.headers.contains_key(sso::HEADER) {
                return Err(Error::new(
                    StatusCode::BAD_REQUEST,
                    "Send a ticket or a token, not both",
                ));
            }
            let (session, removed) = Self::from_token(&PgPool::from_ref(state), token).await?;
            if !removed.is_empty() {
                basic::gate(&PgPool::from_ref(state), &session, parts, &removed).await?;
            }
            crate::data::signed_in(&session.email, session.account_id);
            crate::ui::i18n::note(&PgPool::from_ref(state), session.org_id, session.account_id);
            return Ok(session);
        }
        let who = Identity::from_request_parts(parts, state).await?;
        let (session, removed) = Self::open(&PgPool::from_ref(state), who).await?;
        if !removed.is_empty() {
            basic::gate(&PgPool::from_ref(state), &session, parts, &removed).await?;
        }
        crate::data::signed_in(&session.email, session.account_id);
        crate::ui::i18n::note(&PgPool::from_ref(state), session.org_id, session.account_id);
        Ok(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_editors_and_admins_may_edit() {
        let may = |role: &str| {
            let me = Session {
                account_id: 1,
                email: "a@example.com".into(),
                name: "A".into(),
                is_admin: false,
                org_id: 1,
                org_role: role.into(),
            };
            me.require_editor().is_ok()
        };
        assert!(may("Editor") && may("Admin"));
        assert!(!may("Viewer") && !may(""));
    }
}
