//! Brings in an Alertmanager configuration: receivers become contact points, time intervals become
//! mute timings and the route tree becomes one policy under the root, picked by a label. Nothing
//! existing is replaced, and whatever cannot be carried over refuses the whole file.

use axum::{Json, extract::Path, extract::State, http::StatusCode};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::{
    alerting::{contact_points, mute_timings, policies, routing::Matcher},
    error::Error,
    session::Session,
};

/// (configuration list, contact point type, sends resolved by default, (their field, ours))
type Kind = (
    &'static str,
    &'static str,
    bool,
    &'static [(&'static str, &'static str)],
);

const KINDS: [Kind; 8] = [
    (
        "webhook_configs",
        "webhook",
        true,
        &[("url", "url"), ("max_alerts", "maxAlerts")],
    ),
    ("email_configs", "email", false, &[("to", "addresses")]),
    (
        "slack_configs",
        "slack",
        false,
        &[("api_url", "url"), ("channel", "recipient"), ("username", "username")],
    ),
    (
        "pagerduty_configs",
        "pagerduty",
        true,
        &[
            ("routing_key", "integrationKey"),
            ("service_key", "integrationKey"),
            ("url", "url"),
        ],
    ),
    (
        "opsgenie_configs",
        "opsgenie",
        true,
        &[("api_key", "apiKey"), ("api_url", "apiUrl")],
    ),
    ("discord_configs", "discord", true, &[("webhook_url", "url")]),
    (
        "telegram_configs",
        "telegram",
        true,
        &[("bot_token", "bottoken"), ("chat_id", "chatid")],
    ),
    ("msteams_configs", "teams", true, &[("webhook_url", "url")]),
];

const fn refuse(problem: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, problem)
}

const UNREADABLE: Error = refuse("This is not an Alertmanager configuration that can be read");

fn list(value: &Value) -> Result<&[Value], Error> {
    match value {
        Value::Null => Ok(&[]),
        Value::Array(items) => Ok(items),
        _ => Err(UNREADABLE),
    }
}

/// The object, when it has no field besides these.
fn only<'a>(value: &'a Value, known: &[&str], problem: &'static str) -> Result<&'a Map<String, Value>, Error> {
    let object = value.as_object().ok_or(UNREADABLE)?;
    match object.keys().all(|key| known.contains(&key.as_str())) {
        true => Ok(object),
        false => Err(refuse(problem)),
    }
}

fn plain(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

/// The sign-in of an `http_config`, in the settings of a webhook.
fn sign_in(config: &Value, settings: &mut Map<String, Value>) -> Result<(), Error> {
    const PROBLEM: &str = "Of http_config only basic_auth and authorization can be imported";
    for (name, part) in only(config, &["basic_auth", "authorization"], PROBLEM)? {
        let fields: &[(&str, &str)] = match name.as_str() {
            "basic_auth" => &[("username", "username"), ("password", "password")],
            _ => &[
                ("type", "authorization_scheme"),
                ("credentials", "authorization_credentials"),
            ],
        };
        let known: Vec<&str> = fields.iter().map(|(theirs, _)| *theirs).collect();
        let part = only(part, &known, PROBLEM)?;
        for (theirs, ours) in fields {
            if let Some(value) = part.get(*theirs) {
                settings.insert((*ours).into(), json!(plain(value)));
            }
        }
    }
    Ok(())
}

/// The contact points of one receiver.
fn receiver(receiver: &Value) -> Result<Vec<Value>, Error> {
    let name = receiver["name"].as_str().ok_or(UNREADABLE)?;
    let mut points = Vec::new();
    for (key, configs) in receiver.as_object().ok_or(UNREADABLE)? {
        if key == "name" {
            continue;
        }
        let &(_, kind, resolved, fields) = KINDS
            .iter()
            .find(|kind| kind.0 == key)
            .ok_or(refuse("A receiver has a kind of destination that cannot be imported"))?;
        for config in list(configs)? {
            let mut settings = Map::new();
            let mut send_resolved = resolved;
            for (field, value) in config.as_object().ok_or(UNREADABLE)? {
                match field.as_str() {
                    "send_resolved" => send_resolved = value.as_bool().ok_or(UNREADABLE)?,
                    "http_config" if kind == "webhook" => sign_in(value, &mut settings)?,
                    field => {
                        let (_, ours) = fields
                            .iter()
                            .find(|(theirs, _)| *theirs == field)
                            .ok_or(refuse("A destination has a setting that cannot be imported"))?;
                        settings.insert((*ours).into(), json!(plain(value)));
                    }
                }
            }
            points.push(json!({
                "name": name, "type": kind, "settings": settings,
                "disableResolveMessage": !send_resolved,
            }));
        }
    }
    if points.is_empty() {
        return Err(refuse("A receiver without any destination cannot be imported"));
    }
    Ok(points)
}

/// A route as a policy, with every way of writing matchers turned into `object_matchers`.
fn route(value: &Value) -> Result<Value, Error> {
    const KNOWN: [&str; 14] = [
        "receiver",
        "group_by",
        "match",
        "match_re",
        "matchers",
        "object_matchers",
        "mute_time_intervals",
        "active_time_intervals",
        "continue",
        "group_wait",
        "group_interval",
        "repeat_interval",
        "routes",
        "name",
    ];
    let mut out = only(value, &KNOWN, "A route has a setting that cannot be imported")?.clone();
    out.remove("name");
    let mut matchers = list(&value["object_matchers"])?.to_vec();
    for (key, operator) in [("match", "="), ("match_re", "=~")] {
        out.remove(key);
        for (label, wanted) in value[key].as_object().into_iter().flatten() {
            matchers.push(json!([label, operator, plain(wanted)]));
        }
    }
    out.remove("matchers");
    for text in list(&value["matchers"])? {
        let found = text.as_str().and_then(Matcher::split);
        let (label, operator, wanted) = found.ok_or(refuse("A matcher cannot be read"))?;
        matchers.push(json!([label, operator, wanted]));
    }
    out.insert("object_matchers".into(), json!(matchers));
    let routes = list(&value["routes"])?.iter().map(route);
    out.insert("routes".into(), Value::Array(routes.collect::<Result<_, _>>()?));
    Ok(Value::Object(out))
}

struct Plan {
    points: Vec<Value>,
    timings: Vec<Value>,
    route: Value,
}

fn read(file: &str) -> Result<Plan, Error> {
    let mut document: Value = serde_yaml_ng::from_str(file).map_err(|_| UNREADABLE)?;
    // Mimir wraps the configuration next to its template files.
    if let Some(inner) = document["alertmanager_config"].as_str() {
        if document["template_files"]
            .as_object()
            .is_some_and(|files| !files.is_empty())
        {
            return Err(refuse(
                "Template files cannot be imported, add them on the Templates page",
            ));
        }
        document = serde_yaml_ng::from_str(inner).map_err(|_| UNREADABLE)?;
    }
    const KNOWN: [&str; 7] = [
        "global",
        "route",
        "receivers",
        "time_intervals",
        "mute_time_intervals",
        "inhibit_rules",
        "templates",
    ];
    only(
        &document,
        &KNOWN,
        "The configuration has a section that cannot be imported",
    )?;
    if !list(&document["inhibit_rules"])?.is_empty() {
        return Err(refuse("Inhibition rules cannot be imported, Zenith has none"));
    }
    if !list(&document["templates"])?.is_empty() {
        return Err(refuse(
            "Template files cannot be imported, add them on the Templates page",
        ));
    }
    // Mail servers are settings of the server, anything else shared would be lost.
    let global = document["global"].as_object().into_iter().flatten();
    if global
        .into_iter()
        .any(|(key, _)| !key.starts_with("smtp_") && key != "resolve_timeout")
    {
        return Err(refuse(
            "Move the global addresses and keys into the receivers that use them",
        ));
    }
    let mut points = Vec::new();
    for one in list(&document["receivers"])? {
        points.extend(receiver(one)?);
    }
    let mut timings = list(&document["time_intervals"])?.to_vec();
    timings.extend_from_slice(list(&document["mute_time_intervals"])?);
    for timing in &timings {
        only(
            timing,
            &["name", "time_intervals"],
            "A time interval has a setting that cannot be imported",
        )?;
        for interval in list(&timing["time_intervals"])? {
            const PARTS: [&str; 6] = ["times", "weekdays", "days_of_month", "months", "years", "location"];
            only(
                interval,
                &PARTS,
                "A time interval has a setting that cannot be imported",
            )?;
        }
    }
    Ok(Plan {
        points,
        timings,
        route: route(&document["route"])?,
    })
}

/// The uids of the contact points and the names of the mute timings an import created.
pub type Made = (Vec<String>, Vec<String>);

/// Reads the file and refuses what could not be created, without creating anything.
pub async fn check(me: &Session, pool: &PgPool, file: &str, label: &str, value: &str) -> Result<(), Error> {
    planned(me, pool, file, label, value).await.map(drop)
}

async fn planned(me: &Session, pool: &PgPool, file: &str, label: &str, value: &str) -> Result<Plan, Error> {
    me.require_editor()?;
    if label.is_empty() || value.is_empty() {
        return Err(refuse("Name the label that picks the imported policy"));
    }
    let plan = read(file)?;
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM contact_point WHERE org_id = $1 AND name = ANY($2))")
            .bind(me.org_id)
            .bind(
                plan.points
                    .iter()
                    .filter_map(|p| p["name"].as_str())
                    .collect::<Vec<_>>(),
            )
            .fetch_one(pool)
            .await?;
    if taken {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "A contact point with the name of a receiver exists",
        ));
    }
    Ok(plan)
}

/// Creates what the file describes. The route tree is put first under the root policy and only
/// takes alerts whose `label` is `value`. What was created is removed again when a later part fails.
pub async fn import(me: Session, pool: PgPool, file: &str, label: &str, value: &str) -> Result<Made, Error> {
    let plan = planned(&me, &pool, file, label, value).await?;
    let (mut points, mut timings) = (Vec::new(), Vec::new());
    let done = create(&me, &pool, plan, (label, value), &mut points, &mut timings).await;
    if done.is_err() {
        for uid in std::mem::take(&mut points) {
            let _ = contact_points::remove(me.clone(), State(pool.clone()), Path(uid)).await?;
        }
        for name in std::mem::take(&mut timings) {
            mute_timings::remove(me.clone(), State(pool.clone()), Path(name)).await?;
        }
    }
    done.map(|()| (points, timings))
}

async fn create(
    me: &Session,
    pool: &PgPool,
    plan: Plan,
    (label, value): (&str, &str),
    points: &mut Vec<String>,
    timings: &mut Vec<String>,
) -> Result<(), Error> {
    for timing in plan.timings {
        let name = plain(&timing["name"]);
        let timing = serde_json::from_value(timing).map_err(|_| UNREADABLE)?;
        let _ = mute_timings::create(me.clone(), State(pool.clone()), Json(timing)).await?;
        timings.push(name);
    }
    for point in plan.points {
        let point = serde_json::from_value(point).map_err(|_| UNREADABLE)?;
        let (_, Json(made)) = contact_points::create(me.clone(), State(pool.clone()), Json(point)).await?;
        points.push(plain(&made["uid"]));
    }
    let mut child = plan.route;
    if let Some(matchers) = child["object_matchers"].as_array_mut() {
        matchers.insert(0, json!([label, "=", value]));
    }
    let child = serde_json::from_value(child).map_err(|_| refuse("The route tree cannot be read"))?;
    let mut tree = policies::load(pool, me.org_id).await?;
    tree.routes.insert(0, child);
    let _ = policies::save(me.clone(), State(pool.clone()), Json(tree)).await?;
    Ok(())
}
