//! Changes of state over time, and for one rule a timeline per alert.

use std::collections::{BTreeMap, HashMap};

use askama::Template;
use axum::{
    Extension,
    extract::{Query, State},
    http::StatusCode,
    response::Response,
};
use serde_json::Value;
use sqlx::PgPool;

use super::{Base, Moment, Shell, items, open, page, pairs, problem, text};
use crate::{
    alerting::status,
    error::Error,
    session::Session,
    ui::{
        chart::clock,
        dashboards::{instant, now_ms},
    },
};

const LIMIT: usize = 500;
/// Width of a timeline in its own units.
const WIDTH: i64 = 1000;

struct Event {
    at: Moment,
    uid: String,
    rule: String,
    labels: String,
    pairs: Vec<(String, String)>,
    previous: String,
    current: String,
    value: String,
    error: String,
}

struct Span {
    x: i64,
    width: i64,
    state: String,
}

/// A group of the activity view: most alerts firing or pending at once, and its timeline.
struct Group {
    name: String,
    alerts: usize,
    spans: Vec<Span>,
}

struct Strip {
    labels: String,
    spans: Vec<Span>,
}

#[derive(Template)]
#[template(path = "alerting_history.html")]
struct History {
    shell: Shell,
    rule: String,
    state: String,
    label: String,
    from: String,
    to: String,
    states: [&'static str; 3],
    /// (uid, title)
    rules: Vec<(String, String)>,
    strips: Vec<Strip>,
    group: String,
    groups: Vec<Group>,
    events: Vec<Event>,
    cut: bool,
    error: &'static str,
}

/// The state without the reason behind it, `Alerting (NoData)` is `Alerting`.
fn plain(state: &str) -> String {
    state.split(' ').next().unwrap_or_default().to_owned()
}

fn moment(ms: i64) -> Moment {
    Moment {
        t: ms / 1000,
        text: format!("{} UTC", clock(ms / 1000, true)),
    }
}

/// One strip per label set. `events` are newest first, as the history lists them.
fn strips<'a>(events: impl DoubleEndedIterator<Item = &'a Event> + Clone, from: Option<i64>, to: i64) -> Vec<Strip> {
    let start = from.unwrap_or_else(|| events.clone().next_back().map_or(to, |e| e.at.t * 1000));
    let length = (to - start).max(1);
    let at = |ms: i64| (ms - start).clamp(0, length) * WIDTH / length;
    let mut series: BTreeMap<&str, Vec<&Event>> = BTreeMap::new();
    for event in events.rev() {
        series.entry(&event.labels).or_default().push(event);
    }
    series
        .into_iter()
        .map(|(labels, changes)| {
            let mut spans = Vec::new();
            let (mut since, mut state) = (start, changes[0].previous.clone());
            for change in &changes {
                let x = at(since);
                spans.push(Span {
                    x,
                    width: at(change.at.t * 1000) - x,
                    state,
                });
                (since, state) = (change.at.t * 1000, change.current.clone());
            }
            let x = at(since);
            spans.push(Span {
                x,
                width: WIDTH - x,
                state,
            });
            Strip {
                labels: labels.to_owned(),
                spans,
            }
        })
        .collect()
}

fn urgency(state: &str) -> u8 {
    match plain(state).as_str() {
        "Alerting" => 2,
        "Pending" => 1,
        _ => 0,
    }
}

/// Groups the alerts by the values of the chosen labels. A group shows the worst state any of its
/// alerts has at each moment, groups that were never pending or firing are left out.
fn activity(events: &[Event], by: &[&str], from: Option<i64>, to: i64) -> Vec<Group> {
    let start = from.or_else(|| events.last().map(|e| e.at.t * 1000));
    let mut series: BTreeMap<String, BTreeMap<String, Vec<&Event>>> = BTreeMap::new();
    for event in events {
        let values: Vec<String> = by
            .iter()
            .map(|name| {
                let value = event.pairs.iter().find(|(k, _)| k == name).map_or("none", |(_, v)| v);
                format!("{name}={value}")
            })
            .collect();
        let alert = format!("{} {}", event.uid, event.labels);
        series
            .entry(values.join(", "))
            .or_default()
            .entry(alert)
            .or_default()
            .push(event);
    }
    series
        .into_iter()
        .filter_map(|(name, alerts)| {
            let lines: Vec<Vec<Span>> = alerts
                .values()
                .flat_map(|changes| strips(changes.iter().copied(), start, to))
                .map(|strip| strip.spans)
                .collect();
            let mut edges: Vec<i64> = lines.iter().flatten().map(|s| s.x).chain([WIDTH]).collect();
            edges.sort_unstable();
            edges.dedup();
            let mut most = 0;
            let spans: Vec<Span> = edges
                .windows(2)
                .map(|edge| {
                    let now: Vec<&str> = lines
                        .iter()
                        .flatten()
                        .filter(|s| s.x <= edge[0] && edge[0] < s.x + s.width)
                        .map(|s| s.state.as_str())
                        .collect();
                    most = most.max(now.iter().filter(|state| urgency(state) > 0).count());
                    let worst = now.iter().max_by_key(|state| urgency(state));
                    Span {
                        x: edge[0],
                        width: edge[1] - edge[0],
                        state: worst.map_or_else(|| "Normal".into(), |state| plain(state)),
                    }
                })
                .collect();
            (most > 0).then_some(Group {
                name,
                alerts: most,
                spans,
            })
        })
        .collect()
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
    let param = |name: &str| params.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
    let (rule, state, label) = (param("rule"), param("state"), param("label"));
    let (from, to) = (param("from"), param("to"));
    let now = now_ms();
    let time = |typed: &str| (!typed.is_empty()).then(|| instant(typed, now)).flatten();
    let (start, end) = (time(&from), time(&to));

    let mut error = "";
    if (!from.is_empty() && start.is_none()) || (!to.is_empty() && end.is_none()) {
        error = "A time looks like 2026-12-24T15:00 in UTC, or now-24h";
    }
    let mut wanted = vec![("limit".to_owned(), (LIMIT + 1).to_string())];
    let mut want = |name: &str, value: String| {
        if !value.is_empty() {
            wanted.push((name.to_owned(), value));
        }
    };
    want("ruleUID", rule.clone());
    want("current", state.clone());
    want("from", start.map(|ms| (ms / 1000).to_string()).unwrap_or_default());
    want("to", end.map(|ms| (ms / 1000).to_string()).unwrap_or_default());
    if !label.is_empty() {
        match label.split_once('=') {
            Some((name, value)) => want(&format!("labels_{}", name.trim()), value.trim().to_owned()),
            None => error = "A label filter looks like host=db1",
        }
    }
    let found = async {
        let groups = super::groups(&pool, &me, None).await?;
        let found = status::history(me.clone(), State(pool.clone()), Query(wanted)).await?;
        Ok::<_, Error>((groups, found.0))
    };
    let (groups, found) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let rules = groups
        .iter()
        .flat_map(|g| items(&g["rules"]))
        .map(|r| (text(&r["uid"]), text(&r["name"])))
        .collect();
    let values = &found["data"]["values"];
    let mut events: Vec<Event> = items(&values[0])
        .zip(items(&values[1]))
        .filter_map(|(at, line)| {
            let pairs = pairs(&line["labels"]);
            let labels: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
            Some(Event {
                at: moment(at.as_i64()?),
                uid: text(&line["ruleUID"]),
                rule: text(&line["ruleTitle"]),
                labels: labels.join(", "),
                pairs,
                previous: text(&line["previous"]),
                current: text(&line["current"]),
                value: match &line["value"] {
                    Value::Null => String::new(),
                    value => value.to_string(),
                },
                error: text(&line["error"]),
            })
        })
        .collect();
    let cut = events.len() > LIMIT;
    events.truncate(LIMIT);
    // Strips compare one rule's alerts, a filter on the state would leave holes in them.
    let strips = match rule.is_empty() || !state.is_empty() {
        true => Vec::new(),
        false => {
            let mut strips = strips(events.iter(), start.filter(|_| !cut), end.unwrap_or(now));
            for span in strips.iter_mut().flat_map(|s| &mut s.spans) {
                span.state = plain(&span.state);
            }
            strips
        }
    };
    let group = param("group");
    let by: Vec<&str> = group
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    // Like the strips, groups need every change, not only those to one state.
    let groups = match by.is_empty() || !state.is_empty() {
        true => Vec::new(),
        false => activity(&events, &by, start.filter(|_| !cut), end.unwrap_or(now)),
    };
    let status = if error.is_empty() {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    page(
        status,
        &History {
            shell,
            rule,
            state,
            label,
            from,
            to,
            states: ["Alerting", "Pending", "Normal"],
            rules,
            strips,
            group,
            groups,
            events,
            cut,
            error,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(t: i64, host: &str, previous: &str, current: &str) -> Event {
        Event {
            at: moment(t * 1000),
            uid: "r".into(),
            rule: "R".into(),
            labels: format!("host={host}"),
            pairs: vec![("team".into(), "db".into()), ("host".into(), host.into())],
            previous: previous.into(),
            current: current.into(),
            value: String::new(),
            error: String::new(),
        }
    }

    #[test]
    fn a_group_shows_the_worst_state_of_its_alerts() {
        // Newest first, as the history lists them.
        let events = [
            event(75, "a", "Alerting", "Normal"),
            event(50, "b", "Normal", "Pending"),
            event(25, "a", "Normal", "Alerting"),
        ];
        let groups = activity(&events, &["team"], Some(0), 100_000);
        assert_eq!(
            (groups.len(), groups[0].name.as_str(), groups[0].alerts),
            (1, "team=db", 2)
        );
        let states: Vec<&str> = groups[0].spans.iter().map(|s| s.state.as_str()).collect();
        assert_eq!(states, ["Normal", "Alerting", "Alerting", "Pending"]);
    }
}
