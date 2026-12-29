//! What fires now, grouped the way it is sent, as the start page lists it.

use askama::Template;
use axum::{
    extract::{Query, State},
    http::StatusCode,
};
use serde_json::Value;
use sqlx::PgPool;

use super::{Moment, Shell, encode, items, moment, pairs, text};
use crate::{alerting::status, error::Error, session::Session};

struct Alert {
    name: String,
    summary: String,
    labels: String,
    since: Option<Moment>,
    /// Ids of the silences that hold it back.
    silences: Vec<String>,
    /// The query string that prefills a silence for exactly this alert.
    silence: String,
}

struct Group {
    receiver: String,
    labels: String,
    alerts: Vec<Alert>,
}

fn line(labels: &Value) -> String {
    let all: Vec<String> = pairs(labels).iter().map(|(k, v)| format!("{k}={v}")).collect();
    all.join(", ")
}

fn alert(found: &Value) -> Alert {
    let matchers: String = pairs(&found["labels"])
        .iter()
        .map(|(k, v)| format!("{k}=\"{v}\"\n"))
        .collect();
    Alert {
        name: text(&found["labels"]["alertname"]),
        summary: text(&found["annotations"]["summary"]),
        labels: line(&found["labels"]),
        since: moment(&found["startsAt"]),
        silences: items(&found["status"]["silencedBy"]).map(text).collect(),
        silence: format!("matchers={}", encode(&matchers)),
    }
}

fn grouped(found: &[Value]) -> Vec<Group> {
    let group = |group: &Value| Group {
        receiver: text(&group["receiver"]["name"]),
        labels: line(&group["labels"]),
        alerts: items(&group["alerts"]).map(alert).collect(),
    };
    found.iter().map(group).collect()
}

/// The list alone, for the start page.
#[derive(Template)]
#[template(path = "alerting_alerts.html")]
struct Alerts<'a> {
    shell: &'a Shell,
    groups: Vec<Group>,
    can_silence: bool,
}

/// Everything that fires and that this account may see, as a piece of a page. Empty when nothing does.
pub(in crate::ui) async fn now(shell: &Shell, me: Session, pool: PgPool) -> Result<String, Error> {
    let can_silence = me.require_editor().is_ok();
    let found = status::notified_groups(me, State(pool), Query(Vec::new())).await?;
    let groups = grouped(&found.0);
    let alerts = Alerts {
        shell,
        groups,
        can_silence,
    };
    let html = alerts.render();
    html.map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The alerts could not be shown"))
}
