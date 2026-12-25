//! The panel picture of a notification: the panel an alert names, drawn and, when asked, uploaded.
//! Dependencies: ui::render_image, storage. Main: `Screenshots`. Side effects: see `Storage::upload`.

use std::{sync::Arc, time::Duration};

use sqlx::PgPool;
use tokio::sync::Semaphore;

use super::notification::{Image, Notification};
use crate::{
    platform::{self, Settings},
    session::Session,
    storage::Storage,
    ui::{Wanted, render_image},
};

#[derive(Clone)]
pub struct Screenshots {
    timeout: Duration,
    turns: Arc<Semaphore>,
    /// Whether the state changes of the alert are marked on the picture.
    history: bool,
    /// Set when pictures are to be uploaded, so that a message can link to them.
    storage: Option<Arc<Storage>>,
}

impl Screenshots {
    /// `None` while capturing is off.
    pub fn read(settings: &Settings, storage: Option<Arc<Storage>>) -> Option<Self> {
        let value = |name: &str| platform::value(settings, &format!("unified_alerting.screenshots.{name}"));
        if value("capture") != Some("true") {
            return None;
        }
        let timeout = value("capture_timeout")
            .and_then(super::duration)
            .and_then(|s| u64::try_from(s).ok());
        let turns = value("max_concurrent_screenshots").and_then(|n| n.parse().ok());
        Some(Self {
            timeout: Duration::from_secs(timeout.unwrap_or(10)),
            turns: Arc::new(Semaphore::new(turns.unwrap_or(5))),
            history: value("include_alert_history") != Some("false"),
            storage: storage.filter(|_| value("upload_external_image_storage") == Some("true")),
        })
    }

    /// The picture of the first alert that names a panel, with its address when uploaded.
    /// A message goes out without one rather than not at all.
    pub async fn take(&self, pool: &PgPool, org_id: i64, note: &Notification) -> Option<Image> {
        let (uid, panel) = note.alerts.iter().find_map(|alert| {
            let uid = alert.annotations.get("__dashboardUid__")?;
            let panel: u64 = alert.annotations.get("__panelId__")?.parse().ok()?;
            Some((uid, panel))
        })?;
        // Recipients are unknown, so the picture shows only what every viewer of the org may see.
        let viewer = Session {
            account_id: 0,
            email: String::new(),
            name: String::new(),
            is_admin: false,
            org_id,
            org_role: "Viewer".into(),
        };
        let wanted = Wanted {
            width: 1000,
            height: 500,
            scale: 1,
            dark: false,
            stacked: false,
            pairs: Vec::new(),
            history: self.history,
        };
        let drawn = tokio::time::timeout(self.timeout, async {
            let _turn = self.turns.acquire().await.ok()?;
            render_image(pool, &viewer, uid, Some(panel), &wanted)
                .await
                .inspect_err(|error| tracing::warn!(%error, org_id, uid, panel, "no picture for a notification"))
                .ok()
        });
        let png = drawn.await.ok()??;
        let url = match &self.storage {
            Some(storage) => storage
                .upload(png.clone())
                .await
                .inspect_err(|error| tracing::warn!(%error, "a picture was not uploaded"))
                .ok(),
            None => None,
        };
        Some(Image { png, url })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        access::testing::root,
        alerting::notification::{Alert, Status},
    };
    use serde_json::json;

    fn note(uid: &str) -> Notification {
        let annotations = [("__dashboardUid__", uid), ("__panelId__", "1")];
        Notification {
            receiver: "r".into(),
            status: Status::Firing,
            group_labels: Default::default(),
            common_labels: Default::default(),
            common_annotations: Default::default(),
            alerts: vec![Alert {
                status: Status::Firing,
                labels: Default::default(),
                annotations: annotations.map(|(k, v)| (k.to_owned(), v.to_owned())).into(),
                starts_at: chrono::Utc::now(),
                ends_at: None,
                value: None,
                fingerprint: "f".into(),
                url: String::new(),
            }],
            url: String::new(),
            image: None,
        }
    }

    #[sqlx::test]
    async fn state_changes_of_the_alert_are_marked_unless_turned_off(pool: PgPool) {
        let board = json!({ "dashboard": { "uid": "d1", "title": "B", "panels": [
            { "id": 1, "type": "timeseries", "title": "T", "datasource": { "uid": "td" },
              "targets": [{ "refId": "A", "scenarioId": "csv_metric_values", "stringInput": "1,2,3" }] } ],
            "time": { "from": "2026-01-01T00:00:00.000Z", "to": "2026-01-01T01:00:00.000Z" } } });
        root(
            &pool,
            "POST",
            "/api/datasources",
            json!({ "name": "D", "uid": "td", "type": "testdata" }),
        )
        .await;
        root(&pool, "POST", "/api/dashboards/db", board).await;
        root(&pool, "POST", "/api/folders", json!({ "uid": "f", "title": "F" })).await;
        let org: i64 = sqlx::query_scalar("SELECT org_id FROM dashboard WHERE uid = 'd1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO alert_rule (org_id, uid, folder_uid, rule_group, title, is_paused, spec, interval_seconds,
                 position)
             VALUES ($1, 'r', 'f', 'g', 'R', false,
                 '{\"annotations\":{\"__dashboardUid__\":\"d1\",\"__panelId__\":\"1\"}}', 60, 0)",
        )
        .bind(org)
        .execute(&pool)
        .await
        .unwrap();
        let shot = async |history: &str| {
            let settings = vec![
                ("unified_alerting.screenshots.capture", "true".to_owned()),
                ("unified_alerting.screenshots.include_alert_history", history.to_owned()),
            ];
            let screenshots = Screenshots::read(&settings, None).unwrap();
            screenshots.take(&pool, org, &note("d1")).await.unwrap().png
        };
        let before = shot("true").await;
        sqlx::query(
            "INSERT INTO alert_history (org_id, rule_uid, at, labels, previous, current, value, reason)
             VALUES ($1, 'r', '2026-01-01T00:30:00Z', '{}', 'Normal', 'Alerting', 1, '')",
        )
        .bind(org)
        .execute(&pool)
        .await
        .unwrap();
        assert_ne!(shot("true").await, before, "the change is on the picture");
        // Without the history the picture has no mark, whatever happened.
        let off = shot("false").await;
        sqlx::query("DELETE FROM alert_history").execute(&pool).await.unwrap();
        assert_eq!(shot("false").await, off);
    }

    #[sqlx::test]
    async fn the_panel_of_an_alert_is_drawn_for_its_org_only(pool: PgPool) {
        let board = json!({ "dashboard": { "uid": "d1", "title": "B", "panels": [
            { "id": 1, "type": "text", "title": "T", "options": { "content": "hi" } } ] } });
        root(&pool, "POST", "/api/dashboards/db", board).await;
        assert!(Screenshots::read(&Vec::new(), None).is_none());
        let settings = vec![("unified_alerting.screenshots.capture", "true".to_owned())];
        let screenshots = Screenshots::read(&settings, None).unwrap();
        let org: i64 = sqlx::query_scalar("SELECT org_id FROM dashboard WHERE uid = 'd1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let Image { png, url } = screenshots.take(&pool, org, &note("d1")).await.unwrap();
        assert!(png.starts_with(b"\x89PNG") && url.is_none());
        assert!(screenshots.take(&pool, org + 1, &note("d1")).await.is_none());
        assert!(screenshots.take(&pool, org, &note("gone")).await.is_none());
    }
}
