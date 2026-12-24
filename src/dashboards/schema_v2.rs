//! Dashboards written in the version 2 schema (`elements` placed by a `layout`), or wrapped in
//! an `apiVersion` envelope, turned into the panels list Zenith stores.
//! Dependencies: none. Main functions: classic. Side effects: None.

use serde_json::{Map, Value, json};

/// Rows and tabs inside each other deeper than this are not read.
const DEPTH: usize = 4;

/// Takes a dashboard out of its envelope. Anything else is returned as it came.
pub fn classic(dashboard: Value) -> Value {
    let wrapped = dashboard["apiVersion"]
        .as_str()
        .is_some_and(|v| v.starts_with("dashboard.grafana.app/"));
    let spec = if wrapped { &dashboard["spec"] } else { &dashboard };
    let version_two = spec["elements"].is_object() && spec["layout"]["kind"].is_string();
    if !wrapped && !version_two {
        return dashboard;
    }
    let mut out = if version_two { convert(spec) } else { spec.clone() };
    let name = &dashboard["metadata"]["name"];
    if wrapped && name.is_string() && out.is_object() {
        out["uid"] = name.clone();
    }
    out
}

/// Copies `from[key]` to `to[name]` when it is there.
fn keep(to: &mut Value, name: &str, from: &Value) {
    if !from.is_null() {
        to[name] = from.clone();
    }
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn convert(spec: &Value) -> Value {
    let mut board = json!({ "schemaVersion": 41 });
    for key in ["uid", "title", "description", "tags", "editable", "links", "liveNow"] {
        keep(&mut board, key, &spec[key]);
    }
    board["graphTooltip"] = json!(match spec["cursorSync"].as_str() {
        Some("Crosshair") => 1,
        Some("Tooltip") => 2,
        _ => 0,
    });
    let time = &spec["timeSettings"];
    board["time"] = json!({ "from": time["from"].as_str().unwrap_or("now-6h"),
                            "to": time["to"].as_str().unwrap_or("now") });
    keep(&mut board, "timezone", &time["timezone"]);
    keep(&mut board, "refresh", &time["autoRefresh"]);
    keep(&mut board, "weekStart", &time["weekStart"]);
    keep(&mut board, "fiscalYearStartMonth", &time["fiscalYearStartMonth"]);
    let mut picker = json!({});
    keep(&mut picker, "refresh_intervals", &time["autoRefreshIntervals"]);
    keep(&mut picker, "hidden", &time["hideTimepicker"]);
    board["timepicker"] = picker;
    board["templating"] = json!({ "list": list(&spec["variables"]).map(variable).collect::<Vec<_>>() });
    board["annotations"] = json!({ "list": list(&spec["annotations"]).map(annotation).collect::<Vec<_>>() });

    let mut page = Page {
        elements: &spec["elements"],
        panels: Vec::new(),
        rules: Map::new(),
        bottom: 0,
    };
    page.layout(&spec["layout"], "", DEPTH);
    if spec["layout"]["kind"] == "AutoGridLayout" {
        let mut own = spec["layout"]["spec"].clone();
        if let Some(own) = own.as_object_mut() {
            own.remove("items");
        }
        board["layout"] = json!({ "kind": "AutoGridLayout", "spec": own });
    }
    board["panels"] = Value::Array(page.panels);
    if !page.rules.is_empty() {
        board["tabRules"] = Value::Object(page.rules);
    }
    board
}

struct Page<'a> {
    elements: &'a Value,
    panels: Vec<Value>,
    /// Show and hide rules by tab name.
    rules: Map<String, Value>,
    /// The first grid row under everything placed so far.
    bottom: u64,
}

impl Page<'_> {
    /// Appends what `layout` shows, under what is there already, on the tab `tab`.
    fn layout(&mut self, layout: &Value, tab: &str, depth: usize) {
        let Some(depth) = depth.checked_sub(1) else {
            return;
        };
        let spec = &layout["spec"];
        match layout["kind"].as_str() {
            Some("GridLayout") => {
                let top = self.bottom;
                for item in list(&spec["items"]).map(|item| &item["spec"]) {
                    let number = |key: &str| item[key].as_u64().unwrap_or(0).min(100_000);
                    let y = top + number("y");
                    let grid = json!({ "x": number("x"), "y": y, "w": number("width"), "h": number("height") });
                    self.panel(item, grid, tab);
                }
            }
            // Equal boxes, three to a line where the dashboard as a whole is not an auto grid.
            Some("AutoGridLayout") => {
                let top = self.bottom;
                for (i, item) in list(&spec["items"]).map(|item| &item["spec"]).enumerate() {
                    let i = i as u64;
                    let grid = json!({ "x": i % 3 * 8, "y": top + i / 3 * 8, "w": 8, "h": 8 });
                    self.panel(item, grid, tab);
                }
            }
            Some("RowsLayout") => {
                for row in list(&spec["rows"]).map(|row| &row["spec"]) {
                    let title = row["title"].as_str().unwrap_or_default();
                    let mut heading = json!({ "type": "row", "title": title, "collapsed": row["collapse"] == true,
                                              "gridPos": { "x": 0, "y": self.bottom, "w": 24, "h": 1 } });
                    keep(&mut heading, "conditionalRendering", &row["conditionalRendering"]);
                    keep(&mut heading, "repeat", &row["repeat"]["value"]);
                    if !tab.is_empty() {
                        heading["tab"] = json!(tab);
                    }
                    self.bottom += 1;
                    let at = self.panels.len();
                    self.panels.push(heading);
                    self.layout(&row["layout"], tab, depth);
                    // A collapsed row holds its panels, an open one is followed by them.
                    if row["collapse"] == true {
                        let inside = self.panels.split_off(at + 1);
                        self.panels[at]["panels"] = Value::Array(inside);
                    }
                }
            }
            Some("TabsLayout") => {
                for (i, one) in list(&spec["tabs"]).map(|one| &one["spec"]).enumerate() {
                    let given = one["title"].as_str().filter(|t| !t.is_empty());
                    let name = given.map_or_else(|| format!("Tab {}", i + 1), str::to_owned);
                    if let Some(rule) = one.get("conditionalRendering") {
                        self.rules.insert(name.clone(), rule.clone());
                    }
                    self.layout(&one["layout"], &name, depth);
                }
            }
            _ => {}
        }
    }

    /// One placed element of a grid.
    fn panel(&mut self, item: &Value, grid: Value, tab: &str) {
        let Some(name) = item["element"]["name"].as_str() else {
            return;
        };
        let Some(element) = self.elements.get(name) else {
            return;
        };
        let spec = &element["spec"];
        let mut panel = if element["kind"] == "LibraryPanel" {
            json!({ "libraryPanel": spec["libraryPanel"] })
        } else {
            panel(spec)
        };
        keep(&mut panel, "id", &spec["id"]);
        keep(&mut panel, "title", &spec["title"]);
        let end = grid["y"].as_u64().unwrap_or(0) + grid["h"].as_u64().unwrap_or(0);
        self.bottom = self.bottom.max(end);
        panel["gridPos"] = grid;
        keep(&mut panel, "conditionalRendering", &item["conditionalRendering"]);
        let repeat = &item["repeat"];
        keep(&mut panel, "repeat", &repeat["value"]);
        keep(&mut panel, "repeatDirection", &repeat["direction"]);
        keep(&mut panel, "maxPerRow", &repeat["maxPerRow"]);
        if !tab.is_empty() {
            panel["tab"] = json!(tab);
        }
        self.panels.push(panel);
    }
}

fn panel(spec: &Value) -> Value {
    let viz = &spec["vizConfig"];
    let kind = viz["group"].as_str().or_else(|| viz["kind"].as_str());
    let mut panel = json!({ "type": kind.unwrap_or("timeseries") });
    for key in ["description", "links", "transparent"] {
        keep(&mut panel, key, &spec[key]);
    }
    keep(&mut panel, "pluginVersion", &viz["version"]);
    keep(&mut panel, "options", &viz["spec"]["options"]);
    keep(&mut panel, "fieldConfig", &viz["spec"]["fieldConfig"]);
    let data = &spec["data"]["spec"];
    panel["targets"] = list(&data["queries"]).map(|q| target(&q["spec"])).collect();
    let steps: Vec<Value> = list(&data["transformations"])
        .map(|step| {
            let spec = &step["spec"];
            let id = [&spec["id"], &step["group"], &step["kind"]];
            let mut out = spec.clone();
            if !out.is_object() {
                out = json!({});
            }
            keep(
                &mut out,
                "id",
                id.into_iter().find(|v| v.is_string()).unwrap_or(&Value::Null),
            );
            out
        })
        .collect();
    if !steps.is_empty() {
        panel["transformations"] = Value::Array(steps);
    }
    let options = &data["queryOptions"];
    for key in ["timeFrom", "timeShift", "hideTimeOverride", "interval", "maxDataPoints"] {
        keep(&mut panel, key, &options[key]);
    }
    panel
}

/// The data source a `DataQuery` names: its group is the kind, the name the uid.
fn source(query: &Value) -> Value {
    let mut source = json!({});
    keep(&mut source, "type", &query["group"]);
    keep(&mut source, "uid", &query["datasource"]["name"]);
    source
}

fn target(spec: &Value) -> Value {
    let query = &spec["query"];
    let mut target = query["spec"].clone();
    if !target.is_object() {
        target = json!({});
    }
    keep(&mut target, "refId", &spec["refId"]);
    if spec["hidden"] == true {
        target["hide"] = json!(true);
    }
    // Without a name the query goes to the default source.
    if query["datasource"]["name"].is_string() {
        target["datasource"] = source(query);
    }
    target
}

fn annotation(one: &Value) -> Value {
    let spec = &one["spec"];
    let query = &spec["query"];
    let mut out = query["spec"].clone();
    if !out.is_object() {
        out = json!({});
    }
    for key in ["name", "enable", "hide", "iconColor", "builtIn", "filter", "mappings"] {
        keep(&mut out, key, &spec[key]);
    }
    out["datasource"] = source(query);
    out
}

fn variable(one: &Value) -> Value {
    let kind = one["kind"].as_str().unwrap_or_default();
    let kind = kind.strip_suffix("Variable").unwrap_or(kind);
    let spec = &one["spec"];
    let mut out = spec.clone();
    if !out.is_object() {
        out = json!({});
    }
    out["type"] = json!(match kind {
        "Text" => "textbox".to_owned(),
        other => other.to_ascii_lowercase(),
    });
    out["hide"] = json!(match spec["hide"].as_str() {
        Some("hideLabel") => 1,
        Some("hideVariable" | "inControlsMenu") => 2,
        _ => 0,
    });
    if let Some(sort) = spec["sort"].as_str() {
        out["sort"] = json!(match sort {
            "alphabeticalAsc" | "alphabeticalCaseInsensitiveAsc" | "naturalAsc" => 1,
            "alphabeticalDesc" | "alphabeticalCaseInsensitiveDesc" | "naturalDesc" => 2,
            "numericalAsc" => 3,
            "numericalDesc" => 4,
            _ => 0,
        });
    }
    match kind {
        "Query" => {
            let query = &spec["query"];
            // A source without a query language keeps the text under `__legacyStringValue`.
            let inner = &query["spec"];
            let text = inner["__legacyStringValue"]
                .as_str()
                .or_else(|| inner["query"].as_str());
            out["query"] = text.map_or_else(|| inner.clone(), |text| json!(text));
            out["datasource"] = source(query);
        }
        "Switch" => {
            out["options"] = json!([{ "value": spec["enabledValue"] }, { "value": spec["disabledValue"] }]);
            out["current"] = json!({ "value": spec["current"] });
        }
        // The kind of the source is in `group`, not in the spec.
        "Datasource" => keep(&mut out, "query", &spec["pluginId"]),
        "Adhoc" | "GroupBy" => {
            out["datasource"] = source(one);
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_tabs_and_elements_become_placed_panels() {
        let element = |id: u64, title: &str| {
            json!({ "kind": "Panel", "spec": { "id": id, "title": title,
                "vizConfig": { "group": "stat", "spec": { "options": {} } },
                "data": { "spec": {
                    "queries": [{ "spec": { "refId": "A", "hidden": false, "query": {
                        "group": "prometheus", "datasource": { "name": "p" }, "spec": { "expr": "up" } } } }],
                    "transformations": [{ "group": "organize", "spec": { "options": {} } }],
                    "queryOptions": { "timeFrom": "1h" } } } } })
        };
        let grid = |name: &str| {
            json!({ "kind": "GridLayout", "spec": { "items": [{ "spec": {
                "x": 0, "y": 0, "width": 12, "height": 4, "element": { "name": name } } }] } })
        };
        let rows = json!({ "kind": "RowsLayout", "spec": { "rows": [
            { "spec": { "title": "Folded", "collapse": true, "layout": grid("a") } },
            { "spec": { "title": "Open", "layout": grid("b") } },
        ] } });
        let spec = json!({
            "title": "New shape",
            "cursorSync": "Crosshair",
            "variables": [
                { "kind": "SwitchVariable", "spec": { "name": "s", "enabledValue": "y", "disabledValue": "n",
                    "current": "n", "hide": "dontHide" } },
                { "kind": "QueryVariable", "spec": { "name": "q", "sort": "numericalDesc", "query": {
                    "group": "prometheus", "spec": { "__legacyStringValue": "label_values(job)" } } } },
            ],
            "elements": { "a": element(1, "One"), "b": element(2, "Two") },
            "layout": { "kind": "TabsLayout", "spec": { "tabs": [
                { "spec": { "title": "Main", "layout": rows, "conditionalRendering": { "spec": {} } } },
            ] } },
        });
        let wrapped = json!({ "apiVersion": "dashboard.grafana.app/v2", "metadata": { "name": "abc" }, "spec": spec });
        let board = classic(wrapped);
        assert_eq!(board["uid"], "abc");
        assert_eq!(board["graphTooltip"], 1);
        let folded = &board["panels"][0];
        assert_eq!(
            (folded["type"].as_str(), folded["tab"].as_str()),
            (Some("row"), Some("Main"))
        );
        let inside = &folded["panels"][0];
        assert_eq!(inside["title"], "One");
        assert_eq!(inside["timeFrom"], "1h");
        assert_eq!(inside["transformations"][0]["id"], "organize");
        let target = json!({ "expr": "up", "refId": "A", "datasource": { "type": "prometheus", "uid": "p" } });
        assert_eq!(inside["targets"][0], target);
        assert_eq!(board["panels"][2]["title"], "Two");
        assert_eq!(board["panels"][2]["gridPos"]["y"], 6);
        assert!(board["tabRules"]["Main"].is_object());
        let list = &board["templating"]["list"];
        assert_eq!(list[0]["type"], "switch");
        assert_eq!(list[0]["options"][1]["value"], "n");
        assert_eq!(list[1]["query"], "label_values(job)");
        assert_eq!(list[1]["sort"], 4);
    }

    #[test]
    fn classic_dashboards_pass_through() {
        let plain = json!({ "title": "Old", "panels": [] });
        assert_eq!(classic(plain.clone()), plain);
        let wrapped = json!({ "apiVersion": "dashboard.grafana.app/v1", "metadata": { "name": "u" }, "spec": plain });
        assert_eq!(classic(wrapped), json!({ "title": "Old", "panels": [], "uid": "u" }));
    }
}
