//! The alert rules of the org with their state, as a list, a count or grouped by labels.
//! Dependencies: alerting status API, routing matchers. Main: `draw`. Side effects: None.

use std::collections::BTreeMap;

use askama::Template;
use axum::{
    Json,
    extract::{Query, State},
};
use serde_json::{Value, json};

use super::listing::{Listing, render};
use crate::{
    alerting::{routing::Matcher, status},
    error::Error,
    frame::Labels,
    ui::{
        dashboards::encode,
        options::{Level, Options},
    },
};

const MAX_RULES: usize = 100;
const MAX_ALERTS: usize = 20;

struct Alert {
    state: String,
    labels: String,
    values: Labels,
}

struct Rule {
    name: String,
    url: String,
    folder: String,
    /// The word shown, and how urgent it is.
    state: &'static str,
    level: &'static str,
    /// Larger is more urgent.
    weight: u8,
    since: String,
    alerts: Vec<Alert>,
    /// Alerts of the rule, of which `alerts` may hold only the first.
    count: usize,
}

#[derive(Template)]
#[template(path = "panel_alertlist.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    stat: bool,
    /// The alert list with the filters of this panel that it also has.
    link: String,
    /// The count as shown, its urgency, the words for it, and whether the box is outlined.
    count: (String, &'static str, String, bool),
    rules: Vec<Rule>,
    /// (label values, alerts in the group), for the grouped view.
    groups: Option<Vec<(String, usize)>>,
    cut: bool,
    /// More groups exist than are listed.
    more_groups: bool,
}

/// Whether the panel wants alerts in this state, `"Alerting (NoData)"` counting as both.
fn wanted(filter: &Value, state: &str) -> bool {
    let on = |key: &str, default: bool| filter[key].as_bool().unwrap_or(default);
    if state.contains("(NoData)") {
        on("noData", false)
    } else if state.contains("(Error)") {
        on("error", true)
    } else if state.starts_with("Alerting") {
        on("firing", true)
    } else if state.starts_with("Pending") {
        on("pending", true)
    } else if state.starts_with("Recovering") {
        on("recovering", false)
    } else {
        on("normal", false)
    }
}

/// The list filters one state, so none is picked when the panel wants several.
fn only_state(filter: &Value) -> &'static str {
    let firing = filter["firing"].as_bool().unwrap_or(true);
    let pending = filter["pending"].as_bool().unwrap_or(true);
    match (firing, pending) {
        (true, false) => "firing",
        (false, true) => "pending",
        _ => "",
    }
}

fn rank(state: &str) -> (u8, &'static str, &'static str) {
    if state.starts_with("Alerting") {
        (4, "Firing", "level-bad")
    } else if state.starts_with("Pending") {
        (3, "Pending", "level-warn")
    } else if state.starts_with("Recovering") {
        (2, "Recovering", "level-warn")
    } else {
        (1, "Normal", "level-ok")
    }
}

/// The matchers of `{team="db", env!="test"}`.
fn matchers(text: &str) -> Vec<Matcher> {
    let inside = text.trim().trim_start_matches('{').trim_end_matches('}');
    inside.split(',').filter_map(Matcher::parse).collect()
}

fn pairs(labels: &Labels) -> String {
    let list: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    list.join(", ")
}

/// The rules of the API answer that have at least one alert the panel asks for.
fn pick(l: &Listing, groups: &Value) -> Vec<Rule> {
    let name = l.text("alertName").to_lowercase();
    let matchers = matchers(l.text("alertInstanceLabelFilter"));
    let filter = l.option("stateFilter");
    let inactive = filter["normal"] == true || l.flag("showInactiveAlerts", false);
    let mut rules = Vec::new();
    for group in groups.as_array().into_iter().flatten() {
        for rule in group["rules"].as_array().into_iter().flatten() {
            let title = rule["name"].as_str().unwrap_or_default();
            if rule["type"] == "recording" || !title.to_lowercase().contains(&name) {
                continue;
            }
            let mut since = String::new();
            let mut worst = None;
            let alerts: Vec<Alert> = rule["alerts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|alert| {
                    let state = alert["state"].as_str()?;
                    let values: Labels = serde_json::from_value(alert["labels"].clone()).unwrap_or_default();
                    if !wanted(filter, state) || !matchers.iter().all(|m| m.accepts(&values)) {
                        return None;
                    }
                    worst = worst.max(Some(rank(state)));
                    let at = alert["activeAt"].as_str().unwrap_or_default();
                    since = since.clone().max(at.to_owned());
                    Some(Alert {
                        state: state.replace("Alerting", "Firing"),
                        labels: pairs(&values),
                        values,
                    })
                })
                .collect();
            // A rule without alerts is only listed when quiet rules are asked for.
            let quiet = alerts.is_empty() && inactive && matchers.is_empty();
            let Some((weight, state, level)) = worst.or_else(|| quiet.then(|| rank("Normal"))) else {
                continue;
            };
            let uid = rule["uid"].as_str().unwrap_or_default();
            rules.push(Rule {
                name: title.to_owned(),
                url: l.url(&format!("/alerting/rules/{uid}")),
                folder: group["file"].as_str().unwrap_or_default().to_owned(),
                state,
                level,
                weight,
                since,
                count: alerts.len(),
                alerts,
            });
        }
    }
    let by_name = |a: &Rule, b: &Rule| a.name.to_lowercase().cmp(&b.name.to_lowercase());
    match l.option("sortOrder").as_u64().unwrap_or(1) {
        2 => rules.sort_by(|a, b| by_name(b, a)),
        3 => rules.sort_by(|a, b| b.weight.cmp(&a.weight).then_with(|| by_name(a, b))),
        4 => rules.sort_by(|a, b| a.since.cmp(&b.since)),
        5 => rules.sort_by(|a, b| b.since.cmp(&a.since)),
        _ => rules.sort_by(by_name),
    }
    rules
}

/// How many alerts share each set of the chosen label values.
fn grouped(rules: &[Rule], by: &[&str]) -> Vec<(String, usize)> {
    let mut groups: BTreeMap<String, usize> = BTreeMap::new();
    for alert in rules.iter().flat_map(|r| &r.alerts) {
        let values: Vec<String> = by
            .iter()
            .map(|label| {
                let value = alert.values.get(*label).map_or("none", String::as_str);
                format!("{label}={value}")
            })
            .collect();
        *groups.entry(values.join(", ")).or_default() += 1;
    }
    groups.into_iter().collect()
}

/// The count in the single number view, coloured by the panel's own thresholds and mappings.
fn counted(l: &Listing, total: usize) -> (String, &'static str, String, bool) {
    let mode = l.text("statColorMode");
    let defaults = json!({ "thresholds": l.option("statThresholds"), "mappings": l.option("statValueMappings") });
    let options = Options::read(&json!({ "fieldConfig": { "defaults": defaults } }));
    let (mut level, words) = options.level(total as f64);
    let mut shown = total.to_string();
    if let Some((text, mapped)) = options.map(Some(&shown)) {
        shown = text;
        if mapped != Level::Plain {
            level = mapped;
        }
    }
    let class = if mode == "none" { "" } else { level.class() };
    (shown, class, words, mode.starts_with("background"))
}

/// Keeps the rules that query the named data source.
async fn of_source(l: &Listing<'_>, groups: &mut Value) -> Result<(), Error> {
    let wanted = l.text("datasource");
    if wanted.is_empty() {
        return Ok(());
    }
    let uid: Option<String> =
        sqlx::query_scalar("SELECT uid FROM data_source WHERE org_id = $1 AND (uid = $2 OR name = $2)")
            .bind(l.me.org_id)
            .bind(wanted)
            .fetch_optional(l.pool)
            .await?;
    for group in groups.as_array_mut().into_iter().flatten() {
        if let Some(rules) = group["rules"].as_array_mut() {
            rules.retain(|rule| uid.as_deref().is_some_and(|uid| queries(rule, uid)));
        }
    }
    Ok(())
}

/// Whether a rule of the alerting API asks this data source.
fn queries(rule: &Value, uid: &str) -> bool {
    let text = rule["query"].as_str().unwrap_or_default();
    let list: Vec<Value> = serde_json::from_str(text).unwrap_or_default();
    list.iter().any(|query| query["datasourceUid"] == uid)
}

pub async fn draw(l: &Listing<'_>) -> Result<String, Error> {
    let mut params = Vec::new();
    if let Some(uid) = l.option("folder")["uid"].as_str().filter(|u| !u.is_empty()) {
        params.push(("folder_uid".to_owned(), uid.to_owned()));
    }
    if l.flag("dashboardAlerts", false) {
        params.push(("dashboard_uid".to_owned(), l.page("uid").to_owned()));
    }
    // The alerting API lists only the folders this viewer may see.
    let Json(mut found) = status::rules(l.me.clone(), State(l.pool.clone()), Query(params)).await?;
    of_source(l, &mut found["data"]["groups"]).await?;
    let mut rules = pick(l, &found["data"]["groups"]);
    let total: usize = rules.iter().map(|r| r.alerts.len()).sum();
    let by: Vec<&str> = l
        .option("groupBy")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut groups = (l.text("groupMode") == "custom" && !by.is_empty()).then(|| grouped(&rules, &by));
    let more_groups = groups.as_ref().is_some_and(|g| g.len() > MAX_RULES);
    if let Some(groups) = &mut groups {
        groups.truncate(MAX_RULES);
    }
    let limit = l.count("maxItems", 20, MAX_RULES);
    let cut = groups.is_none() && rules.len() > limit;
    rules.truncate(limit);
    for rule in &mut rules {
        rule.alerts.truncate(MAX_ALERTS);
    }
    let filtered = format!(
        "q={}&folder={}&state={}",
        encode(l.text("alertName")),
        encode(l.option("folder")["title"].as_str().unwrap_or_default()),
        only_state(l.option("stateFilter"))
    );
    render(&View {
        link: l.url(&format!("/alerting?{filtered}")),
        id: l.id,
        title: l.title,
        stat: l.text("viewMode") == "stat",
        count: counted(l, total),
        rules,
        groups,
        cut,
        more_groups,
    })
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;

    use super::*;
    use crate::{data::query::Range, session::Session, ui::panels::listing::tests::page_with};

    fn found() -> Value {
        let alert = |state: &str, team: &str| json!({ "state": state, "labels": { "team": team }, "activeAt": "2026-12-24T00:00:00Z" });
        json!([{ "file": "Ops", "rules": [
            { "uid": "a", "name": "Disk", "type": "alerting", "alerts": [alert("Pending", "db")] },
            { "uid": "b", "name": "Errors", "type": "alerting", "alerts": [alert("Alerting", "web"), alert("Normal", "db")] },
            { "uid": "c", "name": "Quiet", "type": "alerting", "alerts": [] },
        ] }])
    }

    fn picked(pool: &PgPool, options: Value) -> Vec<Rule> {
        let panel = json!({ "options": options, "__page": { "base": "/tools/zenith" } });
        let me = Session {
            account_id: 1,
            org_id: 1,
            org_role: "Viewer".into(),
            is_admin: false,
            email: String::new(),
            name: String::new(),
        };
        let listing = Listing {
            pool,
            me,
            id: "p",
            title: "T",
            panel: &panel,
            range: Range { from: 0, to: 1 },
        };
        pick(&listing, &found())
    }

    #[test]
    fn a_long_alert_list_says_how_many_there_are() {
        let alerts = (0..50)
            .map(|_| Alert {
                state: "Firing".into(),
                labels: String::new(),
                values: Labels::new(),
            })
            .take(MAX_ALERTS)
            .collect();
        let rule = Rule {
            name: "Disk".into(),
            url: String::new(),
            folder: String::new(),
            state: "Firing",
            level: "level-bad",
            weight: 4,
            since: String::new(),
            alerts,
            count: 50,
        };
        let html = render(&View {
            id: "p",
            title: "T",
            stat: false,
            link: String::new(),
            count: (String::new(), "", String::new(), false),
            rules: vec![rule],
            groups: None,
            cut: false,
            more_groups: false,
        })
        .unwrap();
        assert!(
            html.contains("Alerts: 50") && html.contains("Showing the first 20"),
            "{html}"
        );
    }

    #[sqlx::test]
    async fn colours_the_count_and_reads_the_data_source_of_a_rule(pool: PgPool) {
        let rule = json!({ "query": "[{\"refId\":\"A\",\"datasourceUid\":\"prom\"}]" });
        assert!(queries(&rule, "prom") && !queries(&rule, "other"));
        let options = json!({ "viewMode": "stat", "statColorMode": "background",
            "statThresholds": { "steps": [{ "color": "green", "value": null }, { "color": "red", "value": 0 }] } });
        let html = page_with(&pool, "user", "alertlist", options).await;
        assert!(
            html.contains("level-bad") && html.contains("at or above 0") && html.contains("outlined"),
            "{html}"
        );
    }

    #[sqlx::test]
    async fn filters_orders_and_groups_alerts(pool: PgPool) {
        let names = |rules: &[Rule]| rules.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
        let rules = picked(&pool, json!({ "sortOrder": 3 }));
        assert_eq!(names(&rules), ["Errors", "Disk"]);
        assert_eq!((rules[0].state, rules[0].alerts.len()), ("Firing", 1));
        assert_eq!(rules[0].url, "/tools/zenith/alerting/rules/b");
        let rules = picked(&pool, json!({ "alertInstanceLabelFilter": "{team=\"db\"}" }));
        assert_eq!(names(&rules), ["Disk"]);
        let rules = picked(&pool, json!({ "alertName": "qui", "stateFilter": { "normal": true } }));
        assert_eq!(names(&rules), ["Quiet"]);
        let rules = picked(&pool, json!({}));
        assert_eq!(
            grouped(&rules, &["team"]),
            [("team=db".to_owned(), 1), ("team=web".to_owned(), 1)]
        );
        let html = page_with(&pool, "user", "alertlist", json!({})).await;
        assert!(html.contains("No alerts match this panel"));
    }
}
