//! Keeps the notification settings imported from a Mimir or Cortex Alertmanager in step with it.
//! The imported policy is the one whose first matcher is `__grafana_managed_route__=<uid>`.
//! Dependencies: convert, config_history. Side effects: rewrites what it imported before.

use std::time::Duration;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use super::{config_history, contact_points, convert, mute_timings, policies};
use crate::{data::alertmanager, error::Error, session::Session};

const EVERY: Duration = Duration::from_secs(300);
const LABEL: &str = "__grafana_managed_route__";

/// The data source kept in step, and the error of the last try.
pub async fn read(pool: &PgPool, org_id: i64) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT datasource_uid, error FROM alertmanager_sync WHERE org_id = $1")
        .bind(org_id)
        .fetch_optional(pool)
        .await
}

/// Starts keeping the settings of `source`, or stops when it is empty. What was imported stays.
/// The caller checks that this is an Admin of the org.
pub async fn set(pool: &PgPool, me: &Session, source: &str) -> Result<(), sqlx::Error> {
    if source.is_empty() {
        sqlx::query("DELETE FROM alertmanager_sync WHERE org_id = $1")
            .bind(me.org_id)
            .execute(pool)
            .await?;
        return Ok(());
    }
    // What an earlier source made is still remembered, so the next import replaces it.
    sqlx::query(
        "INSERT INTO alertmanager_sync (org_id, datasource_uid, account_id) VALUES ($1, $2, $3)
         ON CONFLICT (org_id) DO UPDATE SET datasource_uid = excluded.datasource_uid,
             account_id = excluded.account_id, config = '', synced_at = NULL, error = ''",
    )
    .bind(me.org_id)
    .bind(source)
    .bind(me.account_id)
    .execute(pool)
    .await
    .map(drop)
}

/// Takes away the imported policy, contact points and mute timings, not the inhibition rules.
/// `picked` are the `label=value` pairs of the imported routes. When something else still uses a
/// contact point or mute timing of the import, nothing is changed.
pub(super) async fn remove(
    pool: &PgPool,
    me: &Session,
    picked: &[(&str, &str)],
    points: &[String],
    timings: &[String],
) -> Result<(), Error> {
    let mut tree = policies::load(pool, me.org_id).await?;
    let before = tree.routes.len();
    tree.routes.retain(|route| {
        let first = route.object_matchers.first();
        first.is_none_or(|(label, _, value)| !picked.contains(&(label.as_str(), value.as_str())))
    });
    // All of it is checked before the first write.
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM contact_point WHERE org_id = $1 AND uid = ANY($2)")
        .bind(me.org_id)
        .bind(points)
        .fetch_all(pool)
        .await?;
    let remaining = serde_json::to_value(&tree)
        .map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The policy tree cannot be written"))?;
    for name in &names {
        contact_points::keep_routed_without(pool, me.org_id, points, name, Some(&remaining)).await?;
    }
    for name in timings {
        mute_timings::keep_used(pool, me.org_id, name, &tree).await?;
    }
    if tree.routes.len() != before {
        let _ = policies::save(me.clone(), State(pool.clone()), Json(tree)).await?;
    }
    for uid in points {
        let _ = contact_points::remove(me.clone(), State(pool.clone()), Path(uid.clone())).await?;
    }
    for name in timings {
        mute_timings::remove(me.clone(), State(pool.clone()), Path(name.clone())).await?;
    }
    Ok(())
}

async fn sync(pool: &PgPool, me: &Session, source: &str) -> Result<(), String> {
    let text = |error: Error| error.to_string();
    let stored = alertmanager::configuration(pool, me.org_id, source, None)
        .await?
        .ok_or("The Alertmanager has no configuration")?;
    let document: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&stored).map_err(|_| "The stored configuration is not readable YAML")?;
    let file = document["alertmanager_config"]
        .as_str()
        .ok_or("The stored configuration has no alertmanager_config")?;
    let (old, imported, points, timings): (String, String, Vec<String>, Vec<String>) =
        sqlx::query_as("SELECT config, imported, points, timings FROM alertmanager_sync WHERE org_id = $1")
            .bind(me.org_id)
            .fetch_one(pool)
            .await
            .map_err(|error| error.to_string())?;
    // The file holds passwords, so only its hash is kept.
    let mark = hex::encode(Sha256::digest(file));
    if old == mark {
        return Ok(());
    }
    // The state to go back to when the new configuration cannot be imported.
    let before = config_history::saved(pool, me.org_id)
        .await
        .map_err(|error| error.to_string())?
        .first()
        .map(|state| state.id);
    let done = async {
        remove(pool, me, &[(LABEL, &imported)], &points, &timings).await?;
        convert::alertmanager::import(me.clone(), pool.clone(), file, LABEL, source).await
    };
    match done.await {
        Ok((points, timings, _)) => {
            // The import swapped the rules of this source. Those of an earlier one go only now, so
            // that a file which cannot be imported takes none away.
            if imported != source {
                crate::alerting::inhibitions::replace(pool, me.org_id, &imported, &[])
                    .await
                    .map_err(|error| error.to_string())?;
            }
            sqlx::query(
                "UPDATE alertmanager_sync SET config = $2, points = $3, timings = $4, imported = $5 WHERE org_id = $1",
            )
            .bind(me.org_id)
            .bind(mark)
            .bind(points)
            .bind(timings)
            .bind(source)
            .execute(pool)
            .await
            .map_err(|error| error.to_string())?;
            Ok(())
        }
        Err(error) => {
            if let Some(before) = before {
                config_history::restore(pool, me, before).await.map_err(text)?;
            }
            Err(text(error))
        }
    }
}

/// Syncs the orgs whose turn it is. Claiming them first keeps two servers apart.
pub(super) async fn tick(pool: &PgPool) -> Result<(), sqlx::Error> {
    let due: Vec<(i64, i64, String, bool)> = sqlx::query_as(
        "UPDATE alertmanager_sync s SET synced_at = now()
         WHERE synced_at IS NULL OR synced_at <= now() - make_interval(secs => $1)
         RETURNING org_id, account_id, datasource_uid,
             EXISTS (SELECT 1 FROM account a WHERE a.id = s.account_id AND NOT a.is_disabled
                 AND (a.is_admin OR EXISTS (SELECT 1 FROM org_member m
                     WHERE m.org_id = s.org_id AND m.account_id = a.id AND m.role = 'Admin')))",
    )
    .bind(EVERY.as_secs_f64())
    .fetch_all(pool)
    .await?;
    for (org_id, account_id, source, allowed) in due {
        let me = Session {
            account_id,
            email: String::new(),
            name: String::new(),
            is_admin: false,
            org_id,
            org_role: "Admin".into(),
        };
        let error = if allowed {
            sync(pool, &me, &source).await.err().unwrap_or_default()
        } else {
            "The one who turned this on is no longer an Admin, save it again".to_owned()
        };
        sqlx::query("UPDATE alertmanager_sync SET error = $2 WHERE org_id = $1")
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
            tracing::warn!(%error, "Alertmanager settings were not synced");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::tests::call;

    const ADMIN: Option<&str> = Some("superadmin");

    #[sqlx::test]
    async fn the_settings_follow_the_alertmanager(pool: PgPool) {
        let file = |name: &str| {
            format!(
                "alertmanager_config: |\n  route: {{ receiver: {name} }}\n  inhibit_rules: [{{ source_matchers: ['a=b'], target_matchers: ['c=d'] }}]\n  receivers: [{{ name: {name}, webhook_configs: [{{ url: 'http://x.test' }}] }}]\n"
            )
        };
        let stored = Arc::new(Mutex::new(file("first")));
        let kept = stored.clone();
        let app = axum::Router::new().fallback(move || {
            let answer = kept.lock().unwrap().clone();
            async move { answer }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let am = json!({ "name": "AM", "uid": "am", "type": "alertmanager", "access": "proxy", "url": url,
            "jsonData": { "implementation": "mimir" } });
        call(&pool, "POST", "/api/datasources", ADMIN, Some(am)).await;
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
        set(&pool, &me, "am").await.unwrap();
        let names = || async {
            let found: Vec<String> = sqlx::query_scalar("SELECT name FROM contact_point ORDER BY name")
                .fetch_all(&pool)
                .await
                .unwrap();
            found
        };
        tick(&pool).await.unwrap();
        assert_eq!(read(&pool, org_id).await.unwrap().unwrap().1, "");
        assert_eq!(names().await, ["first"]);

        *stored.lock().unwrap() = file("second");
        sqlx::query("UPDATE alertmanager_sync SET synced_at = NULL")
            .execute(&pool)
            .await
            .unwrap();
        tick(&pool).await.unwrap();
        assert_eq!(names().await, ["second"]);
        let kept: String = sqlx::query_scalar("SELECT config FROM alertmanager_sync")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(!kept.contains("x.test"), "{kept}");

        // A file that cannot be imported leaves everything as it was, the inhibition rules too.
        *stored.lock().unwrap() = "alertmanager_config: |\n  nonsense: 1\n".to_owned();
        sqlx::query("UPDATE alertmanager_sync SET synced_at = NULL")
            .execute(&pool)
            .await
            .unwrap();
        tick(&pool).await.unwrap();
        assert_ne!(read(&pool, org_id).await.unwrap().unwrap().1, "");
        assert_eq!(names().await, ["second"]);
        let rules: i64 = sqlx::query_scalar("SELECT count(*) FROM inhibition_rule")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rules, 1);
    }
}
