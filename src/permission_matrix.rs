//! Every `/api` route, asked by four people, against what `route_access.tsv` says it needs.
//! The routes are read from the source, so a new one without a line in the table fails the test.

use std::{collections::BTreeSet, fmt::Write as _, path::Path, time::Duration};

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
    let value = &source[start..start + source[start..].find(';').unwrap()];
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

fn scan(folder: &Path, out: &mut BTreeSet<(String, String)>) {
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            scan(&path, out);
            continue;
        }
        let name = path.to_string_lossy();
        if !name.ends_with(".rs") || name.contains("tests") || name.ends_with("permission_matrix.rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        let code = source.split("#[cfg(test)]\nmod ").next().unwrap();
        for call in code.split(".route(").skip(1) {
            let argument = argument(call);
            // `rule.route()` of an alert is no route.
            if argument.trim().is_empty() {
                continue;
            }
            let (paths, handlers) = paths(&source, argument);
            for path in paths.iter().filter(|path| path.starts_with("/api/")) {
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
                assert!(out.len() > before, "no method read for {path} in {name}");
            }
        }
    }
}

fn routes() -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
    out
}

/// Ask as `who`, `None` without a session.
async fn ask(pool: &PgPool, method: &str, path: &str, who: Option<&str>, body: &Value) -> (u16, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(who) = who {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut claims = sso::tests::claims("user", now + 60);
        claims["email"] = json!(format!("{who}@example.com"));
        request = request.header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
    }
    let body = if method == "GET" {
        String::new()
    } else {
        body.to_string()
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
async fn asked(pool: &PgPool, method: &str, path: &str, who: Option<&str>) -> (u16, String, Value) {
    let mut body = json!({});
    for _ in 0..20 {
        let (status, answer) = ask(pool, method, path, who, &body).await;
        if status != 422 || !mend(&mut body, &answer) {
            return (status, answer, body);
        }
    }
    (422, String::new(), body)
}

const MARK: &str = "zzmark";

/// Objects of the first org, all named with `MARK`, and the three people with a session.
async fn setup(pool: &PgPool) {
    const ADMIN: Option<&str> = Some("superadmin");
    let team = json!({ "name": format!("{MARK}-team") });
    let source = json!({ "name": format!("{MARK}-source"), "uid": "mk", "type": "prometheus",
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
    for who in ["viewer", "editor", "outsider"] {
        ask(pool, "GET", "/api/user", Some(who), &Value::Null).await;
    }
    for sql in [
        "UPDATE org_member m SET role = 'Editor' FROM account a WHERE a.id = m.account_id AND a.email = 'editor@example.com'",
        "UPDATE org_member m SET role = 'Viewer' FROM account a WHERE a.id = m.account_id AND a.email = 'viewer@example.com'",
        "UPDATE org_member m SET role = 'Admin', org_id = (SELECT id FROM org WHERE name = 'Other')
         FROM account a WHERE a.id = m.account_id AND a.email = 'outsider@example.com'",
        "UPDATE account SET current_org_id = (SELECT id FROM org WHERE name = 'Other')
         WHERE email = 'outsider@example.com'",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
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
fn filled(pool_ids: &Value, path: &str) -> String {
    path.split('/')
        .map(|part| {
            let Some(name) = part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) else {
                return part.to_owned();
            };
            match &pool_ids[name] {
                Value::String(value) => value.clone(),
                _ => "mk".to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[sqlx::test]
async fn every_api_route_asks_for_what_the_table_says(pool: PgPool) {
    setup(&pool).await;
    let id = |sql: &'static str| sqlx::query_scalar::<_, String>(sql).fetch_one(&pool);
    let team = id("SELECT id::text FROM team").await.unwrap();
    let org = id("SELECT min(id)::text FROM org").await.unwrap();
    let robot = id("SELECT id::text FROM account WHERE is_service").await.unwrap();
    let ids = json!({ "id": "1", "teamId": team, "team_id": team, "orgId": org, "org_id": org,
        "userId": "1", "user_id": "1", "accountId": robot, "serviceAccountId": robot });

    let all = routes();
    let mut lines = std::collections::BTreeMap::<(String, String), Vec<String>>::new();
    let before = digest(&pool).await;
    // The other org first: whatever it asks, nothing of the first org is read or changed. Then the
    // people of the first org, reading first, removing last, those who should get least first.
    for who in [Some("outsider"), None, Some("viewer"), Some("editor")] {
        for methods in [&["GET"][..], &["POST", "PUT", "PATCH"], &["DELETE"]] {
            for (method, path) in all.iter().filter(|(method, _)| methods.contains(&method.as_str())) {
                let (status, answer, body) = asked(&pool, method, &filled(&ids, path), who).await;
                let leak = who == Some("outsider") && answer.contains(MARK);
                let mut cell = format!("{status}{}", if leak { "!LEAK" } else { "" });
                if method != "GET" && who == Some("viewer") && status != 403 {
                    let said: String = answer.chars().take(100).filter(|c| !c.is_control()).collect();
                    let _ = write!(cell, "\t{body}\t{said}");
                }
                lines.entry((method.clone(), path.clone())).or_default().push(cell);
            }
        }
        if who == Some("outsider") {
            let after = digest(&pool).await;
            assert_eq!(before, after, "the other org changed something of the first");
        }
    }
    let mut seen = String::new();
    for ((method, path), cells) in &lines {
        let _ = writeln!(seen, "MATRIX\t{method}\t{path}\t{}", cells.join("\t"));
    }
    panic!("{} routes\n{seen}", all.len());
}
