//! The record of what was done with a repository, and the push job that exports dashboards to it.
//! Dependencies: git_sync (write), table git_sync_job.
//! Main functions: start, finish, list, create. Side effects: writes to the repository.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Push, bad, one, sync_now, write};
use crate::{error::Error, session::Session};

/// `provisioning.max_job_body_size` when unset.
const MAX_BODY: usize = 150 * 1024;
/// Jobs kept of each repository.
const KEPT: i64 = 100;

pub(super) async fn start(pool: &PgPool, sync_id: i64, action: &str) -> Result<i64, sqlx::Error> {
    sqlx::query(
        "DELETE FROM git_sync_job WHERE sync_id = $1 AND id <=
             (SELECT id FROM git_sync_job WHERE sync_id = $1 ORDER BY id DESC OFFSET $2 LIMIT 1)",
    )
    .bind(sync_id)
    .bind(KEPT - 1)
    .execute(pool)
    .await?;
    sqlx::query_scalar("INSERT INTO git_sync_job (sync_id, action) VALUES ($1, $2) RETURNING id")
        .bind(sync_id)
        .bind(action)
        .fetch_one(pool)
        .await
}

pub(super) async fn finish(pool: &PgPool, id: i64, done: &Result<String, String>) -> Result<(), sqlx::Error> {
    let (state, message) = match done {
        Ok(message) => ("success", message),
        Err(problem) => ("error", problem),
    };
    sqlx::query("UPDATE git_sync_job SET state = $2, message = $3, finished_at = now() WHERE id = $1")
        .bind(id)
        .bind(state)
        .bind(message)
        .execute(pool)
        .await?;
    Ok(())
}

/// Newest first. A job with state `working` has no end yet, the others are history.
pub(super) async fn list(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    one(&pool, &me, id).await?;
    let jobs: Value = sqlx::query_scalar(
        "SELECT coalesce(json_agg(json_build_object('id', id, 'action', action, 'state', state,
             'message', message, 'started', started_at, 'finished', finished_at) ORDER BY id DESC), '[]')
         FROM git_sync_job WHERE sync_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(jobs))
}

#[derive(Deserialize)]
struct New {
    /// `pull` reads the repository, `push` writes the dashboards of `uids` into it.
    action: String,
    #[serde(default)]
    uids: Vec<String>,
    #[serde(default)]
    message: String,
    /// A pull request holds one dashboard, so a branch takes one uid.
    branch: Option<String>,
}

pub(super) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Result<Json<Value>, Error> {
    one(&pool, &me, id).await?;
    let most = crate::platform::stored(&pool, "provisioning.max_job_body_size").await;
    let most = most.and_then(|n| n.parse().ok()).filter(|n| *n > 0).unwrap_or(MAX_BODY);
    if body.len() > most {
        return Err(Error::new(StatusCode::PAYLOAD_TOO_LARGE, "The job is too large"));
    }
    let new: New = serde_json::from_slice(&body).map_err(|_| bad("That is not a job"))?;
    match new.action.as_str() {
        "pull" => sync_now(&pool, &me, id).await?,
        "push" => {
            if new.uids.is_empty() || new.branch.is_some() && new.uids.len() > 1 {
                return Err(bad("Name the dashboards to push, only one when pushing to a branch"));
            }
            let job = start(&pool, id, "push").await?;
            let mut done = Ok(format!("Pushed {} dashboards", new.uids.len()));
            for uid in &new.uids {
                let push = Push {
                    message: new.message.clone(),
                    branch: new.branch.clone(),
                    ..Push::default()
                };
                if let Err(error) = write(&pool, &me, id, uid, push).await {
                    done = Err(format!("{uid}: {error}"));
                    break;
                }
            }
            finish(&pool, job, &done).await?;
        }
        _ => return Err(bad("A job is pull or push")),
    }
    let state: (i64, String, String) =
        sqlx::query_as("SELECT id, state, message FROM git_sync_job WHERE sync_id = $1 ORDER BY id DESC LIMIT 1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    Ok(Json(json!({ "id": state.0, "state": state.1, "message": state.2 })))
}
