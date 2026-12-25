//! What each receiving service refuses to do without: one test per notifier type, after the public
//! reference of the service. Dependencies: the builders. Side effects: None.

use super::*;

const HOOK: &str = "https://hooks.example/x";

fn json_of(kind: &str, settings: Value, status: Status) -> (Request, Value) {
    let (request, body) = request(kind, settings, status);
    assert_eq!(request.method, Method::POST, "{kind}");
    assert_eq!(header(&request, "content-type"), "application/json", "{kind}");
    (request, body)
}

fn text_of(value: &Value) -> &str {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| panic!("empty or not text: {value}"))
}

/// Builds with an own title and no address of the alerts.
fn titled(kind: &str, settings: Value, title: &str) -> Outgoing {
    let mut note = note(Status::Firing);
    note.url.clear();
    note.common_labels = (0..30).map(|n| (format!("label{n:02}"), "v".repeat(80))).collect();
    let message = Message {
        note: &note,
        title: title.into(),
        text: "M".into(),
        payload: None,
    };
    build(kind, settings.as_object().unwrap(), &message, Utc::now()).unwrap()
}

fn titled_body(kind: &str, settings: Value, title: &str) -> Value {
    match titled(kind, settings, title) {
        Outgoing::Http(request) => serde_json::from_slice(&request.body).unwrap(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn webhook() {
    let (_, body) = json_of("webhook", json!({ "url": HOOK }), Status::Firing);
    for field in ["receiver", "title", "message", "externalURL", "version"] {
        text_of(&body[field]);
    }
    assert_eq!(body["status"], "firing");
    assert_eq!(body["alerts"][0]["labels"]["alertname"], "Disk");
    assert!(
        body["groupLabels"].is_object() && body["commonLabels"].is_object(),
        "{body}"
    );
}

#[test]
fn oncall() {
    for (status, state) in [(Status::Firing, "alerting"), (Status::Resolved, "ok")] {
        let (_, body) = json_of("oncall", json!({ "url": HOOK }), status);
        assert_eq!(body["state"], state);
        text_of(&body["alert_uid"]);
        text_of(&body["title"]);
    }
}

#[test]
fn slack() {
    let settings = json!({ "token": "x", "recipient": "#ops" });
    let (request, body) = json_of("slack", settings, Status::Firing);
    assert_eq!(header(&request, "authorization"), "Bearer x");
    assert_eq!(body["channel"], "#ops");
    text_of(&body["attachments"][0]["fallback"]);
    text_of(&body["attachments"][0]["text"]);
}

#[test]
fn discord() {
    let (_, body) = json_of("discord", json!({ "url": HOOK }), Status::Firing);
    assert!(text_of(&body["content"]).len() <= 2000);
}

#[test]
fn telegram() {
    let settings = json!({ "bottoken": "1:ab", "chatid": "-5" });
    let (request, body) = json_of("telegram", settings, Status::Firing);
    assert_eq!(request.url, "https://api.telegram.org/bot1:ab/sendMessage");
    assert_eq!(body["chat_id"], "-5");
    assert!(text_of(&body["text"]).len() <= 4096);
}

#[test]
fn teams() {
    let (_, body) = json_of("teams", json!({ "url": HOOK }), Status::Firing);
    assert_eq!(body["type"], "message");
    let card = &body["attachments"][0];
    assert_eq!(card["contentType"], "application/vnd.microsoft.card.adaptive");
    assert_eq!(card["content"]["type"], "AdaptiveCard");
    text_of(&card["content"]["version"]);
    text_of(&card["content"]["body"][0]["text"]);
}

#[test]
fn googlechat() {
    let (_, body) = json_of("googlechat", json!({ "url": HOOK }), Status::Firing);
    text_of(&body["cardsV2"][0]["cardId"]);
    let card = &body["cardsV2"][0]["card"];
    text_of(&card["header"]["title"]);
    text_of(&card["sections"][0]["widgets"][0]["textParagraph"]["text"]);
}

#[test]
fn pagerduty() {
    let settings = json!({ "integrationKey": "k" });
    let (_, body) = json_of("pagerduty", settings.clone(), Status::Firing);
    assert_eq!(
        (&body["routing_key"], &body["event_action"]),
        (&json!("k"), &json!("trigger"))
    );
    assert!(text_of(&body["dedup_key"]).len() <= 255);
    for field in ["summary", "source", "severity"] {
        text_of(&body["payload"][field]);
    }
    text_of(&body["links"][0]["href"]);
    assert!(titled_body("pagerduty", settings, "T")["links"].is_null());
}

#[test]
fn opsgenie() {
    let settings = json!({ "apiKey": "k" });
    let (request, body) = json_of("opsgenie", settings.clone(), Status::Firing);
    assert_eq!(header(&request, "authorization"), "GenieKey k");
    assert!(text_of(&body["message"]).len() <= 130);
    assert!(text_of(&body["alias"]).len() <= 512);
    let body = titled_body("opsgenie", settings, &"T".repeat(200));
    let tags = body["tags"].as_array().unwrap();
    assert!(
        tags.len() == 20 && tags.iter().all(|tag| text_of(tag).len() <= 50),
        "{body}"
    );
    assert_eq!(text_of(&body["message"]).len(), 130);
}

#[test]
fn pushover() {
    let settings = json!({ "apiToken": "a", "userKey": "u" });
    let (_, body) = json_of("pushover", settings, Status::Firing);
    assert_eq!((&body["token"], &body["user"]), (&json!("a"), &json!("u")));
    assert!(text_of(&body["message"]).len() <= 1024);
    assert!(text_of(&body["title"]).len() <= 250);
}

#[test]
fn victorops() {
    for (status, kind) in [(Status::Firing, "CRITICAL"), (Status::Resolved, "RECOVERY")] {
        let (_, body) = json_of("victorops", json!({ "url": HOOK }), status);
        assert_eq!(body["message_type"], kind);
        text_of(&body["entity_id"]);
    }
}

#[test]
fn webex() {
    let settings = json!({ "bot_token": "b", "room_id": "r" });
    let (request, body) = json_of("webex", settings, Status::Firing);
    assert_eq!(header(&request, "authorization"), "Bearer b");
    assert_eq!(body["roomId"], "r");
    assert!(text_of(&body["markdown"]).len() <= 7439);
}

#[test]
fn wecom() {
    let (_, body) = json_of("wecom", json!({ "url": HOOK }), Status::Firing);
    assert_eq!(body["msgtype"], "markdown");
    assert!(text_of(&body["markdown"]["content"]).len() <= 4096);
    let (_, body) = json_of("wecom", json!({ "url": HOOK, "msgtype": "text" }), Status::Firing);
    assert!(text_of(&body["text"]["content"]).len() <= 2048);
}

#[test]
fn wechat() {
    let settings = json!({ "corp_id": "c", "api_secret": "s", "agent_id": "7" });
    let Outgoing::Wechat {
        token_url,
        send_url,
        body,
    } = built("wechat", settings, Status::Firing)
    else {
        panic!("wechat");
    };
    assert!(token_url.contains("corpid=c&corpsecret=s"), "{token_url}");
    assert!(send_url.ends_with("/message/send"), "{send_url}");
    assert_eq!((&body["msgtype"], &body["agentid"]), (&json!("text"), &json!("7")));
    assert_eq!(body["touser"], "@all");
    assert!(text_of(&body["text"]["content"]).len() <= 2048);
}

#[test]
fn jira() {
    let settings = json!({ "api_url": "https://x.atlassian.net", "api_token": "p", "project": "OPS",
        "labels": "on call" });
    let Outgoing::Jira { issue, label, .. } = titled("jira", settings, "one\ntwo") else {
        panic!("jira");
    };
    let fields = &issue["fields"];
    assert_eq!(fields["project"]["key"], "OPS");
    text_of(&fields["issuetype"]["name"]);
    assert_eq!(fields["summary"], "one two");
    assert_eq!(fields["labels"], json!([label, "on_call"]));
}

#[test]
fn alertmanager() {
    let (request, body) = json_of("alertmanager", json!({ "url": "http://am:9093" }), Status::Firing);
    assert_eq!(request.url, "http://am:9093/api/v2/alerts");
    assert!(
        body[0]["labels"].is_object() && body[0]["annotations"].is_object(),
        "{body}"
    );
    assert!(DateTime::parse_from_rfc3339(text_of(&body[0]["startsAt"])).is_ok());
    assert!(body[0].get("endsAt").is_none(), "{body}");
}

#[test]
fn sns() {
    let settings = json!({ "region": "eu-west-1", "access_key": "a", "secret_key": "s", "topic_arn": "arn:x" });
    let Outgoing::Http(request) = titled("sns", settings, "é Disk") else {
        panic!("sns");
    };
    let form = String::from_utf8(request.body.clone()).unwrap();
    let parsed = Url::parse(&format!("http://x/?{form}")).unwrap();
    let fields: std::collections::HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    assert_eq!(fields["Action"], "Publish");
    assert_eq!(fields["TopicArn"], "arn:x");
    assert_eq!(fields["Subject"], "Disk");
    assert_eq!(fields["Message"], "M");
}

#[test]
fn email() {
    let Outgoing::Mail(mail) = built("email", json!({ "addresses": "a@example.com" }), Status::Firing) else {
        panic!("email");
    };
    assert_eq!(mail.to.len(), 1);
    assert_eq!(mail.subject, "T");
}

#[test]
fn mqtt() {
    let settings = json!({ "brokerUrl": "tcp://broker", "topic": "a/b" });
    let Outgoing::Mqtt(mqtt) = built("mqtt", settings, Status::Firing) else {
        panic!("mqtt");
    };
    assert_eq!((mqtt.port, mqtt.qos, mqtt.topic.as_str()), (1883, 1, "a/b"));
    assert!(!mqtt.client_id.is_empty());
    let payload: Value = serde_json::from_slice(&mqtt.payload).unwrap();
    text_of(&payload["message"]);
}
