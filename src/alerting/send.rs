//! Delivery: each integration turns its settings and a message into one request, `deliver` sends
//! it. Written from the public API documentation of each service.

use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac as _};
use lettre::{
    AsyncSmtpTransport, AsyncTransport as _, Message as Mime, Tokio1Executor,
    message::{Attachment, Mailbox, MultiPart, SinglePart, header::ContentType},
    transport::smtp::{
        authentication::Credentials,
        client::{Tls, TlsParameters},
    },
};
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

use super::{
    contact_points::Row,
    notification::{Alert, Notification, Status},
    templates,
};
use crate::data::{Key, http};

const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REPLY: usize = 1 << 20;

type Settings = Map<String, Value>;

/// What the integrations say: the notification with its rendered title and text.
pub struct Message<'a> {
    pub note: &'a Notification,
    pub title: String,
    pub text: String,
}

#[derive(Debug, PartialEq)]
pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct Mail {
    pub to: Vec<String>,
    /// One message to all addresses instead of one each.
    pub single: bool,
    pub subject: String,
    pub body: String,
    /// Empty for none.
    pub reply_to: String,
    /// File name, content type and content.
    pub attachments: Vec<(String, &'static str, Vec<u8>)>,
}

#[derive(Debug)]
pub struct Mqtt {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub client_id: String,
    pub user: Option<String>,
    pub password: Option<String>,
    pub topic: String,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub enum Outgoing {
    Http(Request),
    /// WeChat Work hands out a short-lived token first.
    Wechat {
        token_url: String,
        send_url: String,
        body: Value,
    },
    /// Looks for an open issue of the same group before creating one.
    Jira {
        base: String,
        auth: String,
        label: String,
        issue: Value,
        comment: String,
        create: bool,
    },
    Mail(Mail),
    Mqtt(Mqtt),
}

/// The settings of each type that are credentials.
pub fn secret_settings(kind: &str) -> &'static [&'static str] {
    match kind {
        "webhook" | "oncall" => &["password", "authorization_credentials"],
        "slack" => &["url", "token"],
        "discord" | "teams" | "googlechat" | "victorops" => &["url"],
        "telegram" => &["bottoken"],
        "pagerduty" => &["integrationKey"],
        "opsgenie" => &["apiKey"],
        "pushover" => &["apiToken", "userKey"],
        "webex" => &["bot_token"],
        "wecom" => &["url"],
        "wechat" => &["api_secret"],
        "jira" => &["password", "api_token"],
        "alertmanager" | "prometheus-alertmanager" => &["basicAuthPassword"],
        "sns" => &["access_key", "secret_key"],
        "mqtt" => &["password"],
        _ => &[],
    }
}

fn get(settings: &Settings, name: &str) -> Option<String> {
    match settings.get(name)? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn flag(settings: &Settings, name: &str) -> bool {
    matches!(settings.get(name), Some(Value::Bool(true))) || get(settings, name).as_deref() == Some("true")
}

fn need(settings: &Settings, name: &str, problem: &'static str) -> Result<String, &'static str> {
    get(settings, name).ok_or(problem)
}

/// At most `max` bytes, cut at a character boundary.
fn cut(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn web(url: &str) -> Result<String, &'static str> {
    let parsed = Url::parse(url).map_err(|_| "The URL is not valid")?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("The URL must start with http:// or https://");
    }
    Ok(url.to_owned())
}

/// The documented endpoint, unless the settings name another one.
fn endpoint(settings: &Settings, name: &str, default: &str) -> Result<String, &'static str> {
    web(&get(settings, name).unwrap_or_else(|| default.to_owned())).map(|url| url.trim_end_matches('/').to_owned())
}

fn basic(user: &str, password: &str) -> String {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    format!("Basic {}", STANDARD.encode(format!("{user}:{password}")))
}

fn post(url: String, mut headers: Vec<(&'static str, String)>, body: &Value) -> Outgoing {
    headers.push(("content-type", "application/json".into()));
    Outgoing::Http(Request {
        method: Method::POST,
        url,
        headers,
        body: body.to_string().into_bytes(),
    })
}

fn firing(message: &Message) -> bool {
    message.note.status == Status::Firing
}

/// Stable for one group of one receiver, so a resolve closes what the firing opened.
fn group_key(note: &Notification) -> String {
    let id = json!([note.receiver, note.group_labels]).to_string();
    hex::encode(&Sha256::digest(id)[..16])
}

/// The authorization of a generic HTTP receiver: a header scheme or basic authentication.
fn authorization(settings: &Settings) -> Vec<(&'static str, String)> {
    if let Some(credentials) = get(settings, "authorization_credentials") {
        let scheme = get(settings, "authorization_scheme").unwrap_or_else(|| "Bearer".into());
        return vec![("authorization", format!("{scheme} {credentials}"))];
    }
    get(settings, "username").map_or_else(Vec::new, |user| {
        let password = get(settings, "password").unwrap_or_default();
        vec![("authorization", basic(&user, &password))]
    })
}

fn full_json(message: &Message) -> Value {
    let mut body = json!(message.note);
    body["title"] = json!(message.title);
    body["message"] = json!(message.text);
    body["externalURL"] = json!(message.note.url);
    body["version"] = json!("1");
    body
}

fn webhook(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let method = match get(s, "httpMethod").as_deref() {
        None | Some("POST") => Method::POST,
        Some("PUT") => Method::PUT,
        _ => return Err("httpMethod is POST or PUT"),
    };
    let mut headers = authorization(s);
    headers.push(("content-type", "application/json".into()));
    Ok(Outgoing::Http(Request {
        method,
        url: web(&need(s, "url", "A webhook needs a url")?)?,
        headers,
        body: full_json(m).to_string().into_bytes(),
    }))
}

/// Grafana OnCall and IRM formatted webhook.
fn oncall(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let body = json!({
        "alert_uid": group_key(m.note), "title": m.title, "message": m.text,
        "state": if firing(m) { "alerting" } else { "ok" }, "link_to_upstream_details": m.note.url,
    });
    let url = web(&need(s, "url", "IRM needs the integration url")?)?;
    Ok(post(url, authorization(s), &body))
}

fn slack(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let mut body = json!({ "text": format!("*{}*\n{}", m.title, m.text) });
    for (setting, field) in [
        ("username", "username"),
        ("icon_emoji", "icon_emoji"),
        ("recipient", "channel"),
    ] {
        if let Some(value) = get(s, setting) {
            body[field] = json!(value);
        }
    }
    if let Some(token) = get(s, "token") {
        if body["channel"].is_null() {
            return Err("Slack with a token needs a recipient");
        }
        let url = endpoint(s, "endpointUrl", "https://slack.com/api/chat.postMessage")?;
        return Ok(post(url, vec![("authorization", format!("Bearer {token}"))], &body));
    }
    let url = web(&need(s, "url", "Slack needs a webhook url or a token")?)?;
    Ok(post(url, Vec::new(), &body))
}

fn discord(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let content = format!("**{}**\n{}", m.title, m.text);
    let mut body = json!({ "content": cut(&content, 2000), "allowed_mentions": { "parse": [] } });
    for name in ["username", "avatar_url"] {
        if let Some(value) = get(s, name) {
            body[name] = json!(value);
        }
    }
    let url = web(&need(s, "url", "Discord needs a webhook url")?)?;
    Ok(post(url, Vec::new(), &body))
}

fn telegram(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let token = need(s, "bottoken", "Telegram needs a bottoken")?;
    if !token.chars().all(|c| c.is_ascii_alphanumeric() || ":_-".contains(c)) {
        return Err("This is not a bot token");
    }
    let text = format!("{}\n{}", m.title, m.text);
    let mut body = json!({ "chat_id": need(s, "chatid", "Telegram needs a chatid")?, "text": cut(&text, 4096) });
    for name in ["message_thread_id", "parse_mode"] {
        if let Some(value) = get(s, name) {
            body[name] = json!(value);
        }
    }
    let base = endpoint(s, "apiUrl", "https://api.telegram.org")?;
    Ok(post(format!("{base}/bot{token}/sendMessage"), Vec::new(), &body))
}

/// An Adaptive Card for a Teams workflow webhook.
fn teams(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let block = |text: &str| json!({ "type": "TextBlock", "text": text, "wrap": true });
    let mut title = block(&m.title);
    title["weight"] = json!("Bolder");
    let body = json!({ "type": "message", "attachments": [{
        "contentType": "application/vnd.microsoft.card.adaptive",
        "content": { "type": "AdaptiveCard", "version": "1.4", "body": [title, block(&m.text)] },
    }] });
    let url = web(&need(s, "url", "Teams needs a webhook url")?)?;
    Ok(post(url, Vec::new(), &body))
}

fn googlechat(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let text = format!("*{}*\n{}", m.title, m.text);
    let url = web(&need(s, "url", "Google Chat needs a webhook url")?)?;
    Ok(post(url, Vec::new(), &json!({ "text": cut(&text, 4096) })))
}

/// PagerDuty Events API v2.
fn pagerduty(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let severity = get(s, "severity").unwrap_or_else(|| "critical".into());
    if !["critical", "error", "warning", "info"].contains(&severity.as_str()) {
        return Err("severity is critical, error, warning or info");
    }
    let body = json!({
        "routing_key": need(s, "integrationKey", "PagerDuty needs an integrationKey")?,
        "event_action": if firing(m) { "trigger" } else { "resolve" },
        "dedup_key": group_key(m.note),
        "payload": {
            "summary": cut(&m.title, 1024), "severity": severity,
            "source": get(s, "source").unwrap_or_else(|| "zenith".into()),
            "custom_details": { "message": m.text, "labels": m.note.common_labels },
        },
        "links": [{ "href": m.note.url, "text": "Alerts" }],
    });
    let url = endpoint(s, "url", "https://events.pagerduty.com/v2/enqueue")?;
    Ok(post(url, Vec::new(), &body))
}

fn opsgenie(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let key = need(s, "apiKey", "Opsgenie needs an apiKey")?;
    let base = endpoint(s, "apiUrl", "https://api.opsgenie.com/v2/alerts")?;
    let headers = vec![("authorization", format!("GenieKey {key}"))];
    let alias = group_key(m.note);
    if !firing(m) {
        let url = format!("{base}/{alias}/close?identifierType=alias");
        return Ok(post(url, headers, &json!({ "source": "zenith" })));
    }
    let body = json!({
        "message": cut(&m.title, 130), "alias": alias, "description": cut(&m.text, 15000),
        "details": m.note.common_labels, "source": "zenith",
    });
    Ok(post(base, headers, &body))
}

fn pushover(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let mut body = json!({
        "token": need(s, "apiToken", "Pushover needs an apiToken")?,
        "user": need(s, "userKey", "Pushover needs a userKey")?,
        "title": cut(&m.title, 250), "message": cut(&m.text, 1024), "url": m.note.url,
    });
    for name in ["priority", "device", "sound"] {
        if let Some(value) = get(s, name) {
            body[name] = json!(value);
        }
    }
    let url = endpoint(s, "apiUrl", "https://api.pushover.net/1/messages.json")?;
    Ok(post(url, Vec::new(), &body))
}

/// The REST endpoint integration of Splunk On-Call (VictorOps).
fn victorops(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let kind = get(s, "messageType").unwrap_or_else(|| "CRITICAL".into());
    let body = json!({
        "message_type": if firing(m) { kind } else { "RECOVERY".into() },
        "entity_id": group_key(m.note), "entity_display_name": m.title, "state_message": m.text,
        "alert_url": m.note.url, "monitoring_tool": "zenith",
    });
    let url = web(&need(s, "url", "VictorOps needs the REST endpoint url")?)?;
    Ok(post(url, Vec::new(), &body))
}

fn webex(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let token = need(s, "bot_token", "Webex needs a bot_token")?;
    let text = format!("**{}**\n\n{}", m.title, m.text);
    let body = json!({ "roomId": need(s, "room_id", "Webex needs a room_id")?, "markdown": cut(&text, 7000) });
    let url = endpoint(s, "api_url", "https://webexapis.com/v1/messages")?;
    Ok(post(url, vec![("authorization", format!("Bearer {token}"))], &body))
}

/// A WeCom group robot.
fn wecom(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let text = format!("**{}**\n{}", m.title, m.text);
    let body = json!({ "msgtype": "markdown", "markdown": { "content": cut(&text, 4096) } });
    let url = web(&need(s, "url", "WeCom needs the robot webhook url")?)?;
    Ok(post(url, Vec::new(), &body))
}

/// A WeChat Work application message.
fn wechat(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let base = endpoint(s, "api_url", "https://qyapi.weixin.qq.com/cgi-bin")?;
    let corp = need(s, "corp_id", "WeChat needs a corp_id")?;
    let secret = need(s, "api_secret", "WeChat needs an api_secret")?;
    let token_url = Url::parse_with_params(&format!("{base}/gettoken"), [("corpid", corp), ("corpsecret", secret)])
        .map_err(|_| "The URL is not valid")?;
    let text = format!("{}\n{}", m.title, m.text);
    let mut body = json!({
        "msgtype": "text", "text": { "content": cut(&text, 2048) },
        "agentid": need(s, "agent_id", "WeChat needs an agent_id")?,
    });
    for name in ["touser", "toparty", "totag"] {
        if let Some(value) = get(s, name) {
            body[name] = json!(value);
        }
    }
    if ["touser", "toparty", "totag"].iter().all(|name| body[*name].is_null()) {
        body["touser"] = json!("@all");
    }
    Ok(Outgoing::Wechat {
        token_url: token_url.into(),
        send_url: format!("{base}/message/send"),
        body,
    })
}

fn jira(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let base = web(&need(s, "api_url", "Jira needs an api_url")?)?
        .trim_end_matches('/')
        .to_owned();
    let auth = match (get(s, "user"), get(s, "api_token").or_else(|| get(s, "password"))) {
        (Some(user), Some(secret)) => basic(&user, &secret),
        (None, Some(token)) => format!("Bearer {token}"),
        _ => return Err("Jira needs an api_token, or a user and password"),
    };
    let label = format!("zenith-{}", group_key(m.note));
    let issue = json!({ "fields": {
        "project": { "key": need(s, "project", "Jira needs a project key")? },
        "issuetype": { "name": get(s, "issue_type").unwrap_or_else(|| "Task".into()) },
        "summary": cut(&m.title, 255), "description": cut(&m.text, 30000), "labels": [label],
    } });
    Ok(Outgoing::Jira {
        base,
        auth,
        label,
        issue,
        comment: format!("{}\n{}", m.title, m.text),
        create: firing(m),
    })
}

/// The v2 API of an Alertmanager, which takes alerts rather than a message.
fn alertmanager(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let base = web(&need(s, "url", "Alertmanager needs a url")?)?;
    let alerts: Vec<Value> = m
        .note
        .alerts
        .iter()
        .map(|alert| {
            let mut body = json!({
                "labels": alert.labels, "annotations": alert.annotations,
                "startsAt": alert.starts_at, "generatorURL": alert.url,
            });
            if let Some(end) = alert.ends_at {
                body["endsAt"] = json!(end);
            }
            body
        })
        .collect();
    let headers = get(s, "basicAuthUser").map_or_else(Vec::new, |user| {
        let password = get(s, "basicAuthPassword").unwrap_or_default();
        vec![("authorization", basic(&user, &password))]
    });
    Ok(post(
        format!("{}/api/v2/alerts", base.trim_end_matches('/')),
        headers,
        &json!(alerts),
    ))
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    // Any key length is valid for HMAC.
    let mut mac = <Hmac<Sha256>>::new_from_slice(key).expect("HMAC takes any key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Amazon SNS `Publish`, signed with AWS Signature Version 4.
fn sns(s: &Settings, m: &Message, now: DateTime<Utc>) -> Result<Outgoing, &'static str> {
    let region = need(s, "region", "SNS needs a region")?;
    if !region.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err("This is not an AWS region");
    }
    let access = need(s, "access_key", "SNS needs an access_key")?;
    let secret = need(s, "secret_key", "SNS needs a secret_key")?;
    let url = endpoint(s, "api_url", &format!("https://sns.{region}.amazonaws.com"))?;
    let parsed = Url::parse(&url).map_err(|_| "The URL is not valid")?;
    let mut host = parsed.host_str().unwrap_or_default().to_owned();
    if let Some(port) = parsed.port() {
        host = format!("{host}:{port}");
    }

    let mut form = parsed.clone();
    form.query_pairs_mut()
        .clear()
        .append_pair("Action", "Publish")
        .append_pair("Version", "2010-03-31")
        .append_pair("TopicArn", &need(s, "topic_arn", "SNS needs a topic_arn")?)
        .append_pair(
            "Subject",
            cut(&m.title.replace(|c: char| !c.is_ascii() || c.is_control(), " "), 100),
        )
        .append_pair("Message", cut(&m.text, 256 << 10));
    let body = form.query().unwrap_or_default().to_owned();

    let time = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = &time[..8];
    let content_type = "application/x-www-form-urlencoded";
    let canonical = format!(
        "POST\n{}\n\ncontent-type:{content_type}\nhost:{host}\nx-amz-date:{time}\n\ncontent-type;host;x-amz-date\n{}",
        parsed.path(),
        hex::encode(Sha256::digest(&body))
    );
    let scope = format!("{date}/{region}/sns/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical))
    );
    let key = [date, &region, "sns", "aws4_request"]
        .iter()
        .fold(format!("AWS4{secret}").into_bytes(), |key, part| hmac(&key, part));
    let signature = hex::encode(hmac(&key, &to_sign));
    Ok(Outgoing::Http(Request {
        method: Method::POST,
        url,
        headers: vec![
            ("content-type", content_type.into()),
            ("x-amz-date", time),
            (
                "authorization",
                format!(
                    "AWS4-HMAC-SHA256 Credential={access}/{scope}, SignedHeaders=content-type;host;x-amz-date, Signature={signature}"
                ),
            ),
        ],
        body: body.into_bytes(),
    }))
}

fn email(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let addresses = need(s, "addresses", "Email needs addresses")?;
    let to: Vec<String> = addresses
        .split([';', ',', '\n'])
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .map(str::to_owned)
        .collect();
    if to.is_empty() || to.iter().any(|address| address.parse::<Mailbox>().is_err()) {
        return Err("An email address is not valid");
    }
    Ok(Outgoing::Mail(Mail {
        to,
        single: flag(s, "singleEmail"),
        subject: m.title.replace(['\r', '\n'], " "),
        body: format!("{}\n\n{}\n", m.text, m.note.url),
        ..Mail::default()
    }))
}

fn mqtt(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let broker = need(s, "brokerUrl", "MQTT needs a brokerUrl")?;
    let url = Url::parse(&broker).map_err(|_| "brokerUrl looks like tcp://host:1883")?;
    let tls = match url.scheme() {
        "tcp" | "mqtt" => false,
        "ssl" | "tls" | "mqtts" => true,
        _ => return Err("brokerUrl looks like tcp://host:1883"),
    };
    let topic = need(s, "topic", "MQTT needs a topic")?;
    if topic.contains(['#', '+', '\0']) || topic.len() > 1000 {
        return Err("The topic cannot hold wildcards");
    }
    let payload = match get(s, "messageFormat").as_deref() {
        Some("text") => m.text.clone().into_bytes(),
        None | Some("json") => full_json(m).to_string().into_bytes(),
        _ => return Err("messageFormat is json or text"),
    };
    Ok(Outgoing::Mqtt(Mqtt {
        host: url
            .host_str()
            .ok_or("brokerUrl has no host")?
            .trim_matches(['[', ']'])
            .to_owned(),
        port: url.port().unwrap_or(if tls { 8883 } else { 1883 }),
        tls,
        client_id: get(s, "clientId").unwrap_or_else(|| format!("zenith-{}", &group_key(m.note)[..12])),
        user: get(s, "username"),
        password: get(s, "password"),
        topic,
        payload,
    }))
}

pub fn build(kind: &str, s: &Settings, m: &Message, now: DateTime<Utc>) -> Result<Outgoing, &'static str> {
    match kind {
        "webhook" => webhook(s, m),
        "oncall" => oncall(s, m),
        "slack" => slack(s, m),
        "discord" => discord(s, m),
        "telegram" => telegram(s, m),
        "teams" => teams(s, m),
        "googlechat" => googlechat(s, m),
        "pagerduty" => pagerduty(s, m),
        "opsgenie" => opsgenie(s, m),
        "pushover" => pushover(s, m),
        "victorops" => victorops(s, m),
        "webex" => webex(s, m),
        "wecom" => wecom(s, m),
        "wechat" => wechat(s, m),
        "jira" => jira(s, m),
        "alertmanager" | "prometheus-alertmanager" => alertmanager(s, m),
        "sns" => sns(s, m, now),
        "email" => email(s, m),
        "mqtt" => mqtt(s, m),
        _ => Err("Unknown contact point type"),
    }
}

/// Whether these settings are enough for this type.
pub fn check(kind: &str, settings: &Settings) -> Result<(), &'static str> {
    let note = Notification {
        receiver: "check".into(),
        status: Status::Firing,
        group_labels: Default::default(),
        common_labels: Default::default(),
        common_annotations: Default::default(),
        alerts: Vec::new(),
        url: String::new(),
    };
    let message = Message {
        note: &note,
        title: String::new(),
        text: String::new(),
    };
    build(kind, settings, &message, Utc::now()).map(drop)
}

fn word(status: Status) -> &'static str {
    match status {
        Status::Firing => "firing",
        Status::Resolved => "resolved",
    }
}

fn pairs(labels: &super::routing::Labels) -> String {
    let pairs: Vec<String> = labels.iter().map(|(name, value)| format!("{name}={value}")).collect();
    pairs.join(", ")
}

fn default_title(note: &Notification) -> String {
    let count = note.alerts.iter().filter(|alert| alert.status == note.status).count();
    let subject = if note.group_labels.is_empty() {
        note.receiver.clone()
    } else {
        note.group_labels.values().cloned().collect::<Vec<_>>().join(" ")
    };
    format!("[{}:{count}] {subject}", word(note.status).to_uppercase())
}

fn default_text(note: &Notification) -> String {
    let one = |alert: &Alert| {
        let mut text = format!("{}: {}", word(alert.status), pairs(&alert.labels));
        for value in alert.annotations.values() {
            text += &format!("\n  {value}");
        }
        if let Some(value) = alert.value {
            text += &format!("\n  value {value}");
        }
        if !alert.url.is_empty() {
            text += &format!("\n  {}", alert.url);
        }
        text
    };
    note.alerts.iter().map(one).collect::<Vec<_>>().join("\n")
}

/// The names templates use, which are those of exported alerting files.
fn template_data(note: &Notification) -> Value {
    let alerts: Vec<Value> = note
        .alerts
        .iter()
        .map(|alert| {
            json!({
                "Status": word(alert.status), "Labels": alert.labels, "Annotations": alert.annotations,
                "StartsAt": alert.starts_at, "EndsAt": alert.ends_at, "Value": alert.value,
                "Fingerprint": alert.fingerprint, "GeneratorURL": alert.url,
            })
        })
        .collect();
    json!({
        "Receiver": note.receiver, "Status": word(note.status), "Alerts": alerts,
        "GroupLabels": note.group_labels, "CommonLabels": note.common_labels,
        "CommonAnnotations": note.common_annotations, "ExternalURL": note.url,
    })
}

/// A broken custom template falls back to the default text, an alert must still arrive.
fn message<'a>(settings: &Settings, library: &[(String, String)], note: &'a Notification) -> Message<'a> {
    let data = template_data(note);
    let custom = |names: [&str; 2], fallback: String| {
        let Some(source) = names.iter().find_map(|name| get(settings, name)) else {
            return fallback;
        };
        match templates::render_with(library, &source, &data) {
            Ok(text) => text,
            Err(problem) => format!("{fallback}\n(template not used: {problem})"),
        }
    };
    Message {
        note,
        title: custom(["title", "subject"], default_title(note)),
        text: custom(["message", "text"], default_text(note)),
    }
}

/// Sends through the guarded client. Errors never carry the URL, it can hold a credential.
async fn http_send(request: Request) -> Result<Value, String> {
    let client = http::guarded_client(&request.url).await?;
    let mut call = client.request(request.method, &request.url).timeout(TIMEOUT);
    for (name, value) in request.headers {
        call = call.header(name, value);
    }
    let failed = |error: reqwest::Error| error.without_url().to_string();
    let mut response = call.body(request.body).send().await.map_err(failed)?;
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_REPLY {
            break;
        }
    }
    if !status.is_success() {
        let text = String::from_utf8_lossy(&body);
        return Err(format!("answered {}: {}", status.as_u16(), cut(&text, 200)));
    }
    let reply: Value = serde_json::from_slice(&body).unwrap_or_default();
    // Slack, WeCom and WeChat report failures inside a successful response.
    if reply["ok"] == false || reply["errcode"].as_i64().is_some_and(|code| code != 0) {
        return Err(format!("refused the message: {}", cut(&reply.to_string(), 200)));
    }
    Ok(reply)
}

fn json_request(method: Method, url: String, auth: Option<&str>, body: Option<&Value>) -> Request {
    let mut headers = vec![("content-type", "application/json".to_owned())];
    headers.extend(auth.map(|auth| ("authorization", auth.to_owned())));
    Request {
        method,
        url,
        headers,
        body: body.map_or_else(Vec::new, |body| body.to_string().into_bytes()),
    }
}

/// Outgoing mail server, from `ZENITH_SMTP_*`.
pub struct Smtp {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub from: String,
    pub from_name: String,
    /// `mandatory` (the default), `opportunistic` or `none`.
    pub starttls: String,
}

impl Smtp {
    fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(format!("ZENITH_SMTP_{name}")).unwrap_or_default();
        let host = var("HOST");
        let (host, port) = host
            .rsplit_once(':')
            .ok_or("ZENITH_SMTP_HOST is not set to host:port")?;
        Ok(Self {
            host: host.to_owned(),
            port: port.parse().map_err(|_| "ZENITH_SMTP_HOST has no valid port")?,
            user: var("USER"),
            password: var("PASSWORD"),
            from: var("FROM_ADDRESS"),
            from_name: var("FROM_NAME"),
            starttls: var("STARTTLS_POLICY"),
        })
    }
}

/// Sends through the server that `ZENITH_SMTP_*` names.
pub async fn send_from_env(mail: Mail) -> Result<(), String> {
    send_mail(&Smtp::from_env()?, mail).await
}

pub async fn send_mail(smtp: &Smtp, mail: Mail) -> Result<(), String> {
    let parameters = || TlsParameters::new(smtp.host.clone()).map_err(|error| error.to_string());
    let tls = match smtp.starttls.to_ascii_lowercase().as_str() {
        "none" | "nostarttls" => Tls::None,
        _ if smtp.port == 465 => Tls::Wrapper(parameters()?),
        "opportunistic" | "opportunisticstarttls" => Tls::Opportunistic(parameters()?),
        _ => Tls::Required(parameters()?),
    };
    let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&smtp.host)
        .port(smtp.port)
        .tls(tls)
        .timeout(Some(TIMEOUT));
    if !smtp.user.is_empty() {
        builder = builder.credentials(Credentials::new(smtp.user.clone(), smtp.password.clone()));
    }
    let transport = builder.build();
    let address = smtp.from.parse().map_err(|_| "ZENITH_SMTP_FROM_ADDRESS is not valid")?;
    let name = (!smtp.from_name.is_empty()).then(|| smtp.from_name.clone());
    let from = Mailbox::new(name, address);
    let groups: Vec<Vec<String>> = if mail.single {
        vec![mail.to]
    } else {
        mail.to.into_iter().map(|to| vec![to]).collect()
    };
    for group in groups {
        let mut message = Mime::builder().from(from.clone()).subject(mail.subject.clone());
        if !mail.reply_to.is_empty() {
            message = message.reply_to(mail.reply_to.parse().map_err(|_| "The reply address is not valid")?);
        }
        for to in &group {
            message = message.to(to.parse().map_err(|_| "An email address is not valid")?);
        }
        let message = if mail.attachments.is_empty() {
            message.header(ContentType::TEXT_PLAIN).body(mail.body.clone())
        } else {
            let mut parts = MultiPart::mixed().singlepart(SinglePart::plain(mail.body.clone()));
            for (name, kind, content) in &mail.attachments {
                let kind = ContentType::parse(kind).map_err(|error| error.to_string())?;
                parts = parts.singlepart(Attachment::new(name.clone()).body(content.clone(), kind));
            }
            message.multipart(parts)
        };
        let message = message.map_err(|error| error.to_string())?;
        transport.send(message).await.map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// A length-prefixed MQTT string.
fn mqtt_string(out: &mut Vec<u8>, text: &[u8]) {
    out.extend_from_slice(&u16::try_from(text.len()).unwrap_or(u16::MAX).to_be_bytes());
    out.extend_from_slice(&text[..text.len().min(usize::from(u16::MAX))]);
}

fn mqtt_packet(kind: u8, body: Vec<u8>) -> Vec<u8> {
    let mut out = vec![kind];
    let mut length = body.len();
    loop {
        let byte = (length % 128) as u8;
        length /= 128;
        out.push(if length > 0 { byte | 0x80 } else { byte });
        if length == 0 {
            break;
        }
    }
    out.extend(body);
    out
}

/// MQTT 3.1.1: connect, publish once with QoS 1 so the broker confirms it, disconnect.
async fn publish(stream: impl AsyncRead + AsyncWrite + Unpin, mqtt: &Mqtt) -> Result<(), String> {
    let mut stream = stream;
    let io = |error: std::io::Error| error.to_string();
    let mut connect = Vec::new();
    mqtt_string(&mut connect, b"MQTT");
    connect.push(4);
    let mut flags = 0x02;
    if mqtt.user.is_some() {
        flags |= 0x80;
        if mqtt.password.is_some() {
            flags |= 0x40;
        }
    }
    connect.push(flags);
    connect.extend_from_slice(&[0, 30]);
    mqtt_string(&mut connect, mqtt.client_id.as_bytes());
    if let Some(user) = &mqtt.user {
        mqtt_string(&mut connect, user.as_bytes());
        if let Some(password) = &mqtt.password {
            mqtt_string(&mut connect, password.as_bytes());
        }
    }
    stream.write_all(&mqtt_packet(0x10, connect)).await.map_err(io)?;
    let mut ack = [0; 4];
    stream.read_exact(&mut ack).await.map_err(io)?;
    if ack[0] != 0x20 || ack[3] != 0 {
        return Err(format!("The broker refused the connection with code {}", ack[3]));
    }
    let mut message = Vec::new();
    mqtt_string(&mut message, mqtt.topic.as_bytes());
    message.extend_from_slice(&[0, 1]);
    message.extend_from_slice(&mqtt.payload);
    stream.write_all(&mqtt_packet(0x32, message)).await.map_err(io)?;
    stream.read_exact(&mut ack).await.map_err(io)?;
    if ack[0] != 0x40 {
        return Err("The broker did not confirm the message".into());
    }
    // The broker has confirmed. Failing to say goodbye must not make the message be sent again.
    let _ = stream.write_all(&[0xE0, 0]).await;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn mqtt_send(mqtt: Mqtt) -> Result<(), String> {
    let addrs = http::resolve(&mqtt.host, mqtt.port).await?;
    let stream = tokio::net::TcpStream::connect(&addrs[..])
        .await
        .map_err(|error| error.to_string())?;
    if !mqtt.tls {
        return publish(stream, &mqtt).await;
    }
    use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto::ring, pki_types::ServerName};
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // Named explicitly, the process has no default provider to rely on.
    #[allow(deprecated)]
    let provider = ring::default_provider();
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(mqtt.host.clone()).map_err(|error| error.to_string())?;
    let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
        .map_err(|error| error.to_string())?;
    publish(stream, &mqtt).await
}

async fn send(outgoing: Outgoing) -> Result<(), String> {
    match outgoing {
        Outgoing::Http(request) => http_send(request).await.map(drop),
        Outgoing::Wechat {
            token_url,
            send_url,
            body,
        } => {
            let reply = http_send(json_request(Method::GET, token_url, None, None)).await?;
            let token = reply["access_token"].as_str().ok_or("WeChat gave no access token")?;
            let url = Url::parse_with_params(&send_url, [("access_token", token)]).map_err(|e| e.to_string())?;
            let request = json_request(Method::POST, url.into(), None, Some(&body));
            http_send(request).await.map(drop)
        }
        Outgoing::Jira {
            base,
            auth,
            label,
            issue,
            comment,
            create,
        } => {
            // Jira Cloud replaced the older search address.
            let cloud =
                Url::parse(&base).is_ok_and(|url| url.host_str().is_some_and(|h| h.ends_with(".atlassian.net")));
            let search = if cloud { "api/3/search/jql" } else { "api/2/search" };
            let jql = format!("labels = \"{label}\" AND statusCategory != Done");
            let url = Url::parse_with_params(&format!("{base}/rest/{search}"), [("jql", &*jql), ("fields", "key")])
                .map_err(|error| error.to_string())?;
            let found = http_send(json_request(Method::GET, url.into(), Some(&auth), None)).await?;
            let request = match found["issues"][0]["key"].as_str() {
                Some(key) => json_request(
                    Method::POST,
                    format!("{base}/rest/api/2/issue/{key}/comment"),
                    Some(&auth),
                    Some(&json!({ "body": comment })),
                ),
                None if create => json_request(
                    Method::POST,
                    format!("{base}/rest/api/2/issue"),
                    Some(&auth),
                    Some(&issue),
                ),
                None => return Ok(()),
            };
            http_send(request).await.map(drop)
        }
        Outgoing::Mail(mail) => send_mail(&Smtp::from_env()?, mail).await,
        Outgoing::Mqtt(mqtt) => tokio::time::timeout(TIMEOUT, mqtt_send(mqtt))
            .await
            .map_err(|_| "The broker took too long".to_owned())?,
    }
}

/// Sends one note through one integration. One that is gone, or that asked not to hear about
/// resolved alerts, has nothing to do.
pub async fn deliver(pool: &PgPool, org_id: i64, uid: &str, note: &Notification) -> Result<(), String> {
    let database = |_: sqlx::Error| "The contact point could not be read".to_owned();
    let row: Option<Row> = sqlx::query_as(
        "SELECT uid, name, kind, settings, secrets, disable_resolve FROM contact_point
         WHERE org_id = $1 AND uid = $2",
    )
    .bind(org_id)
    .bind(uid)
    .fetch_optional(pool)
    .await
    .map_err(database)?;
    let Some(row) = row else {
        return Ok(());
    };
    if row.disable_resolve && note.status == Status::Resolved {
        return Ok(());
    }
    let library = templates::library(pool, org_id).await.map_err(database)?;
    let failed = |problem: String| format!("{} {}: {problem}", row.kind, row.uid);
    let settings = row
        .all_settings(&Key::from_env(), org_id)
        .map_err(|_| failed("Its credentials cannot be read".into()))?;
    let message = message(&settings, &library, note);
    let outgoing = build(&row.kind, &settings, &message, Utc::now()).map_err(|problem| failed(problem.to_owned()))?;
    send(outgoing).await.map_err(failed)
}

#[cfg(test)]
mod tests;
