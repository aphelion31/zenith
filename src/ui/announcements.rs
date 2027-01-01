//! The banner of an org: admins write it on /admin/banner, everyone sees it above each page.
//! Dependencies: ui::markdown. Main: router, banner. Side effects: Writes the banner and who closed it.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, markdown, open, page, problem};
use crate::{AppState, error::Error, session::Session};

const LONGEST: usize = 2000;

/// The banner as one account sees it.
pub(super) struct Banner {
    /// Markdown drawn as safe HTML, so raw HTML in it shows as text.
    pub html: String,
    pub dismissible: bool,
}

#[derive(Template)]
#[template(path = "announcement.html")]
struct Editor {
    shell: Shell,
    message: String,
    dismissible: bool,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/banner", get(edit).post(save))
        .route("/banner/dismiss", post(dismiss))
        .route("/api/org/banner", get(current).put(write))
        .route("/api/org/banner/dismiss", post(close))
}

/// The banner as the new interface reads it: the text for its editor, and whether to show it here.
async fn current(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let found: Option<(String, bool)> =
        sqlx::query_as("SELECT message, dismissible FROM announcement WHERE org_id = $1")
            .bind(me.org_id)
            .fetch_optional(&pool)
            .await?;
    let (message, dismissible) = found.unwrap_or_default();
    let shown = banner(&pool, &me).await?.map(|banner| banner.html);
    Ok(Json(
        json!({ "message": message, "dismissible": dismissible, "html": shown }),
    ))
}

#[derive(Deserialize)]
struct Written {
    message: String,
    #[serde(default)]
    dismissible: bool,
}

async fn write(me: Session, State(pool): State<PgPool>, Json(new): Json<Written>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    store(&pool, me.org_id, new.message.trim(), new.dismissible).await?;
    Ok(Json(json!({ "message": "Banner saved" })))
}

async fn close(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    dismissed(&pool, &me).await?;
    Ok(Json(json!({ "message": "Banner closed" })))
}

async fn store(pool: &PgPool, org_id: i64, message: &str, dismissible: bool) -> Result<(), Error> {
    if message.chars().count() > LONGEST {
        return Err(Error::new(StatusCode::BAD_REQUEST, "The banner is too long"));
    }
    sqlx::query(
        "INSERT INTO announcement (org_id, message, dismissible) VALUES ($1, $2, $3)
         ON CONFLICT (org_id) DO UPDATE SET message = excluded.message, dismissible = excluded.dismissible,
             revision = announcement.revision + 1",
    )
    .bind(org_id)
    .bind(message)
    .bind(dismissible)
    .execute(pool)
    .await?;
    Ok(())
}

async fn dismissed(pool: &PgPool, me: &Session) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO announcement_dismissal (org_id, account_id, revision)
         SELECT org_id, $2, revision FROM announcement WHERE org_id = $1 AND dismissible
         ON CONFLICT (org_id, account_id) DO UPDATE SET revision = excluded.revision",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The banner to show, unless this account closed this revision of it.
pub(super) async fn banner(pool: &PgPool, me: &Session) -> sqlx::Result<Option<Banner>> {
    let found: Option<(String, bool)> = sqlx::query_as(
        "SELECT a.message, a.dismissible FROM announcement a WHERE a.org_id = $1 AND a.message <> ''
         AND NOT (a.dismissible AND EXISTS (SELECT 1 FROM announcement_dismissal d
             WHERE d.org_id = a.org_id AND d.account_id = $2 AND d.revision = a.revision))",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .fetch_optional(pool)
    .await?;
    Ok(found.map(|(message, dismissible)| Banner {
        html: markdown::render(&message),
        dismissible,
    }))
}

async fn edit(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    let (shell, me) = match open(&base, &pool, me, "admin").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_org_admin().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let found: Result<Option<(String, bool)>, _> =
        sqlx::query_as("SELECT message, dismissible FROM announcement WHERE org_id = $1")
            .bind(me.org_id)
            .fetch_optional(&pool)
            .await;
    match found {
        Ok(found) => {
            let (message, dismissible) = found.unwrap_or_default();
            let editor = Editor {
                shell,
                message,
                dismissible,
            };
            page(StatusCode::OK, &editor)
        }
        Err(error) => problem(base, Error::from(error).status()),
    }
}

async fn save(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    if me.require_org_admin().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let message = form.get("message").map(|m| m.trim()).unwrap_or_default();
    match store(&pool, me.org_id, message, form.contains_key("dismissible")).await {
        Ok(()) => Redirect::to(&base.url("/admin/banner")).into_response(),
        Err(error) => problem(base, error.status()),
    }
}

async fn dismiss(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    match dismissed(&pool, &me).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => problem(base, Error::from(error).status()),
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt as _;

    use super::*;
    use crate::sso;

    async fn send(pool: &PgPool, role: &str, method: &str, path: &str, form: &str) -> (u16, String) {
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut claims = sso::tests::claims(role, now + 60);
        claims["email"] = serde_json::json!(format!("{role}@example.com"));
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
            .unwrap();
        let state = AppState {
            pool: pool.clone(),
            secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
        };
        let reply = crate::app(state).oneshot(request).await.unwrap();
        let status = reply.status().as_u16();
        let body = axum::body::to_bytes(reply.into_body(), 1 << 22).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[sqlx::test]
    async fn a_banner_shows_as_safe_text_until_closed_or_changed(pool: PgPool) {
        send(&pool, "user", "GET", "/", "").await;
        let form = "message=Down+at+noon+%3Cscript%3Ex%3C%2Fscript%3E&dismissible=on";
        assert_eq!(send(&pool, "user", "POST", "/admin/banner", form).await.0, 403);
        assert_eq!(send(&pool, "superadmin", "POST", "/admin/banner", form).await.0, 303);
        let (_, html) = send(&pool, "user", "GET", "/", "").await;
        assert!(html.contains("Down at noon") && !html.contains("<script>x"), "{html}");
        assert_eq!(send(&pool, "user", "POST", "/banner/dismiss", "").await.0, 204);
        assert!(!send(&pool, "user", "GET", "/", "").await.1.contains("Down at noon"));
        send(
            &pool,
            "superadmin",
            "POST",
            "/admin/banner",
            "message=Down+at+one&dismissible=on",
        )
        .await;
        assert!(send(&pool, "user", "GET", "/", "").await.1.contains("Down at one"));
    }

    #[sqlx::test]
    async fn the_banner_is_written_read_and_closed_over_the_api(pool: PgPool) {
        use crate::tests::call;
        let (admin, member) = (Some("superadmin"), Some("user"));
        let new = json!({ "message": "**Hi**", "dismissible": true });
        assert_eq!(
            call(&pool, "PUT", "/api/org/banner", member, Some(new.clone())).await.0,
            403
        );
        assert_eq!(call(&pool, "PUT", "/api/org/banner", admin, Some(new)).await.0, 200);
        let found = call(&pool, "GET", "/api/org/banner", member, None).await.1;
        assert_eq!(found["message"], "**Hi**");
        assert!(
            found["html"].as_str().unwrap().contains("<strong>Hi</strong>"),
            "{found}"
        );
        assert_eq!(
            call(&pool, "POST", "/api/org/banner/dismiss", member, None).await.0,
            200
        );
        let found = call(&pool, "GET", "/api/org/banner", member, None).await.1;
        assert!(found["html"].is_null(), "{found}");
        // Only for the one who closed it, and only until the message changes.
        let other = call(&pool, "GET", "/api/org/banner", admin, None).await.1;
        assert!(other["html"].is_string(), "{other}");
        let next = json!({ "message": "Bye", "dismissible": true });
        assert_eq!(call(&pool, "PUT", "/api/org/banner", admin, Some(next)).await.0, 200);
        let found = call(&pool, "GET", "/api/org/banner", member, None).await.1;
        assert!(found["html"].as_str().unwrap().contains("Bye"), "{found}");
        let long = json!({ "message": "x".repeat(LONGEST + 1) });
        assert_eq!(call(&pool, "PUT", "/api/org/banner", admin, Some(long)).await.0, 400);
    }
}
