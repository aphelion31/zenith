//! The fields of every answer of a GET route, against `docs/parity/api-fields.tsv`, which lists
//! what the public contract names. A client written for that contract reads these.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    alerting::convert::tests::send,
    permission_matrix::{filled, ids, objects, setup},
    tests::call,
};

const LIST: &str = include_str!("../docs/parity/api-fields.tsv");
const ADMIN: Option<&str> = Some("superadmin");

type Found = BTreeMap<String, &'static str>;

/// Every field below `value` with its type. A field that is `null` once and filled in another item
/// of the same list has the type of the filled one.
fn fields(value: &Value, path: &str, out: &mut Found) {
    match value {
        Value::Object(object) => {
            for (name, value) in object {
                let path = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path}.{name}")
                };
                let kind = match value {
                    Value::Null => "null",
                    Value::Bool(_) => "boolean",
                    Value::Number(number) if number.is_f64() => "number",
                    Value::Number(_) => "integer",
                    Value::String(_) => "string",
                    Value::Array(_) => "array",
                    Value::Object(_) => "object",
                };
                let known = out.entry(path.clone()).or_insert(kind);
                if *known == "null" {
                    *known = kind;
                }
                fields(value, &path, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| fields(item, &format!("{path}[]"), out)),
        _ => {}
    }
}

/// Fills every optional field of the objects that `objects` made. `made` finds their ids.
async fn enrich(pool: &PgPool, made: impl Fn(&str) -> String) -> Vec<String> {
    let mut problems = Vec::new();
    let query = json!([{ "refId": "A", "datasourceUid": "mk", "model": { "expr": "up" } }]);
    let own = json!({ "receiver": "zzmark-contact", "group_by": ["a"], "group_wait": "1s", "group_interval": "1m",
        "repeat_interval": "1h", "mute_time_intervals": ["mk"], "active_time_intervals": ["mk"] });
    let tree = json!({ "receiver": "zzmark-contact", "group_by": ["a"], "group_wait": "1s", "group_interval": "1m",
        "repeat_interval": "1h", "routes": [{ "receiver": "zzmark-contact", "continue": true, "group_by": ["a"],
            "group_wait": "1s", "group_interval": "1m", "repeat_interval": "1h", "object_matchers": [["a", "=", "b"]],
            "mute_time_intervals": ["mk"], "active_time_intervals": ["mk"],
            "routes": [{ "receiver": "zzmark-contact" }] }] });
    let preferences = json!({ "homeDashboardUID": "mk", "homeURL": "/d/mk", "language": "id-ID", "theme": "dark",
        "timezone": "utc", "weekStart": "monday", "navbar": { "bookmarkUrls": ["/explore"] },
        "queryHistory": { "homeTab": "starred" } });
    let variable = json!([{ "name": "env", "type": "custom", "query": "a,b" }]);
    let board = |uid: &str| {
        json!({ "folderUid": "mk", "dashboard": { "uid": uid, "title": uid, "description": "x",
            "templating": { "list": variable }, "annotations": { "list": [{ "name": "n", "enable": true,
                "hide": false, "iconColor": "red", "type": "tags", "builtIn": 0, "placement": "inControlsMenu",
                "datasource": { "type": "grafana", "uid": "-- Grafana --" },
                "filter": { "exclude": false, "ids": [1] },
                "target": { "type": "tags", "limit": 10, "matchAny": true, "tags": ["t"] } }] },
            "panels": [{ "id": 1, "type": "text", "title": "p", "libraryPanel": { "uid": "mk", "name": "m" } }] } })
    };
    let intervals = json!([{ "times": [{ "start_time": "01:00", "end_time": "02:00" }], "weekdays": ["monday"],
        "days_of_month": ["1"], "months": ["1"], "years": ["2030"], "location": "Asia/Jakarta" }]);
    let report = json!({ "name": "r", "recipients": "a@example.com", "replyTo": "b@example.com", "subject": "s",
        "message": "m", "formats": ["pdf"], "enableCsv": true, "enableDashboardUrl": true, "scaleFactor": 2,
        "state": "scheduled", "urls": [{ "title": "t", "url": "https://example.com" }],
        "options": { "orientation": "portrait", "layout": "grid", "pdfCombineOneFile": true, "csvEncoding": "utf-8",
            "pdfShowTemplateVariables": true, "timeRange": { "from": "now-1h", "to": "now" } },
        "schedule": { "frequency": "monthly", "startDate": "2030-01-01T00:00:00Z", "endDate": "2031-01-01T00:00:00Z",
            "timeZone": "UTC", "dayOfMonth": "last", "workdaysOnly": false, "intervalAmount": 1,
            "intervalFrequency": "days" },
        "dashboards": [{ "dashboard": { "uid": "mk" }, "timeRange": { "from": "now-1h", "to": "now" },
            "reportVariables": { "env": "a" } }] });
    let settings = json!({ "footerFontFamily": "times", "footerItems": [{ "type": "text", "value": "x",
        "color": "#ff0000", "fontSize": "9", "fontStyle": "italic", "fontWeight": "bold" }],
        "branding": { "emailFooterMode": "sent-by", "emailFooterText": "x", "emailFooterLink": "https://example.com" } });
    let mut open = board("open");
    open["folderUid"] = json!("");
    let link = json!({ "targetUID": "td", "label": "l", "description": "d", "type": "query", "config": { "field": "a",
        "type": "query", "target": { "expr": "up" }, "transformations": [{ "type": "regex", "field": "a",
            "expression": "(x)", "mapValue": "v" }] } });
    let team = made("team");
    let robot = made("robot");
    for (method, path, body) in [
        ("POST", format!("/api/teams/{team}/members"), json!({ "userId": 1 })),
        (
            "POST",
            "/api/folders/mk/permissions".into(),
            json!({ "items": [
            { "teamId": made("team").parse::<i64>().unwrap(), "permission": 2 }, { "userId": 1, "permission": 4 },
            { "role": "Editor", "permission": 1 }] }),
        ),
        (
            "POST",
            "/api/dashboards/uid/mk/permissions".into(),
            json!({ "items": [
            { "teamId": made("team").parse::<i64>().unwrap(), "permission": 2 }, { "userId": 1, "permission": 4 },
            { "role": "Editor", "permission": 1 }] }),
        ),
        (
            "POST",
            format!("/api/access-control/datasources/mk/teams/{team}"),
            json!({ "permission": "Edit" }),
        ),
        (
            "POST",
            "/api/access-control/datasources/mk/users/1".into(),
            json!({ "permission": "Admin" }),
        ),
        (
            "PUT",
            "/api/access-control/roles/mk".into(),
            json!({ "uid": "mk", "name": "zzmark", "displayName": "M",
            "description": "d", "group": "g", "hidden": false, "version": 2,
            "permissions": [{ "action": "teams:read", "scope": "teams:*" }] }),
        ),
        (
            "POST",
            "/api/access-control/users/1/roles".into(),
            json!({ "roleUid": "mk" }),
        ),
        (
            "POST",
            format!("/api/access-control/teams/{team}/roles"),
            json!({ "roleUid": "mk" }),
        ),
        ("POST", "/api/datasources/mk/cache".into(), json!({ "enabled": true })),
        (
            "POST",
            "/api/datasources".into(),
            json!({ "uid": "td", "name": "td", "type": "testdata" }),
        ),
        ("POST", "/api/datasources/uid/mk/correlations".into(), link),
        (
            "POST",
            "/api/folders".into(),
            json!({ "uid": "child", "title": "child", "parentUid": "mk" }),
        ),
        (
            "PUT",
            "/api/v1/provisioning/mute-timings/mk".into(),
            json!({ "name": "mk", "time_intervals": intervals }),
        ),
        ("PUT", "/api/v1/provisioning/policies".into(), tree),
        (
            "PUT",
            "/api/v1/provisioning/alert-rules/mk".into(),
            json!({ "uid": "mk", "folderUID": "mk", "ruleGroup": "mk",
            "title": "zzmark-rule", "condition": "A", "data": query, "for": "1m", "keep_firing_for": "1m",
            "missingSeriesEvalsToResolve": 3, "labels": { "a": "b" }, "notification_settings": own,
            "annotations": { "__dashboardUid__": "mk", "__panelId__": "1" } }),
        ),
        (
            "POST",
            "/api/v1/provisioning/alert-rules".into(),
            json!({ "uid": "rec", "folderUID": "mk", "ruleGroup": "mk",
            "title": "rec", "data": query, "record": { "metric": "m", "from": "A", "target_datasource_uid": "mk" } }),
        ),
        (
            "PUT",
            "/api/v1/provisioning/policy-trees/tree".into(),
            json!({ "receiver": "zzmark-contact" }),
        ),
        (
            "POST",
            "/api/v1/provisioning/alert-rules".into(),
            json!({ "uid": "pol", "folderUID": "mk", "ruleGroup": "mk", "title": "pol", "condition": "A",
            "data": query, "notification_settings": { "policy": "tree" } }),
        ),
        (
            "PUT",
            made("playlist"),
            json!({ "name": "p", "interval": "5m", "items": [{ "type": "dashboard_by_uid", "value": "mk",
            "title": "t", "order": 1 }] }),
        ),
        (
            "POST",
            "/api/snapshots".into(),
            json!({ "dashboard": { "title": "s" }, "name": "s", "key": "zzsnapshot", "expires": 3600 }),
        ),
        ("POST", "/api/dashboards/db".into(), board("one")),
        ("POST", "/api/dashboards/db".into(), open),
        ("POST", "/api/dashboards/db".into(), board("two")),
        (
            "POST",
            "/api/dashboards/uid/open/public-dashboards".into(),
            json!({ "isEnabled": true, "share": "public", "annotationsEnabled": true,
            "timeSelectionEnabled": true, "recipients": [{ "recipient": "a@example.com" }] }),
        ),
        (
            "POST",
            "/api/annotations".into(),
            json!({ "text": "o", "time": 1, "timeEnd": 2, "tags": ["t"], "dashboardUID": "open", "panelId": 1 }),
        ),
        (
            "POST",
            "/api/annotations".into(),
            json!({ "text": "n", "time": 1, "tags": ["t"], "dashboardUID": "mk",
            "panelId": 1, "data": {} }),
        ),
        ("PUT", format!("/api/reports/{}", made("report")), report),
        ("POST", "/api/reports/settings".into(), settings),
        (
            "POST",
            format!("/api/serviceaccounts/{robot}/tokens"),
            json!({ "name": "t", "secondsToLive": 60 }),
        ),
        ("PUT", "/api/org/preferences".into(), preferences.clone()),
        ("PUT", "/api/user/preferences".into(), preferences.clone()),
        ("PUT", format!("/api/teams/{team}/preferences"), preferences),
    ] {
        let (status, answer) = call(pool, method, &path, ADMIN, Some(body)).await;
        if status >= 300 {
            problems.push(format!("{method} {path}: {status} {answer}"));
        }
    }
    for sql in [
        "INSERT INTO alert_history (org_id, rule_uid, at, labels, previous, current, reason)
         VALUES (1, 'mk', to_timestamp(5), '{}', 'Normal', 'Firing', '')",
        "INSERT INTO git_sync (org_id, url, token, path, folder, interval_minutes)
         VALUES (1, 'https://example.com', '', '', 'zzmark-folder', 1000)",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    problems
}

/// What to ask besides the plain path, for fields that only some answers have.
fn also(route: &str) -> &'static [&'static str] {
    match route {
        "/api/search" => &["/api/search?sort=views-desc&usage=true", "/api/search?deleted=true"],
        "/api/folders" => &["/api/folders?parentUid=mk"],
        "/api/folders/{uid}" => &["/api/folders/child"],
        "/api/v1/provisioning/alert-rules/{uid}" => &[
            "/api/v1/provisioning/alert-rules/rec",
            "/api/v1/provisioning/alert-rules/pol",
        ],
        "/api/v1/provisioning/alert-rules/{uid}/export" => &["/api/v1/provisioning/alert-rules/rec/export?format=json"],
        _ => &[],
    }
}

#[sqlx::test]
async fn answers_have_the_fields_of_the_contract(pool: PgPool) {
    setup(&pool).await;
    let made = objects(&pool).await;
    let ids = ids(&pool).await;
    let place = |path: &str| filled(&ids, &made, path);
    let ask = async |path: &str| call(&pool, "GET", path, ADMIN, None).await;
    let mut answers: BTreeMap<String, Found> = BTreeMap::new();
    // Before anyone chooses a dashboard to start on, there is one without a name.
    let home = answers.entry("/api/dashboards/home".into()).or_default();
    fields(&ask("/api/dashboards/home").await.1, "", home);
    let mut problems = enrich(&pool, |what| match what {
        "team" => ids["team"].as_str().unwrap().to_owned(),
        "robot" => ids["robot"].as_str().unwrap().to_owned(),
        "playlist" => place("/api/playlists/{uid}"),
        _ => place("/api/reports/{id}").rsplit_once('/').unwrap().1.into(),
    })
    .await;

    let group = json!({ "name": "mk", "interval": "1m", "query_offset": "1m", "limit": 5, "labels": { "a": "b" },
        "rules": [{ "alert": "up", "expr": "up == 0", "for": "1m", "keep_firing_for": "1m", "labels": { "a": "b" },
            "annotations": { "a": "b" } }, { "record": "a:b", "expr": "up" }] });
    let from = [("x-grafana-alerting-datasource-uid", "mk")];
    let path = "/api/convert/prometheus/config/v1/rules/mk";
    let (status, answer) = send(&pool, "POST", path, &from, &group.to_string()).await;
    if status >= 300 {
        problems.push(format!("{path}: {status} {answer}"));
    }
    // Last, because who is limited by these rules may not save alert rules on the source.
    let team = ids["team"].as_str().unwrap();
    let path = "/api/datasources/uid/mk/lbac/teams";
    let rules = json!({ "rules": [{ "teamId": team, "teamUid": team, "rules": ["{ a=\"b\" }"] }] });
    let (status, answer) = call(&pool, "PUT", path, ADMIN, Some(rules)).await;
    if status >= 300 {
        problems.push(format!("{path}: {status} {answer}"));
    }
    let token = ask("/api/dashboards/uid/open/public-dashboards").await.1["accessToken"].take();
    let token = token.as_str().unwrap_or_default().to_owned();
    let links = ask("/api/datasources/uid/mk/correlations").await.1;
    let link = links
        .as_array()
        .into_iter()
        .flatten()
        .find(|link| link["type"] == "query");
    let link = link.map(|link| link["uid"].as_str().unwrap_or_default().to_owned());

    let mut asked = std::collections::BTreeSet::new();
    for line in LIST.lines().filter(|line| !line.starts_with('#')) {
        let mut columns = line.split('\t');
        let mut next = || columns.next().unwrap_or_default();
        let (route, field, kind, state) = (next(), next(), next(), next());
        if state == "n/a" {
            assert!(!next().is_empty(), "{route} {field}: n/a without a reason");
            continue;
        }
        if asked.insert(route) {
            let plain = match route {
                "/api/access-control/{resource}/{id}" => "/api/access-control/datasources/mk".into(),
                "/api/datasources/uid/{uid}/health" => "/api/datasources/uid/td/health".into(),
                "/api/users/lookup" => {
                    "/api/users/lookup?loginOrEmail=superadmin@example.com&accesscontrol=true".into()
                }
                "/api/snapshots/{key}" => "/api/snapshots/zzsnapshot".into(),
                "/api/dashboards/uid/{uid}/public-dashboards" => "/api/dashboards/uid/open/public-dashboards".into(),
                "/api/datasources/uid/{uid}/correlations/{correlation}" => {
                    format!(
                        "/api/datasources/uid/mk/correlations/{}",
                        link.clone().unwrap_or_default()
                    )
                }
                _ if route.starts_with("/api/public/dashboards/{token}") => route.replace("{token}", &token),
                "/api/dashboards/variables/shared-clusters/occurrences" => {
                    let (_, found) = ask("/api/dashboards/variables/shared-clusters").await;
                    let id = found["clusters"][0]["id"].as_str().unwrap_or_default();
                    format!("{route}?id={id}")
                }
                _ if route.ends_with("/export") => place(route) + "?format=json",
                _ => place(route) + "?accesscontrol=true",
            };
            let extra = also(route).iter().map(|path| (*path).to_owned());
            for path in std::iter::once(plain).chain(extra) {
                let (status, answer) = match route.starts_with("/api/convert/") {
                    // Rule files are answered as YAML.
                    true => {
                        let (status, text) = send(&pool, "GET", &path, &[], "").await;
                        (status, serde_yaml_ng::from_str(&text).unwrap_or(Value::Null))
                    }
                    false => ask(&path).await,
                };
                // Nothing listens behind the source, so its own pages answer with an error, which is the row.
                if status != 200 && !route.contains("/resources/") {
                    problems.push(format!("{path}: {status} {answer}"));
                }
                fields(&answer, "", answers.entry(route.to_owned()).or_default());
            }
        }
        let found = answers[route].get(field).copied();
        let fits = found.is_some_and(|found| {
            found == kind || matches!((found, kind), ("null", _) | (_, "any") | ("integer", "number"))
        });
        match (fits, state) {
            (true, "done") | (false, "todo") => {}
            (true, _) => problems.push(format!("FIELD\t{route}\t{field}\tis there, mark it done")),
            (false, _) => problems.push(format!(
                "FIELD\t{route}\t{field}\t{} not {kind}",
                found.unwrap_or("nothing")
            )),
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
