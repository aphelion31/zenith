//! Contact points: where notifications go. Each type has its own fields.

use std::collections::{BTreeMap, HashMap};

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use chrono::Utc;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{Base, Shell, items, open, page, problem, text};
use crate::{
    alerting::{
        contact_points::{self, ContactPoint, Filter},
        notification::{Alert, Notification, Status},
        send,
    },
    error::Error,
    session::Session,
};

#[derive(Clone, Copy, PartialEq)]
enum Input {
    Text,
    Area,
    Check,
    /// An object typed as `name: value` lines.
    Lines,
    /// A list typed with commas between its items.
    Commas,
}

use Input::{Area, Check, Commas, Lines, Text};

/// The settings of a type: name, label and input. Credentials are those `send` names as such, and a
/// dot in a name is a field inside an object.
type Fields = &'static [(&'static str, &'static str, Input)];

const TITLE: (&str, &str, Input) = ("title", "Title template", Text);
const MESSAGE: (&str, &str, Input) = ("message", "Message template", Area);

/// (type, name shown, settings)
const TYPES: &[(&str, &str, Fields)] = &[
    (
        "email",
        "Email",
        &[
            ("addresses", "Addresses, separated by commas", Area),
            ("singleEmail", "Send one mail to all addresses", Check),
            ("subject", "Subject template", Text),
            MESSAGE,
        ],
    ),
    (
        "slack",
        "Slack",
        &[
            ("url", "Webhook URL, or leave empty and use a token", Text),
            ("token", "Bot token", Text),
            ("recipient", "Channel, needed with a token", Text),
            ("username", "Sender name", Text),
            ("icon_emoji", "Sender icon code", Text),
            ("endpointUrl", "API address, if not the default", Text),
            TITLE,
            ("text", "Message template", Area),
        ],
    ),
    (
        "teams",
        "Microsoft Teams",
        &[("url", "Workflow webhook URL", Text), TITLE, MESSAGE],
    ),
    (
        "discord",
        "Discord",
        &[
            ("url", "Webhook URL", Text),
            ("username", "Sender name", Text),
            ("avatar_url", "Avatar address", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "googlechat",
        "Google Chat",
        &[("url", "Webhook URL", Text), TITLE, MESSAGE],
    ),
    (
        "telegram",
        "Telegram",
        &[
            ("bottoken", "Bot token", Text),
            ("chatid", "Chat id", Text),
            ("message_thread_id", "Thread id", Text),
            ("parse_mode", "Parse mode", Text),
            ("apiUrl", "API address, if not the default", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "webhook",
        "Webhook",
        &[
            ("url", "URL", Text),
            ("httpMethod", "Method, POST or PUT", Text),
            ("username", "User name", Text),
            ("password", "Password", Text),
            ("authorization_scheme", "Authorization scheme, Bearer if empty", Text),
            ("authorization_credentials", "Authorization credentials", Text),
            TITLE,
            MESSAGE,
            ("maxAlerts", "Most alerts in one call, all when empty", Text),
            ("headers", "Extra headers, one per line as name: value", Lines),
            ("hmacConfig.secret", "Signing secret (HMAC SHA-256)", Text),
            ("hmacConfig.header", "Signature header, if not the default", Text),
            (
                "hmacConfig.timestampHeader",
                "Timestamp header, signs the time with the body",
                Text,
            ),
            ("tlsConfig.caCertificate", "CA certificate, PEM", Area),
            ("tlsConfig.clientCertificate", "Client certificate, PEM", Area),
            ("tlsConfig.clientKey", "Client key, PEM", Area),
            (
                "tlsConfig.insecureSkipVerify",
                "Do not verify the server certificate",
                Check,
            ),
            ("payload.template", "Body template, the usual JSON when empty", Area),
            (
                "payload.vars",
                "Values for the body template, one per line as name: value",
                Lines,
            ),
            ("oauth2.client_id", "OAuth 2 client id", Text),
            ("oauth2.client_secret", "OAuth 2 client secret", Text),
            ("oauth2.token_url", "OAuth 2 token URL", Text),
            ("oauth2.scopes", "OAuth 2 scopes, separated by commas", Commas),
            (
                "oauth2.endpoint_params",
                "Extra token request values, one per line as name: value",
                Lines,
            ),
            (
                "oauth2.tls_config.caCertificate",
                "Token server CA certificate, PEM",
                Area,
            ),
            (
                "oauth2.tls_config.clientCertificate",
                "Token server client certificate, PEM",
                Area,
            ),
            ("oauth2.tls_config.clientKey", "Token server client key, PEM", Area),
            (
                "oauth2.tls_config.insecureSkipVerify",
                "Do not verify the token server certificate",
                Check,
            ),
            ("oauth2.proxy_config.proxy_url", "Proxy for the token request", Text),
            (
                "oauth2.proxy_config.no_proxy",
                "Hosts reached without the proxy, separated by commas",
                Text,
            ),
            (
                "oauth2.proxy_config.proxy_from_environment",
                "Use the proxy of the server's environment",
                Check,
            ),
            (
                "oauth2.proxy_config.proxy_connect_header",
                "Headers for the proxy, one per line as name: value",
                Lines,
            ),
        ],
    ),
    (
        "pagerduty",
        "PagerDuty",
        &[
            ("integrationKey", "Integration key", Text),
            ("severity", "Severity: critical, error, warning or info", Text),
            ("source", "Source", Text),
            ("url", "Events address, if not the default", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "opsgenie",
        "Opsgenie",
        &[
            ("apiKey", "API key", Text),
            ("apiUrl", "API address, if not the default", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "victorops",
        "Splunk On-Call (VictorOps)",
        &[
            ("url", "REST endpoint URL", Text),
            ("messageType", "Message type, CRITICAL if empty", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "oncall",
        "IRM webhook",
        &[
            ("url", "Integration URL", Text),
            ("username", "User name", Text),
            ("password", "Password", Text),
            ("authorization_scheme", "Authorization scheme", Text),
            ("authorization_credentials", "Authorization credentials", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "pushover",
        "Pushover",
        &[
            ("apiToken", "API token", Text),
            ("userKey", "User key", Text),
            ("priority", "Priority", Text),
            ("device", "Device", Text),
            ("sound", "Sound", Text),
            ("apiUrl", "API address, if not the default", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "webex",
        "Webex",
        &[
            ("bot_token", "Bot token", Text),
            ("room_id", "Room id", Text),
            ("api_url", "API address, if not the default", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    ("wecom", "WeCom", &[("url", "Robot webhook URL", Text), TITLE, MESSAGE]),
    (
        "wechat",
        "WeChat Work",
        &[
            ("corp_id", "Corp id", Text),
            ("api_secret", "API secret", Text),
            ("agent_id", "Agent id", Text),
            ("touser", "To users", Text),
            ("toparty", "To departments", Text),
            ("totag", "To tags", Text),
            ("api_url", "API address, if not the default", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "jira",
        "Jira",
        &[
            ("api_url", "API address", Text),
            ("project", "Project key", Text),
            ("issue_type", "Issue type, Task if empty", Text),
            ("user", "User", Text),
            ("api_token", "API token", Text),
            ("password", "Password", Text),
            ("labels", "More labels, separated by commas", Commas),
            ("priority", "Priority", Text),
            ("components", "Components, separated by commas", Commas),
            ("resolve_transition", "Transition when the alert resolves", Text),
            ("reopen_transition", "Transition when it fires again", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "prometheus-alertmanager",
        "Alertmanager",
        &[
            ("url", "Alertmanager address", Text),
            ("basicAuthUser", "User name", Text),
            ("basicAuthPassword", "Password", Text),
        ],
    ),
    (
        "sns",
        "Amazon SNS",
        &[
            ("topic_arn", "Topic ARN, or give a target ARN or phone number", Text),
            ("target_arn", "Target ARN", Text),
            ("phone_number", "Phone number", Text),
            ("region", "Region", Text),
            ("access_key", "Access key", Text),
            ("secret_key", "Secret key", Text),
            ("role_arn", "Role to assume, ARN", Text),
            ("external_id", "External id of the role", Text),
            ("sts_url", "STS address, if not the default", Text),
            ("attributes", "Message attributes, one per line as name: value", Lines),
            ("api_url", "API address, if not the default", Text),
            TITLE,
            MESSAGE,
        ],
    ),
    (
        "mqtt",
        "MQTT",
        &[
            ("brokerUrl", "Broker, such as tcp://host:1883", Text),
            ("topic", "Topic", Text),
            ("username", "User name", Text),
            ("password", "Password", Text),
            ("clientId", "Client id", Text),
            ("messageFormat", "Format, json or text", Text),
            ("qos", "Quality of service, 0 or 1", Text),
            ("retain", "Keep the last message on the broker", Check),
            ("tlsConfig.caCertificate", "CA certificate, PEM", Area),
            ("tlsConfig.clientCertificate", "Client certificate, PEM", Area),
            ("tlsConfig.clientKey", "Client key, PEM", Area),
            (
                "tlsConfig.insecureSkipVerify",
                "Do not verify the broker certificate",
                Check,
            ),
            TITLE,
            MESSAGE,
        ],
    ),
];

fn type_of(kind: &str) -> Option<&'static (&'static str, &'static str, Fields)> {
    // Both spellings are accepted by the API.
    let kind = if kind == "alertmanager" {
        "prometheus-alertmanager"
    } else {
        kind
    };
    TYPES.iter().find(|t| t.0 == kind)
}

pub(super) async fn all(pool: &PgPool, me: &Session) -> Result<Vec<Value>, Error> {
    let filter = Filter { name: None };
    let Json(found) = contact_points::list(me.clone(), State(pool.clone()), Query(filter)).await?;
    Ok(found.as_array().cloned().unwrap_or_default())
}

struct Integration {
    uid: String,
    kind: String,
}

#[derive(Template)]
#[template(path = "alerting_contacts.html")]
struct List {
    shell: Shell,
    points: BTreeMap<String, Vec<Integration>>,
    can_edit: bool,
    /// The outcome of a test or of a refused delete.
    notice: String,
    failed: bool,
}

async fn listing(
    base: Base,
    pool: PgPool,
    me: Session,
    shell: Shell,
    outcome: Option<Result<&str, String>>,
) -> Response {
    let found = match all(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let mut points: BTreeMap<String, Vec<Integration>> = BTreeMap::new();
    for point in &found {
        let kind = text(&point["type"]);
        points.entry(text(&point["name"])).or_default().push(Integration {
            uid: text(&point["uid"]),
            kind: type_of(&kind).map_or(kind.clone(), |t| t.1.into()),
        });
    }
    let failed = matches!(outcome, Some(Err(_)));
    let notice = match outcome {
        Some(Ok(notice)) => notice.to_owned(),
        Some(Err(notice)) => notice,
        None => String::new(),
    };
    page(
        StatusCode::OK,
        &List {
            shell,
            points,
            can_edit: me.require_editor().is_ok(),
            notice,
            failed,
        },
    )
}

/// The page shell and session of an editor, or the error page.
async fn editor_of(base: &Base, pool: &PgPool, me: Result<Session, Error>) -> Result<(Shell, Session), StatusCode> {
    let (shell, me) = open(base, pool, me, "alerts").await?;
    me.require_editor().map_err(|e| e.status())?;
    Ok((shell, me))
}

pub(super) async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    match open(&base, &pool, me, "alerts").await {
        Ok((shell, me)) => listing(base, pool, me, shell, None).await,
        Err(status) => problem(base, status),
    }
}

/// Sends one made-up alert through a saved integration.
pub(super) async fn test(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match editor_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let found = match all(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let Some(point) = found.iter().find(|p| p["uid"] == uid.as_str()) else {
        return problem(base, StatusCode::NOT_FOUND);
    };
    let labels: BTreeMap<String, String> = [("alertname".to_owned(), "Test alert".to_owned())].into();
    let annotations: BTreeMap<String, String> =
        [("summary".to_owned(), format!("{} sent this test from Zenith", me.email))].into();
    let note = Notification {
        receiver: text(&point["name"]),
        status: Status::Firing,
        group_labels: labels.clone(),
        common_labels: labels.clone(),
        common_annotations: annotations.clone(),
        url: String::new(),
        image: None,
        alerts: vec![Alert {
            status: Status::Firing,
            labels,
            annotations,
            starts_at: Utc::now(),
            ends_at: None,
            value: None,
            fingerprint: "test".into(),
            url: String::new(),
        }],
    };
    let outcome = send::deliver(&pool, me.org_id, &uid, &note).await;
    let outcome = outcome.map(|()| "Test sent. Check that it arrived.");
    listing(base, pool, me, shell, Some(outcome)).await
}

pub(super) async fn delete(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match editor_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    if let Err(error) = crate::alerting::provenance::unlocked(&pool, me.org_id, "contact", &uid).await {
        return listing(base, pool, me, shell, Some(Err(error.to_string()))).await;
    }
    match contact_points::remove(me.clone(), State(pool.clone()), Path(uid)).await {
        Ok(_) => Redirect::to(&base.url("/alerting/contacts")).into_response(),
        Err(error) => listing(base, pool, me, shell, Some(Err(error.to_string()))).await,
    }
}

struct Field {
    key: &'static str,
    label: &'static str,
    value: String,
    area: bool,
    check: bool,
    secret: bool,
}

#[derive(Template)]
#[template(path = "alerting_contact.html")]
struct Editor {
    shell: Shell,
    action: String,
    new: bool,
    name: String,
    /// (type, name shown)
    types: Vec<(&'static str, &'static str)>,
    /// Empty until a type is picked.
    kind: &'static str,
    kind_name: &'static str,
    fields: Vec<Field>,
    quiet: bool,
    error: String,
}

/// Credentials are stored under their dotted name, everything else inside its object.
fn setting<'a>(settings: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    settings.get(key).or_else(|| {
        let (outer, inner) = key.split_once('.')?;
        setting(settings.get(outer)?.as_object()?, inner)
    })
}

fn put(settings: &mut Map<String, Value>, kind: &str, key: &str, value: Option<Value>) {
    let nested = key
        .split_once('.')
        .filter(|_| !send::secret_settings(kind).contains(&key));
    let Some((outer, inner)) = nested else {
        match value {
            Some(value) => settings.insert(key.into(), value),
            None => settings.remove(key),
        };
        return;
    };
    let mut object = settings
        .get(outer)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Deeper names have no credentials of their own.
    put(&mut object, "", inner, value);
    if object.is_empty() {
        settings.remove(outer);
    } else {
        settings.insert(outer.into(), Value::Object(object));
    }
}

/// A stored value as its box shows it.
fn shown(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(v)) => v.clone(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(name, value)| format!("{name}: {}\n", value.as_str().unwrap_or_default()))
            .collect(),
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// What the form holds, whether it comes from the store or was just posted.
struct Draft {
    name: String,
    kind: String,
    settings: Map<String, Value>,
    quiet: bool,
}

fn editor(base: &Base, shell: Shell, uid: Option<&str>, draft: Draft, error: String, status: StatusCode) -> Response {
    let found = type_of(&draft.kind);
    let secrets = send::secret_settings(&draft.kind);
    let fields = found
        .map(|t| t.2)
        .unwrap_or_default()
        .iter()
        .map(|&(key, label, input)| {
            let value = shown(setting(&draft.settings, key));
            Field {
                key,
                label,
                // A one-line box drops line breaks, so a value that has them gets a text area.
                area: input == Area || input == Lines || value.contains('\n'),
                check: input == Check,
                secret: secrets.contains(&key),
                value,
            }
        })
        .collect();
    let action = match uid {
        Some(uid) => base.url(&format!("/alerting/contacts/{}", super::encode(uid))),
        None => base.url("/alerting/contacts/new"),
    };
    page(
        status,
        &Editor {
            shell,
            action,
            new: uid.is_none(),
            name: draft.name,
            types: TYPES.iter().map(|t| (t.0, t.1)).collect(),
            kind: found.map_or("", |t| t.0),
            kind_name: found.map_or("", |t| t.1),
            fields,
            quiet: draft.quiet,
            error,
        },
    )
}

pub(super) async fn new_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let shell = match editor_of(&base, &pool, me).await {
        Ok((shell, _)) => shell,
        Err(status) => return problem(base, status),
    };
    let draft = Draft {
        name: params.get("name").cloned().unwrap_or_default(),
        kind: params.get("kind").cloned().unwrap_or_default(),
        settings: Map::new(),
        quiet: false,
    };
    editor(&base, shell, None, draft, String::new(), StatusCode::OK)
}

fn stored(point: &Value) -> Draft {
    Draft {
        name: text(&point["name"]),
        kind: text(&point["type"]),
        settings: point["settings"].as_object().cloned().unwrap_or_default(),
        quiet: point["disableResolveMessage"] == true,
    }
}

pub(super) async fn edit_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
) -> Response {
    let (shell, me) = match editor_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let found = match all(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    match items(&Value::Array(found)).find(|p| p["uid"] == uid.as_str()) {
        Some(point) => editor(&base, shell, Some(&uid), stored(point), String::new(), StatusCode::OK),
        None => problem(base, StatusCode::NOT_FOUND),
    }
}

/// Writes the fields that were changed over the stored settings. What the form does not show, and
/// what it cannot show in full, stays as it is stored.
fn posted(form: &HashMap<String, String>, old: Option<&Value>) -> Draft {
    // Browsers send line ends as CR LF.
    let field = |name: &str| {
        let typed = form.get(name).map(|v| v.replace("\r\n", "\n")).unwrap_or_default();
        typed.trim().to_owned()
    };
    let kind = old.map_or_else(|| field("kind"), |p| text(&p["type"]));
    let mut settings = old.map(|p| stored(p).settings).unwrap_or_default();
    for &(key, _, input) in type_of(&kind).map(|t| t.2).unwrap_or_default() {
        let typed = field(&format!("s_{key}"));
        let before = shown(setting(&settings, key));
        let unchanged = match input {
            // An unticked box must not create an object such as `oauth2`, which switches OAuth on.
            Check => !typed.is_empty() == (before == "true"),
            _ => typed == before.trim(),
        };
        if unchanged {
            continue;
        }
        let value = if input == Check {
            Some(json!(!typed.is_empty()))
        } else if typed.is_empty() {
            None
        } else if input == Lines {
            let pair = |line: &str| {
                let (name, value) = line.split_once(':').unwrap_or((line, ""));
                (name.trim().to_owned(), json!(value.trim()))
            };
            let lines = typed.lines().map(str::trim).filter(|line| !line.is_empty());
            Some(Value::Object(lines.map(pair).collect()))
        } else if input == Commas {
            let items = typed.split(',').map(str::trim).filter(|item| !item.is_empty());
            Some(json!(items.collect::<Vec<_>>()))
        } else {
            Some(json!(typed))
        };
        put(&mut settings, &kind, key, value);
    }
    Draft {
        name: field("name"),
        kind,
        settings,
        quiet: form.contains_key("quiet"),
    }
}

async fn submit(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    uid: Option<String>,
    form: HashMap<String, String>,
) -> Response {
    let (shell, me) = match editor_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let found = match all(&pool, &me).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let old = uid.as_deref().and_then(|uid| found.iter().find(|p| p["uid"] == uid));
    if uid.is_some() && old.is_none() {
        return problem(base, StatusCode::NOT_FOUND);
    }
    let draft = posted(&form, old);
    let point: Result<ContactPoint, _> = serde_json::from_value(json!({
        "uid": uid.as_deref().unwrap_or_default(), "name": draft.name, "type": draft.kind,
        "settings": draft.settings, "disableResolveMessage": draft.quiet,
    }));
    let Ok(point) = point else {
        return problem(base, StatusCode::BAD_REQUEST);
    };
    if let Some(uid) = &uid
        && let Err(error) = crate::alerting::provenance::unlocked(&pool, me.org_id, "contact", uid).await
    {
        return editor(&base, shell, Some(uid), draft, error.to_string(), error.status());
    }
    let done = match &uid {
        Some(uid) => contact_points::update(me, State(pool), Path(uid.clone()), Json(point))
            .await
            .map(drop),
        None => contact_points::create(me, State(pool), Json(point)).await.map(drop),
    };
    match done {
        Ok(()) => Redirect::to(&base.url("/alerting/contacts")).into_response(),
        Err(error) => {
            let (status, said) = (error.status(), error.to_string());
            editor(&base, shell, uid.as_deref(), draft, said, status)
        }
    }
}

pub(super) async fn create(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    submit(base, pool, me, None, form).await
}

pub(super) async fn edit(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    submit(base, pool, me, Some(uid), form).await
}
