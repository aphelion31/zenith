//! Public links for named addresses: an invited address asks for a link by mail, the link works
//! once and opens a session for a day. Asking answers the same whether or not one is invited.
//! Dependencies: public_dashboard tables, alerting::send. Main: router, set, admit, request, redeem.
//! Side effects: Sends mail, writes keys.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::{bad, not_found, public};
use crate::{
    AppState,
    alerting::send::{self, Mail},
    error::Error,
    session,
};

const MOST: usize = 50;
/// Links one address gets for one dashboard in an hour.
const AN_HOUR: i64 = 3;
pub(crate) const ASKED: &str = "If this address is invited, a link is on its way";
pub(crate) const SPENT: &str = "This link was used or has ended, ask for a new one";

pub fn router() -> Router<AppState> {
    Router::new().route("/api/public/dashboards/{token}/login", post(ask))
}

/// The session key a visitor of an invited link sends along.
#[derive(Default, Deserialize)]
pub(crate) struct Visitor {
    #[serde(default)]
    pub(crate) key: String,
}

/// Replaces who is invited. Removing an address ends its links and sessions.
pub(super) async fn set(tx: &mut PgConnection, org_id: i64, link_uid: &str, emails: &[String]) -> Result<(), Error> {
    let emails: Vec<String> = emails
        .iter()
        .map(|email| email.trim().to_lowercase())
        .filter(|email| !email.is_empty())
        .collect();
    if emails.len() > MOST || emails.iter().any(|e| e.parse::<lettre::message::Mailbox>().is_err()) {
        return Err(bad("Give at most 50 valid mail addresses"));
    }
    sqlx::query("DELETE FROM public_dashboard_email WHERE org_id = $1 AND link_uid = $2 AND NOT email = ANY($3)")
        .bind(org_id)
        .bind(link_uid)
        .bind(&emails)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO public_dashboard_email (org_id, link_uid, email) SELECT $1, $2, unnest($3::text[])
         ON CONFLICT DO NOTHING",
    )
    .bind(org_id)
    .bind(link_uid)
    .bind(emails)
    .execute(tx)
    .await?;
    Ok(())
}

/// Lets a visitor of the link through: anyone for a public one, a session for an invited one.
pub(crate) async fn admit(pool: &PgPool, token: &str, visitor: &Visitor) -> Result<(), Error> {
    let closed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM public_dashboard p WHERE p.access_token = $1 AND p.share = 'email'
             AND NOT EXISTS (SELECT 1 FROM public_dashboard_key k WHERE k.org_id = p.org_id
                 AND k.link_uid = p.uid AND k.hash = $2 AND k.session AND k.expires_at > now()))",
    )
    .bind(token)
    .bind(session::token_hash(&visitor.key))
    .fetch_one(pool)
    .await?;
    if closed {
        return Err(Error::new(
            axum::http::StatusCode::FORBIDDEN,
            "Ask for a link by mail to open this dashboard",
        ));
    }
    Ok(())
}

/// The org and uid of an enabled link for invited addresses.
async fn invited_link(pool: &PgPool, token: &str) -> Result<(i64, String), Error> {
    sqlx::query_as(
        "SELECT org_id, uid FROM public_dashboard WHERE access_token = $1 AND is_enabled AND share = 'email'",
    )
    .bind(token)
    .fetch_optional(pool)
    .await?
    .ok_or(not_found("This public link does not exist"))
}

/// Mails a single use link, when the address is invited and did not get too many.
async fn invite<F>(pool: PgPool, token: String, email: String, deliver: impl FnOnce(Mail) -> F) -> Result<(), Error>
where
    F: Future<Output = Result<(), String>>,
{
    let (org_id, link_uid) = invited_link(&pool, &token).await?;
    let email = email.trim().to_lowercase();
    let root: Option<String> = sqlx::query_scalar("SELECT value FROM server_setting WHERE key = 'server.root_url'")
        .fetch_optional(&pool)
        .await?;
    let Some(root) = root else {
        tracing::warn!("a dashboard link was asked for, but server.root_url is not set");
        return Ok(());
    };
    sqlx::query("DELETE FROM public_dashboard_key WHERE expires_at < now() - interval '1 hour'")
        .execute(&pool)
        .await?;
    let key = session::new_token()?;
    // The lock makes requests that arrive together count one after another.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM public_dashboard_email WHERE org_id = $1 AND link_uid = $2 AND email = $3 FOR UPDATE")
        .bind(org_id)
        .bind(&link_uid)
        .bind(&email)
        .execute(&mut *tx)
        .await?;
    let made = sqlx::query(
        "INSERT INTO public_dashboard_key (hash, org_id, link_uid, email, session, expires_at)
         SELECT $1, e.org_id, e.link_uid, e.email, false, now() + interval '15 minutes'
         FROM public_dashboard_email e WHERE e.org_id = $2 AND e.link_uid = $3 AND e.email = $4
             AND (SELECT count(*) FROM public_dashboard_key k WHERE k.org_id = $2 AND k.link_uid = $3
                 AND k.email = $4 AND NOT k.session AND k.created_at > now() - interval '1 hour') < $5",
    )
    .bind(session::token_hash(&key))
    .bind(org_id)
    .bind(link_uid)
    .bind(&email)
    .bind(AN_HOUR)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if made.rows_affected() == 0 {
        return Ok(());
    }
    let root = root.trim_end_matches('/');
    let mail = Mail {
        to: vec![email],
        single: false,
        subject: "Your dashboard link".into(),
        body: format!(
            "Open the dashboard within 15 minutes, the link works once:\n{root}/public-dashboards/{token}?key={key}\n"
        ),
        reply_to: String::new(),
        attachments: Vec::new(),
        html: String::new(),
        picture: Vec::new(),
    };
    if let Err(error) = deliver(mail).await {
        tracing::warn!(%error, "a dashboard link was not sent");
    }
    Ok(())
}

#[derive(Deserialize)]
struct Ask {
    email: String,
}

async fn ask(
    State(pool): State<PgPool>,
    Path(token): Path<String>,
    Json(asked): Json<Ask>,
) -> Result<Json<Value>, Error> {
    request(pool, token, asked.email).await?;
    Ok(Json(json!({ "message": ASKED })))
}

/// Asks for a link by mail. The answer does not say whether the address is invited.
pub(crate) async fn request(pool: PgPool, token: String, email: String) -> Result<(), Error> {
    public::spare(&token)?;
    invited_link(&pool, &token).await?;
    // Done aside, so that the time of the answer does not say who is invited.
    tokio::spawn(async move {
        if let Err(error) = invite(pool, token, email, send::send_from_env).await {
            tracing::warn!(%error, "a dashboard link could not be made");
        }
    });
    Ok(())
}

/// Uses up a mailed link and returns the key of a session of a day.
pub(crate) async fn redeem(pool: &PgPool, token: &str, key: &str) -> Result<String, Error> {
    let (org_id, link_uid) = invited_link(pool, token).await?;
    let email: String = sqlx::query_scalar(
        "UPDATE public_dashboard_key SET used_at = now() WHERE hash = $1 AND org_id = $2 AND link_uid = $3
             AND NOT session AND used_at IS NULL AND expires_at > now() RETURNING email",
    )
    .bind(session::token_hash(key))
    .bind(org_id)
    .bind(&link_uid)
    .fetch_optional(pool)
    .await?
    .ok_or(not_found(SPENT))?;
    let key = session::new_token()?;
    sqlx::query(
        "INSERT INTO public_dashboard_key (hash, org_id, link_uid, email, session, expires_at)
         VALUES ($1, $2, $3, $4, true, now() + interval '1 day')",
    )
    .bind(session::token_hash(&key))
    .bind(org_id)
    .bind(link_uid)
    .bind(email)
    .execute(pool)
    .await?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::{
        access::testing::{root, status},
        tests::call,
    };

    #[sqlx::test]
    async fn invited_addresses_get_single_use_links_until_removed(pool: PgPool) {
        let board = json!({ "dashboard": { "uid": "d1", "title": "Board", "panels": [] } });
        root(&pool, "POST", "/api/dashboards/db", board).await;
        let path = "/api/dashboards/uid/d1/public-dashboards";
        let new = json!({ "isEnabled": true, "share": "email", "recipients": [{ "recipient": "A@example.com" }] });
        let link = root(&pool, "POST", path, new).await;
        assert_eq!(link["recipients"][0]["recipient"], "a@example.com");
        let token = link["accessToken"].as_str().unwrap().to_owned();
        let open = format!("/api/public/dashboards/{token}");
        assert_eq!(status(&pool, "GET", &open, None, Value::Null).await, 403);
        sqlx::query("INSERT INTO server_setting (key, value) VALUES ('server.root_url', 'https://z.test')")
            .execute(&pool)
            .await
            .unwrap();
        let sent = Mutex::new(Vec::new());
        for email in [
            "b@example.com",
            "a@example.com",
            "a@example.com",
            "a@example.com",
            "a@example.com",
        ] {
            let deliver = |mail: Mail| {
                sent.lock().unwrap().push(mail.body);
                async { Ok(()) }
            };
            invite(pool.clone(), token.clone(), email.into(), deliver)
                .await
                .unwrap();
        }
        let sent = sent.into_inner().unwrap();
        assert_eq!(sent.len(), 3, "one address, three an hour");
        // Both addresses get the same answer. Asked after the count, as the mail is made aside.
        let ask = format!("{open}/login");
        let mut answers = Vec::new();
        for email in ["a@example.com", "b@example.com"] {
            let (status, reply) = call(&pool, "POST", &ask, None, Some(json!({ "email": email }))).await;
            answers.push((status, reply));
        }
        assert_eq!(answers[0], answers[1]);
        assert!(
            sent[0].contains(&format!("https://z.test/public-dashboards/{token}?key=")),
            "{}",
            sent[0]
        );
        let key = sent[0].split("key=").nth(1).unwrap().trim();
        let enter = format!("/public-dashboards/{token}?key={key}");
        assert_eq!(status(&pool, "GET", &enter, None, Value::Null).await, 303);
        assert_eq!(status(&pool, "GET", &enter, None, Value::Null).await, 404);

        let session = session::new_token().unwrap();
        sqlx::query(
            "INSERT INTO public_dashboard_key (hash, org_id, link_uid, email, session, expires_at)
             SELECT $1, org_id, link_uid, email, true, now() + interval '1 day' FROM public_dashboard_email",
        )
        .bind(session::token_hash(&session))
        .execute(&pool)
        .await
        .unwrap();
        let visit = format!("{open}?key={session}");
        assert_eq!(status(&pool, "GET", &visit, None, Value::Null).await, 200);
        let one = format!("{path}/{}", link["uid"].as_str().unwrap());
        root(&pool, "PATCH", &one, json!({ "recipients": [] })).await;
        assert_eq!(status(&pool, "GET", &visit, None, Value::Null).await, 403);
    }
}
