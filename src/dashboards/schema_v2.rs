//! Dashboards written in the version 2 schema (`elements` placed by a `layout`), or wrapped in
//! an `apiVersion` envelope, turned into the panels list Zenith stores.
//! Dependencies: none. Main functions: classic, version_two. Side effects: None.

use serde_json::{Map, Value, json};

/// Rows and tabs inside each other deeper than this are not read.
const DEPTH: usize = 4;

/// The spec of a dashboard, and whether it came in an envelope.
fn unwrap(dashboard: &Value) -> (&Value, bool) {
    let wrapped = dashboard["apiVersion"]
        .as_str()
        .is_some_and(|v| v.starts_with("dashboard.grafana.app/"));
    (if wrapped { &dashboard["spec"] } else { dashboard }, wrapped)
}

fn is_version_two(spec: &Value) -> bool {
    spec["elements"].is_object() && spec["layout"]["kind"].is_string()
}

/// The version 2 spec to keep beside the classic model, so that it reads back as it was written.
/// An older alpha writes its queries another way and is only converted.
pub fn kept(dashboard: &Value) -> Option<Value> {
    let (spec, _) = unwrap(dashboard);
    let alpha = dashboard["apiVersion"].as_str() == Some("dashboard.grafana.app/v2alpha1");
    (is_version_two(spec) && !alpha).then(|| spec.clone())
}

/// Takes a dashboard out of its envelope. Anything else is returned as it came.
pub fn classic(dashboard: Value) -> Value {
    let (spec, wrapped) = unwrap(&dashboard);
    let version_two = is_version_two(spec);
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
    for key in [
        "uid",
        "title",
        "description",
        "tags",
        "editable",
        "links",
        "liveNow",
        "hideControlsInKiosk",
        "preferences",
    ] {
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
                    for key in ["variables", "annotations", "filters"] {
                        keep(&mut heading, key, &row[key]);
                    }
                    keep(&mut heading, "repeat", &row["repeat"]["value"]);
                    if !tab.is_empty() {
                        heading["tab"] = json!(tab);
                    }
                    // A row without a header only groups what stands above the first heading.
                    if row["hideHeader"] == true && row["collapse"] != true {
                        self.layout(&row["layout"], tab, depth);
                        continue;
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
        keep(&mut panel, "autoHeight", &item["fitContent"]);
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

pub(crate) fn variable(one: &Value) -> Value {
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

/// The stored dashboard as a version 1 file: unchanged, in its envelope.
pub fn version_one(board: &Value) -> Value {
    let mut spec = board.clone();
    let name = spec.as_object_mut().and_then(|map| {
        map.remove("id");
        map.remove("uid")
    });
    json!({ "apiVersion": "dashboard.grafana.app/v1", "kind": "Dashboard", "metadata": { "name": name }, "spec": spec })
}

/// The stored dashboard as a version 2 file, in its envelope.
pub fn version_two(board: &Value) -> Value {
    let mut spec = json!({ "title": board["title"], "elements": {} });
    for key in [
        "description",
        "tags",
        "links",
        "liveNow",
        "hideControlsInKiosk",
        "preferences",
    ] {
        keep(&mut spec, key, &board[key]);
    }
    // Classic dashboards without the field are editable.
    spec["editable"] = json!(board["editable"].as_bool().unwrap_or(true));
    spec["cursorSync"] = json!(match board["graphTooltip"].as_u64() {
        Some(1) => "Crosshair",
        Some(2) => "Tooltip",
        _ => "Off",
    });
    let mut time = json!({});
    keep(&mut time, "from", &board["time"]["from"]);
    keep(&mut time, "to", &board["time"]["to"]);
    keep(&mut time, "timezone", &board["timezone"]);
    keep(&mut time, "autoRefresh", &board["refresh"]);
    keep(&mut time, "weekStart", &board["weekStart"]);
    keep(&mut time, "fiscalYearStartMonth", &board["fiscalYearStartMonth"]);
    keep(
        &mut time,
        "autoRefreshIntervals",
        &board["timepicker"]["refresh_intervals"],
    );
    keep(&mut time, "hideTimepicker", &board["timepicker"]["hidden"]);
    spec["timeSettings"] = time;
    spec["variables"] = list(&board["templating"]["list"]).map(variable_out).collect();
    spec["annotations"] = list(&board["annotations"]["list"]).map(annotation_out).collect();

    let mut panels: Vec<&Value> = list(&board["panels"]).collect();
    panels.sort_by_key(|p| (p["gridPos"]["y"].as_u64(), p["gridPos"]["x"].as_u64()));
    let mut tabs: Vec<&str> = Vec::new();
    for name in panels.iter().filter_map(|p| p["tab"].as_str()) {
        if !name.is_empty() && !tabs.contains(&name) {
            tabs.push(name);
        }
    }
    let mut elements = Map::new();
    let layout = if tabs.is_empty() {
        section(board, &panels, &mut elements)
    } else {
        let tabs: Vec<Value> = tabs
            .iter()
            .map(|name| {
                // What names no tab stands on every tab.
                let on = |p: &&&Value| p["tab"].as_str().is_none_or(|t| t.is_empty() || t == *name);
                let inside: Vec<&Value> = panels.iter().filter(on).copied().collect();
                let mut tab = json!({ "title": name, "layout": section(board, &inside, &mut elements) });
                keep(&mut tab, "conditionalRendering", &board["tabRules"][*name]);
                json!({ "kind": "TabsLayoutTab", "spec": tab })
            })
            .collect();
        json!({ "kind": "TabsLayout", "spec": { "tabs": tabs } })
    };
    spec["layout"] = layout;
    spec["elements"] = Value::Object(elements);
    json!({ "apiVersion": "dashboard.grafana.app/v2", "kind": "Dashboard",
            "metadata": { "name": board["uid"] }, "spec": spec })
}

/// The layout of the panels of one tab, or of a dashboard without tabs.
fn section(board: &Value, panels: &[&Value], elements: &mut Map<String, Value>) -> Value {
    if !panels.iter().any(|p| p["type"] == "row") {
        return grid(board, panels, 0, elements);
    }
    // A row owns the panels after it, or keeps them inside itself while collapsed.
    let mut groups: Vec<(Option<&Value>, Vec<&Value>)> = vec![(None, Vec::new())];
    for &panel in panels {
        if panel["type"] == "row" {
            groups.push((Some(panel), list(&panel["panels"]).collect()));
        } else if let Some(group) = groups.last_mut() {
            group.1.push(panel);
        }
    }
    let rows: Vec<Value> = groups
        .into_iter()
        .filter(|(row, inside)| row.is_some() || !inside.is_empty())
        .map(|(row, inside)| {
            let Some(row) = row else {
                let layout = grid(board, &inside, 0, elements);
                return json!({ "kind": "RowsLayoutRow", "spec": { "hideHeader": true, "layout": layout } });
            };
            let below = row["gridPos"]["y"].as_u64().unwrap_or(0) + 1;
            let layout = grid(board, &inside, below, elements);
            let mut spec = json!({ "title": row["title"], "collapse": row["collapsed"] == true, "layout": layout });
            keep(&mut spec, "conditionalRendering", &row["conditionalRendering"]);
            for key in ["variables", "annotations", "filters"] {
                keep(&mut spec, key, &row[key]);
            }
            if row["repeat"].is_string() {
                spec["repeat"] = json!({ "mode": "variable", "value": row["repeat"] });
            }
            json!({ "kind": "RowsLayoutRow", "spec": spec })
        })
        .collect();
    json!({ "kind": "RowsLayout", "spec": { "rows": rows } })
}

/// Puts each panel among the elements and places it, counting grid rows from `top`.
fn grid(board: &Value, panels: &[&Value], top: u64, elements: &mut Map<String, Value>) -> Value {
    let auto = board["layout"]["kind"] == "AutoGridLayout";
    let items: Vec<Value> = panels
        .iter()
        .map(|panel| {
            let number = |key: &str| panel["gridPos"][key].as_u64().unwrap_or(0);
            let id = panel["id"].as_u64();
            let name = id.map_or_else(|| format!("panel-n{}", elements.len()), |id| format!("panel-{id}"));
            elements.insert(name.clone(), element(panel));
            let mut item = json!({ "element": { "kind": "ElementReference", "name": name } });
            keep(&mut item, "conditionalRendering", &panel["conditionalRendering"]);
            keep(&mut item, "fitContent", &panel["autoHeight"]);
            if panel["repeat"].is_string() {
                let mut repeat = json!({ "mode": "variable", "value": panel["repeat"] });
                keep(&mut repeat, "direction", &panel["repeatDirection"]);
                keep(&mut repeat, "maxPerRow", &panel["maxPerRow"]);
                item["repeat"] = repeat;
            }
            if auto {
                return json!({ "kind": "AutoGridLayoutItem", "spec": item });
            }
            item["x"] = json!(number("x"));
            item["y"] = json!(number("y").saturating_sub(top));
            item["width"] = json!(number("w"));
            item["height"] = json!(number("h"));
            json!({ "kind": "GridLayoutItem", "spec": item })
        })
        .collect();
    if !auto {
        return json!({ "kind": "GridLayout", "spec": { "items": items } });
    }
    let mut spec = board["layout"]["spec"].clone();
    if !spec.is_object() {
        spec = json!({});
    }
    spec["items"] = Value::Array(items);
    json!({ "kind": "AutoGridLayout", "spec": spec })
}

fn element(panel: &Value) -> Value {
    let mut spec = json!({ "id": panel["id"], "title": panel["title"].as_str().unwrap_or_default() });
    if panel["libraryPanel"].is_object() {
        spec["libraryPanel"] = panel["libraryPanel"].clone();
        return json!({ "kind": "LibraryPanel", "spec": spec });
    }
    for key in ["description", "links", "transparent"] {
        keep(&mut spec, key, &panel[key]);
    }
    let queries: Vec<Value> = list(&panel["targets"])
        .map(|target| {
            let mut rest = target.clone();
            if let Some(map) = rest.as_object_mut() {
                for key in ["datasource", "refId", "hide"] {
                    map.remove(key);
                }
            }
            let own = &target["datasource"];
            let source = if own.is_null() { &panel["datasource"] } else { own };
            let query = query(source, rest);
            json!({ "kind": "PanelQuery", "spec": {
                "refId": target["refId"].as_str().unwrap_or("A"), "hidden": target["hide"] == true, "query": query } })
        })
        .collect();
    let steps: Vec<Value> = list(&panel["transformations"])
        .map(|step| json!({ "kind": "Transformation", "group": step["id"], "spec": step }))
        .collect();
    let mut options = json!({});
    for key in ["timeFrom", "timeShift", "hideTimeOverride", "interval", "maxDataPoints"] {
        keep(&mut options, key, &panel[key]);
    }
    spec["data"] = json!({ "kind": "QueryGroup",
        "spec": { "queries": queries, "transformations": steps, "queryOptions": options } });
    let mut viz = json!({ "options": {}, "fieldConfig": { "defaults": {}, "overrides": [] } });
    keep(&mut viz, "options", &panel["options"]);
    keep(&mut viz, "fieldConfig", &panel["fieldConfig"]);
    spec["vizConfig"] = json!({ "kind": "VizConfig", "group": panel["type"].as_str().unwrap_or("timeseries"),
        "version": panel["pluginVersion"].as_str().unwrap_or_default(), "spec": viz });
    json!({ "kind": "Panel", "spec": spec })
}

/// A `DataQuery` of the source a classic `datasource` value names.
fn query(source: &Value, spec: Value) -> Value {
    let mut query = json!({ "kind": "DataQuery", "version": "v0", "group": "", "spec": spec });
    keep(&mut query, "group", &source["type"]);
    let uid = source["uid"].as_str().or_else(|| source.as_str());
    if let Some(uid) = uid {
        query["datasource"] = json!({ "name": uid });
    }
    query
}

fn annotation_out(one: &Value) -> Value {
    let mut spec = json!({});
    let mut rest = one.clone();
    for key in ["name", "enable", "hide", "iconColor", "builtIn", "filter", "mappings"] {
        keep(&mut spec, key, &one[key]);
        if let Some(map) = rest.as_object_mut() {
            map.remove(key);
        }
    }
    if let Some(map) = rest.as_object_mut() {
        map.remove("datasource");
    }
    spec["query"] = query(&one["datasource"], rest);
    json!({ "kind": "AnnotationQuery", "spec": spec })
}

pub(crate) fn variable_out(one: &Value) -> Value {
    let kind = one["type"].as_str().unwrap_or("query");
    let name = match kind {
        "textbox" => "Text",
        "custom" => "Custom",
        "constant" => "Constant",
        "interval" => "Interval",
        "datasource" => "Datasource",
        "adhoc" => "Adhoc",
        "groupby" => "GroupBy",
        "switch" => "Switch",
        _ => "Query",
    };
    let mut spec = one.clone();
    if let Some(map) = spec.as_object_mut() {
        map.remove("type");
        map.remove("datasource");
    }
    spec["hide"] = json!(match one["hide"].as_u64() {
        Some(1) => "hideLabel",
        Some(2) => "hideVariable",
        _ => "dontHide",
    });
    if let Some(sort) = one["sort"].as_u64() {
        spec["sort"] = json!(match sort {
            1 | 5 => "alphabeticalAsc",
            2 | 6 => "alphabeticalDesc",
            3 => "numericalAsc",
            4 => "numericalDesc",
            _ => "disabled",
        });
    }
    let mut out = json!({ "kind": format!("{name}Variable") });
    match name {
        "Query" => {
            let inner = match &one["query"] {
                Value::Object(map) => Value::Object(map.clone()),
                text => json!({ "__legacyStringValue": text }),
            };
            spec["query"] = query(&one["datasource"], inner);
        }
        "Switch" => {
            let value = |at: usize, default: &str| one["options"][at]["value"].as_str().unwrap_or(default).to_owned();
            spec["enabledValue"] = json!(value(0, "true"));
            spec["disabledValue"] = json!(value(1, "false"));
            let current = one["current"]["value"]
                .as_str()
                .map_or_else(|| value(1, "false"), str::to_owned);
            spec["current"] = json!(current);
            if let Some(map) = spec.as_object_mut() {
                map.remove("options");
                map.remove("query");
            }
        }
        "Datasource" => {
            spec["pluginId"] = one["query"].clone();
        }
        "Adhoc" | "GroupBy" => {
            out["group"] = json!(one["datasource"]["type"].as_str().unwrap_or_default());
            if let Some(uid) = one["datasource"]["uid"].as_str() {
                out["datasource"] = json!({ "name": uid });
            }
        }
        _ => {}
    }
    // The interface reads these lists without asking whether they are there.
    if name == "Adhoc" {
        for key in ["filters", "baseFilters", "defaultKeys"] {
            if spec[key].is_null() {
                spec[key] = json!([]);
            }
        }
    }
    out["spec"] = spec;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_dashboard_editable_default_survives_version_two() {
        assert_eq!(version_two(&json!({"title": "Default"}))["spec"]["editable"], true);
        assert_eq!(
            version_two(&json!({"title": "Locked", "editable": false}))["spec"]["editable"],
            false
        );
    }

    #[test]
    fn an_ad_hoc_variable_carries_every_list() {
        let spec = variable_out(&json!({"type": "adhoc", "name": "filters"}));
        for key in ["filters", "baseFilters", "defaultKeys"] {
            assert_eq!(spec["spec"][key], json!([]), "{key}");
        }
    }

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
    fn a_dashboard_written_as_version_two_reads_back_the_same() {
        let source = json!({ "type": "prometheus", "uid": "p" });
        let panel = |id: u64, y: u64, tab: &str| {
            json!({ "id": id, "type": "stat", "title": "S", "tab": tab, "timeShift": "1d",
                    "gridPos": { "x": 0, "y": y, "w": 12, "h": 4 }, "options": {}, "fieldConfig": {},
                    "targets": [{ "refId": "A", "expr": "up", "datasource": source }] })
        };
        let row = json!({ "type": "row", "title": "R", "collapsed": false, "tab": "Main",
                          "gridPos": { "x": 0, "y": 4, "w": 24, "h": 1 } });
        let board = json!({
            "uid": "u", "title": "Round", "panels": [panel(1, 0, "Main"), row, panel(2, 5, "Main")],
            "templating": { "list": [
                { "name": "s", "type": "switch", "options": [{ "value": "y" }, { "value": "n" }] },
                { "name": "q", "type": "query", "query": "label_values(job)", "datasource": source },
            ] },
        });
        let back = classic(version_two(&board));
        assert_eq!(back["uid"], "u");
        for at in [0, 2] {
            for key in ["id", "type", "tab", "timeShift", "gridPos", "targets"] {
                assert_eq!(back["panels"][at][key], board["panels"][at][key], "{key} of {at}");
            }
        }
        assert_eq!(back["panels"][1]["title"], "R");
        assert_eq!(back["templating"]["list"][0]["options"][0]["value"], "y");
        assert_eq!(back["templating"]["list"][1]["query"], "label_values(job)");
        assert_eq!(back["templating"]["list"][1]["datasource"], source);
    }

    #[test]
    fn classic_dashboards_pass_through() {
        let plain = json!({ "title": "Old", "panels": [] });
        assert_eq!(classic(plain.clone()), plain);
        let wrapped = json!({ "apiVersion": "dashboard.grafana.app/v1", "metadata": { "name": "u" }, "spec": plain });
        assert_eq!(classic(wrapped), json!({ "title": "Old", "panels": [], "uid": "u" }));
    }

    #[test]
    fn scoped_row_fields_survive_version_two_round_trip() {
        let board = json!({"uid":"u", "title":"Scoped", "panels":[{
            "id":1, "type":"row", "title":"R", "collapsed":true,
            "gridPos":{"x":0,"y":0,"w":24,"h":1},
            "variables":[{"name":"region","type":"custom","query":"east,west"}],
            "annotations":[{"name":"events","enable":true}],
            "panels":[{"id":2,"title":"P","type":"stat","gridPos":{"x":0,"y":1,"w":12,"h":4}}]
        }]});
        let back = classic(version_two(&board));
        assert_eq!(back["panels"][0]["variables"], board["panels"][0]["variables"]);
        assert_eq!(back["panels"][0]["annotations"], board["panels"][0]["annotations"]);
    }
}
