//! Delivery: each integration turns its settings and a message into one request, `deliver` sends
//! it. Written from the public API documentation of each service.

use crate::data::egress::Outgoing as _;
use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac as _};
use lettre::{
    AsyncSmtpTransport, AsyncTransport as _, Message as Mime, Tokio1Executor,
    message::{Attachment, Mailbox, MultiPart, SinglePart, header::ContentType},
    transport::smtp::{
        authentication::Credentials,
        client::{Identity, Tls, TlsParameters},
        extension::ClientId,
    },
};
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

use super::{
    contact_points::Row,
    notification::{Alert, Image, Notification, Status},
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
    /// The body a webhook's `payload.template` made of the notification.
    pub payload: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
    /// Headers named by the settings.
    pub extra: Vec<(String, String)>,
    pub tls: http::Tls,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            method: Method::POST,
            url: String::new(),
            headers: Vec::new(),
            body: Vec::new(),
            extra: Vec::new(),
            tls: http::Tls::default(),
        }
    }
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
    /// The same text as a page, empty for plain mail.
    pub html: String,
    /// A PNG the page shows as `cid:alert`, empty for none.
    pub picture: Vec<u8>,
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
    /// 0 sends without waiting, 1 waits for the broker to confirm.
    pub qos: u8,
    pub retain: bool,
    pub certificates: http::Tls,
}

#[derive(Debug)]
// Built once per notification and sent at once, the size of the variants does not matter.
#[allow(clippy::large_enum_variant)]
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
        /// The transition taken when the alerts resolve.
        resolve: Option<String>,
        /// The transition that opens a finished issue again instead of creating one.
        reopen: Option<String>,
    },
    /// Fetches a token with client credentials, then sends.
    OAuth {
        token: Request,
        then: Request,
    },
    /// Takes on a role and publishes to SNS with its temporary credentials.
    AssumeRole {
        sts: Request,
        region: String,
        url: String,
        form: String,
    },
    Mail(Mail),
    Mqtt(Mqtt),
}

/// The settings of each type that are credentials.
pub fn secret_settings(kind: &str) -> &'static [&'static str] {
    match kind {
        "webhook" => &[
            "password",
            "authorization_credentials",
            "hmacConfig.secret",
            "tlsConfig.clientKey",
            "oauth2.client_secret",
            "oauth2.tls_config.clientKey",
        ],
        "oncall" => &["password", "authorization_credentials"],
        "slack" => &["url", "token"],
        "discord" | "teams" | "googlechat" | "victorops" => &["url"],
        "telegram" => &["bottoken"],
        "pagerduty" => &["integrationKey"],
        "opsgenie" => &["apiKey"],
        "pushover" => &["apiToken", "userKey"],
        "webex" => &["bot_token"],
        "wecom" => &["url", "secret"],
        "wechat" => &["api_secret"],
        "jira" => &["password", "api_token"],
        "alertmanager" | "prometheus-alertmanager" => &["basicAuthPassword"],
        "sns" => &["access_key", "secret_key"],
        "mqtt" => &["password", "tlsConfig.clientKey"],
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
        ..Request::default()
    })
}

/// A form with one PNG file, for the services that take the picture itself.
fn upload(url: String, fields: &Value, file: &str, png: &[u8]) -> Outgoing {
    let boundary = hex::encode(&Sha256::digest(png)[..16]);
    let mut body = Vec::new();
    for (name, value) in fields.as_object().into_iter().flatten() {
        let value = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
        let part = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n");
        body.extend_from_slice(part.as_bytes());
    }
    let head = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{file}\"; filename=\"panel.png\"\r\n\
         Content-Type: image/png\r\n\r\n"
    );
    body.extend_from_slice(head.as_bytes());
    body.extend_from_slice(png);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Outgoing::Http(Request {
        method: Method::POST,
        url,
        headers: vec![("content-type", format!("multipart/form-data; boundary={boundary}"))],
        body,
        ..Request::default()
    })
}

/// The address of the uploaded picture, for services that only take a link.
fn picture_url<'a>(message: &Message<'a>) -> Option<&'a str> {
    message.note.image.as_ref()?.url.as_deref()
}

/// Copies the settings that are set under the names the service uses.
fn copy(settings: &Settings, body: &mut Value, names: &[(&str, &str)]) {
    for (setting, field) in names {
        if let Some(value) = get(settings, setting) {
            body[*field] = json!(value);
        }
    }
}

/// A setting that is a list, or a text separated by commas.
fn list(settings: &Settings, name: &str) -> Vec<String> {
    match settings.get(name) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        _ => get(settings, name)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
    }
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

fn webhook(s: &Settings, m: &Message, now: DateTime<Utc>) -> Result<Outgoing, &'static str> {
    let method = match get(s, "httpMethod").as_deref() {
        None | Some("POST") => Method::POST,
        Some("PUT") => Method::PUT,
        _ => return Err("httpMethod is POST or PUT"),
    };
    let mut headers = authorization(s);
    let oauth = s.get("oauth2").filter(|oauth| oauth.is_object());
    if oauth.is_some() && !headers.is_empty() {
        return Err("Use either oauth2 or another authorization");
    }
    headers.push(("content-type", "application/json".into()));
    let mut body = full_json(m);
    let most = get(s, "maxAlerts").and_then(|most| most.parse::<usize>().ok());
    if let (Some(most @ 1..), Some(alerts)) = (most, body["alerts"].as_array_mut()) {
        let cut = alerts.len().saturating_sub(most);
        alerts.truncate(most);
        body["truncatedAlerts"] = json!(cut);
    }
    let body = m.payload.clone().unwrap_or_else(|| body.to_string());

    let mut extra = Vec::new();
    for (name, value) in s.get("headers").and_then(Value::as_object).into_iter().flatten() {
        let value = value.as_str().ok_or("Header values are text")?;
        if ["host", "content-length", "content-type", "authorization"].contains(&&*name.to_ascii_lowercase()) {
            return Err("headers cannot replace Host, Content-Length, Content-Type or Authorization");
        }
        extra.push((name.clone(), value.to_owned()));
    }
    if let Some(secret) = get(s, "hmacConfig.secret") {
        let config = &s.get("hmacConfig").cloned().unwrap_or_default();
        let named = |name: &str| config[name].as_str().filter(|name| !name.is_empty()).map(str::to_owned);
        let signed = match named("timestampHeader") {
            Some(header) => {
                let time = now.timestamp().to_string();
                extra.push((header, time.clone()));
                format!("{time}:{body}")
            }
            None => body.clone(),
        };
        let header = named("header").unwrap_or_else(|| "X-Grafana-Alerting-Signature".into());
        extra.push((header, hex::encode(hmac(secret.as_bytes(), &signed))));
    }

    let request = Request {
        method,
        url: web(&need(s, "url", "A webhook needs a url")?)?,
        headers,
        body: body.into_bytes(),
        extra,
        tls: certificates(s.get("tlsConfig"), get(s, "tlsConfig.clientKey"))?,
    };
    let Some(oauth) = oauth else {
        return Ok(Outgoing::Http(request));
    };
    Ok(Outgoing::OAuth {
        token: token_request(s, oauth)?,
        then: request,
    })
}

/// A `tlsConfig` object and the client key that is stored sealed next to it.
fn certificates(config: Option<&Value>, key: Option<String>) -> Result<http::Tls, &'static str> {
    let config = config.cloned().unwrap_or_default();
    let pem = |name: &str| config[name].as_str().filter(|pem| !pem.is_empty());
    let identity = match (pem("clientCertificate"), key) {
        (Some(certificate), Some(key)) => Some(format!("{certificate}\n{key}")),
        (None, None) => None,
        _ => return Err("A client certificate needs both clientCertificate and clientKey"),
    };
    Ok(http::Tls {
        skip_verify: config["insecureSkipVerify"] == true,
        ca: pem("caCertificate").map(str::to_owned),
        identity,
        server_name: None,
        proxy: None,
    })
}

/// The `proxy_config` of an OAuth 2 token request.
fn proxy(config: &Value) -> Result<Option<http::Proxy>, &'static str> {
    let from_environment = config["proxy_from_environment"] == true;
    let url = config["proxy_url"].as_str().unwrap_or_default();
    if url.is_empty() && !from_environment {
        return Ok(None);
    }
    if !url.is_empty() {
        let parsed = Url::parse(url).map_err(|_| "The proxy address is not valid")?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("A proxy address cannot hold a password");
        }
        web(url)?;
    }
    let mut headers = Vec::new();
    for (name, value) in config["proxy_connect_header"].as_object().into_iter().flatten() {
        // One value, or a list of them.
        let values = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
        for value in values {
            let value = value.as_str().ok_or("Proxy header values are text")?;
            headers.push((name.clone(), value.to_owned()));
        }
    }
    Ok(Some(http::Proxy {
        url: url.to_owned(),
        no_proxy: config["no_proxy"].as_str().unwrap_or_default().to_owned(),
        from_environment,
        headers,
    }))
}

/// The OAuth 2 client credentials grant.
fn token_request(s: &Settings, oauth: &Value) -> Result<Request, &'static str> {
    let text = |name: &str| oauth[name].as_str().filter(|value| !value.is_empty());
    let id = text("client_id").ok_or("oauth2 needs a client_id")?;
    let secret = get(s, "oauth2.client_secret").ok_or("oauth2 needs a client_secret")?;
    let url = web(text("token_url").ok_or("oauth2 needs a token_url")?)?;
    let mut form = Url::parse(&url).map_err(|_| "The URL is not valid")?;
    {
        let mut pairs = form.query_pairs_mut();
        pairs.clear().append_pair("grant_type", "client_credentials");
        let scopes = list(oauth.as_object().ok_or("oauth2 is an object")?, "scopes");
        if !scopes.is_empty() {
            pairs.append_pair("scope", &scopes.join(" "));
        }
        for (name, value) in oauth["endpoint_params"].as_object().into_iter().flatten() {
            pairs.append_pair(name, value.as_str().ok_or("endpoint_params are text")?);
        }
    }
    let body = form.query().unwrap_or_default().to_owned().into_bytes();
    Ok(Request {
        url,
        headers: vec![
            ("content-type", "application/x-www-form-urlencoded".into()),
            ("authorization", basic(id, &secret)),
            ("accept", "application/json".into()),
        ],
        body,
        tls: http::Tls {
            proxy: proxy(&oauth["proxy_config"])?,
            ..certificates(oauth.get("tls_config"), get(s, "oauth2.tls_config.clientKey"))?
        },
        ..Request::default()
    })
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
    let color = get(s, "color").unwrap_or_else(|| if firing(m) { "#d63232".into() } else { "#2e9e5b".into() });
    let mut card = json!({ "color": color, "title": m.title, "text": m.text, "fallback": m.title });
    if !m.note.url.is_empty() {
        card["title_link"] = json!(m.note.url);
    }
    if let Some(url) = picture_url(m) {
        card["image_url"] = json!(url);
    }
    let mut mentions: Vec<String> = Vec::new();
    match get(s, "mentionChannel").as_deref() {
        None => {}
        Some(who @ ("here" | "channel")) => mentions.push(format!("<!{who}>")),
        Some(_) => return Err("mentionChannel is here or channel"),
    }
    mentions.extend(list(s, "mentionUsers").iter().map(|id| format!("<@{id}>")));
    mentions.extend(list(s, "mentionGroups").iter().map(|id| format!("<!subteam^{id}>")));
    let mut body = json!({ "attachments": [card] });
    if !mentions.is_empty() {
        body["text"] = json!(mentions.join(" "));
    }
    copy(
        s,
        &mut body,
        &[
            ("username", "username"),
            ("icon_emoji", "icon_emoji"),
            ("icon_url", "icon_url"),
            ("recipient", "channel"),
        ],
    );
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
    copy(s, &mut body, &[("username", "username"), ("avatar_url", "avatar_url")]);
    // The webhook has its own name, this keeps it.
    if flag(s, "use_discord_username") {
        body.as_object_mut().map(|body| body.remove("username"));
    }
    let url = web(&need(s, "url", "Discord needs a webhook url")?)?;
    match &m.note.image {
        Some(Image { url: Some(link), .. }) => body["embeds"] = json!([{ "image": { "url": link } }]),
        Some(Image { png, url: None }) => return Ok(upload(url, &json!({ "payload_json": body }), "files[0]", png)),
        None => {}
    }
    Ok(post(url, Vec::new(), &body))
}

fn telegram(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let token = need(s, "bottoken", "Telegram needs a bottoken")?;
    if !token.chars().all(|c| c.is_ascii_alphanumeric() || ":_-".contains(c)) {
        return Err("This is not a bot token");
    }
    let text = format!("{}\n{}", m.title, m.text);
    let mut body = json!({ "chat_id": need(s, "chatid", "Telegram needs a chatid")?, "text": cut(&text, 4096) });
    copy(
        s,
        &mut body,
        &[("message_thread_id", "message_thread_id"), ("parse_mode", "parse_mode")],
    );
    for (setting, field) in [
        ("disable_notifications", "disable_notification"),
        ("protect_content", "protect_content"),
        ("disable_web_page_preview", "disable_web_page_preview"),
    ] {
        if flag(s, setting) {
            body[field] = json!(true);
        }
    }
    let base = endpoint(s, "apiUrl", "https://api.telegram.org")?;
    if let Some(image) = &m.note.image {
        // A photo carries its words as a caption, which is shorter than a message.
        if let Some(fields) = body.as_object_mut() {
            fields.remove("text");
            fields.remove("disable_web_page_preview");
        }
        body["caption"] = json!(cut(&text, 1024));
        return Ok(upload(
            format!("{base}/bot{token}/sendPhoto"),
            &body,
            "photo",
            &image.png,
        ));
    }
    Ok(post(format!("{base}/bot{token}/sendMessage"), Vec::new(), &body))
}

/// An Adaptive Card for a Teams workflow webhook.
fn teams(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let block = |text: &str| json!({ "type": "TextBlock", "text": text, "wrap": true });
    let mut title = block(&m.title);
    title["weight"] = json!("Bolder");
    let mut blocks = vec![title];
    if let Some(section) = get(s, "sectiontitle") {
        let mut section = block(&section);
        section["weight"] = json!("Bolder");
        blocks.push(section);
    }
    blocks.push(block(&m.text));
    if let Some(url) = picture_url(m) {
        blocks.push(json!({ "type": "Image", "url": url, "altText": "The panel of the alert" }));
    }
    let mut card = json!({ "type": "AdaptiveCard", "version": "1.4", "body": blocks });
    if !m.note.url.is_empty() {
        card["actions"] = json!([{ "type": "Action.OpenUrl", "title": "Alerts", "url": m.note.url }]);
    }
    let body = json!({ "type": "message", "attachments": [{
        "contentType": "application/vnd.microsoft.card.adaptive", "content": card,
    }] });
    let url = web(&need(s, "url", "Teams needs a webhook url")?)?;
    Ok(post(url, Vec::new(), &body))
}

/// Text for a page or a card: markup characters are escaped, line breaks stay.
fn markup(text: &str) -> String {
    let escaped = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    escaped.replace('"', "&quot;").replace('\n', "<br>")
}

/// A card of an incoming webhook.
fn googlechat(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let url = web(&need(s, "url", "Google Chat needs a webhook url")?)?;
    let mut widgets = vec![json!({ "textParagraph": { "text": markup(cut(&m.text, 4000)) } })];
    if let Some(picture) = m.note.image.as_ref().and_then(|image| image.url.as_ref()) {
        widgets.push(json!({ "image": { "imageUrl": picture, "altText": "Alert panel" } }));
    }
    if !m.note.url.is_empty() {
        let open = json!({ "openLink": { "url": m.note.url } });
        widgets.push(json!({ "buttonList": { "buttons": [{ "text": "Open alerts", "onClick": open }] } }));
    }
    let card = json!({ "header": { "title": m.title }, "sections": [{ "widgets": widgets }] });
    // The plain text is what a notification on a phone shows.
    let body = json!({ "text": cut(&m.title, 4000), "cardsV2": [{ "cardId": "alert", "card": card }] });
    Ok(post(url, Vec::new(), &body))
}

/// PagerDuty Events API v2.
fn pagerduty(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let severity = get(s, "severity").unwrap_or_else(|| "critical".into());
    if !["critical", "error", "warning", "info"].contains(&severity.as_str()) {
        return Err("severity is critical, error, warning or info");
    }
    let mut body = json!({
        "routing_key": need(s, "integrationKey", "PagerDuty needs an integrationKey")?,
        "event_action": if firing(m) { "trigger" } else { "resolve" },
        "dedup_key": group_key(m.note),
        "payload": {
            "summary": cut(&m.title, 1024), "severity": severity,
            "source": get(s, "source").unwrap_or_else(|| "zenith".into()),
            "custom_details": { "message": m.text, "labels": m.note.common_labels },
        },
    });
    // A link without an address is refused.
    if !m.note.url.is_empty() {
        body["links"] = json!([{ "href": m.note.url, "text": "Alerts" }]);
    }
    copy(s, &mut body, &[("client", "client"), ("client_url", "client_url")]);
    let payload = &mut body["payload"];
    copy(
        s,
        payload,
        &[("class", "class"), ("component", "component"), ("group", "group")],
    );
    if let Some(summary) = get(s, "summary") {
        payload["summary"] = json!(cut(&summary, 1024));
    }
    for (name, value) in s.get("details").and_then(Value::as_object).into_iter().flatten() {
        payload["custom_details"][name] = value.clone();
    }
    let url = endpoint(s, "url", "https://events.pagerduty.com/v2/enqueue")?;
    Ok(post(url, Vec::new(), &body))
}

fn opsgenie(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let key = need(s, "apiKey", "Opsgenie needs an apiKey")?;
    let base = endpoint(s, "apiUrl", "https://api.opsgenie.com/v2/alerts")?;
    let headers = vec![("authorization", format!("GenieKey {key}"))];
    let alias = group_key(m.note);
    if !firing(m) {
        // Without autoClose the alert stays open and only learns that it resolved.
        let close = settings_allow(s, "autoClose");
        let (action, note) = if close {
            ("close", None)
        } else {
            ("notes", Some("Resolved"))
        };
        let url = format!("{base}/{alias}/{action}?identifierType=alias");
        let mut body = json!({ "source": "zenith" });
        if let Some(note) = note {
            body["note"] = json!(note);
        }
        return Ok(post(url, headers, &body));
    }
    let mut body = json!({
        "message": cut(&m.title, 130), "alias": alias, "description": cut(&m.text, 15000), "source": "zenith",
    });
    let labels = &m.note.common_labels;
    let send_as = get(s, "sendTagsAs").unwrap_or_else(|| "tags".into());
    if !["tags", "details", "both"].contains(&send_as.as_str()) {
        return Err("sendTagsAs is tags, details or both");
    }
    if send_as != "details" {
        // Opsgenie takes 20 tags of 50 characters.
        let tags: Vec<String> = labels
            .iter()
            .map(|(name, value)| format!("{name}:{value}").chars().take(50).collect())
            .take(20)
            .collect();
        body["tags"] = json!(tags);
    }
    if send_as != "tags" {
        body["details"] = json!(labels);
    }
    if settings_allow(s, "overridePriority")
        && let Some(priority) = labels.get("og_priority")
        && matches!(priority.as_str(), "P1" | "P2" | "P3" | "P4" | "P5")
    {
        body["priority"] = json!(priority);
    }
    if let Some(responders) = s.get("responders").filter(|responders| responders.is_array()) {
        body["responders"] = responders.clone();
    }
    Ok(post(base, headers, &body))
}

/// A switch that is on unless the settings turn it off.
fn settings_allow(settings: &Settings, name: &str) -> bool {
    !matches!(settings.get(name), Some(Value::Bool(false))) && get(settings, name).as_deref() != Some("false")
}

fn pushover(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let mut body = json!({
        "token": need(s, "apiToken", "Pushover needs an apiToken")?,
        "user": need(s, "userKey", "Pushover needs a userKey")?,
        "title": cut(&m.title, 250), "message": cut(&m.text, 1024), "url": m.note.url,
    });
    copy(
        s,
        &mut body,
        &[("device", "device"), ("retry", "retry"), ("expire", "expire")],
    );
    let (priority, sound) = if firing(m) {
        ("priority", "sound")
    } else {
        ("okPriority", "okSound")
    };
    copy(s, &mut body, &[(priority, "priority"), (sound, "sound")]);
    if flag(s, "html") {
        body["html"] = json!(1);
    }
    let url = endpoint(s, "apiUrl", "https://api.pushover.net/1/messages.json")?;
    if let Some(image) = &m.note.image {
        return Ok(upload(url, &body, "attachment", &image.png));
    }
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
    let body = match get(s, "msgtype").as_deref() {
        None | Some("markdown") => json!({ "msgtype": "markdown", "markdown": { "content": cut(&text, 4096) } }),
        // Only plain text can mention people.
        Some("text") => json!({ "msgtype": "text", "text": {
            "content": cut(&format!("{}\n{}", m.title, m.text), 2048),
            "mentioned_list": list(s, "mentioned_list"),
            "mentioned_mobile_list": list(s, "mentioned_mobile_list"),
        } }),
        _ => return Err("msgtype is markdown or text"),
    };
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
    let kind = get(s, "msgtype").unwrap_or_else(|| "text".into());
    if kind != "text" && kind != "markdown" {
        return Err("msgtype is text or markdown");
    }
    let mut body = json!({
        "msgtype": kind, kind.as_str(): { "content": cut(&text, 2048) },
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
    let mut issue = json!({ "fields": {
        "project": { "key": need(s, "project", "Jira needs a project key")? },
        "issuetype": { "name": get(s, "issue_type").unwrap_or_else(|| "Task".into()) },
        "summary": cut(&m.title.replace(['\r', '\n'], " "), 255), "description": cut(&m.text, 30000),
    } });
    let fields = &mut issue["fields"];
    let mut labels = vec![label.clone()];
    // Jira labels cannot hold spaces.
    labels.extend(
        list(s, "labels")
            .iter()
            .map(|label| label.split_whitespace().collect::<Vec<_>>().join("_")),
    );
    fields["labels"] = json!(labels);
    if let Some(priority) = get(s, "priority") {
        fields["priority"] = json!({ "name": priority });
    }
    let components: Vec<Value> = list(s, "components")
        .iter()
        .map(|name| json!({ "name": name }))
        .collect();
    if !components.is_empty() {
        fields["components"] = json!(components);
    }
    for (name, value) in s.get("fields").and_then(Value::as_object).into_iter().flatten() {
        fields[name] = value.clone();
    }
    Ok(Outgoing::Jira {
        base,
        auth,
        label,
        issue,
        comment: format!("{}\n{}", m.title, m.text),
        create: firing(m),
        resolve: get(s, "resolve_transition"),
        reopen: get(s, "reopen_transition"),
    })
}

/// The alerts as the v2 API of an Alertmanager takes them.
pub fn postable(note: &Notification) -> Vec<Value> {
    note.alerts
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
        .collect()
}

/// The v2 API of an Alertmanager, which takes alerts rather than a message.
fn alertmanager(s: &Settings, m: &Message) -> Result<Outgoing, &'static str> {
    let base = web(&need(s, "url", "Alertmanager needs a url")?)?;
    let alerts = postable(m.note);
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
    let targets: Vec<(&str, String)> = [
        ("topic_arn", "TopicArn"),
        ("target_arn", "TargetArn"),
        ("phone_number", "PhoneNumber"),
    ]
    .into_iter()
    .filter_map(|(setting, field)| Some((field, get(s, setting)?)))
    .collect();
    let [target] = targets.as_slice() else {
        return Err("SNS needs one of topic_arn, target_arn or phone_number");
    };

    let mut form = parsed.clone();
    form.query_pairs_mut()
        .clear()
        .append_pair("Action", "Publish")
        .append_pair("Version", "2010-03-31")
        .append_pair(target.0, &target.1)
        .append_pair(
            "Subject",
            // ASCII that does not begin with a space.
            cut(
                m.title
                    .replace(|c: char| !c.is_ascii() || c.is_control(), " ")
                    .trim_start(),
                100,
            ),
        )
        .append_pair("Message", cut(&m.text, 256 << 10));
    let attributes = s.get("attributes").and_then(Value::as_object).into_iter().flatten();
    for (number, (name, value)) in (1..).zip(attributes) {
        let value = value.as_str().ok_or("Message attributes are text")?;
        let entry = format!("MessageAttributes.entry.{number}");
        form.query_pairs_mut()
            .append_pair(&format!("{entry}.Name"), name)
            .append_pair(&format!("{entry}.Value.DataType"), "String")
            .append_pair(&format!("{entry}.Value.StringValue"), value);
    }
    let form = form.query().unwrap_or_default().to_owned();

    let Some(role) = get(s, "role_arn") else {
        let keys = Keys {
            access: &access,
            secret: &secret,
            session: None,
        };
        return Ok(Outgoing::Http(signed("sns", &region, &url, form, &keys, now)?));
    };
    let sts_url = endpoint(s, "sts_url", &format!("https://sts.{region}.amazonaws.com"))?;
    let mut ask = Url::parse(&sts_url).map_err(|_| "The URL is not valid")?;
    ask.query_pairs_mut()
        .clear()
        .append_pair("Action", "AssumeRole")
        .append_pair("Version", "2011-06-15")
        .append_pair("RoleArn", &role)
        .append_pair("RoleSessionName", "zenith");
    if let Some(external) = get(s, "external_id") {
        ask.query_pairs_mut().append_pair("ExternalId", &external);
    }
    let ask = ask.query().unwrap_or_default().to_owned();
    let keys = Keys {
        access: &access,
        secret: &secret,
        session: None,
    };
    Ok(Outgoing::AssumeRole {
        sts: signed("sts", &region, &sts_url, ask, &keys, now)?,
        region,
        url,
        form,
    })
}

struct Keys<'a> {
    access: &'a str,
    secret: &'a str,
    /// The token of temporary credentials.
    session: Option<&'a str>,
}

/// A form post to an AWS service, signed with Signature Version 4.
fn signed(
    service: &str,
    region: &str,
    url: &str,
    body: String,
    keys: &Keys,
    now: DateTime<Utc>,
) -> Result<Request, &'static str> {
    let parsed = Url::parse(url).map_err(|_| "The URL is not valid")?;
    let mut host = parsed.host_str().unwrap_or_default().to_owned();
    if let Some(port) = parsed.port() {
        host = format!("{host}:{port}");
    }
    let time = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = &time[..8];
    let content_type = "application/x-www-form-urlencoded";
    let mut canonical_headers = format!("content-type:{content_type}\nhost:{host}\nx-amz-date:{time}\n");
    let mut names = "content-type;host;x-amz-date".to_owned();
    if let Some(session) = keys.session {
        canonical_headers += &format!("x-amz-security-token:{session}\n");
        names += ";x-amz-security-token";
    }
    let canonical = format!(
        "POST\n{}\n\n{canonical_headers}\n{names}\n{}",
        parsed.path(),
        hex::encode(Sha256::digest(&body))
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical))
    );
    let key = [date, region, service, "aws4_request"]
        .iter()
        .fold(format!("AWS4{}", keys.secret).into_bytes(), |key, part| {
            hmac(&key, part)
        });
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={}",
        keys.access,
        hex::encode(hmac(&key, &to_sign))
    );
    let mut headers = vec![("content-type", content_type.into()), ("x-amz-date", time)];
    if let Some(session) = keys.session {
        headers.push(("x-amz-security-token", session.to_owned()));
    }
    headers.push(("authorization", authorization));
    Ok(Request {
        url: url.to_owned(),
        headers,
        body: body.into_bytes(),
        ..Request::default()
    })
}

/// The text of an element of an AWS reply.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let after = xml.split_once(&format!("<{name}>"))?.1;
    Some(after.split_once(&format!("</{name}>"))?.0.trim())
}

/// The HTML form of an alert mail.
fn page(m: &Message) -> String {
    let pattern = std::env::var("ZENITH_EMAILS_TEMPLATES_PATTERN").unwrap_or_default();
    own_page(m, &pattern).unwrap_or_else(|| built_page(m))
}

/// The page from `ng_alert_notification.html` in the folder of `emails.templates_pattern`, with
/// `.Title`, `.Message`, `.AlertPageUrl` and `.ImageSrc`. Nothing when there is no usable file.
fn own_page(m: &Message, pattern: &str) -> Option<String> {
    let folder = std::path::Path::new(pattern)
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())?;
    let text = std::fs::read_to_string(folder.join("ng_alert_notification.html")).ok()?;
    let image = m
        .note
        .image
        .as_ref()
        .map(|image| image.url.as_deref().unwrap_or("cid:alert"));
    let data = json!({ "Title": markup(&m.title), "Message": markup(&m.text),
        "AlertPageUrl": markup(&m.note.url), "ImageSrc": markup(image.unwrap_or_default()) });
    super::templates::render(&text, &data)
        .inspect_err(|_| tracing::warn!("the mail template could not be filled, the built-in page is sent"))
        .ok()
}

fn built_page(m: &Message) -> String {
    let mut page = format!("<h2>{}</h2><p>{}</p>", markup(&m.title), markup(&m.text));
    if let Some(image) = &m.note.image {
        let source = image.url.as_deref().unwrap_or("cid:alert");
        page += &format!(
            "<p><img src=\"{}\" alt=\"Alert panel\" style=\"max-width:100%\"></p>",
            markup(source)
        );
    }
    if !m.note.url.is_empty() {
        page += &format!("<p><a href=\"{}\">Open alerts</a></p>", markup(&m.note.url));
    }
    page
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
        html: page(m),
        picture: m
            .note
            .image
            .as_ref()
            .filter(|image| image.url.is_none())
            .map(|image| image.png.clone())
            .unwrap_or_default(),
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
        qos: match get(s, "qos").as_deref() {
            Some("0") => 0,
            None | Some("1") => 1,
            _ => return Err("qos is 0 or 1"),
        },
        retain: flag(s, "retain"),
        certificates: certificates(s.get("tlsConfig"), get(s, "tlsConfig.clientKey"))?,
    }))
}

pub fn build(kind: &str, s: &Settings, m: &Message, now: DateTime<Utc>) -> Result<Outgoing, &'static str> {
    match kind {
        "webhook" => webhook(s, m, now),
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
        image: None,
    };
    let message = Message {
        note: &note,
        title: String::new(),
        text: String::new(),
        payload: None,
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
pub(super) fn template_data(note: &Notification) -> Value {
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
    let custom = |names: &[&str], fallback: String| {
        let Some(source) = names.iter().find_map(|name| get(settings, name)) else {
            return fallback;
        };
        match templates::render_with(library, &source, &data) {
            Ok(text) => text,
            Err(problem) => format!("{fallback}\n(template not used: {problem})"),
        }
    };
    let template = settings.get("payload").and_then(|payload| payload["template"].as_str());
    let payload = template.filter(|source| !source.is_empty()).and_then(|source| {
        let mut data = data.clone();
        data["Vars"] = settings["payload"]["vars"].clone();
        // A broken template leaves the usual body, an alert must still arrive.
        templates::render_with(library, source, &data).ok()
    });
    Message {
        payload,
        note,
        title: custom(&["title", "subject"], default_title(note)),
        text: custom(&["message", "text", "description"], default_text(note)),
    }
}

/// Sends through the guarded client. Errors never carry the URL, it can hold a credential.
async fn http_text(request: Request) -> Result<Vec<u8>, String> {
    let client = http::guarded_client_with(&request.url, &request.tls).await?;
    let mut call = client.request(request.method, &request.url).timeout(TIMEOUT);
    for (name, value) in request.headers {
        call = call.header(name, value);
    }
    for (name, value) in request.extra {
        call = call.header(name, value);
    }
    let failed = |error: reqwest::Error| error.without_url().to_string();
    let mut response = call.body(request.body).send_cleaned().await.map_err(failed)?;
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
    Ok(body)
}

async fn http_send(request: Request) -> Result<Value, String> {
    let body = http_text(request).await?;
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
        ..Request::default()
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
    /// Accept any certificate, for a relay with a self-signed one.
    pub skip_verify: bool,
    /// The name given in EHLO, the machine's own when empty.
    pub ehlo_identity: String,
    /// PEM files of a certificate to show the server, both empty for none.
    pub cert_file: String,
    pub key_file: String,
}

impl Smtp {
    fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(format!("ZENITH_SMTP_{name}")).unwrap_or_default();
        if var("ENABLED") == "false" {
            return Err("Mail is turned off by ZENITH_SMTP_ENABLED".into());
        }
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
            skip_verify: var("SKIP_VERIFY") == "true",
            ehlo_identity: var("EHLO_IDENTITY"),
            cert_file: var("CERT_FILE"),
            key_file: var("KEY_FILE"),
        })
    }
}

/// Sends through the server that `ZENITH_SMTP_*` names.
pub async fn send_from_env(mail: Mail) -> Result<(), String> {
    let smtp = Smtp::from_env()?;
    let start = std::time::SystemTime::now();
    let sent = send_mail(&smtp, mail).await;
    crate::obs::mail(start, sent.is_ok());
    sent
}

/// Drops the page when `emails.content_types` allows plain text only. Plain text always goes,
/// so a mail program that shows no pages still has something to show.
fn limit(mail: &mut Mail, types: Option<&str>) {
    if types.is_some_and(|types| !types.contains("text/html")) {
        mail.html.clear();
        mail.picture.clear();
    }
}

/// Plain text and page as alternatives, with the picture the page refers to.
fn content(mail: &Mail) -> Result<MultiPart, String> {
    let text = MultiPart::alternative().singlepart(SinglePart::plain(mail.body.clone()));
    if mail.picture.is_empty() {
        return Ok(text.singlepart(SinglePart::html(mail.html.clone())));
    }
    let png = ContentType::parse("image/png").map_err(|error| error.to_string())?;
    let shown = Attachment::new_inline("alert".to_owned()).body(mail.picture.clone(), png);
    Ok(text.multipart(
        MultiPart::related()
            .singlepart(SinglePart::html(mail.html.clone()))
            .singlepart(shown),
    ))
}

pub async fn send_mail(smtp: &Smtp, mut mail: Mail) -> Result<(), String> {
    limit(&mut mail, std::env::var("ZENITH_EMAILS_CONTENT_TYPES").ok().as_deref());
    let identity = match (smtp.cert_file.as_str(), smtp.key_file.as_str()) {
        ("", "") => None,
        (cert, key) => {
            let read = |path: &str| std::fs::read(path).map_err(|error| format!("The mail certificate: {error}"));
            Some(Identity::from_pem(&read(cert)?, &read(key)?).map_err(|error| error.to_string())?)
        }
    };
    let parameters = || {
        let mut builder = TlsParameters::builder(smtp.host.clone()).dangerous_accept_invalid_certs(smtp.skip_verify);
        if let Some(identity) = identity.clone() {
            builder = builder.identify_with(identity);
        }
        builder.build().map_err(|error| error.to_string())
    };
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
    if !smtp.ehlo_identity.is_empty() {
        builder = builder.hello_name(ClientId::Domain(smtp.ehlo_identity.clone()));
    }
    if !smtp.user.is_empty() {
        builder = builder.credentials(Credentials::new(smtp.user.clone(), smtp.password.clone()));
    }
    let transport = builder.build();
    let address = smtp.from.parse().map_err(|_| "ZENITH_SMTP_FROM_ADDRESS is not valid")?;
    let name = (!smtp.from_name.is_empty()).then(|| smtp.from_name.clone());
    let from = Mailbox::new(name, address);
    let to = std::mem::take(&mut mail.to);
    let groups: Vec<Vec<String>> = if mail.single {
        vec![to]
    } else {
        to.into_iter().map(|to| vec![to]).collect()
    };
    for group in groups {
        let mut message = Mime::builder().from(from.clone()).subject(mail.subject.clone());
        if !mail.reply_to.is_empty() {
            message = message.reply_to(mail.reply_to.parse().map_err(|_| "The reply address is not valid")?);
        }
        for to in &group {
            message = message.to(to.parse().map_err(|_| "An email address is not valid")?);
        }
        let message = if mail.attachments.is_empty() && mail.html.is_empty() {
            message.header(ContentType::TEXT_PLAIN).body(mail.body.clone())
        } else if mail.attachments.is_empty() {
            message.multipart(content(&mail)?)
        } else {
            let mut parts = if mail.html.is_empty() {
                MultiPart::mixed().singlepart(SinglePart::plain(mail.body.clone()))
            } else {
                MultiPart::mixed().multipart(content(&mail)?)
            };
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
    if mqtt.qos > 0 {
        // The packet id, the only one of this connection.
        message.extend_from_slice(&[0, 1]);
    }
    message.extend_from_slice(&mqtt.payload);
    let kind = 0x30 | (mqtt.qos << 1) | u8::from(mqtt.retain);
    stream.write_all(&mqtt_packet(kind, message)).await.map_err(io)?;
    if mqtt.qos > 0 {
        stream.read_exact(&mut ack).await.map_err(io)?;
        if ack[0] != 0x40 {
            return Err("The broker did not confirm the message".into());
        }
    }
    // The broker has confirmed. Failing to say goodbye must not make the message be sent again.
    let _ = stream.write_all(&[0xE0, 0]).await;
    let _ = stream.shutdown().await;
    Ok(())
}

/// Trusts the usual authorities plus the configured one, and presents the client certificate.
fn broker_tls(tls: &http::Tls) -> Result<tokio_rustls::rustls::ClientConfig, String> {
    use tokio_rustls::rustls::{
        ClientConfig, RootCertStore,
        crypto::ring,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _},
    };
    let certificates = |pem: &str| {
        let found: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(pem.as_bytes()).collect();
        found
            .ok()
            .filter(|found| !found.is_empty())
            .ok_or("A certificate is not valid PEM")
    };
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    if let Some(ca) = &tls.ca {
        for certificate in certificates(ca)? {
            roots.add(certificate).map_err(|error| error.to_string())?;
        }
    }
    // Named explicitly, the process has no default provider to rely on.
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?;
    let builder = if tls.skip_verify {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
    } else {
        builder.with_root_certificates(roots)
    };
    let Some(identity) = &tls.identity else {
        return Ok(builder.with_no_client_auth());
    };
    let key = PrivateKeyDer::from_pem_slice(identity.as_bytes()).map_err(|_| "The client key is not valid PEM")?;
    builder
        .with_client_auth_cert(certificates(identity)?, key)
        .map_err(|error| error.to_string())
}

/// For `insecureSkipVerify`: any certificate is taken, the handshake signatures are still checked.
#[derive(Debug)]
struct AnyCertificate(Arc<tokio_rustls::rustls::crypto::CryptoProvider>);

mod any_certificate {
    use tokio_rustls::rustls::{
        DigitallySignedStruct, Error, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::{verify_tls12_signature, verify_tls13_signature},
        pki_types::{CertificateDer, ServerName, UnixTime},
    };

    impl ServerCertVerifier for super::AnyCertificate {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            certificate: &CertificateDer<'_>,
            signature: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            verify_tls12_signature(
                message,
                certificate,
                signature,
                &self.0.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            certificate: &CertificateDer<'_>,
            signature: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            verify_tls13_signature(
                message,
                certificate,
                signature,
                &self.0.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }
}

async fn mqtt_send(mqtt: Mqtt) -> Result<(), String> {
    let addrs = http::resolve(&mqtt.host, mqtt.port).await?;
    let stream = tokio::net::TcpStream::connect(&addrs[..])
        .await
        .map_err(|error| error.to_string())?;
    if !mqtt.tls {
        return publish(stream, &mqtt).await;
    }
    use tokio_rustls::rustls::pki_types::ServerName;
    let config = broker_tls(&mqtt.certificates)?;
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
            resolve,
            reopen,
        } => {
            // Jira Cloud replaced the older search address.
            let cloud =
                Url::parse(&base).is_ok_and(|url| url.host_str().is_some_and(|h| h.ends_with(".atlassian.net")));
            let search = if cloud { "api/3/search/jql" } else { "api/2/search" };
            let find = async |category: &str| {
                let jql = format!("labels = \"{label}\" AND statusCategory {category} Done");
                let query = [("jql", &*jql), ("fields", "key")];
                let url = Url::parse_with_params(&format!("{base}/rest/{search}"), query)
                    .map_err(|error| error.to_string())?;
                let found = http_send(json_request(Method::GET, url.into(), Some(&auth), None)).await?;
                Ok::<_, String>(found["issues"][0]["key"].as_str().map(str::to_owned))
            };
            let post = async |path: String, body: Value| {
                let url = format!("{base}/rest/api/2/{path}");
                http_send(json_request(Method::POST, url, Some(&auth), Some(&body)))
                    .await
                    .map(drop)
            };
            let transition = async |key: &str, name: &str| {
                let url = format!("{base}/rest/api/2/issue/{key}/transitions");
                let offered = http_send(json_request(Method::GET, url, Some(&auth), None)).await?;
                let id = offered["transitions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|one| {
                        one["name"]
                            .as_str()
                            .is_some_and(|found| found.eq_ignore_ascii_case(name))
                    })
                    .map(|one| one["id"].clone())
                    .ok_or_else(|| format!("The issue {key} has no transition named {name}"))?;
                post(
                    format!("issue/{key}/transitions"),
                    json!({ "transition": { "id": id } }),
                )
                .await
            };
            let note = json!({ "body": comment });
            if let Some(key) = find("!=").await? {
                // The transition goes first: a failed one is tried again, and would repeat the comment.
                if let Some(name) = resolve.filter(|_| !create) {
                    transition(&key, &name).await?;
                }
                return post(format!("issue/{key}/comment"), note).await;
            }
            if !create {
                return Ok(());
            }
            if let Some(name) = reopen
                && let Some(key) = find("=").await?
            {
                transition(&key, &name).await?;
                return post(format!("issue/{key}/comment"), note).await;
            }
            post("issue".into(), issue).await
        }
        Outgoing::OAuth { token, mut then } => {
            let reply = http_send(token).await?;
            let token = reply["access_token"]
                .as_str()
                .ok_or("The token server gave no access token")?;
            then.headers.push(("authorization", format!("Bearer {token}")));
            http_send(then).await.map(drop)
        }
        Outgoing::AssumeRole { sts, region, url, form } => {
            let reply = String::from_utf8_lossy(&http_text(sts).await?).into_owned();
            let value = |name| element(&reply, name).ok_or_else(|| format!("The role gave no {name}"));
            let keys = Keys {
                access: value("AccessKeyId")?,
                secret: value("SecretAccessKey")?,
                session: Some(value("SessionToken")?),
            };
            http_send(signed("sns", &region, &url, form, &keys, Utc::now())?)
                .await
                .map(drop)
        }
        Outgoing::Mail(mail) => send_mail(&Smtp::from_env()?, mail).await,
        Outgoing::Mqtt(mqtt) => tokio::time::timeout(TIMEOUT, mqtt_send(mqtt))
            .await
            .map_err(|_| "The broker took too long".to_owned())?,
    }
}

/// With `unified_alerting.limit_email_to_org_members`, alert mail never leaves the org's members.
async fn members_only(pool: &PgPool, org_id: i64, mail: &mut Mail) -> Result<(), sqlx::Error> {
    let members: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT array(SELECT lower(a.email) FROM org_member m JOIN account a ON a.id = m.account_id
             WHERE m.org_id = $1)
         FROM server_setting WHERE key = 'unified_alerting.limit_email_to_org_members' AND value = 'true'",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await?;
    if let Some(members) = members {
        mail.to.retain(|to| members.contains(&to.to_lowercase()));
    }
    Ok(())
}

const TEMPLATE_OUTPUT_BYTES: i64 = 10 << 20;

/// Cuts what the templates made to `most` bytes, 0 for no limit.
fn truncate(message: &mut Message, most: i64) {
    let Ok(most @ 1..) = usize::try_from(most) else {
        return;
    };
    for text in [&mut message.title, &mut message.text]
        .into_iter()
        .chain(&mut message.payload)
    {
        let kept = cut(text, most).len();
        text.truncate(kept);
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
    let failed = |problem: String| format!("{} {}: {problem}", row.kind, row.uid);
    let settings = row
        .all_settings(&Key::from_env(), org_id)
        .map_err(|_| failed("Its credentials cannot be read".into()))?;
    attempt(pool, org_id, &row.kind, &settings, note).await.map_err(failed)
}

/// Sends once with these settings, whether they are stored or not.
pub async fn attempt(
    pool: &PgPool,
    org_id: i64,
    kind: &str,
    settings: &Settings,
    note: &Notification,
) -> Result<(), String> {
    let database = |_: sqlx::Error| "The settings could not be read".to_owned();
    let library = templates::library(pool, org_id).await.map_err(database)?;
    let mut message = message(settings, &library, note);
    let limits = super::settings::Settings::load(pool).await.map_err(database)?;
    let most = limits.number("unified_alerting.alertmanager_max_template_output_bytes");
    truncate(&mut message, most.unwrap_or(TEMPLATE_OUTPUT_BYTES));
    let mut outgoing = build(kind, settings, &message, Utc::now()).map_err(str::to_owned)?;
    if let Outgoing::Mail(mail) = &mut outgoing {
        members_only(pool, org_id, mail).await.map_err(database)?;
        if mail.to.is_empty() {
            return Err("None of the addresses belongs to a member of the org".into());
        }
    }
    send(outgoing).await
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod content_types {
    use super::*;

    #[test]
    fn plain_only_drops_the_page() {
        let mut mail = Mail {
            body: "text".into(),
            html: "<p>page</p>".into(),
            ..Default::default()
        };
        limit(&mut mail, Some("text/html, text/plain"));
        assert!(!mail.html.is_empty());
        limit(&mut mail, Some("text/plain"));
        assert_eq!((mail.body.as_str(), mail.html.as_str()), ("text", ""));
    }
}
