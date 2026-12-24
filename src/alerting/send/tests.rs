use axum::{Router, extract::Request as Incoming, http::StatusCode};
use std::sync::Mutex;
use tokio::{io::AsyncBufReadExt as _, net::TcpListener};

use super::*;
use crate::tests::call;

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
    }
}

fn built(kind: &str, settings: Value, status: Status) -> Outgoing {
    let note = note(status);
    let message = Message {
        note: &note,
        title: "T".into(),
        text: "M".into(),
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
        ("slack", json!({ "url": url }), url, "/text", "*T*\nM"),
        ("slack", json!({ "token": "x", "recipient": "#ops" }), "https://slack.com/api/chat.postMessage", "/channel", "#ops"),
        ("discord", json!({ "url": url }), url, "/content", "**T**\nM"),
        ("telegram", json!({ "bottoken": "1:ab", "chatid": -5 }), "https://api.telegram.org/bot1:ab/sendMessage", "/chat_id", "-5"),
        ("teams", json!({ "url": url }), url, "/attachments/0/content/body/0/text", "T"),
        ("googlechat", json!({ "url": url }), url, "/text", "*T*\nM"),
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
    };
    let mail = Mail {
        to: vec!["a@example.com".into()],
        single: false,
        subject: "Disk".into(),
        body: "almost full".into(),
    };
    send_mail(&smtp, mail).await.unwrap();
    let seen = server.await.unwrap();
    assert!(
        seen.contains("RCPT TO:<a@example.com>") && seen.contains("Subject: Disk"),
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
async fn deliver_tells_every_integration_and_reports_the_failures(pool: PgPool) {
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

    let error = deliver(&pool, org, &note(Status::Firing)).await.unwrap_err();
    assert!(error.starts_with("webhook bad: answered 500"), "{error}");
    assert!(!error.contains(&url), "{error}");
    let paths = |seen: &Mutex<Vec<(String, String)>>| {
        let mut paths: Vec<String> = seen.lock().unwrap().drain(..).map(|(p, _)| p).collect();
        paths.sort();
        paths
    };
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|(_, body)| body.contains("\"message\":\"firing 1\""))
    );
    assert_eq!(paths(&seen), ["/fail", "/ok", "/quiet"]);
    assert!(deliver(&pool, org, &note(Status::Resolved)).await.is_err());
    assert_eq!(paths(&seen), ["/fail", "/ok"]);

    let mut other = note(Status::Firing);
    assert!(deliver(&pool, org + 1, &other).await.is_err());
    other.receiver = "default".into();
    assert_eq!(deliver(&pool, org, &other).await, Ok(()));
    assert!(seen.lock().unwrap().is_empty());
}
