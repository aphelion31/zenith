//! The signed-in account behind a request and the org it works in.

use axum::{
    extract::{FromRef, FromRequestParts},
    http::{StatusCode, request::Parts},
};
use sqlx::PgPool;

use crate::{
    error::Error,
    sso::{Identity, Role, Secret},
};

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

    /// Editors and Admins may change org content. A superadmin always carries the Admin role.
    #[allow(dead_code)] // the first callers are the data and dashboard areas
    pub fn require_editor(&self) -> Result<(), Error> {
        if matches!(self.org_role.as_str(), "Editor" | "Admin") {
            return Ok(());
        }
        Err(Error::new(StatusCode::FORBIDDEN, "This needs the Editor or Admin role"))
    }

    /// Creates the account on first sight, as a Viewer of the first org. A member removed later is
    /// not added again.
    // ponytail: one small write per request, throttle last_seen_at if it shows up in a profile.
    async fn open(pool: &PgPool, who: Identity) -> Result<Self, Error> {
        let is_admin = who.role == Role::Superadmin;
        let email = who.email.trim().to_lowercase();
        let mut tx = pool.begin().await?;
        let (account_id, org_id, created): (i64, i64, bool) = sqlx::query_as(
            "INSERT INTO account (email, name, is_admin, current_org_id)
             VALUES ($1, $2, $3, (SELECT min(id) FROM org))
             ON CONFLICT (email) DO UPDATE
             SET name = excluded.name, is_admin = excluded.is_admin, last_seen_at = now()
             RETURNING id, current_org_id, xmax = 0",
        )
        .bind(&email)
        .bind(&who.name)
        .bind(is_admin)
        .fetch_one(&mut *tx)
        .await?;
        if created {
            sqlx::query("INSERT INTO org_member (org_id, account_id, role) VALUES ($1, $2, 'Viewer')")
                .bind(org_id)
                .bind(account_id)
                .execute(&mut *tx)
                .await?;
        }
        let role: Option<String> =
            sqlx::query_scalar("SELECT role FROM org_member WHERE org_id = $1 AND account_id = $2")
                .bind(org_id)
                .bind(account_id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let org_role = if is_admin { Some("Admin".into()) } else { role };
        Ok(Self {
            account_id,
            email,
            name: who.name,
            is_admin,
            org_id,
            org_role: org_role.ok_or(Error::new(StatusCode::FORBIDDEN, "You are not a member of this org"))?,
        })
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Session
where
    Secret: FromRef<S>,
    PgPool: FromRef<S>,
{
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Error> {
        let who = Identity::from_request_parts(parts, state).await?;
        Self::open(&PgPool::from_ref(state), who).await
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
