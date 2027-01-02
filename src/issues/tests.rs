use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::Query, routing::get};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::HashMap;

use super::*;
use crate::tests::call;

const ADMIN: Option<&str> = Some("superadmin");
/// `user@example.com`, a Viewer until `promote` makes an Editor of it.
const USER: Option<&str> = Some("user");

type Lines = Arc<Mutex<Vec<(i64, String)>>>;

/// A Loki that answers `query_range` forward, with `start` inclusive and `end` exclusive.
async fn loki() -> (String, Lines) {
    let lines: Lines = Arc::default();
    let held = lines.clone();
    let app = Router::new().route(
        "/loki/api/v1/query_range",
        get(move |Query(asked): Query<HashMap<String, String>>| {
            let held = held.clone();
            async move {
                let number = |name: &str| asked[name].parse::<i64>().unwrap();
                let needles: Vec<&str> = asked["query"]
                    .split("|= \"")
                    .skip(1)
                    .filter_map(|p| p.split('"').next())
                    .collect();
                let mut found: Vec<(i64, String)> = held
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(at, line)| {
                        *at >= number("start") && *at < number("end") && needles.iter().all(|n| line.contains(n))
                    })
                    .cloned()
                    .collect();
                found.sort();
                found.truncate(number("limit") as usize);
                let values: Vec<Value> = found
                    .into_iter()
                    .map(|(at, line)| json!([at.to_string(), line]))
                    .collect();
                Json(json!({ "status": "success", "data": { "resultType": "streams",
                    "result": [{ "stream": {}, "values": values }] } }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, lines)
}

fn ns(at: DateTime<Utc>) -> i64 {
    at.timestamp_nanos_opt().unwrap()
}

/// A line as Alloy's faro.receiver writes it in logfmt.
fn exception(n: u32, value: &str, line: u32) -> String {
    format!(
        "timestamp=\"2027-01-01 00:00:00.{n:03} +0000 UTC\" kind=exception type=TypeError value=\"{value}\" \
         stacktrace=\"TypeError: {value}\\n  at render (https://a.example/static/main.3f2a9c1b.js:{line}:7)\\n  at run (https://a.example/node_modules/react/index.js:1:1)\" \
         hash=1 app_name=shop app_environment=prod session_id=s-{n} page_url=https://a.example/cart browser_name=Firefox"
    )
}

async fn configured(pool: &PgPool) -> Lines {
    let (url, lines) = loki().await;
    // The account exists once it has signed in.
    call(pool, "GET", "/api/user", USER, None).await;
    let source = json!({ "name": "vps-loki", "uid": "vps-loki", "type": "loki", "url": url });
    let (status, out) = call(pool, "POST", "/api/datasources", ADMIN, Some(source)).await;
    assert_eq!(status, 200, "{out}");
    let settings = json!({ "datasourceUid": "vps-loki", "selector": "{source=\"faro\"}" });
    let (status, out) = call(pool, "PUT", "/api/issues/settings", ADMIN, Some(settings)).await;
    assert_eq!(status, 200, "{out}");
    lines
}

async fn promote(pool: &PgPool) {
    sqlx::query("UPDATE org_member m SET role = 'Editor' FROM account a WHERE a.id = m.account_id AND a.email = 'user@example.com'")
        .execute(pool)
        .await
        .unwrap();
}

async fn issues(pool: &PgPool, query: &str) -> Vec<Value> {
    let (status, out) = call(pool, "GET", &format!("/api/issues{query}"), USER, None).await;
    assert_eq!(status, 200, "{out}");
    out["issues"].as_array().unwrap().clone()
}

async fn org(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT min(id) FROM org")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[test]
fn logfmt_reads_quoted_values_and_survives_a_cut_line() {
    let found = logfmt(r#"kind=exception value="a \"b\" c\\d" stacktrace="x\n  at y" empty= app_name=shop"#);
    assert_eq!(found["value"], "a \"b\" c\\d");
    assert_eq!(found["stacktrace"], "x\n  at y");
    assert_eq!((found["empty"].as_str(), found["app_name"].as_str()), ("", "shop"));
    assert_eq!(logfmt(r#"kind=event event_data_event="{\"a\":1"#)["kind"], "event");
}

#[test]
fn the_fingerprint_ignores_what_differs_between_occurrences() {
    let stack = |hash: &str, line: u32, vendor: &str| {
        format!("E: x\n  at f (https://a.example/main.{hash}.js:{line}:2)\n  at g (/node_modules/{vendor}.js:1:1)")
    };
    let first = fingerprint(
        "TypeError",
        "user 41 of 3f2a9c1b-0000-4000-8000-000000000000",
        &stack("3f2a9c1b", 10, "a"),
    );
    let second = fingerprint(
        "TypeError",
        "user 7 of 9e107d9d-1111-4000-8000-000000000001",
        &stack("aa11bb22", 99, "b"),
    );
    assert_eq!(first, second);
    assert_ne!(
        first,
        fingerprint("RangeError", "user 7 of x", &stack("3f2a9c1b", 10, "a"))
    );
    let other = "E: x\n  at h (https://a.example/main.js:1:1)";
    assert_ne!(
        first,
        fingerprint("TypeError", "user 41 of 3f2a9c1b-0000-4000-8000-000000000000", other)
    );
}

#[sqlx::test]
async fn reading_again_never_counts_twice(pool: PgPool) {
    let lines = configured(&pool).await;
    let now = Utc::now();
    let at = |seconds| ns(now - TimeDelta::seconds(seconds));
    lines.lock().unwrap().extend([
        (at(60), exception(1, "user 1 is missing", 10)),
        (at(50), exception(2, "user 2 is missing", 12)),
        // The browser sent the same event again.
        (at(40), exception(2, "user 2 is missing", 12)),
    ]);
    assert_eq!(poll(&pool, org(&pool).await, now).await.unwrap(), 2);
    assert_eq!(poll(&pool, org(&pool).await, now).await.unwrap(), 0);
    // A line that arrives late, inside the overlap, is still counted once.
    lines
        .lock()
        .unwrap()
        .push((at(45), exception(3, "user 3 is missing", 10)));
    assert_eq!(
        poll(&pool, org(&pool).await, now + TimeDelta::seconds(30))
            .await
            .unwrap(),
        1
    );
    let found = issues(&pool, "").await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!((&found[0]["count"], &found[0]["app"]), (&json!(3), &json!("shop")));
    assert_eq!(found[0]["title"], "TypeError: user 1 is missing");
    assert_eq!(
        (&found[0]["status"], &found[0]["regression"]),
        (&json!("open"), &json!(false))
    );
}

#[sqlx::test]
async fn a_burst_larger_than_one_page_is_counted_whole(pool: PgPool) {
    let lines = configured(&pool).await;
    let now = Utc::now();
    let start = ns(now - TimeDelta::minutes(5));
    lines
        .lock()
        .unwrap()
        .extend((0..PAGE as u32 + 20).map(|n| (start + i64::from(n), exception(n, "boom", 1))));
    assert_eq!(poll(&pool, org(&pool).await, now).await.unwrap(), PAGE as u64 + 20);
}

#[sqlx::test]
async fn viewers_read_and_editors_change(pool: PgPool) {
    let lines = configured(&pool).await;
    let now = Utc::now();
    lines
        .lock()
        .unwrap()
        .push((ns(now - TimeDelta::seconds(9)), exception(1, "boom", 1)));
    poll(&pool, org(&pool).await, now).await.unwrap();
    let path = format!("/api/issues/{}", issues(&pool, "").await[0]["id"]);
    let (status, out) = call(&pool, "GET", &path, USER, None).await;
    assert_eq!(status, 200, "{out}");
    assert_eq!(out["occurrences"][0]["sessionId"], "s-1");
    assert_eq!(out["occurrences"][0]["happenedAt"], "2027-01-01T00:00:00.001Z");
    assert!(
        out["occurrences"][0]["stacktrace"]
            .as_str()
            .unwrap()
            .contains("at render")
    );

    let change = json!({ "status": "resolved" });
    assert_eq!(call(&pool, "PATCH", &path, USER, Some(change.clone())).await.0, 403);
    promote(&pool).await;
    assert_eq!(call(&pool, "PATCH", &path, USER, Some(change)).await.0, 200);
    let me: i64 = sqlx::query_scalar("SELECT id FROM account WHERE email = 'user@example.com'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        call(&pool, "PATCH", &path, USER, Some(json!({ "assigneeId": me })))
            .await
            .0,
        200
    );
    assert_eq!(
        call(&pool, "PATCH", &path, USER, Some(json!({ "assigneeId": 999_999 })))
            .await
            .0,
        400
    );
    assert_eq!(
        call(&pool, "PATCH", &path, USER, Some(json!({ "status": "gone" })))
            .await
            .0,
        400
    );
    let found = issues(&pool, "?status=resolved").await;
    assert_eq!(found[0]["assigneeId"], me);
    assert!(issues(&pool, "?status=open").await.is_empty());
    assert!(issues(&pool, "?q=nothing").await.is_empty());
    assert_eq!(issues(&pool, "?q=BOOM&app=shop").await.len(), 1);
    assert_eq!(
        call(&pool, "PUT", "/api/issues/settings", USER, Some(json!({})))
            .await
            .0,
        403
    );
}

#[sqlx::test]
async fn a_resolved_issue_reopens_only_for_something_newer(pool: PgPool) {
    let lines = configured(&pool).await;
    let now = Utc::now();
    let org = org(&pool).await;
    lines
        .lock()
        .unwrap()
        .push((ns(now - TimeDelta::seconds(60)), exception(1, "boom", 1)));
    poll(&pool, org, now).await.unwrap();
    let path = format!("/api/issues/{}", issues(&pool, "").await[0]["id"]);
    promote(&pool).await;
    call(&pool, "PATCH", &path, USER, Some(json!({ "status": "resolved" }))).await;
    // Older than the resolving, only late.
    lines
        .lock()
        .unwrap()
        .push((ns(now - TimeDelta::seconds(50)), exception(2, "boom", 1)));
    assert_eq!(poll(&pool, org, now).await.unwrap(), 1);
    assert_eq!(issues(&pool, "").await[0]["status"], "resolved");
    let later = Utc::now() + TimeDelta::seconds(5);
    lines.lock().unwrap().push((ns(later), exception(3, "boom", 1)));
    poll(&pool, org, later + TimeDelta::seconds(30)).await.unwrap();
    let found = issues(&pool, "").await;
    assert_eq!(
        (&found[0]["status"], &found[0]["regression"]),
        (&json!("open"), &json!(true))
    );

    call(&pool, "PATCH", &path, USER, Some(json!({ "status": "ignored" }))).await;
    lines
        .lock()
        .unwrap()
        .push((ns(later + TimeDelta::seconds(10)), exception(4, "boom", 1)));
    poll(&pool, org, later + TimeDelta::seconds(60)).await.unwrap();
    assert_eq!(issues(&pool, "").await[0]["status"], "ignored");
}

#[sqlx::test]
async fn another_org_sees_and_changes_nothing(pool: PgPool) {
    let lines = configured(&pool).await;
    let now = Utc::now();
    lines
        .lock()
        .unwrap()
        .push((ns(now - TimeDelta::seconds(9)), exception(1, "boom", 1)));
    poll(&pool, org(&pool).await, now).await.unwrap();
    let path = format!("/api/issues/{}", issues(&pool, "").await[0]["id"]);
    promote(&pool).await;
    call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Other" }))).await;
    sqlx::query(
        "UPDATE org_member m SET org_id = (SELECT id FROM org WHERE name = 'Other') FROM account a
                 WHERE a.id = m.account_id AND a.email = 'user@example.com'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE account SET current_org_id = (SELECT id FROM org WHERE name = 'Other')
                 WHERE email = 'user@example.com'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(call(&pool, "GET", &path, USER, None).await.0, 404);
    assert_eq!(
        call(&pool, "PATCH", &path, USER, Some(json!({ "status": "ignored" })))
            .await
            .0,
        404
    );
}

fn recording(seq: u32, kind: u8, data: &str) -> String {
    let event = json!({ "type": kind, "timestamp": 1000 + seq, "data": data }).to_string();
    let event = serde_json::to_string(&event).unwrap();
    format!(
        "timestamp=x kind=event event_name=faro.session_recording.event event_data_event={event} \
         event_data_gen=1 event_data_recording_id=r1 event_data_seq={seq} session_id=abc123 app_name=shop"
    )
}

#[sqlx::test]
async fn a_replay_is_put_in_order_and_says_what_it_lacks(pool: PgPool) {
    let lines = configured(&pool).await;
    let now = Utc::now();
    let big = "x".repeat(200_000);
    // A line that holds no whole event.
    let broken = recording(3, 3, "x").replace("event_data_event=", "event_data_event=\"{\" was=");
    lines.lock().unwrap().extend(
        [
            recording(1, 2, &big),
            recording(0, 4, "meta"),
            broken,
            recording(5, 3, "c"),
            recording(5, 3, "c"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, line)| (ns(now - TimeDelta::seconds(60)) + i as i64, line)),
    );
    let path = format!("/api/issues/replay?session=abc123&at={}", now.timestamp_millis());
    let (status, out) = call(&pool, "GET", &path, USER, None).await;
    assert_eq!(status, 200, "{out}");
    let events = out["recordings"][0]["events"].as_array().unwrap();
    assert_eq!(events.len(), 3, "{}", out["recordings"][0]["id"]);
    assert!(events[1].as_str().unwrap().contains(&big));
    assert_eq!((&out["corrupt"], &out["missing"]), (&json!(1), &json!(3)));
    for bad in ["", "a%22%7D", &"a".repeat(65)] {
        let path = format!("/api/issues/replay?session={bad}&at=1");
        assert_eq!(call(&pool, "GET", &path, USER, None).await.0, 400, "{bad}");
    }
}

/// Browser apps here send `app_version` and no `app_release`.
#[sqlx::test]
async fn the_version_of_a_live_line_is_its_release(pool: PgPool) {
    let lines = configured(&pool).await;
    let now = Utc::now();
    let line = "timestamp=\"2027-01-02 03:00:00.5 +0000 UTC\" kind=exception type=Error value=boom \
                stacktrace=\"Error: boom\\n  at ? (https://hris.example/assets/app.js)\" app_name=hris \
                app_version=1.4.0 app_environment=production session_id=abc page_url=https://hris.example/";
    lines
        .lock()
        .unwrap()
        .push((ns(now - TimeDelta::seconds(9)), line.to_owned()));
    poll(&pool, org(&pool).await, now).await.unwrap();
    let release: String = sqlx::query_scalar("SELECT release FROM issue_occurrence")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(release, "1.4.0");
}

/// Alloy cuts addresses at `?` and `#`, which can take the line and column with it.
#[test]
fn a_frame_without_line_and_column_still_names_its_file() {
    let stack = |frame: &str| fingerprint("E", "x", &format!("E: x\n  at f ({frame}"));
    assert_ne!(stack("https://a.example/one.js)"), stack("https://a.example/two.js)"));
    assert_eq!(
        stack("https://a.example/one.js)"),
        stack("https://a.example/one.js:10:4)")
    );
    assert_eq!(
        stack("https://a.example/one.js"),
        stack("https://a.example/one.js:10:4)")
    );
}

/// A word that differs for every `n` and has no digit, which grouping would fold together.
fn word(n: u32) -> String {
    format!("{n:04}")
        .bytes()
        .map(|digit| char::from(digit - b'0' + b'a'))
        .collect()
}

#[sqlx::test]
async fn a_flood_of_new_errors_ends_in_one_issue_and_is_still_counted(pool: PgPool) {
    let lines = configured(&pool).await;
    let now = Utc::now();
    let start = ns(now - TimeDelta::minutes(5));
    lines
        .lock()
        .unwrap()
        .extend((0..520).map(|n| (start + i64::from(n), exception(n, &word(n), 1))));
    assert_eq!(poll(&pool, org(&pool).await, now).await.unwrap(), 520);
    let (kept, total): (i64, i64) = sqlx::query_as("SELECT count(*), sum(count)::bigint FROM issue")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((kept, total), (501, 520));
}

#[sqlx::test]
async fn only_the_newest_occurrences_keep_their_detail(pool: PgPool) {
    let lines = configured(&pool).await;
    let now = Utc::now();
    let old = ns(now - TimeDelta::minutes(70));
    let new = ns(now - TimeDelta::seconds(9));
    lines
        .lock()
        .unwrap()
        .extend((0..150).map(|n| (old + i64::from(n), exception(n, "old", 1))));
    lines
        .lock()
        .unwrap()
        .extend((0..150).map(|n| (new + i64::from(n), exception(n, "new", 1))));
    tick(&pool).await.unwrap();
    let mut found: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT i.title, i.count, count(*), count(*) FILTER (WHERE o.stacktrace <> '')
         FROM issue i JOIN issue_occurrence o ON o.issue_id = i.id GROUP BY i.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    found.sort();
    // Too old to be read again: the row goes. Still inside the overlap: the row stays to count once.
    assert_eq!(
        found,
        [
            ("TypeError: new".to_owned(), 150, 150, 100),
            ("TypeError: old".to_owned(), 150, 100, 100)
        ]
    );
}
