//! Keeps the rules of one data source per org imported into a folder.
//! Dependencies: convert, session. Side effects: rewrites imported rules, stores ruler_sync.

use std::time::Duration;

use sqlx::PgPool;

use super::convert;
use crate::session::Session;

const EVERY: Duration = Duration::from_secs(300);

/// (data source, folder, when last synced in seconds, error of that time)
pub type Sync = (String, String, Option<i64>, String);

pub async fn read(pool: &PgPool, org_id: i64) -> Result<Option<Sync>, sqlx::Error> {
    sqlx::query_as(
        "SELECT datasource_uid, folder_uid, extract(epoch FROM synced_at)::bigint, error
         FROM ruler_sync WHERE org_id = $1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await
}

/// Starts keeping `source` in `folder`, or stops when the source is empty. The caller checks that
/// this is an Admin of the org.
pub async fn set(pool: &PgPool, me: &Session, source: &str, folder: &str) -> Result<(), sqlx::Error> {
    if source.is_empty() {
        sqlx::query("DELETE FROM ruler_sync WHERE org_id = $1")
            .bind(me.org_id)
            .execute(pool)
            .await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO ruler_sync (org_id, datasource_uid, folder_uid, account_id) VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id) DO UPDATE SET datasource_uid = excluded.datasource_uid,
             folder_uid = excluded.folder_uid, account_id = excluded.account_id, synced_at = NULL, error = ''",
    )
    .bind(me.org_id)
    .bind(source)
    .bind(folder)
    .bind(me.account_id)
    .execute(pool)
    .await
    .map(drop)
}

/// Syncs the orgs whose turn it is. Claiming them first keeps two servers apart.
pub(super) async fn tick(pool: &PgPool) -> Result<(), sqlx::Error> {
    // It reads as the one who turned it on, for as long as that is an Admin.
    let due: Vec<(i64, i64, String, String, bool)> = sqlx::query_as(
        "UPDATE ruler_sync s SET synced_at = now()
         WHERE synced_at IS NULL OR synced_at <= now() - make_interval(secs => $1)
         RETURNING org_id, account_id, datasource_uid, folder_uid,
             EXISTS (SELECT 1 FROM account a WHERE a.id = s.account_id AND NOT a.is_disabled
                 AND (a.is_admin OR EXISTS (SELECT 1 FROM org_member m
                     WHERE m.org_id = s.org_id AND m.account_id = a.id AND m.role = 'Admin')))",
    )
    .bind(EVERY.as_secs_f64())
    .fetch_all(pool)
    .await?;
    for (org_id, account_id, source, folder, allowed) in due {
        let me = Session {
            account_id,
            email: String::new(),
            name: String::new(),
            is_admin: false,
            org_id,
            org_role: "Admin".into(),
        };
        let error = if allowed {
            let done = convert::mirror(pool, &me, &source, &folder).await;
            done.err().map(|error| error.to_string()).unwrap_or_default()
        } else {
            "The one who turned this on is no longer an Admin, save it again".to_owned()
        };
        sqlx::query("UPDATE ruler_sync SET error = $2 WHERE org_id = $1")
            .bind(org_id)
            .bind(error)
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub(super) async fn run(pool: PgPool) {
    let mut clock = tokio::time::interval(Duration::from_secs(30));
    loop {
        clock.tick().await;
        if let Err(error) = tick(&pool).await {
            tracing::warn!(%error, "rules of data sources were not synced");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use super::*;
    use crate::tests::call;

    const ADMIN: Option<&str> = Some("superadmin");

    #[sqlx::test]
    async fn the_folder_follows_the_rules_of_the_data_source(pool: PgPool) {
        let group = |name: &str| {
            json!({ "name": name, "file": "disk", "interval": 60,
                "rules": [{ "type": "alerting", "name": name, "query": "up == 0", "duration": 60 }] })
        };
        let groups = Arc::new(Mutex::new(vec![group("one"), group("two")]));
        let kept = groups.clone();
        let app = axum::Router::new().fallback(move || {
            let groups: Vec<Value> = kept.lock().unwrap().clone();
            async move { axum::Json(json!({ "status": "success", "data": { "groups": groups } })) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let prom = json!({ "name": "Prom", "uid": "prom", "type": "prometheus", "access": "proxy", "url": url });
        call(&pool, "POST", "/api/datasources", ADMIN, Some(prom)).await;
        let folder = json!({ "uid": "copy", "title": "Copy" });
        assert_eq!(call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
        let (account_id, org_id): (i64, i64) =
            sqlx::query_as("SELECT account_id, org_id FROM org_member ORDER BY account_id LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        let me = Session {
            account_id,
            email: String::new(),
            name: String::new(),
            is_admin: false,
            org_id,
            org_role: "Admin".into(),
        };
        set(&pool, &me, "prom", "copy").await.unwrap();
        let titles = || async {
            let found: Vec<String> = sqlx::query_scalar("SELECT title FROM alert_rule ORDER BY title")
                .fetch_all(&pool)
                .await
                .unwrap();
            found
        };
        tick(&pool).await.unwrap();
        assert_eq!(read(&pool, org_id).await.unwrap().unwrap().3, "");
        assert_eq!(titles().await, ["one", "two"]);

        groups.lock().unwrap().pop();
        sqlx::query("UPDATE ruler_sync SET synced_at = NULL")
            .execute(&pool)
            .await
            .unwrap();
        tick(&pool).await.unwrap();
        assert_eq!(titles().await, ["one"]);
    }
}
