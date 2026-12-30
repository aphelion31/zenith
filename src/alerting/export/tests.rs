use axum::{body::Body, http::Request};
use tower::ServiceExt as _;

use super::*;
use crate::{sso, tests::call};

const ADMIN: Option<&str> = Some("superadmin");
const USER: Option<&str> = Some("user");
const API: &str = "/api/v1/provisioning";

/// Like `call`, for replies that are files: status, content type, disposition and the text.
async fn download(pool: &PgPool, path: &str, role: &str) -> (u16, String, String, String) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = sso::tests::claims(role, now + 60);
    claims["email"] = json!(format!("{role}@example.com"));
    let request = Request::builder()
        .uri(format!("{API}{path}"))
        .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims))
        .body(Body::empty())
        .unwrap();
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let response = crate::app(state).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let header = |name: header::HeaderName| {
        let value = response.headers().get(name).and_then(|value| value.to_str().ok());
        value.unwrap_or_default().to_owned()
    };
    let (kind, disposition) = (header(header::CONTENT_TYPE), header(header::CONTENT_DISPOSITION));
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, kind, disposition, String::from_utf8_lossy(&bytes).into_owned())
}

async fn file(pool: &PgPool, path: &str) -> Value {
    let (status, body) = call(pool, "GET", &format!("{API}{path}"), ADMIN, None).await;
    assert_eq!(status, 200, "{path} {body}");
    body
}

async fn seed(pool: &PgPool) {
    let folder = json!({ "uid": "infra", "title": "Infra" });
    assert_eq!(call(pool, "POST", "/api/folders", ADMIN, Some(folder)).await.0, 200);
    let rule = json!({
        "uid": "disk", "title": "Disk full", "folderUID": "infra", "ruleGroup": "hosts",
        "condition": "A", "for": "5m", "noDataState": "OK", "execErrState": "Error",
        "labels": { "team": "ops" },
        "data": [{ "refId": "A", "datasourceUid": "d", "relativeTimeRange": { "from": 600, "to": 0 },
            "model": { "expr": "up${x}" } }]
    });
    let point = json!({ "uid": "hook", "name": "ops", "type": "webhook",
        "settings": { "url": "http://127.0.0.1:9/x", "username": "u", "password": "hunter2" } });
    let timing = json!({ "name": "nights", "time_intervals": [
        { "times": [{ "start_time": "22:00", "end_time": "24:00" }], "weekdays": ["monday"] }] });
    let tree = json!({ "receiver": "default", "routes": [{ "receiver": "ops",
        "object_matchers": [["team", "=", "ops"]], "mute_time_intervals": ["nights"] }] });
    for (method, path, body) in [
        ("POST", "alert-rules", rule),
        ("POST", "contact-points", point),
        ("POST", "mute-timings", timing),
        ("PUT", "policies", tree),
    ] {
        let (status, reply) = call(pool, method, &format!("{API}/{path}"), ADMIN, Some(body)).await;
        assert!(status < 300, "{path} {reply}");
    }
}

#[sqlx::test]
async fn each_part_is_written_as_a_provisioning_file(pool: PgPool) {
    seed(&pool).await;
    for path in [
        "/alert-rules/export?format=json",
        "/alert-rules/export?format=json&folderUid=infra&group=hosts",
        "/alert-rules/export?format=json&ruleUid=disk",
        "/alert-rules/disk/export?format=json",
        "/folder/infra/rule-groups/hosts/export?format=json",
    ] {
        let body = file(&pool, path).await;
        let group = &body["groups"][0];
        assert_eq!(body["apiVersion"], 1);
        assert_eq!(
            (&group["name"], &group["folder"], &group["interval"]),
            (&json!("hosts"), &json!("Infra"), &json!("60s")),
            "{path}"
        );
        let rule = &group["rules"][0];
        assert_eq!((&rule["uid"], &rule["for"]), (&json!("disk"), &json!("5m")));
        assert!(rule.get("folderUID").is_none() && group.get("folderUid").is_none());
    }

    let points = file(&pool, "/contact-points/export?format=json").await;
    let receiver = &points["contactPoints"][0]["receivers"][0];
    assert_eq!(receiver["settings"]["password"], "[REDACTED]");
    let clear = file(&pool, "/contact-points/export?format=json&decrypt=true&name=ops").await;
    assert_eq!(
        clear["contactPoints"][0]["receivers"][0]["settings"]["password"],
        "hunter2"
    );
    let none = file(&pool, "/contact-points/export?format=json&name=nobody").await;
    assert_eq!(none, json!({ "apiVersion": 1 }));

    for path in [
        "/mute-timings/export?format=json",
        "/mute-timings/nights/export?format=json",
    ] {
        assert_eq!(file(&pool, path).await["muteTimes"][0]["name"], "nights");
    }
    let missing = "/api/v1/provisioning/policies/export?routeName=nobody";
    assert_eq!(
        crate::tests::call(&pool, "GET", missing, Some("superadmin"), None)
            .await
            .0,
        404
    );
    let tree = file(&pool, "/policies/export?format=json").await;
    assert_eq!(tree["policies"][0]["routes"][0]["receiver"], "ops");

    let (status, kind, disposition, yaml) = download(&pool, "/alert-rules/export?download=true", "superadmin").await;
    assert_eq!((status, kind.as_str()), (200, "application/yaml"));
    assert_eq!(disposition, "attachment; filename=\"export.yaml\"");
    let yaml: Value = serde_yaml_ng::from_str(&yaml).unwrap();
    assert_eq!(yaml["groups"][0]["rules"][0]["title"], "Disk full");
}

#[sqlx::test]
async fn terraform_gets_resources(pool: PgPool) {
    seed(&pool).await;
    for (path, expected) in [
        (
            "/alert-rules/export?format=hcl",
            vec![
                "resource \"grafana_rule_group\" \"rule_group_1\" {",
                "  folder_uid = \"infra\"",
                "  interval_seconds = 60",
                "    name = \"Disk full\"",
                "      relative_time_range {\n        from = 600",
                "up$${x}",
            ],
        ),
        (
            "/contact-points/export?format=hcl",
            vec!["  webhook {\n", "    password = \"[REDACTED]\""],
        ),
        (
            "/mute-timings/export?format=hcl",
            vec!["    times {\n      start = \"22:00\"\n      end = \"24:00\"\n    }"],
        ),
        (
            "/policies/export?format=hcl",
            vec![
                "  contact_point = \"default\"",
                "    mute_timings = [\"nights\"]",
                "    matcher {\n      label = \"team\"",
            ],
        ),
    ] {
        let (status, _, _, body) = download(&pool, path, "superadmin").await;
        assert_eq!(status, 200, "{path}");
        for part in expected {
            assert!(body.contains(part), "{part} not in {body}");
        }
    }
}

#[sqlx::test]
async fn exports_keep_to_what_the_caller_may_see(pool: PgPool) {
    seed(&pool).await;
    let status = async |path: &str, who| call(&pool, "GET", &format!("{API}{path}"), who, None).await.0;
    for (path, expected) in [
        ("/contact-points/export?decrypt=true", 403),
        ("/contact-points/export?format=json", 200),
        ("/alert-rules/export?format=toml", 400),
        ("/alert-rules/export?ruleUid=disk&folderUid=infra", 400),
        ("/alert-rules/export?group=hosts", 400),
        ("/alert-rules/nothing/export", 404),
        ("/mute-timings/nothing/export", 404),
    ] {
        assert_eq!(status(path, USER).await, expected, "{path}");
    }

    let hidden = json!({ "items": [{ "role": "Editor", "permission": 2 }] });
    let permissions = "/api/folders/infra/permissions";
    assert_eq!(call(&pool, "POST", permissions, ADMIN, Some(hidden)).await.0, 200);
    for path in [
        "/alert-rules/disk/export",
        "/alert-rules/export?folderUid=infra",
        "/folder/infra/rule-groups/hosts/export",
    ] {
        assert_eq!(status(path, USER).await, 404, "{path}");
    }
    let (_, _, _, all) = download(&pool, "/alert-rules/export", "user").await;
    assert!(!all.contains("Disk full"), "{all}");

    let org = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
        .await
        .1;
    let switch = format!("/api/user/using/{}", org["orgId"]);
    assert_eq!(call(&pool, "POST", &switch, ADMIN, None).await.0, 200);
    for path in [
        "/alert-rules/disk/export",
        "/folder/infra/rule-groups/hosts/export",
        "/mute-timings/nights/export",
    ] {
        assert_eq!(status(path, ADMIN).await, 404, "{path}");
    }
    let (_, _, _, points) = download(&pool, "/contact-points/export?decrypt=true", "superadmin").await;
    assert!(!points.contains("hunter2"), "{points}");
}
