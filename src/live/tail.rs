//! A Loki live tail, `ds/<uid>/tail/<key>`: the source is asked for newer lines every second.
// ponytail: polled rather than Loki's tail socket, which asks nothing of proxies in between.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    data::query::{Range, run_queries, wire_lines},
    frame::Values,
};

/// The data source a tail channel reads.
pub(super) fn uid(channel: &str) -> Option<&str> {
    let (uid, path) = channel.strip_prefix("ds/")?.split_once('/')?;
    path.starts_with("tail/").then_some(uid)
}

pub(super) struct Tail {
    query: Value,
    /// Where the next lines start, in milliseconds.
    from: i64,
}

impl Tail {
    /// `data` is the query the subscriber sent. Only what a log query needs is taken from it.
    pub(super) fn new(uid: &str, data: &Value) -> Option<Self> {
        let query = json!({
            "refId": data["refId"].as_str().unwrap_or("A"), "datasource": { "uid": uid },
            "expr": data["expr"].as_str()?, "maxLines": data["maxLines"],
            "queryType": "stream", "labelTypes": true,
        });
        let from = chrono::Utc::now().timestamp_millis() - 3_600_000;
        Some(Self { query, from })
    }

    /// The lines that arrived since the last ask, as one frame.
    pub(super) async fn due(&mut self, pool: &PgPool, org_id: i64) -> Option<Value> {
        let range = Range {
            from: self.from,
            to: chrono::Utc::now().timestamp_millis(),
        };
        let results = run_queries(pool, org_id, vec![self.query.clone()], range).await.ok()?;
        let frames = results.into_values().next()?.ok()?;
        let newest = frames
            .iter()
            .filter_map(|frame| match &frame.fields.first()?.values {
                Values::Time(at) => at.iter().flatten().max().copied(),
                _ => None,
            })
            .max()?;
        self.from = newest + 1;
        wire_lines(&frames, &self.query, range)
    }
}
