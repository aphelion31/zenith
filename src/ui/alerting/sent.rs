//! What was sent to the contact points, and whether it arrived.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension,
    extract::{Query, State},
    http::StatusCode,
    response::Response,
};
use sqlx::PgPool;

use super::{Base, Moment, Shell, contacts, items, moment, open, page, pairs, problem, text};
use crate::{alerting::deliveries, error::Error, session::Session};

struct Entry {
    at: Option<Moment>,
    receiver: String,
    status: String,
    error: String,
    /// (name, labels)
    alerts: Vec<(String, String)>,
}

#[derive(Template)]
#[template(path = "alerting_sent.html")]
struct Sent {
    shell: Shell,
    receiver: String,
    outcome: String,
    rule: String,
    receivers: Vec<String>,
    entries: Vec<Entry>,
    cut: bool,
}

pub(super) async fn page_of(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let param = |name: &str| params.get(name).cloned().unwrap_or_default();
    let (receiver, outcome, rule) = (param("receiver"), param("outcome"), param("rule"));
    let wanted = vec![
        ("receiver".to_owned(), receiver.clone()),
        ("outcome".to_owned(), outcome.clone()),
        ("rule".to_owned(), rule.clone()),
    ];
    let found = async {
        let points = contacts::all(&pool, &me).await?;
        let sent = deliveries::list(me.clone(), State(pool.clone()), Query(wanted)).await?;
        Ok::<_, Error>((points, sent.0))
    };
    let (points, found) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let mut receivers: Vec<String> = points.iter().map(|point| text(&point["name"])).collect();
    receivers.sort();
    receivers.dedup();
    let alert = |alert: &serde_json::Value| {
        let labels: Vec<String> = pairs(&alert["labels"])
            .iter()
            .filter(|(name, _)| name != "alertname")
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        let name = format!("{}, {}", text(&alert["labels"]["alertname"]), text(&alert["status"]));
        (name, labels.join(", "))
    };
    let entries: Vec<Entry> = items(&found)
        .map(|entry| Entry {
            at: moment(&entry["at"]),
            receiver: text(&entry["receiver"]),
            status: text(&entry["status"]),
            error: text(&entry["error"]),
            alerts: items(&entry["alerts"]).map(alert).collect(),
        })
        .collect();
    page(
        StatusCode::OK,
        &Sent {
            shell,
            receiver,
            outcome,
            rule,
            receivers,
            cut: i64::try_from(entries.len()).is_ok_and(|n| n == deliveries::LIMIT),
            entries,
        },
    )
}
