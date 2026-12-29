//! Brings in an Alertmanager configuration: receivers become contact points, time intervals become
//! mute timings, templates and inhibition rules keep their kind and the route tree becomes one
//! policy under the root, picked by a label. Nothing existing is replaced: a taken name gets the
//! label's value as a suffix, as Grafana does it. Inhibition rules of an earlier import under the
//! same value are replaced. Whatever cannot be carried over refuses the whole file.

use std::collections::{HashMap, HashSet};

use axum::{Json, extract::Path, extract::Query, extract::State, http::StatusCode};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::{
    alerting::{contact_points, inhibitions, mute_timings, policies, routing::Matcher, templates},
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
        &[("bot_token", "bottoken"), ("chat_id", "chatid"), ("api_url", "apiUrl")],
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

const HTTP: &str = "Of http_config only basic_auth, authorization, oauth2 and tls_config with inline certificates \
     can be imported";

/// A `tls_config` in the form of a contact point. Files and the server name have no counterpart.
fn tls(config: &Value) -> Result<Value, Error> {
    let mut out = Map::new();
    for (name, value) in only(config, &["ca", "cert", "key", "insecure_skip_verify"], HTTP)? {
        let ours = match name.as_str() {
            "ca" => "caCertificate",
            "cert" => "clientCertificate",
            "key" => "clientKey",
            _ => "insecureSkipVerify",
        };
        out.insert(ours.into(), value.clone());
    }
    Ok(Value::Object(out))
}

/// The sign-in and TLS of an `http_config`, in the settings of a webhook.
fn sign_in(config: &Value, settings: &mut Map<String, Value>) -> Result<(), Error> {
    const KNOWN: [&str; 4] = ["basic_auth", "authorization", "oauth2", "tls_config"];
    for (name, part) in only(config, &KNOWN, HTTP)? {
        let fields: &[(&str, &str)] = match name.as_str() {
            "basic_auth" => &[("username", "username"), ("password", "password")],
            "authorization" => &[
                ("type", "authorization_scheme"),
                ("credentials", "authorization_credentials"),
            ],
            "tls_config" => {
                settings.insert("tlsConfig".into(), tls(part)?);
                continue;
            }
            _ => {
                const OAUTH: [&str; 6] = [
                    "client_id",
                    "client_secret",
                    "token_url",
                    "scopes",
                    "endpoint_params",
                    "tls_config",
                ];
                let mut oauth = only(part, &OAUTH, HTTP)?.clone();
                if let Some(config) = oauth.get_mut("tls_config") {
                    *config = tls(config)?;
                }
                settings.insert("oauth2".into(), Value::Object(oauth));
                continue;
            }
        };
        let known: Vec<&str> = fields.iter().map(|(theirs, _)| *theirs).collect();
        let part = only(part, &known, HTTP)?;
        for (theirs, ours) in fields {
            if let Some(value) = part.get(*theirs) {
                settings.insert((*ours).into(), json!(plain(value)));
            }
        }
    }
    Ok(())
}

/// What `global` gives every destination of a kind that does not say it itself.
const DEFAULTS: [(&str, &str, &str); 6] = [
    ("slack", "api_url", "slack_api_url"),
    ("pagerduty", "url", "pagerduty_url"),
    ("opsgenie", "api_key", "opsgenie_api_key"),
    ("opsgenie", "api_url", "opsgenie_api_url"),
    ("telegram", "api_url", "telegram_api_url"),
    ("webhook", "http_config", "http_config"),
];

/// Refuses what of `global` would be lost. Mail servers are settings of the server, and the other
/// prefixes belong to destinations that cannot be imported at all.
fn check_global(global: &Map<String, Value>) -> Result<(), Error> {
    const UNUSED: [&str; 6] = ["smtp_", "victorops_", "wechat_", "webex_", "jira_", "rocketchat_"];
    let carried = |key: &str| {
        key == "resolve_timeout"
            || UNUSED.iter().any(|prefix| key.starts_with(prefix))
            || DEFAULTS.iter().any(|(.., theirs)| *theirs == key)
    };
    match global.keys().all(|key| carried(key)) {
        true => Ok(()),
        false => Err(refuse(
            "A global setting cannot be imported, move it into the receivers that use it",
        )),
    }
}

/// The contact points of one receiver, none for one that sends nowhere.
fn receiver(receiver: &Value, global: &Map<String, Value>) -> Result<Vec<Value>, Error> {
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
        // Only a webhook takes a sign-in or TLS settings. Mail does not go over HTTP.
        let global_http = global.get("http_config").and_then(Value::as_object);
        if !matches!(kind, "webhook" | "email")
            && global_http.is_some_and(|http| !http.is_empty())
            && !list(configs)?.is_empty()
        {
            return Err(refuse(
                "global.http_config cannot be carried to every destination, move it into the webhooks that use it",
            ));
        }
        for config in list(configs)? {
            let mut config = config.as_object().ok_or(UNREADABLE)?.clone();
            for (_, field, theirs) in DEFAULTS.iter().filter(|(of, ..)| *of == kind) {
                // PagerDuty's two keys and the like stay as the receiver has them.
                if let Some(value) = global.get(*theirs) {
                    config.entry(*field).or_insert_with(|| value.clone());
                }
            }
            let mut settings = Map::new();
            let mut send_resolved = resolved;
            for (field, value) in &config {
                match field.as_str() {
                    "send_resolved" => send_resolved = value.as_bool().ok_or(UNREADABLE)?,
                    "http_config" if kind == "webhook" => sign_in(value, &mut settings)?,
                    field => {
                        let (_, ours) = fields
                            .iter()
                            .find(|(theirs, _)| *theirs == field)
                            .ok_or(refuse("A destination has a setting that cannot be imported"))?;
                        let mut value = plain(value);
                        // Alertmanager takes the address of the API, a contact point that of the alerts.
                        if kind == "opsgenie" && field == "api_url" {
                            value = format!("{}/v2/alerts", value.trim_end_matches('/'));
                        }
                        settings.insert((*ours).into(), json!(value));
                    }
                }
            }
            points.push(json!({
                "name": name, "type": kind, "settings": settings,
                "disableResolveMessage": !send_resolved,
            }));
        }
    }
    Ok(points)
}

/// An inhibition rule with every way of writing matchers turned into one.
fn inhibition(value: &Value) -> Result<Value, Error> {
    const PROBLEM: &str = "An inhibition rule cannot be read";
    const KNOWN: [&str; 7] = [
        "source_match",
        "source_match_re",
        "source_matchers",
        "target_match",
        "target_match_re",
        "target_matchers",
        "equal",
    ];
    only(value, &KNOWN, PROBLEM)?;
    let side = |side: &str| -> Result<Value, Error> {
        let mut found = Vec::new();
        for (key, operator) in [("match", "="), ("match_re", "=~")] {
            for (label, wanted) in value[format!("{side}_{key}")].as_object().into_iter().flatten() {
                found.push(json!({ "label": label, "type": operator, "value": plain(wanted) }));
            }
        }
        for text in list(&value[format!("{side}_matchers")])? {
            let read = text.as_str().and_then(Matcher::split);
            let (label, operator, wanted) = read.ok_or(refuse(PROBLEM))?;
            found.push(json!({ "label": label, "type": operator, "value": wanted }));
        }
        let works = found.iter().all(|one| {
            let text = |key: &str| one[key].as_str().unwrap_or_default();
            Matcher::new(text("label"), text("type"), text("value")).is_some()
        });
        // An empty side would match every alert.
        match works && !found.is_empty() {
            true => Ok(Value::Array(found)),
            false => Err(refuse(PROBLEM)),
        }
    };
    Ok(
        json!({ "source_matchers": side("source")?, "target_matchers": side("target")?,
        "equal": list(&value["equal"])? }),
    )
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
    templates: Vec<(String, String)>,
    inhibitions: Vec<Value>,
    route: Value,
}

fn read(file: &str) -> Result<Plan, Error> {
    let mut document: Value = serde_yaml_ng::from_str(file).map_err(|_| UNREADABLE)?;
    let mut templates = Vec::new();
    // Mimir wraps the configuration next to its template files.
    if let Some(inner) = document["alertmanager_config"].as_str() {
        for (name, body) in document["template_files"].as_object().into_iter().flatten() {
            templates.push((name.clone(), body.as_str().ok_or(UNREADABLE)?.to_owned()));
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
    // `templates` names files, which have to come with the configuration.
    if templates.is_empty() && !list(&document["templates"])?.is_empty() {
        return Err(refuse(
            "Send the template files with the configuration, or add them on the Templates page",
        ));
    }
    let global = document["global"].as_object().cloned().unwrap_or_default();
    check_global(&global)?;
    let mut points = Vec::new();
    // A receiver that sends nowhere is the built in empty one.
    let mut silent = HashMap::new();
    for one in list(&document["receivers"])? {
        let made = receiver(one, &global)?;
        if made.is_empty() {
            silent.insert(plain(&one["name"]), policies::EMPTY_RECEIVER.to_owned());
        }
        points.extend(made);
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
    let inhibitions = list(&document["inhibit_rules"])?.iter().map(inhibition);
    let mut route = route(&document["route"])?;
    renamed(&mut route, &silent, &HashMap::new());
    Ok(Plan {
        points,
        timings,
        templates,
        inhibitions: inhibitions.collect::<Result<_, _>>()?,
        route,
    })
}

/// `name`, or with `_suffix` and then a number after it, whichever is free first. It is then taken.
fn free(name: &str, suffix: &str, taken: &mut HashSet<String>) -> String {
    let mut candidate = name.to_owned();
    let mut n = 0;
    while !taken.insert(candidate.clone()) {
        candidate = match n {
            0 => format!("{name}_{suffix}"),
            _ => format!("{name}_{suffix}_{n:02}"),
        };
        n += 1;
    }
    candidate
}

/// Follows new names through a route tree.
fn renamed(route: &mut Value, receivers: &HashMap<String, String>, timings: &HashMap<String, String>) {
    if let Some(new) = route["receiver"].as_str().and_then(|old| receivers.get(old)) {
        route["receiver"] = new.clone().into();
    }
    for key in ["mute_time_intervals", "active_time_intervals"] {
        for name in route.get_mut(key).and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(new) = name.as_str().and_then(|old| timings.get(old)) {
                *name = new.clone().into();
            }
        }
    }
    for child in route
        .get_mut("routes")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        renamed(child, receivers, timings);
    }
}

/// The uids of the contact points, the names of the mute timings and of the templates an import created.
pub type Made = (Vec<String>, Vec<String>, Vec<String>);

/// The configuration list a contact point type is imported from.
pub(super) fn configs_of(kind: &str) -> Option<&'static str> {
    KINDS.iter().find(|of| of.1 == kind).map(|of| of.0)
}

/// Reads the file and refuses what could not be created, without creating anything.
pub async fn check(me: &Session, pool: &PgPool, file: &str, label: &str, value: &str) -> Result<(), Error> {
    planned(me, pool, file, label, value).await.map(drop)
}

async fn planned(me: &Session, pool: &PgPool, file: &str, label: &str, value: &str) -> Result<Plan, Error> {
    me.require_editor()?;
    if label.is_empty() || value.is_empty() {
        return Err(refuse("Name the label that picks the imported policy"));
    }
    let mut plan = read(file)?;
    // As Grafana merges them: a rule only holds back the alerts the imported policy takes.
    let scope = json!({ "label": label, "type": "=", "value": value });
    for rule in &mut plan.inhibitions {
        for side in ["source_matchers", "target_matchers"] {
            if let Some(matchers) = rule[side].as_array_mut() {
                matchers.push(scope.clone());
            }
        }
    }
    let taken = async |sql: &'static str| -> Result<HashSet<String>, sqlx::Error> {
        let names: Vec<String> = sqlx::query_scalar(sql).bind(me.org_id).fetch_all(pool).await?;
        Ok(names.into_iter().collect())
    };
    let mut names = taken("SELECT name FROM contact_point WHERE org_id = $1").await?;
    names.insert(policies::EMPTY_RECEIVER.to_owned());
    // Destinations of one receiver share its name, so it is chosen once.
    let mut receivers = HashMap::new();
    for point in &mut plan.points {
        let old = plain(&point["name"]);
        let new = receivers
            .entry(old.clone())
            .or_insert_with(|| free(&old, value, &mut names));
        point["name"] = new.clone().into();
    }
    let mut names = taken("SELECT name FROM mute_timing WHERE org_id = $1").await?;
    let mut timings = HashMap::new();
    for timing in &mut plan.timings {
        let old = plain(&timing["name"]);
        let new = free(&old, value, &mut names);
        timing["name"] = new.clone().into();
        timings.insert(old, new);
    }
    let mut names = taken("SELECT name FROM notification_template WHERE org_id = $1").await?;
    for (name, _) in &mut plan.templates {
        *name = free(name, value, &mut names);
    }
    receivers.retain(|old, new| old != new);
    timings.retain(|old, new| old != new);
    renamed(&mut plan.route, &receivers, &timings);
    Ok(plan)
}

/// Creates what the file describes. The route tree is put first under the root policy and only
/// takes alerts whose `label` is `value`. What was created is removed again when a later part fails.
pub async fn import(me: Session, pool: PgPool, file: &str, label: &str, value: &str) -> Result<Made, Error> {
    let plan = planned(&me, &pool, file, label, value).await?;
    let (mut points, mut timings, mut added) = (Vec::new(), Vec::new(), Vec::new());
    let done = create(&me, &pool, plan, (label, value), &mut points, &mut timings, &mut added).await;
    if done.is_err() {
        for name in std::mem::take(&mut added) {
            let expected = Query(templates::Expected::default());
            templates::remove(me.clone(), State(pool.clone()), Path(name), expected).await?;
        }
        for uid in std::mem::take(&mut points) {
            let _ = contact_points::remove(me.clone(), State(pool.clone()), Path(uid)).await?;
        }
        for name in std::mem::take(&mut timings) {
            mute_timings::remove(me.clone(), State(pool.clone()), Path(name)).await?;
        }
    }
    done.map(|()| (points, timings, added))
}

async fn create(
    me: &Session,
    pool: &PgPool,
    plan: Plan,
    (label, value): (&str, &str),
    points: &mut Vec<String>,
    timings: &mut Vec<String>,
    added: &mut Vec<String>,
) -> Result<(), Error> {
    for (name, body) in plan.templates {
        let content = serde_json::from_value(json!({ "template": body })).map_err(|_| UNREADABLE)?;
        let _ = templates::save(me.clone(), State(pool.clone()), Path(name.clone()), Json(content)).await?;
        added.push(name);
    }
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
    // Last, as nothing after them can fail and leave them behind.
    inhibitions::replace(pool, me.org_id, value, &plan.inhibitions).await?;
    Ok(())
}
