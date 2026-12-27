//! Every option of every panel kind, as listed in docs/parity/panel-options.tsv, has to change what
//! the panel shows, and the editor has to have a box for it. An option that is read but changes
//! nothing counts as missing.
//! Dependencies: the option list, option_fixtures.json, the built-in test data source. Main: the
//! test below. Side effects: a database of its own.

use std::fmt::Write as _;

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{
    draw_marked,
    tests::{save, send, source},
};
use crate::{
    data::query::Range,
    tests::call,
    ui::{chart::Event, panels, table},
};

/// Alert rules with firing and quiet alerts, annotations and a few dashboards, so that the panels
/// that list them have something to filter and order.
async fn seed(pool: &PgPool) {
    let post = |path: &'static str, body: Value| async move {
        let (status, out) = call(pool, "POST", path, Some("superadmin"), Some(body)).await;
        assert!(status < 300, "{path}: {out}");
    };
    post("/api/folders", json!({ "uid": "zzf", "title": "zzfolder" })).await;
    for (uid, title, tag) in [
        ("zz1", "zzboard one", "max"),
        ("zz2", "zzboard two", "1h"),
        ("zz3", "Other", "zz"),
    ] {
        let board = json!({ "uid": uid, "title": title, "tags": [tag], "panels": [] });
        post("/api/dashboards/db", json!({ "folderUid": "zzf", "dashboard": board })).await;
    }
    for (at, tag, dashboard) in [
        (600, "zz", "zzboard"),
        (900, "max", "zz1"),
        (1200, "1h", "zzboard"),
        (-90_000, "zz", "zz2"),
    ] {
        let time = RANGE.from + at * 1000;
        let note = json!({ "text": format!("zznote {at}"), "tags": [tag], "time": time, "dashboardUID": dashboard,
            "panelId": 1 });
        post("/api/annotations", note).await;
    }
    for (uid, title, group) in [
        ("zzr1", "zzrule disk", "g1"),
        ("zzr2", "Errors", "g2"),
        ("zzr3", "Quiet", "g3"),
    ] {
        let rule = json!({ "uid": uid, "folderUID": "zzf", "ruleGroup": group, "title": title, "condition": "A",
            "data": [{ "refId": "A", "datasourceUid": "test", "model": {} }],
            "annotations": if uid == "zzr1" { json!({ "__dashboardUid__": "zzboard", "__panelId__": "1" }) } else { json!({}) } });
        post("/api/v1/provisioning/alert-rules", rule).await;
    }
    for (uid, team, state, since, reason) in [
        ("zzr1", "db", "Pending", 1_699_000_000_i64, ""),
        ("zzr2", "web", "Firing", 1_698_000_000, ""),
        ("zzr2", "db", "Firing", 1_697_000_000, "No data"),
        ("zzr2", "ops", "Firing", 1_696_000_000, "Error"),
        ("zzr2", "qa", "Recovering", 1_695_000_000, ""),
    ] {
        sqlx::query(
            "INSERT INTO alert_instance (org_id, rule_uid, key, labels, state, value, reason, missed, queries)
             SELECT org_id, uid, $2, $3, $4, 1, $5, 0, '{}' FROM alert_rule WHERE uid = $1",
        )
        .bind(uid)
        .bind(team)
        .bind(json!({ "team": team }))
        .bind(json!({ "state": state, "since": since, "fired": since }))
        .bind(reason)
        .execute(pool)
        .await
        .unwrap();
    }
    for path in ["/d/zz2", "/d/zz1"] {
        send(pool, "superadmin", path, None).await;
    }
    let (status, out) = call(
        pool,
        "POST",
        "/api/user/stars/dashboard/uid/zz1",
        Some("superadmin"),
        None,
    )
    .await;
    assert!(status < 300, "{out}");
}

const LIST: &str = include_str!("../../../docs/parity/panel-options.tsv");
const FIXTURES: &str = include_str!("option_fixtures.json");
const RANGE: Range = Range {
    from: 1_700_000_000_000,
    to: 1_700_003_600_000,
};

/// Sets `a.0.b` in a panel. What follows `#` only tells rows of the same option apart.
fn set(panel: &mut Value, path: &str, value: &Value) {
    let path = path.split('#').next().unwrap_or_default();
    let mut at = panel;
    for key in path.split('.') {
        at = match key.parse::<usize>() {
            Ok(index) => {
                if !at.is_array() {
                    *at = json!([]);
                }
                let list = at.as_array_mut().unwrap();
                while list.len() <= index {
                    list.push(json!({}));
                }
                &mut list[index]
            }
            Err(_) => {
                if !at.is_object() {
                    *at = Value::Object(Map::new());
                }
                &mut at[key]
            }
        };
    }
    *at = value.clone();
}

async fn drawn(pool: &PgPool, panel: &Value) -> String {
    let page = table::Page {
        query: vec![("from".into(), "now-6h".into()), ("var-zz".into(), "1".into())],
        root: Some(String::new()),
        ..table::Page::default()
    };
    let account = (1, "Admin".to_owned());
    // A span and two moments close together, so that the options of annotations have something
    // to change.
    let events = [
        (600, Some(1200), "zzevent"),
        (2000, None, "zzfirst"),
        (2010, None, "zzsecond"),
    ]
    .map(|(from, to, text)| Event {
        from: RANGE.from / 1000 + from,
        to: to.map(|to| RANGE.from / 1000 + to),
        text: text.into(),
        panel: 0,
        level: "",
        filter: None,
    });
    let view = draw_marked(
        pool.clone(),
        1,
        account,
        panel.clone(),
        RANGE,
        "p1".into(),
        (events.as_slice(), &page),
    )
    .await;
    // A note says what is left out, which is no effect of the option.
    // The page puts the buttons of actions under the panel.
    let buttons: Vec<String> = panels::actions::buttons(panel, "", "")
        .into_iter()
        .map(|b| b.title)
        .collect();
    format!("{:?} {} {:?} {buttons:?}", view.heading, view.html, view.errors)
}

/// The boxes of the editor. They differ when one of them shows the option that was set.
fn boxes(panel: &Value) -> String {
    let own = panels::option_boxes(panel).unwrap();
    own + &panels::standard::form(panel).unwrap()
}

#[sqlx::test]
async fn every_option_changes_what_its_panel_shows(pool: PgPool) {
    source(&pool).await;
    send(&pool, "superadmin", "/dashboards", None).await;
    save(
        &pool,
        json!({ "uid": "zzboard", "title": "Board", "tags": ["zz"], "panels": [] }),
    )
    .await;
    seed(&pool).await;
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let (mut wrong, mut counts) = (String::new(), [0; 4]);
    for line in LIST.lines().filter(|l| !l.starts_with('#')) {
        let cells: Vec<&str> = line.split('\t').collect();
        let [kind, path, state, tries, with, note] = cells[..] else {
            panic!("not six columns: {line}");
        };
        let mut panel = fixtures[kind].clone();
        panel["type"] = json!(kind);
        let with: Map<String, Value> = serde_json::from_str(with).unwrap_or_else(|e| panic!("{line}: {e}"));
        with.iter().for_each(|(path, value)| set(&mut panel, path, value));
        let tries: Vec<Value> = serde_json::from_str(tries).unwrap_or_else(|e| panic!("{line}: {e}"));
        let plain = drawn(&pool, &panel).await;
        let mut works = None;
        for value in &tries {
            let mut changed = panel.clone();
            set(&mut changed, path, value);
            if drawn(&pool, &changed).await != plain {
                // The unit has its box beside the title.
                let boxed = path.ends_with("defaults.unit") || boxes(&changed) != boxes(&panel);
                works = Some((value, boxed || note.starts_with("no box:")));
                break;
            }
        }
        let problem = match (state, works) {
            ("done", Some((_, true))) | ("drawn", Some((_, false))) | ("todo", None) => None,
            ("done" | "drawn", None) => Some("changes nothing".to_owned()),
            ("done", Some(_)) => Some("has no box in the editor".to_owned()),
            ("todo" | "drawn", Some((value, boxed))) => {
                let state = if boxed { "done" } else { "drawn" };
                Some(format!("is {state} with {value}"))
            }
            ("n/a" | "upstream", _) => note.is_empty().then(|| "has no reason".to_owned()),
            _ => Some("has an unknown state".to_owned()),
        };
        // What the upstream interface draws is checked in a browser, and counts as done.
        let state = if state == "upstream" { "done" } else { state };
        counts[["done", "drawn", "todo", "n/a"]
            .iter()
            .position(|s| *s == state)
            .unwrap_or(2)] += 1;
        if let Some(problem) = problem {
            let _ = writeln!(wrong, "OPTION\t{kind}\t{path}\t{problem}");
        }
    }
    let [done, drawn, todo, left_out] = counts;
    assert!(
        wrong.is_empty(),
        "{done} done, {drawn} drawn, {todo} todo, {left_out} n/a\n{wrong}"
    );
}
