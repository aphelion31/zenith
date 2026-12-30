//! Every `/api` route, asked by four people, against what `route_access.tsv` says it needs.
//! The routes are read from the source, so a new one without a line in the table fails the test.

use std::{collections::BTreeSet, path::Path, time::Duration};

use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{AppState, sso, tests::call};

const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

/// The quoted text after `const NAME` in `source`, or every one of a list.
fn constant(source: &str, name: &str) -> Vec<String> {
    let start = source
        .find(&format!("const {name}:"))
        .unwrap_or_else(|| panic!("no constant {name}"));
    let value = &source[start..start + source[start..].find(";\n").unwrap()];
    value.split('"').skip(1).step_by(2).map(str::to_owned).collect()
}

/// The text up to the bracket that closes the one just opened.
fn argument(text: &str) -> &str {
    let (mut depth, mut quoted, mut escaped) = (1, false, false);
    for (at, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return &text[..at];
        }
    }
    panic!("a route is not closed")
}

/// The paths a route's first argument stands for, and the rest of the call.
fn paths<'a>(source: &str, argument: &'a str) -> (Vec<String>, &'a str) {
    let argument = argument.trim_start();
    if let Some(literal) = argument.strip_prefix('"') {
        let (path, rest) = literal.split_once('"').unwrap();
        return (vec![path.to_owned()], rest);
    }
    let (first, rest) = argument.split_once(',').unwrap_or((argument, ""));
    if let Some(format) = first.strip_prefix("&format!(\"{") {
        let (name, tail) = format.split_once('}').unwrap();
        let tail = tail.split('"').next().unwrap().replace("{{", "{").replace("}}", "}");
        let name = if name == "prefix" { "PREFIXES" } else { name };
        let found = constant(source, name);
        return (found.into_iter().map(|base| base + &tail).collect(), rest);
    }
    let name = if first == "prefix" { "PREFIXES" } else { first };
    (constant(source, name), rest)
}

fn scan(folder: &Path, prefix: &str, out: &mut BTreeSet<(String, String)>) {
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            scan(&path, prefix, out);
            continue;
        }
        let name = path.to_string_lossy();
        if !name.ends_with(".rs") || name.contains("tests") || name.ends_with("permission_matrix.rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        // An inline test module ends the code. `mod tests;` names another file and may stand anywhere.
        let end = source
            .match_indices("#[cfg(test)]\nmod ")
            .find(|(at, _)| source[*at..].lines().nth(1).is_some_and(|line| line.ends_with('{')))
            .map_or(source.len(), |(at, _)| at);
        let code = &source[..end];
        for call in code.split(".route(").skip(1) {
            let argument = argument(call);
            // `rule.route()` of an alert is no route.
            if argument.trim().is_empty() {
                continue;
            }
            let (paths, handlers) = paths(&source, argument);
            for path in paths.iter().filter(|path| path.starts_with(prefix)) {
                let before = out.len();
                for method in METHODS {
                    let opens = format!("{method}(");
                    let used = handlers
                        .match_indices(&opens)
                        .any(|(at, _)| !handlers[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_'));
                    if used {
                        out.insert((method.to_uppercase(), path.clone()));
                    }
                }
                if out.len() == before {
                    // A handler built elsewhere. Only the `/api` table needs its methods.
                    assert!(prefix != "/api/", "no method read for {path} in {name}");
                    out.insert(("GET".into(), path.clone()));
                }
            }
        }
    }
}

fn routes() -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), "/api/", &mut out);
    out
}

/// Ask as `who`, `None` without a session.
async fn ask(pool: &PgPool, method: &str, path: &str, who: Option<&str>, body: &Value) -> (u16, String) {
    let mut request = Request::builder().method(method).uri(path).header(
        header::CONTENT_TYPE,
        if path == "/reports/settings" {
            "multipart/form-data; boundary=x"
        } else if path.starts_with("/api/") || path.starts_with("/apis/") {
            "application/json"
        } else {
            "application/x-www-form-urlencoded"
        },
    );
    if let Some(who) = who {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let role = if who == "superadmin" { who } else { "user" };
        let mut claims = sso::tests::claims(role, now + 60);
        claims["email"] = json!(format!("{who}@example.com"));
        request = request.header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
    }
    let body = if method == "GET" {
        String::new()
    } else if path == "/reports/settings" {
        "--x--\r\n".to_owned()
    } else if path.starts_with("/api/") || path.starts_with("/apis/") {
        body.to_string()
    } else {
        form(body)
    };
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let answer = async {
        let request = request.body(Body::from(body)).unwrap();
        let response = crate::app(state).oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), 1 << 22).await;
        (status, String::from_utf8_lossy(&body.unwrap_or_default()).into_owned())
    };
    tokio::time::timeout(Duration::from_secs(5), answer)
        .await
        .unwrap_or((0, String::new()))
}

/// Changes `body` as the complaint of the JSON extractor asks, `false` when it says nothing usable.
/// A body that does not read is refused before the handler looks at who asks, which proves nothing.
fn mend(body: &mut Value, complaint: &str) -> bool {
    let Some((_, detail)) = complaint.split_once("target type: ") else {
        return false;
    };
    let (path, problem) = match detail.split_once(": ") {
        Some((path, problem)) if !path.contains(' ') => (path, problem),
        _ => ("", detail),
    };
    let mut at = body;
    for part in path
        .split(['.', '[', ']'])
        .filter(|part| !part.is_empty() && *part != "?")
    {
        at = match part.parse::<usize>() {
            Ok(index) if at.is_array() => &mut at[index],
            _ if at.is_object() => &mut at[part],
            _ => return false,
        };
    }
    let quoted = |text: &str| text.split('`').nth(1).map(str::to_owned);
    if problem.starts_with("missing field") {
        let Some(name) = quoted(problem) else { return false };
        if !at.is_object() {
            return false;
        }
        at[name] = json!("mk");
    } else if problem.starts_with("unknown variant") {
        let Some(first) = problem.split_once("expected").and_then(|(_, list)| quoted(list)) else {
            return false;
        };
        *at = json!(first);
    } else if let Some((_, wanted)) = problem.split_once("expected ") {
        *at = match wanted {
            w if w.starts_with("a sequence") => json!([]),
            w if w.starts_with("a map") || w.starts_with("struct") => json!({}),
            w if w.starts_with("a bool") => json!(false),
            w if w.starts_with('i') || w.starts_with('u') || w.starts_with('f') => json!(1),
            w if w.contains("string") => json!("mk"),
            _ => return false,
        };
    } else {
        return false;
    }
    true
}

/// `ask` with a body the route can read.
async fn asked(pool: &PgPool, method: &str, path: &str, who: Option<&str>, mut body: Value) -> (u16, String) {
    for _ in 0..20 {
        let (status, answer) = ask(pool, method, path, who, &body).await;
        if status != 422 || !mend(&mut body, &answer) {
            return (status, answer);
        }
    }
    (422, String::new())
}

const MARK: &str = "zzmark";

/// Objects of the first org, all named with `MARK`, and the three people with a session.
pub async fn setup(pool: &PgPool) {
    const ADMIN: Option<&str> = Some("superadmin");
    let team = json!({ "name": format!("{MARK}-team") });
    let source = json!({ "name": format!("{MARK}-source"), "uid": "mk", "type": "prometheus",
        "basicAuth": true, "basicAuthUser": "tenant",
        "url": "http://127.0.0.1:1" });
    let folder = json!({ "uid": "mk", "title": format!("{MARK}-folder") });
    let board = json!({ "folderUid": "mk",
        "dashboard": { "uid": "mk", "title": format!("{MARK}-board"), "tags": [MARK] } });
    let rule = json!({ "uid": "mk", "folderUID": "mk", "ruleGroup": "mk", "title": format!("{MARK}-rule"),
        "condition": "A", "data": [{ "refId": "A", "datasourceUid": "mk", "model": {} }] });
    let contact = json!({ "uid": "mk", "name": format!("{MARK}-contact"), "type": "webhook",
        "settings": { "url": "http://127.0.0.1:1" } });
    let playlist = json!({ "name": format!("{MARK}-playlist"), "interval": "5m", "items": [] });
    let library = json!({ "uid": "mk", "name": format!("{MARK}-library"), "kind": 1, "model": {} });
    let account = json!({ "name": format!("{MARK}-robot"), "role": "Viewer" });
    let annotation = json!({ "text": format!("{MARK}-note"), "time": 1 });
    for (path, body) in [
        ("/api/teams", team),
        ("/api/datasources", source),
        ("/api/folders", folder),
        ("/api/dashboards/db", board),
        ("/api/v1/provisioning/alert-rules", rule),
        ("/api/v1/provisioning/contact-points", contact),
        ("/api/playlists", playlist),
        ("/api/library-elements", library),
        ("/api/serviceaccounts", account),
        ("/api/annotations", annotation),
        ("/api/orgs", json!({ "name": "Other" })),
    ] {
        let (status, out) = call(pool, "POST", path, ADMIN, Some(body)).await;
        assert!(status < 300, "{path}: {status} {out}");
    }
    for who in ["viewer", "editor", "outsider", "stranger"] {
        ask(pool, "GET", "/api/user", Some(who), &Value::Null).await;
    }
    for sql in [
        "UPDATE org_member m SET role = 'Editor' FROM account a WHERE a.id = m.account_id AND a.email = 'editor@example.com'",
        "UPDATE org_member m SET role = 'Viewer' FROM account a WHERE a.id = m.account_id AND a.email = 'viewer@example.com'",
        "UPDATE org_member m SET role = 'Admin', org_id = (SELECT id FROM org WHERE name = 'Other')
         FROM account a WHERE a.id = m.account_id AND a.email = 'outsider@example.com'",
        "UPDATE org_member m SET role = 'Viewer', org_id = (SELECT id FROM org WHERE name = 'Other')
         FROM account a WHERE a.id = m.account_id AND a.email = 'stranger@example.com'",
        "UPDATE account SET current_org_id = (SELECT id FROM org WHERE name = 'Other')
         WHERE email IN ('outsider@example.com', 'stranger@example.com')",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
}

/// Makes one of everything a path can name, and says where its id goes: (start of the path, name, id).
pub async fn objects(pool: &PgPool) -> Vec<(&'static str, &'static str, String)> {
    let mut out = Vec::new();
    let weekdays = json!([{ "weekdays": ["monday"] }]);
    let range = json!({ "from": "now-1h", "to": "now" });
    let gone = json!({ "dashboard": { "uid": "gone", "title": format!("{MARK}-gone") } });
    let silence = json!({ "matchers": [{ "name": "a", "value": MARK, "isRegex": false }],
        "startsAt": "2030-01-01T00:00:00Z", "endsAt": "2031-01-01T00:00:00Z", "comment": MARK, "createdBy": "x" });
    let report = json!({ "name": format!("{MARK}-report"), "formats": ["image"],
        "dashboards": [{ "dashboard": { "uid": "mk" }, "timeRange": range }] });
    for (path, body) in [
        ("/api/scopes", json!({ "uid": "mk", "title": format!("{MARK}-scope") })),
        (
            "/api/notebooks",
            json!({ "title": format!("{MARK}-book"), "cells": [] }),
        ),
        ("/api/custom/apis", json!({ "name": MARK, "title": MARK })),
        (
            "/api/custom/apis/zzmark/kinds",
            json!({ "name": "things", "title": MARK, "fields": [] }),
        ),
        ("/api/custom/apis/zzmark/things", json!({ "name": "mk", "spec": {} })),
        ("/api/reports", report),
        (
            "/api/keepers",
            json!({ "name": "mk", "url": "http://127.0.0.1:1", "token": MARK }),
        ),
        ("/api/secure-values", json!({ "name": "mk", "value": MARK })),
        (
            "/api/git-connections",
            json!({ "name": "mk", "type": "github",
            "url": "https://github.com/zzmark", "token": MARK }),
        ),
        (
            "/api/query-history",
            json!({ "datasourceUid": "mk", "queries": [{ "expr": MARK }] }),
        ),
        ("/api/short-urls", json!({ "path": "d/mk" })),
        (
            "/api/snapshots",
            json!({ "dashboard": { "uid": "mk", "title": MARK }, "name": MARK }),
        ),
        ("/api/dashboards/uid/mk/public-dashboards", json!({ "isEnabled": true })),
        (
            "/api/v1/provisioning/mute-timings",
            json!({ "name": "mk", "time_intervals": weekdays }),
        ),
        ("/api/alertmanager/grafana/api/v2/silences", silence),
        (
            "/api/access-control/roles",
            json!({ "uid": "mk", "name": MARK, "permissions": [] }),
        ),
        (
            "/api/datasources/uid/mk/correlations",
            json!({ "label": MARK, "type": "external",
            "config": { "field": "a", "target": { "url": "http://x.test" } } }),
        ),
        ("/api/dashboards/db", gone),
    ] {
        let (status, answer) = asked(pool, "POST", path, Some("superadmin"), body).await;
        let found: Value = serde_json::from_str(&answer).unwrap_or_default();
        println!(
            "MADE\t{path}\t{status}\t{}",
            answer.chars().take(300).collect::<String>()
        );
        let text = |pointer: &str| match &found.pointer(pointer) {
            Some(Value::String(text)) => text.clone(),
            Some(value) => value.to_string(),
            None => "mk".to_owned(),
        };
        match path {
            "/api/notebooks" => {
                out.push(("/notebooks/", "uid", text("/uid")));
                out.push(("/api/notebooks/", "uid", text("/uid")));
            }
            "/api/reports" => {
                out.push(("/reports/", "id", text("/id")));
                out.push(("/api/reports/", "id", text("/id")));
            }
            "/api/query-history" => out.push(("/api/query-history/", "uid", text("/result/uid"))),
            "/api/short-urls" => out.push(("/goto/", "uid", text("/uid"))),
            "/api/snapshots" => {
                out.push(("/api/snapshots/", "key", text("/key")));
                out.push(("/dashboard/snapshot/", "key", text("/key")));
                out.push(("/api/snapshots-delete/", "key", text("/deleteKey")));
            }
            "/api/dashboards/uid/mk/public-dashboards" => {
                out.push(("/public-dashboards/", "token", text("/accessToken")));
                out.push(("/api/public/dashboards/", "token", text("/accessToken")));
            }
            "/api/alertmanager/grafana/api/v2/silences" => {
                out.push(("/alerting/silences/", "id", text("/silenceID")));
                out.push(("/api/alertmanager/grafana/api/v2/silence/", "id", text("/silenceID")));
            }
            "/api/datasources/uid/mk/correlations" => {
                out.push(("/api/datasources/uid/", "correlation", text("/result/uid")));
            }
            _ => {}
        }
    }
    let template = json!({ "template": "{{ define \"zzmark\" }}x{{ end }}" });
    call(
        pool,
        "PUT",
        "/api/v1/provisioning/templates/mk",
        Some("superadmin"),
        Some(template),
    )
    .await;
    call(pool, "DELETE", "/api/dashboards/uid/gone", Some("superadmin"), None).await;
    let robot = sqlx::query_scalar::<_, String>("SELECT id::text FROM account WHERE is_service")
        .fetch_one(pool)
        .await
        .unwrap();
    let token = json!({ "name": MARK });
    let path = format!("/api/serviceaccounts/{robot}/tokens");
    let (_, made) = call(pool, "POST", &path, Some("superadmin"), Some(token)).await;
    out.push(("/api/serviceaccounts/", "token_id", made["id"].to_string()));
    out.push(("/api/serviceaccounts/", "id", robot.clone()));
    out.push(("/admin/service-accounts/", "id", robot));
    for (sql, starts, name) in [
        ("SELECT uid FROM playlist", "/playlists/", "uid"),
        ("SELECT uid FROM playlist", "/api/playlists/", "uid"),
        ("SELECT id::text FROM team", "/admin/teams/", "id"),
        ("SELECT id::text FROM team", "/api/teams/", "id"),
        ("SELECT min(id)::text FROM org", "/admin/server/orgs/", "id"),
        ("SELECT name FROM org ORDER BY id LIMIT 1", "/api/orgs/name/", "name"),
        ("SELECT name FROM data_source", "/api/datasources/name/", "name"),
        ("SELECT name FROM data_source", "/api/datasources/id/", "name"),
        (
            "SELECT name FROM library_element",
            "/api/library-elements/name/",
            "name",
        ),
    ] {
        let found: String = sqlx::query_scalar(sql).fetch_one(pool).await.unwrap();
        out.push((starts, name, found.replace(' ', "%20")));
    }
    for (starts, name, id) in [
        ("/admin/custom/", "api", MARK),
        ("/admin/custom/", "resource", "things"),
        ("/api/custom/apis/", "api", MARK),
        ("/api/custom/apis/", "resource", "things"),
        ("/api/dashboards/trash/", "uid", "gone"),
        ("/sources/new/", "kind", "prometheus"),
    ] {
        out.push((starts, name, id.to_owned()));
    }
    out
}

/// What stands in for each name of a path.
pub async fn ids(pool: &PgPool) -> Value {
    let id = |sql: &'static str| sqlx::query_scalar::<_, String>(sql).fetch_one(pool);
    let team = id("SELECT id::text FROM team").await.unwrap();
    let org = id("SELECT min(id)::text FROM org").await.unwrap();
    let robot = id("SELECT id::text FROM account WHERE is_service").await.unwrap();
    json!({ "id": "1", "teamId": team, "team": team, "orgId": org, "org_id": org,
        "userId": "1", "user_id": "1", "user": "1", "robot": robot, "resource": "datasources",
        "role": "Viewer", "panel": "1", "token_id": "1", "version": "1", "other": "1",
        "z": "1", "x": "1", "y": "1" })
}

/// What the first org holds, one hash per table.
async fn digest(pool: &PgPool) -> Vec<String> {
    let mut out = Vec::new();
    for table in [
        "dashboard",
        "folder",
        "data_source",
        "team",
        "alert_rule",
        "contact_point",
        "playlist",
        "library_element",
        "annotation",
    ] {
        let sql = format!(
            "SELECT '{table} ' || coalesce(md5(string_agg(t::text, '' ORDER BY t::text)), '')
             FROM {table} t WHERE org_id = (SELECT min(id) FROM org)"
        );
        out.push(sqlx::query_scalar(&sql).fetch_one(pool).await.unwrap());
    }
    out
}

/// The path with something that exists in the first org in every place.
pub fn filled(ids: &Value, made: &[(&str, &str, String)], path: &str) -> String {
    path.split('/')
        .map(|part| {
            let Some(name) = part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) else {
                return part.to_owned();
            };
            // A data source passes on only the resources its plugin offers.
            if name == "*path" && path.contains("/resources/") {
                return "api/v1/rules".to_owned();
            }
            if let Some((.., id)) = made
                .iter()
                .find(|(starts, of, _)| path.starts_with(starts) && *of == name)
            {
                return id.clone();
            }
            match &ids[name] {
                Value::String(value) => value.clone(),
                _ => "mk".to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// What a route needs and the body to send it.
type Table = std::collections::BTreeMap<(String, String), (&'static str, Value)>;

fn table(text: &'static str) -> Table {
    text.lines()
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with('#')
                && !line.split('\t').nth(1).is_some_and(|path| path.starts_with("/apis/"))
        })
        .map(|line| {
            let mut columns = line.split('\t');
            let mut next = || columns.next().unwrap_or_default();
            let route = (next().to_owned(), next().to_owned());
            let need = next();
            // The Grafana action, see `every_route_names_the_grafana_action_it_stands_for`.
            next();
            let body = next();
            let body = if body.is_empty() {
                json!({})
            } else {
                serde_json::from_str(body).unwrap()
            };
            (route, (need, body))
        })
        .collect()
}

/// Why the four answers are not what `need` allows. `none`, `outsider`, `viewer`, `editor`.
fn wrong(need: &str, path: &str, [none, outsider, viewer, editor]: [u16; 4]) -> Vec<&'static str> {
    let level = match need {
        "open" => 0,
        "member" => 1,
        "editor" => 2,
        "admin" => 3,
        "server" => 4,
        _ => return vec!["the table names no known need"],
    };
    // A refusal may hide that the thing exists, but only where the path names one.
    let refused = |status: u16| status == 403 || (status == 404 && path.contains('{'));
    let mut out = Vec::new();
    if level > 0 && none != 401 {
        out.push("answers without a session");
    }
    for (role, status) in [(1, viewer), (2, editor)] {
        let who = if role == 1 { "viewer" } else { "editor" };
        if level > role && !refused(status) {
            out.push(if who == "viewer" {
                "lets a viewer in"
            } else {
                "lets an editor in"
            });
        }
        if level > 0 && level <= role && matches!(status, 401 | 403) {
            out.push(if who == "viewer" {
                "refuses a viewer"
            } else {
                "refuses an editor"
            });
        }
    }
    if level == 4 && !refused(outsider) {
        out.push("lets the admin of another org in");
    }
    out
}

#[sqlx::test]
async fn every_api_route_asks_for_what_the_table_says(pool: PgPool) {
    let all = routes();
    let table = table(include_str!("route_access.tsv"));
    let listed: BTreeSet<(String, String)> = table
        .keys()
        .filter(|(_, path)| path.starts_with("/api/"))
        .cloned()
        .collect();
    let new: Vec<_> = all.difference(&listed).collect();
    let gone: Vec<_> = listed.difference(&all).collect();
    assert!(new.is_empty(), "add to src/route_access.tsv: {new:?}");
    assert!(
        gone.is_empty(),
        "no longer routes, remove from src/route_access.tsv: {gone:?}"
    );

    setup(&pool).await;
    sqlx::query("DELETE FROM alert_provenance WHERE kind = 'rule' AND key = 'mk'")
        .execute(&pool)
        .await
        .unwrap();
    let ids = ids(&pool).await;
    let made = objects(&pool).await;

    let mut answers = std::collections::BTreeMap::<&(String, String), [u16; 4]>::new();
    let mut problems = Vec::new();
    let before = digest(&pool).await;
    // The other org first: whatever it asks, nothing of the first org is read or changed. Then the
    // people of the first org, reading first, removing last, those who should get least first.
    for (place, who) in [
        (1, Some("outsider")),
        (0, None),
        (2, Some("viewer")),
        (3, Some("editor")),
    ] {
        for methods in [&["GET"][..], &["POST", "PUT", "PATCH"], &["DELETE"]] {
            for route in all.iter().filter(|(method, _)| methods.contains(&method.as_str())) {
                let (method, path) = route;
                let body = table[route].1.clone();
                let (status, answer) = asked(&pool, method, &filled(&ids, &made, path), who, body).await;
                // A public link answers whoever holds it, that is what it is for.
                if who == Some("outsider") && table[route].0 != "open" && answer.contains(MARK) {
                    problems.push(format!("{method} {path}: shows another org what the first one holds"));
                }
                answers.entry(route).or_default()[place] = status;
            }
        }
        if who == Some("outsider") {
            assert_eq!(
                before,
                digest(&pool).await,
                "the other org changed something of the first"
            );
        }
    }
    for (route, statuses) in answers {
        let (method, path) = route;
        let need = table[route].0;
        for why in wrong(need, path, statuses) {
            problems.push(format!("{method} {path} needs {need}: {why}, {statuses:?}"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Every route of `src/ui` outside `/api`.
fn pages() -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui"), "/", &mut out);
    out.retain(|(_, path)| !path.starts_with("/api/"));
    out
}

fn form(body: &Value) -> String {
    let encode = |text: &str| -> String {
        text.bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => char::from(b).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    let pairs = body.as_object().into_iter().flatten();
    pairs
        .map(|(name, value)| format!("{}={}", encode(name), encode(value.as_str().unwrap_or_default())))
        .collect::<Vec<_>>()
        .join("&")
}

/// Adds what the form extractor misses, `false` when it says nothing usable.
fn mend_form(body: &mut Value, complaint: &str) -> bool {
    let Some((_, detail)) = complaint.split_once("form body: ") else {
        return false;
    };
    if let Some((_, rest)) = detail.split_once("missing field `") {
        let name = rest.split('`').next().unwrap_or_default();
        body[name] = json!("mk");
        return true;
    }
    let Some((name, problem)) = detail.split_once(": ") else {
        return false;
    };
    body[name] = json!(if problem.contains("digit") { "1" } else { "true" });
    true
}

#[sqlx::test]
async fn every_page_asks_for_what_the_table_says(pool: PgPool) {
    let all = pages();
    let table = table(include_str!("page_access.tsv"));
    let listed: BTreeSet<(String, String)> = table.keys().cloned().collect();
    let new: Vec<_> = all.difference(&listed).collect();
    let gone: Vec<_> = listed.difference(&all).collect();
    assert!(new.is_empty(), "add to src/page_access.tsv: {new:?}");
    assert!(
        gone.is_empty(),
        "no longer routes, remove from src/page_access.tsv: {gone:?}"
    );

    setup(&pool).await;
    let ids = ids(&pool).await;
    let made = objects(&pool).await;
    let mut answers = std::collections::BTreeMap::<&(String, String), [u16; 4]>::new();
    let mut problems = Vec::new();
    let before = digest(&pool).await;
    // The other org first, its admin and a plain member. No session is `None`.
    for (place, who) in [
        (Some(1), Some("outsider")),
        (None, Some("stranger")),
        (Some(0), None),
        (Some(2), Some("viewer")),
        (Some(3), Some("editor")),
    ] {
        for method in ["GET", "POST"] {
            for route in all.iter().filter(|(m, _)| m == method) {
                let (method, path) = route;
                let mut url = filled(&ids, &made, path);
                let mut body = json!({});
                let mut got = (0, String::new());
                for _ in 0..20 {
                    got = ask(&pool, method, &url, who, &body).await;
                    // A page about one file of many takes its path from the query.
                    if let Some((_, missing)) = got.1.split_once("query string: missing field `") {
                        let name = missing.split('`').next().unwrap_or_default();
                        url.push_str(&format!("{}{name}=mk", if url.contains('?') { '&' } else { '?' }));
                        continue;
                    }
                    if got.0 != 422 || !mend_form(&mut body, &got.1) {
                        break;
                    }
                }
                let other_org = matches!(who, Some("outsider" | "stranger"));
                if other_org && table[route].0 != "open" && got.1.contains(MARK) {
                    problems.push(format!("{method} {path}: shows another org what the first one holds"));
                }
                if let Some(place) = place {
                    answers.entry(route).or_default()[place] = got.0;
                }
            }
        }
        if place != Some(0) && place != Some(2) && place != Some(3) {
            assert_eq!(before, digest(&pool).await, "another org changed something");
        }
    }
    for (route, statuses) in answers {
        let (method, path) = route;
        let need = table[route].0;
        for why in wrong(need, path, statuses) {
            problems.push(format!("{method} {path} needs {need}: {why}, {statuses:?}"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Routes open to a lower role than the one `boot_permissions.tsv` gives the action to. Each group
/// says why, a new one has to as well.
const WIDER_THAN_GRAFANA: &[&str] = &[
    // Checked in the handler: only a variable of a folder, for its editors.
    "POST /api/dashboards/variables/promote",
    // Grafana's Editors write and read policies through a managed role, not a fixed one:
    // pkg/services/sqlstore/migrations/accesscontrol/alerting.go (managedRoutesPermissions).
    "DELETE /api/v1/provisioning/policies",
    "GET /api/v1/provisioning/policies",
    "PUT /api/v1/provisioning/policies",
    "GET /api/v1/provisioning/policies/export",
    "GET /api/v1/provisioning/policies/export/",
    "GET /api/v1/provisioning/policy-trees",
    "DELETE /api/v1/provisioning/policy-trees/{name}",
    "GET /api/v1/provisioning/policy-trees/{name}",
    "PUT /api/v1/provisioning/policy-trees/{name}",
    // A folder's editors have its variables (ossaccesscontrol/folder.go), the whole org's are an
    // Admin's: the handler looks at where the variable is.
    "POST /apis/dashboard.grafana.app/v2beta1/namespaces/{namespace}/variables",
    "PATCH /apis/dashboard.grafana.app/v2beta1/namespaces/{namespace}/variables/{name}",
    "DELETE /apis/dashboard.grafana.app/v2beta1/namespaces/{namespace}/variables/{name}",
];

/// Grafana's actions that its frontend is not told of, an Admin's or above.
const UNSENT: &[&str] = &[
    "datasources.permissions:read",
    "datasources.permissions:write",
    "plugins:install",
    "roles:delete",
    "roles:write",
];

/// How many routes stand for no Grafana action, by the reason given.
const WITHOUT_ACTION: [(&str, usize); 4] = [
    // No session at all.
    ("-:open", 7),
    // What is the caller's own.
    ("-:own", 36),
    // What every page needs to open.
    ("-:shell", 8),
    // What Grafana has no action for.
    ("-:zenith", 62),
];

#[test]
fn every_route_names_the_grafana_action_it_stands_for() {
    let mut held = std::collections::HashMap::<&str, u8>::new();
    for (role, action) in include_str!("boot_permissions.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
    {
        let rank = match role {
            "Viewer" => 1,
            "Editor" => 2,
            "Admin" => 3,
            _ => 4,
        };
        held.entry(action)
            .and_modify(|low| *low = (*low).min(rank))
            .or_insert(rank);
    }
    held.extend(UNSENT.iter().map(|action| (*action, 3)));
    let mut without = std::collections::BTreeMap::<&str, usize>::new();
    let mut wider = Vec::new();
    for line in include_str!("route_access.tsv")
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let columns: Vec<&str> = line.split('\t').collect();
        let [method, path, need, action, ..] = columns[..] else {
            panic!("no action for {line}");
        };
        if action.starts_with('-') {
            *without.entry(action).or_default() += 1;
            continue;
        }
        // The action follows the kind of thing named by the path.
        if action == "*resource" {
            assert!(path.starts_with("/api/access-control/{resource}/"), "{line}");
            continue;
        }
        let any = action.contains('|');
        let ranks = action.split(['|', ',']).map(|name| {
            *held
                .get(name)
                .unwrap_or_else(|| panic!("unknown action {name}: {line}"))
        });
        let least = if any { ranks.min() } else { ranks.max() };
        let level = match need {
            "open" => 0,
            "member" => 1,
            "editor" => 2,
            "admin" => 3,
            _ => 4,
        };
        if least.unwrap_or(4) > level {
            wider.push(format!("{method} {path}"));
        }
    }
    assert_eq!(without.into_iter().collect::<Vec<_>>(), WITHOUT_ACTION);
    assert_eq!(wider, WIDER_THAN_GRAFANA);
}

/// Over the whole table: an action taken from the role closes every route that stands for it.
#[sqlx::test]
async fn a_route_is_closed_once_its_action_is_taken_from_the_role(pool: PgPool) {
    ask(&pool, "GET", "/api/user", Some("admin"), &Value::Null).await;
    sqlx::query(
        "UPDATE org_member m SET role = 'Admin' FROM account a
         WHERE a.id = m.account_id AND a.email = 'admin@example.com'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut open = Vec::new();
    for line in include_str!("route_access.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
    {
        let column: Vec<&str> = line.split('\t').collect();
        let (method, route, least, actions) = (column[0], column[1], column[2], column[3]);
        if least == "server" || least == "open" || actions.starts_with('-') {
            continue;
        }
        let path: Vec<&str> = route
            .split('/')
            .map(|part| match part {
                "{resource}" => "folders",
                part if part.starts_with('{') => "1",
                part => part,
            })
            .collect();
        let gone: Vec<&str> = match actions {
            "*resource" => vec!["folders.permissions:read", "folders.permissions:write"],
            actions => actions.split(['|', ',']).collect(),
        };
        sqlx::query("DELETE FROM basic_role_removed")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO basic_role_removed (org_id, role, action) SELECT 1, 'Admin', unnest($1::text[])")
            .bind(&gone)
            .execute(&pool)
            .await
            .unwrap();
        let body = column
            .get(4)
            .and_then(|b| serde_json::from_str(b).ok())
            .unwrap_or(json!({}));
        let (status, _) = asked(&pool, method, &path.join("/"), Some("admin"), body).await;
        if status != 403 {
            open.push(format!("{status} {method} {route}"));
        }
    }
    assert!(open.is_empty(), "{open:#?}");
}

/// A route outside `/api` that is in neither list would be refused to every role an org changed,
/// without anyone having decided that.
#[test]
fn every_route_outside_the_api_is_listed() {
    let mut found = BTreeSet::new();
    scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), "/", &mut found);
    let pages = table(include_str!("page_access.tsv"));
    let missing: Vec<_> = found
        .iter()
        .filter(|(_, path)| !path.starts_with("/api/") && !path.starts_with("/apis"))
        .filter(|route| !pages.contains_key(*route))
        .filter(|(method, path)| {
            !crate::access::basic::OUTSIDE
                .iter()
                .any(|(of, route, _)| of == method && route == path)
        })
        .collect();
    assert!(missing.is_empty(), "add to OUTSIDE in basic.rs: {missing:?}");
}

/// The same for `/apis`, where the action is read off the path.
#[test]
fn every_route_under_apis_is_understood_by_the_gate() {
    let mut found = BTreeSet::new();
    scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), "/apis", &mut found);
    let unknown: Vec<_> = found
        .iter()
        .filter(|(method, path)| {
            let method = method.parse().unwrap();
            crate::access::basic::apis(&method, path).is_none()
        })
        .collect();
    assert!(
        !found.is_empty() && unknown.is_empty(),
        "add to apis() in basic.rs: {unknown:?}"
    );
}
