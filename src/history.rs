//! Query history: what a person ran, searchable and starrable, private to them.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppState, data::query::instant, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/query-history", get(search).post(add))
        .route("/api/query-history/{uid}", patch(comment).delete(remove))
        .route("/api/query-history/star/{uid}", post(star).delete(unstar))
}

macro_rules! dto {
    () => {
        r#"json_build_object('uid', uid, 'datasourceUid', datasource_uid, 'createdBy', account_id,
           'createdAt', floor(extract(epoch FROM created_at))::bigint, 'comment', comment,
           'queries', queries, 'starred', starred)"#
    };
}

fn not_found() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Query not found")
}

fn reply(found: Option<Value>) -> Result<Json<Value>, Error> {
    Ok(Json(json!({ "result": found.ok_or_else(not_found)? })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct New {
    // The frontend spells it with a capital S when it adds.
    #[serde(alias = "dataSourceUid")]
    datasource_uid: String,
    queries: Value,
}

pub(crate) async fn add(me: Session, State(pool): State<PgPool>, Json(new): Json<New>) -> Result<Json<Value>, Error> {
    if new.datasource_uid.is_empty() || new.queries.is_null() {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "datasourceUid and queries are required",
        ));
    }
    let found = sqlx::query_scalar(concat!(
        "INSERT INTO query_history (org_id, account_id, datasource_uid, queries)
         VALUES ($1, $2, $3, $4) RETURNING ",
        dto!()
    ))
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(new.datasource_uid)
    .bind(new.queries)
    .fetch_optional(&pool)
    .await?;
    reply(found)
}

/// `from` and `to` are Unix times, `now` or `now-7d`. Values past the year 5000 in seconds are read
/// as milliseconds.
fn seconds(value: Option<&str>) -> Option<f64> {
    let value = value?;
    if value.starts_with("now") {
        let now = chrono::Utc::now().timestamp_millis();
        return Some(instant(&json!(value), now, now)? as f64 / 1000.0);
    }
    let value: f64 = value.parse().ok()?;
    Some(if value > 1e11 { value / 1000.0 } else { value })
}

pub(crate) async fn search(
    me: Session,
    State(pool): State<PgPool>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Json<Value>, Error> {
    let get = |name: &str| params.iter().find(|p| p.0 == name).map(|p| p.1.as_str());
    let sources: Vec<&str> = params
        .iter()
        .filter(|p| p.0 == "datasourceUid")
        .map(|p| p.1.as_str())
        .collect();
    let number = |name: &str, default: i64| get(name).and_then(|n| n.parse().ok()).unwrap_or(default);
    let (page, limit) = (
        number("page", 1).clamp(1, 1_000_000),
        number("limit", 100).clamp(1, 1000),
    );
    let found: Value = sqlx::query_scalar(concat!(
        "WITH q AS (
           SELECT * FROM query_history WHERE org_id = $1 AND account_id = $2
           AND (cardinality($3::text[]) = 0 OR datasource_uid = ANY($3))
           AND (strpos(lower(queries::text), lower($4)) > 0 OR strpos(lower(comment), lower($4)) > 0)
           AND (NOT $5 OR starred)
           AND ($6::float8 IS NULL OR created_at >= to_timestamp($6))
           AND ($7::float8 IS NULL OR created_at <= to_timestamp($7)))
         SELECT jsonb_build_object('page', $9::bigint, 'perPage', $10::bigint,
           'totalCount', (SELECT count(*) FROM q),
           'queryHistory', (SELECT coalesce(json_agg(",
        dto!(),
        " ORDER BY CASE WHEN $8 THEN id END ASC, id DESC), '[]')
             FROM (SELECT * FROM q ORDER BY CASE WHEN $8 THEN id END ASC, id DESC
                   LIMIT $10 OFFSET ($9 - 1) * $10) p))"
    ))
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&sources)
    .bind(get("searchString").unwrap_or_default())
    .bind(get("onlyStarred") == Some("true"))
    .bind(seconds(get("from")))
    .bind(seconds(get("to")))
    .bind(get("sort") == Some("time-asc"))
    .bind(page)
    .bind(limit)
    .fetch_one(&pool)
    .await?;
    Ok(Json(json!({ "result": found })))
}

#[derive(Deserialize)]
pub(crate) struct Comment {
    pub(crate) comment: String,
}

pub(crate) async fn comment(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(new): Json<Comment>,
) -> Result<Json<Value>, Error> {
    let found = sqlx::query_scalar(concat!(
        "UPDATE query_history SET comment = $4 WHERE org_id = $1 AND account_id = $2 AND uid = $3 RETURNING ",
        dto!()
    ))
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(uid)
    .bind(new.comment)
    .fetch_optional(&pool)
    .await?;
    reply(found)
}

async fn set_star(me: Session, pool: PgPool, uid: String, starred: bool) -> Result<Json<Value>, Error> {
    let found = sqlx::query_scalar(concat!(
        "UPDATE query_history SET starred = $4 WHERE org_id = $1 AND account_id = $2 AND uid = $3 RETURNING ",
        dto!()
    ))
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(uid)
    .bind(starred)
    .fetch_optional(&pool)
    .await?;
    reply(found)
}

pub(crate) async fn star(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    set_star(me, pool, uid, true).await
}

pub(crate) async fn unstar(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    set_star(me, pool, uid, false).await
}

pub(crate) async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let id: i64 =
        sqlx::query_scalar("DELETE FROM query_history WHERE org_id = $1 AND account_id = $2 AND uid = $3 RETURNING id")
            .bind(me.org_id)
            .bind(me.account_id)
            .bind(uid)
            .fetch_optional(&pool)
            .await?
            .ok_or_else(not_found)?;
    Ok(Json(json!({ "id": id, "message": "Query deleted" })))
}

/// One entry of this person.
pub(crate) async fn one(pool: &PgPool, me: &Session, uid: &str) -> Result<Value, Error> {
    let found: Option<Value> = sqlx::query_scalar(concat!(
        "SELECT ",
        dto!(),
        " FROM query_history WHERE org_id = $1 AND account_id = $2 AND uid = $3"
    ))
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?;
    found.ok_or_else(not_found)
}

/// Removes queries older than two weeks that nobody starred.
pub async fn expire(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM query_history WHERE NOT starred AND created_at < now() - interval '14 days'")
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::testing::*;

    #[sqlx::test]
    async fn a_person_keeps_searches_and_stars_their_own_queries(pool: PgPool) {
        viewer(&pool).await;
        let mut uids = Vec::new();
        for (source, expr) in [("prom", "up"), ("logs", "error"), ("prom", "rate")] {
            // As the frontend sends it for one of them.
            let key = if expr.len() % 2 == 0 {
                "dataSourceUid"
            } else {
                "datasourceUid"
            };
            let body = json!({ key: source, "queries": [{ "expr": expr }] });
            let (code, reply) = crate::tests::call(&pool, "POST", "/api/query-history", USER, Some(body)).await;
            assert_eq!(code, 200, "{reply}");
            uids.push(reply["result"]["uid"].as_str().unwrap().to_owned());
        }
        let find = async |query: &str| {
            let path = format!("/api/query-history?{query}");
            crate::tests::call(&pool, "GET", &path, USER, None).await.1["result"].clone()
        };
        assert_eq!(find("").await["totalCount"], 3);
        assert_eq!(find("datasourceUid=prom").await["totalCount"], 2);
        assert_eq!(find("datasourceUid=prom&datasourceUid=logs").await["totalCount"], 3);
        assert_eq!(
            find("searchString=ERR").await["queryHistory"][0]["datasourceUid"],
            "logs"
        );
        assert_eq!(
            find("sort=time-asc&limit=1&page=2").await["queryHistory"][0]["uid"],
            uids[1]
        );
        assert_eq!(find("to=1").await["totalCount"], 0);
        assert_eq!(find("to=now-1h").await["totalCount"], 0);
        assert_eq!(find("from=now-1h&to=now").await["totalCount"], 3);
        assert_eq!(find("from=1000000000000").await["totalCount"], 3);

        let one = format!("/api/query-history/{}", uids[0]);
        let starred = format!("/api/query-history/star/{}", uids[0]);
        assert_eq!(status(&pool, "POST", &starred, USER, Value::Null).await, 200);
        assert_eq!(find("onlyStarred=true").await["totalCount"], 1);
        assert_eq!(
            status(&pool, "PATCH", &one, USER, json!({ "comment": "why" })).await,
            200
        );
        assert_eq!(find("searchString=why").await["queryHistory"][0]["comment"], "why");
        assert_eq!(status(&pool, "DELETE", &starred, USER, Value::Null).await, 200);
        assert_eq!(find("onlyStarred=true").await["totalCount"], 0);

        // Nobody else sees or touches them, and neither does their owner from another org.
        let theirs = [
            ("PATCH", &one, json!({ "comment": "x" })),
            ("DELETE", &one, Value::Null),
            ("POST", &starred, Value::Null),
            ("DELETE", &starred, Value::Null),
        ];
        for (method, path, body) in &theirs {
            assert_eq!(
                status(&pool, method, path, ROOT, body.clone()).await,
                404,
                "{method} {path}"
            );
        }
        assert_eq!(
            root(&pool, "GET", "/api/query-history", Value::Null).await["result"]["totalCount"],
            0
        );
        let org = other_org(&pool).await;
        let add = json!({ "loginOrEmail": "user@example.com", "role": "Viewer" });
        root(&pool, "POST", &format!("/api/orgs/{org}/users"), add).await;
        let switch = format!("/api/user/using/{org}");
        assert_eq!(status(&pool, "POST", &switch, USER, Value::Null).await, 200);
        assert_eq!(status(&pool, "DELETE", &one, USER, Value::Null).await, 404);
        assert_eq!(status(&pool, "POST", "/api/user/using/1", USER, Value::Null).await, 200);
        assert_eq!(status(&pool, "DELETE", &one, USER, Value::Null).await, 200);
        assert_eq!(find("").await["totalCount"], 2);
    }

    #[sqlx::test]
    async fn unstarred_queries_go_after_two_weeks(pool: PgPool) {
        viewer(&pool).await;
        // One old, one old with a star, one of thirteen days.
        for expr in ["old", "kept", "recent"] {
            let body = json!({ "datasourceUid": "prom", "queries": [{ "expr": expr }] });
            let (code, reply) = crate::tests::call(&pool, "POST", "/api/query-history", USER, Some(body)).await;
            assert_eq!(code, 200, "{reply}");
        }
        sqlx::query(
            "UPDATE query_history SET starred = queries->0->>'expr' = 'kept',
                 created_at = now() - CASE queries->0->>'expr' WHEN 'recent' THEN interval '13 days' ELSE interval '15 days' END",
        )
        .execute(&pool)
        .await
        .unwrap();
        expire(&pool).await.unwrap();
        let left: Vec<String> = sqlx::query_scalar("SELECT queries->0->>'expr' FROM query_history ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, ["kept", "recent"]);
    }
}
