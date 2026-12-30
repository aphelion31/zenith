//! Dashboards in the shapes older versions wrote them: rows instead of a grid, the panel kinds
//! that were replaced, and value mappings by type number. They are read as today's shape when
//! shown, what is stored stays as it is until someone saves.
//! Dependencies: serde_json. Main functions: upgrade. Side effects: None.

use serde_json::{Map, Value, json};

/// Columns of the grid, and the pixels one of its rows takes.
const COLUMNS: u64 = 24;
const ROW_PIXELS: f64 = 38.0;

/// Rewrites what `board` holds in an old shape. A current dashboard is left as it is.
pub fn upgrade(board: &mut Value) {
    rows_to_grid(board);
    let version = board["schemaVersion"].as_u64().unwrap_or(0);
    if let Some(panels) = board.get_mut("panels") {
        each(panels, version);
    }
}

fn each(panels: &mut Value, version: u64) {
    for panel in panels.as_array_mut().into_iter().flatten() {
        if panel["panels"].is_array() {
            each(&mut panel["panels"], version);
        }
        kind(panel);
        // The word that older dashboards write for the default data source.
        if panel["datasource"] == "default" {
            panel["datasource"] = Value::Null;
        }
        mappings(panel);
        // Before schema 31 the series of this transformation were put into one table by itself.
        let steps = panel["transformations"].as_array_mut();
        if let Some(steps) = steps.filter(|_| version > 0 && version < 31)
            && let Some(at) = steps.iter().position(|step| step["id"] == "labelsToFields")
        {
            steps.insert(at + 1, json!({ "id": "merge", "options": {} }));
        }
    }
}

/// A number, or a text that holds one.
fn number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.trim().parse().ok())
}

fn pixels(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().trim_end_matches("px").parse().ok())
}

fn grid_height(pixels: f64) -> u64 {
    (pixels.max(90.0) / ROW_PIXELS).ceil() as u64
}

/// Rows of panels that span twelfths of the width become a grid. Row headings are kept when any
/// row is collapsed, repeated or shows its title.
fn rows_to_grid(board: &mut Value) {
    if board["panels"].as_array().is_some_and(|p| !p.is_empty()) {
        return;
    }
    let Some(rows) = board["rows"].as_array().cloned() else {
        return;
    };
    let headed = rows
        .iter()
        .any(|row| row["collapse"] == true || row["showTitle"] == true || row["repeat"].is_string());
    let highest = rows
        .iter()
        .flat_map(|row| row["panels"].as_array().into_iter().flatten())
        .filter_map(|panel| panel["id"].as_u64())
        .max()
        .unwrap_or(0);
    let mut next = highest + 1;
    let mut out = Vec::new();
    let mut y = 0;
    for row in rows.iter().filter(|row| row["repeatIteration"].is_null()) {
        let height = grid_height(pixels(&row["height"]).unwrap_or(250.0));
        let collapsed = row["collapse"] == true;
        let mut heading = json!({ "id": next, "type": "row", "title": row["title"], "collapsed": collapsed,
            "repeat": row["repeat"], "panels": [], "gridPos": { "x": 0, "y": y, "w": COLUMNS, "h": height } });
        if headed {
            next += 1;
            y += 1;
        }
        let mut inside = Vec::new();
        // Left to right, the next line when a panel no longer fits.
        let (mut x, mut tallest) = (0, 0);
        for panel in row["panels"].as_array().into_iter().flatten() {
            let mut panel = panel.clone();
            let span = number(&panel["span"]).filter(|s| *s >= 1.0).unwrap_or(4.0);
            let width = (span.floor() as u64 * 2).min(COLUMNS);
            let tall = pixels(&panel["height"]).map_or(height, grid_height);
            if x + width > COLUMNS {
                (x, y, tallest) = (0, y + tallest, 0);
            }
            panel["gridPos"] = json!({ "x": x, "y": y, "w": width, "h": tall });
            (x, tallest) = (x + width, tallest.max(tall));
            if let Some(map) = panel.as_object_mut() {
                map.remove("span");
            }
            inside.push(panel);
        }
        y += tallest.max(height);
        if headed && collapsed {
            heading["panels"] = inside.into();
            out.push(heading);
        } else {
            if headed {
                out.push(heading);
            }
            out.append(&mut inside);
        }
    }
    board["panels"] = out.into();
}

/// The word of a reducer as older panels name it.
fn reducer(name: &str) -> &str {
    match name {
        "current" => "lastNotNull",
        "avg" => "mean",
        "total" => "sum",
        "" => "mean",
        other => other,
    }
}

fn kind(panel: &mut Value) {
    match panel["type"].as_str().unwrap_or_default() {
        "singlestat" | "grafana-singlestat-panel" => singlestat(panel),
        "graph" | "graphite" => graph(panel),
        "table-old" => table(panel),
        // A table saved by the old renderer has styles and no field configuration.
        "table" if panel["styles"].is_array() && panel["fieldConfig"].is_null() => table(panel),
        "grafana-piechart-panel" => piechart(panel),
        "grafana-worldmap-panel" => panel["type"] = json!("geomap"),
        "natel-discrete-panel" => panel["type"] = json!("state-timeline"),
        // Its cells are edited in place upstream, what it shows is a table.
        "datagrid" => panel["type"] = json!("table"),
        _ => {}
    }
}

/// `"50,80"` with one colour more than it has numbers.
fn steps(thresholds: &[f64], colors: &Value) -> Value {
    let colors = colors.as_array().map(Vec::as_slice).unwrap_or_default();
    colors
        .iter()
        .take(thresholds.len() + 1)
        .enumerate()
        .map(|(i, color)| {
            let value = i.checked_sub(1).map(|i| thresholds[i]);
            json!({ "value": value, "color": color })
        })
        .collect()
}

fn singlestat(panel: &mut Value) {
    let old = panel.clone();
    let mut defaults = Map::new();
    if let Some(unit) = old["format"].as_str() {
        defaults.insert("unit".into(), json!(unit));
    }
    if let Some(decimals) = number(&old["decimals"]) {
        defaults.insert("decimals".into(), json!(decimals as u64));
    }
    if let Some(text) = old["nullText"].as_str() {
        defaults.insert("noValue".into(), json!(text));
    }
    let limits: Vec<f64> = old["thresholds"]
        .as_str()
        .unwrap_or_default()
        .split(',')
        .filter_map(|n| n.trim().parse().ok())
        .collect();
    if !limits.is_empty() {
        let steps = steps(&limits, &old["colors"]);
        defaults.insert("thresholds".into(), json!({ "mode": "absolute", "steps": steps }));
    }
    let wanted = old["mappingType"].as_u64();
    let maps = |key: &str, kind: u64| -> Vec<Value> {
        let maps = old[key].as_array().into_iter().flatten();
        maps.filter(|_| wanted.is_none_or(|w| w == kind))
            .map(|map| {
                let mut map = map.clone();
                map["type"] = json!(kind);
                map
            })
            .collect()
    };
    let mut mappings = maps("valueMaps", 1);
    mappings.extend(maps("rangeMaps", 2));
    defaults.insert("mappings".into(), mappings.into());
    if old["gauge"]["show"] == true {
        defaults.insert("min".into(), old["gauge"]["minValue"].clone());
        defaults.insert("max".into(), old["gauge"]["maxValue"].clone());
    }
    let name = old["valueName"].as_str().unwrap_or_default();
    let sparkline = old["sparkline"]["show"] == true;
    let color = if old["colorBackground"] == true {
        "background"
    } else if old["colorValue"] == true {
        "value"
    } else {
        "none"
    };
    let mut reduce = json!({ "calcs": [if name == "name" { "lastNotNull" } else { reducer(name) }] });
    if let Some(column) = old["tableColumn"].as_str().filter(|c| !c.is_empty()) {
        reduce["fields"] = json!(format!("/^{}$/", regex::escape(column)));
    }
    panel["type"] = json!("stat");
    panel["fieldConfig"] = json!({ "defaults": defaults, "overrides": [] });
    panel["options"] = json!({ "reduceOptions": reduce, "orientation": "horizontal", "colorMode": color,
        "graphMode": if sparkline { "area" } else { "none" },
        "textMode": if name == "name" { "name" } else { "auto" } });
}

fn graph(panel: &mut Value) {
    let old = panel.clone();
    let axis = &old["yaxes"][0];
    let mut defaults = Map::new();
    let mut custom = Map::new();
    axis_of(axis, &mut defaults, &mut custom);
    let series = old["xaxis"]["mode"] == "series";
    if old["xaxis"]["mode"] == "histogram" {
        panel["type"] = json!("histogram");
    } else if series {
        let calc = reducer(old["xaxis"]["values"][0].as_str().unwrap_or("avg"));
        // One bar per series, of the value the axis names.
        if old["legend"]["values"] == true {
            panel["type"] = json!("bargauge");
            panel["options"] = json!({ "reduceOptions": { "calcs": [calc] } });
        } else {
            panel["type"] = json!("barchart");
            let mut steps = old["transformations"].as_array().cloned().unwrap_or_default();
            steps.push(json!({ "id": "reduce", "options": { "reducers": [calc] } }));
            panel["transformations"] = steps.into();
        }
    } else {
        panel["type"] = json!("timeseries");
    }
    let flag = |key: &str| old[key] == true;
    // Lines are drawn unless the panel says otherwise.
    let style = if flag("bars") {
        "bars"
    } else if old["lines"] == false && flag("points") {
        "points"
    } else {
        "line"
    };
    custom.insert("drawStyle".into(), json!(style));
    custom.insert(
        "showPoints".into(),
        json!(if flag("points") { "always" } else { "never" }),
    );
    if let Some(radius) = number(&old["pointradius"]) {
        custom.insert("pointSize".into(), json!(2.0 + radius * 2.0));
    }
    if let Some(width) = number(&old["linewidth"]) {
        custom.insert("lineWidth".into(), json!(width));
    }
    if flag("dashes") {
        custom.insert("lineStyle".into(), json!({ "fill": "dash" }));
    }
    let fill = number(&old["fillGradient"])
        .filter(|g| *g > 0.0)
        .or_else(|| number(&old["fill"]));
    if style == "bars" {
        custom.insert("fillOpacity".into(), json!(100));
    } else if let Some(fill) = fill {
        custom.insert("fillOpacity".into(), json!(fill * 10.0));
    }
    custom.insert("spanNulls".into(), json!(old["nullPointMode"] == "connected"));
    if flag("steppedLine") {
        custom.insert("lineInterpolation".into(), json!("stepAfter"));
    }
    if flag("stack") {
        let mode = if flag("percentage") { "percent" } else { "normal" };
        custom.insert("stacking".into(), json!({ "mode": mode }));
    }
    // Lines across the chart at fixed values.
    let limits = old["thresholds"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut marked: Vec<(f64, &str)> = limits
        .iter()
        .filter_map(|limit| {
            let color = match limit["colorMode"].as_str() {
                Some("warning") => "orange",
                Some("ok") => "green",
                Some("custom") => limit["fillColor"]
                    .as_str()
                    .or_else(|| limit["lineColor"].as_str())
                    .unwrap_or("red"),
                _ => "red",
            };
            Some((number(&limit["value"])?, color))
        })
        .collect();
    marked.sort_by(|a, b| a.0.total_cmp(&b.0));
    if !marked.is_empty() {
        let mut steps = vec![json!({ "value": null, "color": "transparent" })];
        steps.extend(marked.iter().map(|(v, c)| json!({ "value": v, "color": c })));
        defaults.insert("thresholds".into(), json!({ "mode": "absolute", "steps": steps }));
        let area = limits.iter().any(|limit| limit["fill"] == true);
        custom.insert(
            "thresholdsStyle".into(),
            json!({ "mode": if area { "line+area" } else { "line" } }),
        );
    }
    defaults.insert("custom".into(), custom.into());

    let mut overrides = old["fieldConfig"]["overrides"].as_array().cloned().unwrap_or_default();
    let color = |color: &Value| json!({ "id": "color", "value": { "mode": "fixed", "fixedColor": color } });
    for (alias, chosen) in old["aliasColors"].as_object().into_iter().flatten() {
        overrides.push(json!({ "matcher": { "id": "byName", "options": alias }, "properties": [color(chosen)] }));
    }
    for series in old["seriesOverrides"].as_array().into_iter().flatten() {
        let Some(alias) = series["alias"].as_str() else {
            continue;
        };
        let mut set = Vec::new();
        let mut put = |id: &str, value: Value| set.push(json!({ "id": id, "value": value }));
        if series["yaxis"] == 2 {
            let mut right = Map::new();
            let mut side = Map::new();
            axis_of(&old["yaxes"][1], &mut right, &mut side);
            for (key, value) in right {
                put(&key, value);
            }
            put("custom.axisPlacement", json!("right"));
        }
        if let Some(fill) = number(&series["fill"]) {
            put("custom.fillOpacity", json!(fill * 10.0));
        }
        if let Some(bars) = series["bars"].as_bool() {
            put("custom.drawStyle", json!(if bars { "bars" } else { "line" }));
        }
        if series["lines"] == false {
            put("custom.lineWidth", json!(0));
        }
        if let Some(width) = number(&series["linewidth"]) {
            put("custom.lineWidth", json!(width));
        }
        if series["dashes"] == true {
            put("custom.lineStyle", json!({ "fill": "dash" }));
        }
        if series["transform"].is_string() {
            put("custom.transform", series["transform"].clone());
        }
        if !series["color"].is_null() {
            put("color", color(&series["color"])["value"].clone());
        }
        let id = if alias.len() > 1 && alias.starts_with('/') {
            "byRegexp"
        } else {
            "byName"
        };
        overrides.push(json!({ "matcher": { "id": id, "options": alias }, "properties": set }));
    }

    let legend = &old["legend"];
    let calcs: Vec<&str> = if legend["values"] == true {
        ["min", "max", "avg", "current", "total"]
            .into_iter()
            .filter(|key| legend[*key] == true)
            .map(reducer)
            .collect()
    } else {
        Vec::new()
    };
    panel["fieldConfig"] = json!({ "defaults": defaults, "overrides": overrides });
    if !panel["options"].is_object() {
        panel["options"] = json!({});
    }
    panel["options"]["legend"] = json!({ "showLegend": legend["show"] != false,
        "displayMode": if legend["alignAsTable"] == true { "table" } else { "list" },
        "placement": if legend["rightSide"] == true { "right" } else { "bottom" }, "calcs": calcs });
}

/// What one of the old y axes says, as field configuration.
fn axis_of(axis: &Value, defaults: &mut Map<String, Value>, custom: &mut Map<String, Value>) {
    if let Some(unit) = axis["format"].as_str() {
        defaults.insert("unit".into(), json!(unit));
    }
    for key in ["decimals", "min", "max"] {
        if let Some(value) = number(&axis[key]) {
            defaults.insert(key.into(), json!(value));
        }
    }
    if axis["show"] == false {
        custom.insert("axisPlacement".into(), json!("hidden"));
    }
    if let Some(label) = axis["label"].as_str() {
        custom.insert("axisLabel".into(), json!(label));
    }
    if let Some(base) = number(&axis["logBase"]).filter(|b| *b == 2.0 || *b == 10.0) {
        custom.insert("scaleDistribution".into(), json!({ "type": "log", "log": base }));
    }
}

fn table(panel: &mut Value) {
    let old = panel.clone();
    let mut defaults = Map::new();
    let mut overrides = Vec::new();
    for style in old["styles"].as_array().into_iter().flatten() {
        let pattern = style["pattern"].as_str().unwrap_or_default();
        let mut set: Vec<(&str, Value)> = Vec::new();
        if style["type"] == "hidden" {
            set.push(("custom.hidden", json!(true)));
        }
        if let Some(alias) = style["alias"].as_str().filter(|a| !a.is_empty()) {
            set.push(("displayName", json!(alias)));
        }
        if style["type"] == "number" {
            if let Some(unit) = style["unit"].as_str() {
                set.push(("unit", json!(unit)));
            }
            if let Some(decimals) = number(&style["decimals"]) {
                set.push(("decimals", json!(decimals as u64)));
            }
        }
        if let Some(mode) = style["colorMode"].as_str() {
            let cell = if mode == "value" {
                "color-text"
            } else {
                "color-background"
            };
            set.push(("custom.cellOptions", json!({ "type": cell })));
        }
        if let Some(align) = style["align"].as_str().filter(|a| *a != "auto") {
            set.push(("custom.align", json!(align)));
        }
        let limits: Vec<f64> = style["thresholds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(number)
            .collect();
        if !limits.is_empty() {
            let steps = steps(&limits, &style["colors"]);
            set.push(("thresholds", json!({ "mode": "absolute", "steps": steps })));
        }
        if style["link"] == true {
            set.push((
                "links",
                json!([{ "title": style["linkTooltip"].as_str().unwrap_or_default(),
                    "url": style["linkUrl"].as_str().unwrap_or_default(),
                    "targetBlank": style["linkTargetBlank"] == true }]),
            ));
        }
        if set.is_empty() {
            continue;
        }
        // The pattern that matches everything is the default of every column.
        if pattern == "/.*/" {
            for (id, value) in set {
                match id.strip_prefix("custom.") {
                    Some(key) => {
                        let custom = defaults.entry("custom").or_insert_with(|| json!({}));
                        custom[key] = value;
                    }
                    None => drop(defaults.insert(id.to_owned(), value)),
                }
            }
        } else {
            let id = if pattern.len() > 1 && pattern.starts_with('/') {
                "byRegexp"
            } else {
                "byName"
            };
            let set: Vec<Value> = set
                .into_iter()
                .map(|(id, value)| json!({ "id": id, "value": value }))
                .collect();
            overrides.push(json!({ "matcher": { "id": id, "options": pattern }, "properties": set }));
        }
    }
    let step = match old["transform"].as_str() {
        Some("timeseries_to_rows") => Some(json!({ "id": "seriesToRows", "options": {} })),
        Some("timeseries_to_columns") => Some(json!({ "id": "seriesToColumns", "options": {} })),
        Some("table") => Some(json!({ "id": "merge", "options": {} })),
        Some("timeseries_aggregations") => {
            let calcs: Vec<&str> = old["columns"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|column| column["value"].as_str().map(reducer))
                .collect();
            Some(json!({ "id": "reduce", "options": { "reducers": calcs } }))
        }
        _ => None,
    };
    if let Some(step) = step {
        let mut steps = old["transformations"].as_array().cloned().unwrap_or_default();
        steps.push(step);
        panel["transformations"] = steps.into();
    }
    panel["type"] = json!("table");
    panel["fieldConfig"] = json!({ "defaults": defaults, "overrides": overrides });
}

fn piechart(panel: &mut Value) {
    let calc = reducer(panel["valueName"].as_str().unwrap_or("current")).to_owned();
    let unit = panel["format"].clone();
    let donut = panel["pieType"] == "donut";
    panel["type"] = json!("piechart");
    panel["options"] = json!({ "reduceOptions": { "calcs": [calc] },
        "pieType": if donut { "donut" } else { "pie" } });
    if unit.is_string() {
        panel["fieldConfig"] = json!({ "defaults": { "unit": unit }, "overrides": [] });
    }
}

/// Mappings written by type number, in the defaults and in overrides, as today's mappings.
fn mappings(panel: &mut Value) {
    fn update(list: &mut Value) {
        let Some(old) = list.as_array().filter(|l| l.iter().any(|m| m["type"].is_number())) else {
            return;
        };
        let mut values = Map::new();
        let mut rest = Vec::new();
        for map in old {
            let result = json!({ "text": map["text"], "color": map["color"] });
            match map["type"].as_u64() {
                Some(1) => match &map["value"] {
                    Value::Null => {}
                    Value::String(v) if v == "null" => {
                        rest.push(json!({ "type": "special", "options": { "match": "null", "result": result } }));
                    }
                    Value::String(v) => drop(values.insert(v.clone(), result)),
                    other => drop(values.insert(other.to_string(), result)),
                },
                Some(2) => rest.push(json!({ "type": "range", "options": {
                    "from": number(&map["from"]), "to": number(&map["to"]), "result": result } })),
                _ => rest.push(map.clone()),
            }
        }
        if !values.is_empty() {
            rest.insert(0, json!({ "type": "value", "options": values }));
        }
        *list = rest.into();
    }
    let Some(config) = panel.get_mut("fieldConfig") else {
        return;
    };
    if let Some(list) = config.get_mut("defaults").and_then(|d| d.get_mut("mappings")) {
        update(list);
    }
    let overrides = config.get_mut("overrides").and_then(Value::as_array_mut);
    for property in overrides
        .into_iter()
        .flatten()
        .filter_map(|o| o.get_mut("properties").and_then(Value::as_array_mut))
        .flatten()
    {
        if property["id"] == "mappings" {
            update(&mut property["value"]);
        }
    }
}
