//! The global settings and Jira receivers inside a Mimir or Cortex Alertmanager. Stored secrets stay
//! on the server: the page never shows them, and an empty field keeps what is there.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use serde_yaml_ng::{Mapping, Value};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{data::alertmanager, error::Error, session::Session};

/// Key, label, and whether it is a secret.
const GLOBAL: &[(&str, &str, bool)] = &[
    ("resolve_timeout", "Resolve timeout", false),
    ("smtp_smarthost", "SMTP server, host:port", false),
    ("smtp_from", "Sender address", false),
    ("smtp_auth_username", "SMTP user", false),
    ("smtp_auth_password", "SMTP password", true),
    ("slack_api_url", "Slack webhook address", true),
    ("pagerduty_url", "PagerDuty address", false),
    ("opsgenie_api_url", "Opsgenie address", false),
    ("opsgenie_api_key", "Opsgenie key", true),
    ("jira_api_url", "Jira address", false),
];

struct Field {
    key: &'static str,
    label: &'static str,
    value: String,
    secret: bool,
    stored: bool,
}

#[derive(Template)]
#[template(path = "alerting_global.html")]
struct View {
    shell: Shell,
    uid: String,
    error: String,
    /// Empty when the configuration could not be read, so that nothing overwrites it.
    fields: Vec<Field>,
    receivers: Vec<String>,
}

/// The stored document and the Alertmanager configuration inside it.
struct Config {
    outer: Mapping,
    inner: Mapping,
}

fn parse(text: &str) -> Result<Mapping, String> {
    serde_yaml_ng::from_str(text).map_err(|_| "The stored configuration is not readable YAML".to_owned())
}

fn write(value: &Mapping) -> Result<String, String> {
    serde_yaml_ng::to_string(value).map_err(|error| error.to_string())
}

async fn load(pool: &PgPool, org_id: i64, uid: &str) -> Result<Config, String> {
    let stored = alertmanager::configuration(pool, org_id, uid, None).await?;
    let outer = match &stored {
        Some(text) => parse(text)?,
        None => Mapping::new(),
    };
    let inner = match outer.get("alertmanager_config").and_then(Value::as_str) {
        Some(text) => parse(text)?,
        None => parse("route: { receiver: default }\nreceivers: [{ name: default }]")?,
    };
    Ok(Config { outer, inner })
}

async fn store(pool: &PgPool, org_id: i64, uid: &str, mut config: Config) -> Result<(), String> {
    let inner = write(&config.inner)?;
    config.outer.insert("alertmanager_config".into(), inner.into());
    let body = write(&config.outer)?;
    alertmanager::configuration(pool, org_id, uid, Some(body))
        .await
        .map(drop)
}

fn shown(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn set_global(config: &mut Config, form: &HashMap<String, String>) {
    let mut global = config
        .inner
        .get("global")
        .and_then(Value::as_mapping)
        .cloned()
        .unwrap_or_default();
    for (key, _, secret) in GLOBAL {
        match form.get(*key).map(|value| value.trim()) {
            Some("") if !secret => drop(global.remove(*key)),
            Some("") | None => {}
            Some(value) => drop(global.insert((*key).into(), value.into())),
        }
    }
    config.inner.insert("global".into(), global.into());
}

/// Adds a Jira integration to the receiver with this name, or replaces the one it has.
fn set_jira(config: &mut Config, form: &HashMap<String, String>) -> Result<(), String> {
    let field = |key: &str| form.get(key).map(|value| value.trim()).unwrap_or_default();
    let (name, url, project, issue) = (field("name"), field("api_url"), field("project"), field("issue_type"));
    if name.is_empty() || project.is_empty() || issue.is_empty() {
        return Err("A Jira receiver needs a name, a project and an issue type".into());
    }
    let mut receivers = config
        .inner
        .get("receivers")
        .and_then(Value::as_sequence)
        .cloned()
        .unwrap_or_default();
    let at = receivers.iter().position(|one| one["name"].as_str() == Some(name));
    let mut receiver = at.and_then(|i| receivers[i].as_mapping().cloned()).unwrap_or_default();
    let old = receiver
        .get("jira_configs")
        .map(|all| all[0].clone())
        .unwrap_or_default();
    let mut jira = old.as_mapping().cloned().unwrap_or_default();
    // A stored token only goes to the address it was typed for.
    if field("token").is_empty() && jira.contains_key("http_config") && shown(jira.get("api_url")) != url {
        return Err("Type the token again when the Jira address changes".into());
    }
    for (key, value) in [("api_url", url), ("project", project), ("issue_type", issue)] {
        if value.is_empty() {
            jira.remove(key);
        } else {
            jira.insert(key.into(), value.into());
        }
    }
    if !field("token").is_empty() {
        let auth = Mapping::from_iter([
            ("username".into(), field("user").into()),
            ("password".into(), field("token").into()),
        ]);
        let http = Mapping::from_iter([("basic_auth".into(), auth.into())]);
        jira.insert("http_config".into(), http.into());
    }
    receiver.insert("name".into(), name.into());
    receiver.insert("jira_configs".into(), Value::Sequence(vec![jira.into()]));
    match at {
        Some(i) => receivers[i] = receiver.into(),
        None => receivers.push(receiver.into()),
    }
    config.inner.insert("receivers".into(), receivers.into());
    Ok(())
}

async fn admin_of(base: &Base, pool: &PgPool, me: Result<Session, Error>) -> Result<(Shell, Session), StatusCode> {
    let (shell, me) = open(base, pool, me, "alerts").await?;
    me.require_org_admin().map_err(|e| e.status())?;
    Ok((shell, me))
}

async fn view(shell: Shell, pool: &PgPool, org_id: i64, uid: String, mut error: String) -> Response {
    let status = if error.is_empty() {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    let (mut fields, mut receivers) = (Vec::new(), Vec::new());
    match load(pool, org_id, &uid).await {
        Ok(config) => {
            let global = config.inner.get("global");
            fields = GLOBAL
                .iter()
                .map(|&(key, label, secret)| {
                    let found = shown(global.and_then(|g| g.get(key)));
                    Field {
                        key,
                        label,
                        secret,
                        stored: secret && !found.is_empty(),
                        value: if secret { String::new() } else { found },
                    }
                })
                .collect();
            let all = config.inner.get("receivers").and_then(Value::as_sequence);
            receivers = all.into_iter().flatten().map(|one| shown(one.get("name"))).collect();
        }
        Err(problem) => error = problem,
    }
    page(
        status,
        &View {
            shell,
            uid,
            error,
            fields,
            receivers,
        },
    )
}

pub(super) async fn page_of(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    match admin_of(&base, &pool, me).await {
        Ok((shell, me)) => view(shell, &pool, me.org_id, uid, String::new()).await,
        Err(status) => problem(base, status),
    }
}

pub(super) async fn save(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match admin_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let saved = async {
        let mut config = load(&pool, me.org_id, &uid).await?;
        if form.get("part").is_some_and(|part| part == "jira") {
            set_jira(&mut config, &form)?;
        } else {
            set_global(&mut config, &form);
        }
        store(&pool, me.org_id, &uid, config).await
    };
    match saved.await {
        Ok(()) => Redirect::to(&base.url(&format!("/alerting/admin/config/{uid}"))).into_response(),
        Err(error) => view(shell, &pool, me.org_id, uid, error).await,
    }
}
