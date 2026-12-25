//! The same configuration as resources of the Terraform provider.

use serde_json::Value;

use super::File;

/// What goes inside the braces of a resource or a block.
#[derive(Default)]
struct Block(String);

impl Block {
    fn attribute(&mut self, name: &str, value: &Value) {
        if !matches!(value, Value::Null) {
            self.0 += &format!("{} = {}\n", key(name), expression(value));
        }
    }

    /// Copies fields under their Terraform names.
    fn copy(&mut self, from: &Value, names: &[(&str, &str)]) {
        for (source, name) in names {
            self.attribute(name, &from[*source]);
        }
    }

    fn nested(&mut self, name: &str, inner: Block) {
        self.0 += &format!("{name} {{\n{}}}\n", indented(&inner.0));
    }
}

fn indented(body: &str) -> String {
    // String values escape their line breaks, so every line here is one of ours.
    body.lines().map(|line| format!("  {line}\n")).collect()
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn text(text: &str) -> String {
    // A JSON string is a valid HCL string. Only the two template openers need escaping on top.
    Value::from(text).to_string().replace("${", "$${").replace("%{", "%%{")
}

fn key(name: &str) -> String {
    let plain = name.starts_with(|first: char| first.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if plain { name.to_owned() } else { text(name) }
}

fn expression(value: &Value) -> String {
    match value {
        Value::String(value) => text(value),
        Value::Array(values) => format!("[{}]", values.iter().map(expression).collect::<Vec<_>>().join(", ")),
        Value::Object(map) if map.is_empty() => "{}".into(),
        Value::Object(map) => {
            let lines: String = map
                .iter()
                .map(|(name, value)| format!("{} = {}\n", key(name), expression(value)))
                .collect();
            format!("{{\n{}}}", indented(&lines))
        }
        other => other.to_string(),
    }
}

fn snake(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

fn seconds(interval: &Value) -> Value {
    let number = interval.as_str().and_then(|text| text.strip_suffix('s'));
    number.and_then(|text| text.parse::<u32>().ok()).into()
}

fn group(group: &Value) -> Block {
    let mut out = Block::default();
    out.copy(
        group,
        &[("orgId", "org_id"), ("name", "name"), ("folderUid", "folder_uid")],
    );
    out.attribute("interval_seconds", &seconds(&group["interval"]));
    for rule in items(&group["rules"]) {
        let mut block = Block::default();
        block.copy(
            rule,
            &[
                ("uid", "uid"),
                ("title", "name"),
                ("condition", "condition"),
                ("for", "for"),
                ("keepFiringFor", "keep_firing_for"),
                ("missing_series_evals_to_resolve", "missing_series_evals_to_resolve"),
                ("noDataState", "no_data_state"),
                ("execErrState", "exec_err_state"),
                ("isPaused", "is_paused"),
                ("annotations", "annotations"),
                ("labels", "labels"),
            ],
        );
        for query in items(&rule["data"]) {
            let mut data = Block::default();
            data.copy(
                query,
                &[
                    ("refId", "ref_id"),
                    ("queryType", "query_type"),
                    ("datasourceUid", "datasource_uid"),
                ],
            );
            let mut range = Block::default();
            range.copy(&query["relativeTimeRange"], &[("from", "from"), ("to", "to")]);
            data.nested("relative_time_range", range);
            // The provider takes the model as a JSON text.
            data.attribute("model", &query["model"].to_string().into());
            block.nested("data", data);
        }
        let own = &rule["notification_settings"];
        if own.is_object() {
            let mut settings = Block::default();
            settings.copy(own, &ROUTING);
            block.nested("notification_settings", settings);
        }
        if rule["record"].is_object() {
            let mut record = Block::default();
            record.copy(
                &rule["record"],
                &[
                    ("metric", "metric"),
                    ("from", "from"),
                    ("targetDatasourceUid", "target_datasource_uid"),
                ],
            );
            block.nested("record", record);
        }
        out.nested("rule", block);
    }
    out
}

const ROUTING: [(&str, &str); 7] = [
    ("receiver", "contact_point"),
    ("group_by", "group_by"),
    ("mute_time_intervals", "mute_timings"),
    ("active_time_intervals", "active_timings"),
    ("group_wait", "group_wait"),
    ("group_interval", "group_interval"),
    ("repeat_interval", "repeat_interval"),
];

/// One node of the policy tree. The provider calls the nodes below the root `policy`.
fn route(node: &Value, out: &mut Block) {
    out.copy(node, &ROUTING);
    out.copy(node, &[("continue", "continue")]);
    for matcher in items(&node["object_matchers"]) {
        let mut block = Block::default();
        for (index, name) in ["label", "match", "value"].into_iter().enumerate() {
            block.attribute(name, &matcher[index]);
        }
        out.nested("matcher", block);
    }
    for child in items(&node["routes"]) {
        let mut block = Block::default();
        route(child, &mut block);
        out.nested("policy", block);
    }
}

fn contact_point(point: &Value) -> Block {
    let mut out = Block::default();
    out.copy(point, &[("orgId", "org_id"), ("name", "name")]);
    for receiver in items(&point["receivers"]) {
        let mut block = Block::default();
        block.copy(
            receiver,
            &[("uid", "uid"), ("disableResolveMessage", "disable_resolve_message")],
        );
        let settings = receiver["settings"].as_object().cloned().unwrap_or_default();
        // ponytail: setting names are only snake-cased. Where the provider renames one, map it here.
        for (name, value) in &settings {
            block.attribute(&snake(name), value);
        }
        let kind = receiver["type"].as_str().unwrap_or_default().replace('-', "_");
        out.nested(&kind, block);
    }
    out
}

fn mute_timing(timing: &Value) -> Block {
    let mut out = Block::default();
    out.copy(timing, &[("orgId", "org_id"), ("name", "name")]);
    for interval in items(&timing["time_intervals"]) {
        let mut block = Block::default();
        for range in items(&interval["times"]) {
            let mut times = Block::default();
            times.copy(range, &[("start_time", "start"), ("end_time", "end")]);
            block.nested("times", times);
        }
        for name in ["weekdays", "days_of_month", "months", "years", "location"] {
            block.attribute(name, &interval[name]);
        }
        out.nested("intervals", block);
    }
    out
}

fn policy(tree: &Value) -> Block {
    let mut out = Block::default();
    out.copy(tree, &[("orgId", "org_id")]);
    route(tree, &mut out);
    out
}

/// Resource type, label, the items and how one of them is written.
type Section<'a> = (&'static str, &'static str, &'a [Value], fn(&Value) -> Block);

pub(super) fn file(file: &File) -> String {
    let mut out = String::new();
    let sections: [Section; 4] = [
        ("grafana_rule_group", "rule_group", &file.groups, group),
        (
            "grafana_contact_point",
            "contact_point",
            &file.contact_points,
            contact_point,
        ),
        (
            "grafana_notification_policy",
            "notification_policy",
            &file.policies,
            policy,
        ),
        ("grafana_mute_timing", "mute_timing", &file.mute_times, mute_timing),
    ];
    for (kind, label, values, build) in sections {
        for (number, value) in values.iter().enumerate() {
            let body = indented(&build(value).0);
            out += &format!("resource \"{kind}\" \"{label}_{}\" {{\n{body}}}\n\n", number + 1);
        }
    }
    out
}
