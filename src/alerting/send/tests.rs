use axum::{Router, extract::Request as Incoming, http::StatusCode};
use std::sync::Mutex;
use tokio::{io::AsyncBufReadExt as _, net::TcpListener};

use super::*;
use crate::tests::call;

mod contract;

fn note(status: Status) -> Notification {
    let labels: super::super::routing::Labels = [("alertname".to_owned(), "Disk".to_owned())].into();
    Notification {
        receiver: "ops".into(),
        status,
        group_labels: labels.clone(),
        common_labels: labels.clone(),
        common_annotations: Default::default(),
        alerts: vec![Alert {
            status,
            labels,
            annotations: [("summary".to_owned(), "almost full".to_owned())].into(),
            starts_at: "2026-12-24T07:00:00Z".parse().unwrap(),
            ends_at: None,
            value: Some(93.0),
            fingerprint: "f1".into(),
            url: "https://z/rule".into(),
        }],
        url: "https://z/alerts".into(),
        image: None,
    }
}

fn built(kind: &str, settings: Value, status: Status) -> Outgoing {
    let note = note(status);
    let message = Message {
        note: &note,
        title: "T".into(),
        text: "M".into(),
        payload: None,
    };
    let now = "2026-12-24T07:00:00Z".parse().unwrap();
    build(kind, settings.as_object().unwrap(), &message, now).unwrap_or_else(|e| panic!("{kind}: {e}"))
}

fn request(kind: &str, settings: Value, status: Status) -> (Request, Value) {
    match built(kind, settings, status) {
        Outgoing::Http(request) => {
            let body = serde_json::from_slice(&request.body).unwrap_or_default();
            (request, body)
        }
        other => panic!("{kind}: {other:?}"),
    }
}

fn header<'a>(request: &'a Request, name: &str) -> &'a str {
    request.headers.iter().find(|(n, _)| *n == name).map_or("", |(_, v)| v)
}

#[test]
fn every_http_integration_builds_its_documented_request() {
    let url = "https://hooks.example/x";
    let group = group_key(&note(Status::Firing));
    #[rustfmt::skip]
    let table = [
        ("webhook", json!({ "url": url }), url, "/alerts/0/labels/alertname", "Disk"),
        ("oncall", json!({ "url": url }), url, "/state", "alerting"),
        ("slack", json!({ "url": url }), url, "/attachments/0/title", "T"),
        ("slack", json!({ "token": "x", "recipient": "#ops" }), "https://slack.com/api/chat.postMessage", "/channel", "#ops"),
        ("discord", json!({ "url": url }), url, "/content", "**T**\nM"),
        ("telegram", json!({ "bottoken": "1:ab", "chatid": -5 }), "https://api.telegram.org/bot1:ab/sendMessage", "/chat_id", "-5"),
        ("teams", json!({ "url": url }), url, "/attachments/0/content/body/0/text", "T"),
        ("googlechat", json!({ "url": url }), url, "/cardsV2/0/card/header/title", "T"),
        ("pagerduty", json!({ "integrationKey": "k" }), "https://events.pagerduty.com/v2/enqueue", "/event_action", "trigger"),
        ("opsgenie", json!({ "apiKey": "k" }), "https://api.opsgenie.com/v2/alerts", "/message", "T"),
        ("pushover", json!({ "apiToken": "a", "userKey": "u" }), "https://api.pushover.net/1/messages.json", "/user", "u"),
        ("victorops", json!({ "url": url }), url, "/message_type", "CRITICAL"),
        ("webex", json!({ "bot_token": "b", "room_id": "r" }), "https://webexapis.com/v1/messages", "/roomId", "r"),
        ("wecom", json!({ "url": url }), url, "/msgtype", "markdown"),
        ("alertmanager", json!({ "url": "http://am:9093/" }), "http://am:9093/api/v2/alerts", "/0/generatorURL", "https://z/rule"),
    ];
    for (kind, settings, url, pointer, expected) in table {
        let (request, body) = request(kind, settings, Status::Firing);
        assert_eq!((request.url.as_str(), &request.method), (url, &Method::POST), "{kind}");
        assert_eq!(body.pointer(pointer), Some(&json!(expected)), "{kind}: {body}");
    }

    let (pd, body) = request("pagerduty", json!({ "integrationKey": "k" }), Status::Resolved);
    assert_eq!(
        (body["event_action"].as_str(), body["dedup_key"].as_str()),
        (Some("resolve"), Some(&*group))
    );
    assert_eq!(header(&pd, "content-type"), "application/json");
    let (og, _) = request("opsgenie", json!({ "apiKey": "k" }), Status::Resolved);
    assert_eq!(
        og.url,
        format!("https://api.opsgenie.com/v2/alerts/{group}/close?identifierType=alias")
    );
    assert_eq!(header(&og, "authorization"), "GenieKey k");
    let auth = json!({ "url": url, "username": "u", "password": "p", "httpMethod": "PUT" });
    let (hook, _) = request("webhook", auth, Status::Firing);
    assert_eq!(
        (header(&hook, "authorization"), &hook.method),
        ("Basic dTpw", &Method::PUT)
    );
}

#[test]
fn sns_requests_are_signed() {
    let settings = json!({ "region": "eu-west-1", "access_key": "AKID", "secret_key": "SECRET", "topic_arn": "arn:aws:sns:eu-west-1:1:ops" });
    let (request, _) = request("sns", settings, Status::Firing);
    assert_eq!(
        String::from_utf8_lossy(&request.body),
        "Action=Publish&Version=2010-03-31&TopicArn=arn%3Aaws%3Asns%3Aeu-west-1%3A1%3Aops&Subject=T&Message=M"
    );
    // Computed independently with Python's hmac module.
    assert_eq!(
        header(&request, "authorization"),
        "AWS4-HMAC-SHA256 Credential=AKID/20261224/eu-west-1/sns/aws4_request, \
         SignedHeaders=content-type;host;x-amz-date, \
         Signature=335ee6f6cb6f6f21f0c3c564fbef2dd96e8fd23f231a5098de160ef8affbbbf5"
    );
}

#[test]
fn the_other_integrations_build_what_they_need() {
    let wechat = json!({ "corp_id": "c", "api_secret": "s&s", "agent_id": "7" });
    let Outgoing::Wechat { token_url, body, .. } = built("wechat", wechat, Status::Firing) else {
        panic!("wechat");
    };
    assert!(token_url.ends_with("gettoken?corpid=c&corpsecret=s%26s"), "{token_url}");
    assert_eq!(body["touser"], "@all");
    let jira = json!({ "api_url": "https://x.atlassian.net", "user": "u", "api_token": "p", "project": "OPS" });
    let Outgoing::Jira {
        issue, create, label, ..
    } = built("jira", jira, Status::Resolved)
    else {
        panic!("jira");
    };
    assert!(!create);
    assert_eq!(
        (&issue["fields"]["project"]["key"], &issue["fields"]["labels"][0]),
        (&json!("OPS"), &json!(label))
    );
    let email = json!({ "addresses": "a@example.com; b@example.com", "singleEmail": true });
    let Outgoing::Mail(mail) = built("email", email, Status::Firing) else {
        panic!("email");
    };
    assert_eq!((mail.to.len(), mail.single, mail.subject.as_str()), (2, true, "T"));
    let mqtt = json!({ "brokerUrl": "ssl://broker", "topic": "a/b", "messageFormat": "text" });
    let Outgoing::Mqtt(mqtt) = built("mqtt", mqtt, Status::Firing) else {
        panic!("mqtt");
    };
    assert_eq!((mqtt.port, mqtt.tls, mqtt.payload), (8883, true, b"M".to_vec()));
    for (kind, bad) in [
        ("email", json!({ "addresses": "nobody" })),
        ("mqtt", json!({ "brokerUrl": "tcp://b", "topic": "a/#" })),
        ("webhook", json!({ "url": "file:///etc/passwd" })),
        ("telegram", json!({ "bottoken": "../x", "chatid": "1" })),
    ] {
        assert!(check(kind, bad.as_object().unwrap()).is_err(), "{kind}");
    }
}

#[tokio::test]
async fn mail_reaches_an_smtp_server() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let (mut seen, mut data) = (String::new(), false);
        write.write_all(b"220 stub\r\n").await.unwrap();
        while let Ok(Some(line)) = lines.next_line().await {
            seen += &line;
            seen += "\n";
            let reply: &[u8] = match (data, line.as_str()) {
                (true, ".") => {
                    data = false;
                    b"250 ok\r\n"
                }
                (true, _) => continue,
                (false, "DATA") => {
                    data = true;
                    b"354 go\r\n"
                }
                (false, "QUIT") => b"221 bye\r\n",
                _ => b"250 ok\r\n",
            };
            if write.write_all(reply).await.is_err() {
                break;
            }
            if seen.contains("\n.\n") {
                break;
            }
        }
        seen
    });
    let smtp = Smtp {
        host: "127.0.0.1".into(),
        port,
        user: String::new(),
        password: String::new(),
        from: "zenith@example.com".into(),
        from_name: "Zenith".into(),
        starttls: "none".into(),
        skip_verify: false,
        ehlo_identity: "zenith.example".into(),
        cert_file: String::new(),
        key_file: String::new(),
    };
    let mail = Mail {
        to: vec!["a@example.com".into()],
        single: false,
        subject: "Disk".into(),
        body: "almost full".into(),
        ..Mail::default()
    };
    send_mail(&smtp, mail).await.unwrap();
    let seen = server.await.unwrap();
    assert!(
        seen.contains("EHLO zenith.example")
            && seen.contains("RCPT TO:<a@example.com>")
            && seen.contains("Subject: Disk"),
        "{seen}"
    );
}

#[tokio::test]
async fn mqtt_publishes_once_and_waits_for_the_broker() {
    let (client, mut broker) = tokio::io::duplex(1024);
    let server = tokio::spawn(async move {
        let mut connect = [0; 2];
        broker.read_exact(&mut connect).await.unwrap();
        let mut rest = vec![0; usize::from(connect[1])];
        broker.read_exact(&mut rest).await.unwrap();
        broker.write_all(&[0x20, 2, 0, 0]).await.unwrap();
        let mut head = [0; 2];
        broker.read_exact(&mut head).await.unwrap();
        let mut publish = vec![0; usize::from(head[1])];
        broker.read_exact(&mut publish).await.unwrap();
        broker.write_all(&[0x40, 2, 0, 1]).await.unwrap();
        (connect[0], head[0], publish)
    });
    let mqtt = Mqtt {
        qos: 1,
        retain: false,
        certificates: Default::default(),
        host: "b".into(),
        port: 1883,
        tls: false,
        client_id: "z".into(),
        user: Some("u".into()),
        password: Some("p".into()),
        topic: "a/b".into(),
        payload: b"hi".to_vec(),
    };
    publish(client, &mqtt).await.unwrap();
    let (connect, publish, body) = server.await.unwrap();
    assert_eq!((connect, publish), (0x10, 0x32));
    assert_eq!(body, b"\x00\x03a/b\x00\x01hi");
}

/// A server that records each request body with its path. `/fail` answers 500.
async fn stub() -> (String, Arc<Mutex<Vec<(String, String)>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let app = Router::new().fallback(move |request: Incoming| {
        let log = log.clone();
        async move {
            let path = request.uri().path().to_owned();
            let body = axum::body::to_bytes(request.into_body(), 1 << 20).await.unwrap();
            log.lock()
                .unwrap()
                .push((path.clone(), String::from_utf8_lossy(&body).into_owned()));
            if path == "/fail" {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::OK
            }
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, seen)
}

#[sqlx::test]
async fn deliver_sends_through_one_integration(pool: PgPool) {
    const ADMIN: Option<&str> = Some("superadmin");
    let (url, seen) = stub().await;
    let body = json!({ "template": "{{ define \"mine\" }}{{ .Status }} {{ len .Alerts }}{{ end }}" });
    let path = "/api/v1/provisioning/templates/mine";
    assert_eq!(call(&pool, "PUT", path, ADMIN, Some(body)).await.0, 202);
    for (uid, path, quiet) in [
        ("good", "/ok", false),
        ("bad", "/fail", false),
        ("quiet", "/quiet", true),
    ] {
        let body = json!({ "uid": uid, "name": "ops", "type": "webhook", "disableResolveMessage": quiet,
            "settings": { "url": format!("{url}{path}"), "message": "{{ template \"mine\" . }}" } });
        let path = "/api/v1/provisioning/contact-points";
        assert_eq!(call(&pool, "POST", path, ADMIN, Some(body)).await.0, 202);
    }
    let org: i64 = sqlx::query_scalar("SELECT org_id FROM contact_point LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    let taken = |seen: &Mutex<Vec<(String, String)>>| seen.lock().unwrap().drain(..).collect::<Vec<_>>();

    assert_eq!(deliver(&pool, org, "good", &note(Status::Firing)).await, Ok(()));
    let sent = taken(&seen);
    assert_eq!((sent.len(), sent[0].0.as_str()), (1, "/ok"));
    assert!(sent[0].1.contains("\"message\":\"firing 1\""), "{}", sent[0].1);

    let error = deliver(&pool, org, "bad", &note(Status::Firing)).await.unwrap_err();
    assert!(error.starts_with("webhook bad: answered 500"), "{error}");
    assert!(!error.contains(&url), "{error}");
    assert_eq!(taken(&seen).len(), 1);

    assert_eq!(deliver(&pool, org, "quiet", &note(Status::Resolved)).await, Ok(()));
    assert_eq!(deliver(&pool, org, "gone", &note(Status::Firing)).await, Ok(()));
    assert_eq!(deliver(&pool, org + 1, "good", &note(Status::Firing)).await, Ok(()));
    assert!(taken(&seen).is_empty());
}

#[test]
fn the_options_of_each_integration_reach_its_request() {
    let url = "https://hooks.example/x";
    let slack = json!({ "url": url, "mentionChannel": "here", "mentionUsers": "U1, U2", "mentionGroups": "G" });
    let (_, body) = request("slack", slack, Status::Resolved);
    assert_eq!(body["text"], "<!here> <@U1> <@U2> <!subteam^G>");
    assert_eq!(body["attachments"][0]["color"], "#2e9e5b");

    let telegram = json!({ "bottoken": "1:a", "chatid": "1", "disable_notifications": true, "protect_content": true });
    let (_, body) = request("telegram", telegram, Status::Firing);
    assert_eq!(
        (&body["disable_notification"], &body["protect_content"]),
        (&json!(true), &json!(true))
    );

    let pager = json!({ "integrationKey": "k", "class": "c", "component": "d", "group": "g",
        "client": "z", "summary": "S", "details": { "team": "ops" } });
    let (_, body) = request("pagerduty", pager, Status::Firing);
    assert_eq!(body["client"], "z");
    assert_eq!(
        (&body["payload"]["group"], &body["payload"]["summary"]),
        (&json!("g"), &json!("S"))
    );
    assert_eq!(body["payload"]["custom_details"]["team"], "ops");

    let genie = json!({ "apiKey": "k", "sendTagsAs": "both", "responders": [{ "type": "team", "name": "ops" }] });
    let (_, body) = request("opsgenie", genie, Status::Firing);
    assert_eq!(body["tags"], json!(["alertname:Disk"]));
    assert_eq!(body["details"]["alertname"], "Disk");
    assert_eq!(body["responders"][0]["name"], "ops");
    let (kept, body) = request(
        "opsgenie",
        json!({ "apiKey": "k", "autoClose": false }),
        Status::Resolved,
    );
    assert!(kept.url.ends_with("/notes?identifierType=alias"), "{}", kept.url);
    assert_eq!(body["note"], "Resolved");

    let push = json!({ "apiToken": "a", "userKey": "u", "priority": 2, "okPriority": 0, "html": true });
    let (_, body) = request("pushover", push, Status::Resolved);
    assert_eq!((&body["priority"], &body["html"]), (&json!("0"), &json!(1)));

    let jira = json!({ "api_url": "https://j.example", "api_token": "p", "project": "OPS",
        "priority": "High", "labels": ["a"], "components": "db", "fields": { "customfield_1": 7 } });
    let Outgoing::Jira { issue, .. } = built("jira", jira, Status::Firing) else {
        panic!("jira");
    };
    let fields = &issue["fields"];
    assert_eq!(
        (&fields["priority"]["name"], &fields["labels"][1]),
        (&json!("High"), &json!("a"))
    );
    assert_eq!(
        (&fields["components"][0]["name"], &fields["customfield_1"]),
        (&json!("db"), &json!(7))
    );

    let wecom = json!({ "url": url, "msgtype": "text", "mentioned_list": "@all" });
    let (_, body) = request("wecom", wecom, Status::Firing);
    assert_eq!(body["text"]["mentioned_list"], json!(["@all"]));

    let sns = json!({ "region": "eu-west-1", "access_key": "A", "secret_key": "S", "topic_arn": "t",
        "attributes": { "team": "ops" } });
    let (request_, _) = request("sns", sns, Status::Firing);
    assert!(String::from_utf8_lossy(&request_.body).contains("MessageAttributes.entry.1.Value.StringValue=ops"));
}

#[test]
fn a_webhook_can_be_signed_shortened_and_use_its_own_tls() {
    let settings = json!({
        "url": "https://hooks.example/x", "maxAlerts": 1, "headers": { "X-Team": "ops" },
        "hmacConfig": { "timestampHeader": "X-Time" }, "hmacConfig.secret": "k",
        "tlsConfig": { "insecureSkipVerify": true, "caCertificate": "CA", "clientCertificate": "CERT" },
        "tlsConfig.clientKey": "KEY"
    });
    let (request, body) = request("webhook", settings, Status::Firing);
    assert_eq!(body["truncatedAlerts"], 0);
    assert_eq!(request.extra[0], ("X-Team".into(), "ops".into()));
    let time = "1798095600";
    assert_eq!(request.extra[1], ("X-Time".into(), time.into()));
    let signed = format!("{time}:{}", String::from_utf8_lossy(&request.body));
    assert_eq!(
        request.extra[2],
        ("X-Grafana-Alerting-Signature".into(), hex::encode(hmac(b"k", &signed)))
    );
    assert!(request.tls.skip_verify);
    assert_eq!(request.tls.identity.as_deref(), Some("CERT\nKEY"));

    for bad in [
        json!({ "url": "https://h", "headers": { "Authorization": "x" } }),
        json!({ "url": "https://h", "tlsConfig": { "clientCertificate": "CERT" } }),
    ] {
        assert!(check("webhook", bad.as_object().unwrap()).is_err(), "{bad}");
    }
}

#[test]
fn pictures_are_attached_or_linked() {
    let built = |kind: &str, settings: Value, url: Option<&str>| {
        let mut note = note(Status::Firing);
        note.image = Some(super::super::notification::Image {
            png: b"PNGDATA".to_vec(),
            url: url.map(str::to_owned),
        });
        let message = Message {
            note: &note,
            title: "T".into(),
            text: "M".into(),
            payload: None,
        };
        let now = "2026-12-24T07:00:00Z".parse().unwrap();
        match build(kind, settings.as_object().unwrap(), &message, now).unwrap() {
            Outgoing::Http(request) => (request.url, String::from_utf8(request.body).unwrap()),
            other => panic!("{kind}: {other:?}"),
        }
    };
    let hook = json!({ "url": "https://hooks.example/x" });
    let link = Some("https://img.example/a.png");
    for kind in ["slack", "teams", "discord"] {
        let (_, body) = built(kind, hook.clone(), link);
        assert!(body.contains("https://img.example/a.png"), "{kind}: {body}");
    }
    assert!(!built("webhook", hook.clone(), link).1.contains("PNGDATA"));
    let telegram = json!({ "bottoken": "1:ab", "chatid": -5 });
    let (url, body) = built("telegram", telegram, None);
    assert!(url.ends_with("/sendPhoto") && body.contains("name=\"caption\"") && body.contains("PNGDATA"));
    let pushover = json!({ "apiToken": "a", "userKey": "u" });
    assert!(built("pushover", pushover, None).1.contains("name=\"attachment\""));
    assert!(built("discord", hook, None).1.contains("name=\"files[0]\""));
}

/// A server that answers each path with its text and remembers what was asked.
async fn stand_in(replies: &'static [(&'static str, &'static str)]) -> (String, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    let app = Router::new().fallback(move |request: Incoming| {
        let log = log.clone();
        async move {
            let (head, body) = request.into_parts();
            let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
            let target = head.uri.to_string();
            let auth = head.headers.get("authorization").and_then(|value| value.to_str().ok());
            let line = format!(
                "{} {target} {} {}",
                head.method,
                auth.unwrap_or_default(),
                String::from_utf8_lossy(&body)
            );
            log.lock().unwrap().push(line);
            let found = replies.iter().find(|(part, _)| target.contains(part));
            (StatusCode::OK, found.map_or("{}", |(_, reply)| reply))
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, asked)
}

fn settings(value: Value) -> Settings {
    value.as_object().cloned().unwrap()
}

async fn sent(kind: &str, value: Value, status: Status) -> Result<(), String> {
    let note = note(status);
    let library = Vec::new();
    let settings = settings(value);
    let message = message(&settings, &library, &note);
    send(build(kind, &settings, &message, Utc::now()).map_err(str::to_owned)?).await
}

#[tokio::test]
async fn a_webhook_sends_its_own_payload_with_a_client_credentials_token() {
    let (url, asked) = stand_in(&[("/token", r#"{"access_token":"t0k"}"#)]).await;
    let value = json!({
        "url": format!("{url}/hook"),
        "payload": { "template": "{{ .Status }} for {{ .Vars.team }}", "vars": { "team": "ops" } },
        "oauth2": { "client_id": "id", "token_url": format!("{url}/token"), "scopes": ["a", "b"] },
        "oauth2.client_secret": "s"
    });
    sent("webhook", value, Status::Firing).await.unwrap();
    let asked = asked.lock().unwrap();
    assert_eq!(
        asked[0],
        "POST /token Basic aWQ6cw== grant_type=client_credentials&scope=a+b"
    );
    assert_eq!(asked[1], "POST /hook Bearer t0k firing for ops");
}

#[tokio::test]
async fn jira_resolves_and_reopens_by_transition_name() {
    let (open, asked) = stand_in(&[
        ("statusCategory+%21%3D", r#"{"issues":[{"key":"OPS-1"}]}"#),
        ("/transitions", r#"{"transitions":[{"id":"31","name":"Done"}]}"#),
    ])
    .await;
    let value = |url: &str| {
        json!({ "api_url": url, "api_token": "p", "project": "OPS",
            "resolve_transition": "done", "reopen_transition": "Done" })
    };
    sent("jira", value(&open), Status::Resolved).await.unwrap();
    let asked = asked.lock().unwrap().clone();
    let [.., moved, noted] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    assert!(moved.starts_with("POST /rest/api/2/issue/OPS-1/transitions"), "{moved}");
    assert!(moved.ends_with(r#"{"transition":{"id":"31"}}"#), "{moved}");
    // Last, so that trying a failed transition again does not repeat the comment.
    assert!(noted.starts_with("POST /rest/api/2/issue/OPS-1/comment"), "{noted}");

    let (done, asked) = stand_in(&[
        ("statusCategory+%21%3D", r#"{"issues":[]}"#),
        ("statusCategory+%3D", r#"{"issues":[{"key":"OPS-2"}]}"#),
        ("/transitions", r#"{"transitions":[{"id":"11","name":"Done"}]}"#),
    ])
    .await;
    sent("jira", value(&done), Status::Firing).await.unwrap();
    let asked = asked.lock().unwrap();
    assert!(
        asked
            .iter()
            .any(|line| line.starts_with("POST /rest/api/2/issue/OPS-2/transitions")),
        "{asked:?}"
    );
    assert!(
        !asked.iter().any(|line| line.starts_with("POST /rest/api/2/issue ")),
        "{asked:?}"
    );
}

#[tokio::test]
async fn sns_publishes_with_the_credentials_of_an_assumed_role() {
    const ROLE: &str = "<AssumeRoleResponse><AccessKeyId>TEMP</AccessKeyId>\
        <SecretAccessKey>s2</SecretAccessKey><SessionToken>tok</SessionToken></AssumeRoleResponse>";
    let (url, asked) = stand_in(&[("/sts", ROLE)]).await;
    let value = json!({ "region": "eu-west-1", "access_key": "AKID", "secret_key": "S",
        "phone_number": "+620000", "role_arn": "arn:aws:iam::1:role/r",
        "api_url": format!("{url}/sns"), "sts_url": format!("{url}/sts") });
    sent("sns", value, Status::Firing).await.unwrap();
    let asked = asked.lock().unwrap();
    assert!(
        asked[0].contains("Credential=AKID/") && asked[0].contains("/sts/aws4_request"),
        "{asked:?}"
    );
    assert!(
        asked[0].contains("Action=AssumeRole") && asked[0].contains("role%2Fr"),
        "{asked:?}"
    );
    assert!(
        asked[1].contains("Credential=TEMP/") && asked[1].contains("x-amz-security-token"),
        "{asked:?}"
    );
    assert!(asked[1].contains("PhoneNumber=%2B620000"), "{asked:?}");

    for bad in [
        json!({ "region": "eu-west-1", "access_key": "A", "secret_key": "S" }),
        json!({ "region": "eu-west-1", "access_key": "A", "secret_key": "S", "topic_arn": "t", "target_arn": "u" }),
    ] {
        assert!(check("sns", &settings(bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn email_and_google_chat_show_the_page_and_the_picture() {
    let mut note = note(Status::Firing);
    note.image = Some(super::super::notification::Image {
        png: vec![1, 2, 3],
        url: None,
    });
    fn message(note: &Notification) -> Message<'_> {
        Message {
            note,
            title: "<T>".into(),
            text: "a\nb".into(),
            payload: None,
        }
    }
    let built = email(&settings(json!({ "addresses": "a@example.com" })), &message(&note)).unwrap();
    let Outgoing::Mail(mail) = built else {
        panic!("email");
    };
    assert!(mail.html.contains("<h2>&lt;T&gt;</h2><p>a<br>b</p>"), "{}", mail.html);
    assert!(mail.html.contains("src=\"cid:alert\""), "{}", mail.html);
    assert_eq!(mail.picture, [1, 2, 3]);
    let shown = String::from_utf8(
        Mime::builder()
            .from("a@example.com".parse().unwrap())
            .to("a@example.com".parse().unwrap())
            .multipart(content(&mail).unwrap())
            .unwrap()
            .formatted(),
    )
    .unwrap();
    assert!(
        shown.contains("multipart/related") && shown.contains("Content-ID: <alert>"),
        "{shown}"
    );

    note.image = Some(super::super::notification::Image {
        png: Vec::new(),
        url: Some("https://img.example/a.png".into()),
    });
    let built = googlechat(&settings(json!({ "url": "https://chat.example" })), &message(&note)).unwrap();
    let Outgoing::Http(request) = built else {
        panic!("googlechat");
    };
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    let widgets = &body["cardsV2"][0]["card"]["sections"][0]["widgets"];
    assert_eq!(widgets[0]["textParagraph"]["text"], "a<br>b");
    assert_eq!(widgets[1]["image"]["imageUrl"], "https://img.example/a.png");
}

#[tokio::test]
async fn a_broker_behind_its_own_authority_gets_the_client_certificate() {
    use tokio_rustls::{
        TlsAcceptor,
        rustls::{
            RootCertStore, ServerConfig,
            crypto::ring,
            pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
            server::WebPkiClientVerifier,
        },
    };
    let own = |name: &str| rcgen::generate_simple_self_signed(vec![name.to_owned()]).unwrap();
    let (server, client) = (own("127.0.0.1"), own("client"));
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let mut trusted = RootCertStore::empty();
    trusted.add(client.cert.der().clone()).unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(trusted), provider.clone())
        .build()
        .unwrap();
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(server.signing_key.serialize_der()));
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![server.cert.der().clone()], key)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let broker = tokio::spawn(async move {
        let mut greeted = Vec::new();
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let Ok(mut stream) = acceptor.accept(stream).await else {
                continue;
            };
            let mut head = [0; 2];
            stream.read_exact(&mut head).await.unwrap();
            greeted.push(head[0]);
            let mut rest = vec![0; usize::from(head[1])];
            stream.read_exact(&mut rest).await.unwrap();
            stream.write_all(&[0x20, 2, 0, 0]).await.unwrap();
            // Quality 0 needs no answer.
            let mut left = Vec::new();
            let _ = stream.read_to_end(&mut left).await;
        }
        greeted
    });
    let value = |tls: Value| {
        json!({ "brokerUrl": format!("ssl://127.0.0.1:{port}"), "topic": "t", "qos": "0",
            "tlsConfig": tls, "tlsConfig.clientKey": client.signing_key.serialize_pem() })
    };
    let unknown = json!({ "clientCertificate": client.cert.pem() });
    assert!(
        sent("mqtt", value(unknown), Status::Firing).await.is_err(),
        "unknown authority"
    );
    let known = json!({ "clientCertificate": client.cert.pem(), "caCertificate": server.cert.pem() });
    sent("mqtt", value(known), Status::Firing).await.unwrap();
    assert_eq!(broker.await.unwrap(), [0x10]);
}

#[test]
fn an_own_mail_template_is_filled_and_a_missing_one_is_ignored() {
    let folder = std::env::temp_dir().join(format!("zenith-mail-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("ng_alert_notification.html"), "<b>{{ .Title }}</b>").unwrap();
    let note = note(Status::Firing);
    let message = Message {
        note: &note,
        title: "Disk <1".into(),
        text: "M".into(),
        payload: None,
    };
    let pattern = folder.join("*.html");
    assert_eq!(
        own_page(&message, pattern.to_str().unwrap()).as_deref(),
        Some("<b>Disk &lt;1</b>")
    );
    assert_eq!(own_page(&message, ""), None);
    std::fs::remove_dir_all(folder).unwrap();
}
