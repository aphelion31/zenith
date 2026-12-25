//! What a dashboard shows where: rows, collapsed rows, repeated panels and the 24 column grid.
//! Dependencies: ui::variables.
//! Main functions: arrange, tabs, auto, sheet. Side effects: None.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{conditions::Rule, variables::Variables};
use crate::data::query::Range;

/// Panels one stylesheet may place.
const MAX_PLACED: usize = 100;
/// How many copies of a repeated panel sit side by side unless the panel says otherwise.
const PER_LINE: u64 = 4;

pub struct Placed {
    /// The panel with its variables already filled in.
    pub panel: Value,
    /// Set for a row heading: the address parameter of the row and whether it is open.
    pub row: Option<(String, bool)>,
    /// Set on a panel whose rules wait for its data.
    pub rule: Option<Rule>,
    /// Left out by its show and hide rules.
    pub hidden: bool,
}

fn sorted(panels: &Value) -> Vec<&Value> {
    let mut list: Vec<&Value> = panels.as_array().into_iter().flatten().collect();
    list.sort_by_key(|p| (p["gridPos"]["y"].as_u64(), p["gridPos"]["x"].as_u64()));
    list
}

/// The variables to draw `item` with: one set per picked value when it repeats.
fn scopes(item: &Value, vars: &Variables, limit: usize) -> Vec<Variables> {
    let repeated = item["repeat"].as_str().map(|name| vars.each(name, limit));
    repeated
        .filter(|list| !list.is_empty())
        .unwrap_or_else(|| vec![vars.clone()])
}

fn place(panels: &[&Value], vars: &Variables, out: &mut Vec<Placed>, limit: usize, range: Range) {
    for item in panels {
        if out.len() >= limit {
            return;
        }
        let copies = scopes(item, vars, limit - out.len());
        let across = item["maxPerRow"].as_u64().unwrap_or(PER_LINE).max(1);
        let side_by_side = copies.len() > 1 && item["repeatDirection"] != "v";
        for (i, scope) in copies.iter().enumerate() {
            if out.len() >= limit {
                return;
            }
            let mut panel = scope.apply(item);
            if side_by_side {
                let per_line = across.min(copies.len() as u64).min(24);
                panel["gridPos"]["w"] = json!(24 / per_line);
                panel["gridPos"]["x"] = json!((i as u64 % per_line) * (24 / per_line));
            }
            let rule = Rule::read(&panel["conditionalRendering"], scope, range);
            let hidden = rule.as_ref().is_some_and(|r| !r.waits_for_data() && !r.shows(None));
            out.push(Placed {
                panel,
                row: None,
                rule: rule.filter(Rule::waits_for_data),
                hidden,
            });
        }
    }
}

/// The auto grid a dashboard asks for instead of placed panels: equal boxes that wrap.
pub struct Auto {
    /// Most boxes side by side.
    columns: u64,
    /// Narrowest a box gets before there is one column less, and how high it is, in pixels.
    width: u64,
    height: u64,
}

impl Auto {
    /// The request for its stylesheet.
    pub fn spec(&self) -> String {
        format!("{}.{}.{}", self.columns, self.width, self.height)
    }
}

/// `layout` in the shape of the dashboard schema, `None` for the free grid.
pub fn auto(board: &Value) -> Option<Auto> {
    // A dashboard that says nothing about its layout follows its own default.
    let own = &board["layout"];
    let layout = if own["kind"].is_string() {
        own
    } else {
        &board["preferences"]["layout"]
    };
    if layout["kind"] != "AutoGridLayout" {
        return None;
    }
    let spec = &layout["spec"];
    let custom = |key: &str, default: u64| spec[key].as_u64().unwrap_or(default).clamp(100, 2000);
    Some(Auto {
        columns: match spec["maxColumnCount"].as_u64() {
            None | Some(0) => 3,
            Some(n) => n.min(10),
        },
        width: match spec["columnWidthMode"].as_str() {
            Some("narrow") => 192,
            Some("wide") => 768,
            Some("custom") => custom("columnWidth", 448),
            _ => 448,
        },
        height: match spec["rowHeightMode"].as_str() {
            Some("short") => 168,
            Some("tall") => 512,
            Some("custom") => custom("rowHeight", 320),
            _ => 320,
        },
    })
}

/// The tabs of a dashboard: every `tab` its panels and rows name, in reading order.
pub fn tabs(board: &Value, vars: &Variables, range: Range) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for panel in sorted(&board["panels"]) {
        if let Some(name) = panel["tab"].as_str().filter(|n| !n.is_empty())
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_owned());
        }
    }
    names.retain(|name| {
        let rule = Rule::read(&board["tabRules"][name.as_str()], vars, range);
        rule.is_none_or(|r| r.shows(None))
    });
    names
}

/// The tab the address asks for, else the first. `None` when there are no tabs.
pub fn open_tab<'a>(tabs: &'a [String], chosen: &HashMap<String, String>) -> Option<&'a str> {
    let wanted = chosen.get("dtab");
    let found = tabs.iter().find(|tab| Some(*tab) == wanted);
    found.or(tabs.first()).map(String::as_str)
}

/// At most `limit` headings and panels, the hidden ones included. `chosen` holds the `row-<n>` and `dtab` address parameters.
pub fn arrange(
    board: &Value,
    vars: &Variables,
    chosen: &HashMap<String, String>,
    limit: usize,
    range: Range,
) -> Vec<Placed> {
    // A row owns the panels after it, or keeps them inside itself while collapsed.
    let mut groups: Vec<(Option<&Value>, Vec<&Value>)> = vec![(None, Vec::new())];
    for panel in sorted(&board["panels"]) {
        if panel["type"] == "row" {
            groups.push((Some(panel), sorted(&panel["panels"])));
        } else if let Some(group) = groups.last_mut() {
            group.1.push(panel);
        }
    }
    let tabs = tabs(board, vars, range);
    let open_tab = open_tab(&tabs, chosen);
    // What names no tab stands on every tab. A row decides for the panels it owns.
    let shown = |item: &Value| item["tab"].as_str().is_none_or(|t| t.is_empty() || Some(t) == open_tab);
    let mut out = Vec::new();
    for (i, (row, mut inside)) in groups.into_iter().enumerate() {
        let Some(row) = row else {
            inside.retain(|panel| shown(panel));
            place(&inside, vars, &mut out, limit, range);
            continue;
        };
        if !shown(row) {
            continue;
        }
        let left = limit.saturating_sub(out.len()).max(1);
        for (n, scope) in scopes(row, vars, left).iter().enumerate() {
            if out.len() >= limit {
                break;
            }
            let key = format!("row-{i}-{n}");
            // A row has no data of its own.
            let rule = Rule::read(&row["conditionalRendering"], scope, range);
            if rule.is_some_and(|r| !r.shows(None)) {
                continue;
            }
            let open = chosen
                .get(&key)
                .map_or(row["collapsed"] != true, |state| state == "open");
            let mut panel = scope.apply(row);
            panel["type"] = json!("row");
            out.push(Placed {
                panel,
                row: Some((key, open)),
                rule: None,
                hidden: false,
            });
            if open {
                place(&inside, scope, &mut out, limit, range);
            }
        }
    }
    if let Some(auto) = auto(board) {
        // Where the boxes land on a wide screen, for pictures of the dashboard.
        for item in out.iter_mut().filter(|item| item.row.is_none()) {
            let w = 24 / auto.columns;
            item.panel["gridPos"] = json!({ "w": w, "h": (auto.height + 8) / 38 });
        }
    }
    compact(&mut out);
    out
}

/// Writes each panel's final place into its `gridPos`. Panels float up as far as the ones before
/// them allow, so closed rows and repeats leave no holes. One without `x` takes the highest gap.
pub fn compact(placed: &mut [Placed]) {
    // The first free grid row under each of the 24 columns.
    let mut free = [0u64; 24];
    for item in placed.iter_mut().filter(|item| !item.hidden) {
        if !item.panel.is_object() {
            item.panel = json!({});
        }
        let heading = item.row.is_some();
        let grid = &item.panel["gridPos"];
        let w = if heading {
            24
        } else {
            grid["w"].as_u64().unwrap_or(12).clamp(1, 24)
        };
        let h = if heading {
            1
        } else {
            grid["h"].as_u64().unwrap_or(8).clamp(1, 100)
        };
        let top = |x: u64| {
            let under = &free[x as usize..(x + w) as usize];
            under.iter().copied().max().unwrap_or(0)
        };
        let x = match grid["x"].as_u64() {
            _ if heading => 0,
            Some(x) => x.min(24 - w),
            None => (0..=24 - w).min_by_key(|x| (top(*x), *x)).unwrap_or(0),
        };
        let y = top(x);
        free[x as usize..(x + w) as usize].fill(y + h);
        item.panel["gridPos"] = json!({ "x": x, "y": y, "w": w, "h": h });
    }
}

/// The stylesheet that puts the n-th panel of the grid at `spec`'s n-th `x.y.w.h`, on wide screens.
/// The page may not style elements itself, so it links to this. `None` when `spec` is not that.
pub fn sheet(spec: &str) -> Option<String> {
    let mut css = String::from("@media (min-width: 56rem) {\n");
    for (i, one) in spec.split('-').enumerate() {
        let numbers: Vec<u32> = one.split('.').map(str::parse).collect::<Result<_, _>>().ok()?;
        let [x, y, w, h] = numbers[..] else { return None };
        if i >= MAX_PLACED || x >= 24 || w == 0 || w > 24 - x || h == 0 || h > 100 || y > 100_000 {
            return None;
        }
        let (column, row) = (x + 1, y + 1);
        css.push_str(&format!(
            ".grid-panels > .at{i} {{ grid-column: {column} / span {w}; grid-row: {row} / span {h}; }}\n"
        ));
    }
    css.push_str("}\n");
    Some(css)
}

/// The stylesheet of an auto grid, from `columns.width.height`.
pub fn auto_sheet(spec: &str) -> Option<String> {
    let numbers: Vec<u32> = spec.split('.').map(str::parse).collect::<Result<_, _>>().ok()?;
    let [columns, width, height] = numbers[..] else {
        return None;
    };
    if !(1..=10).contains(&columns) || !(100..=2000).contains(&width) || !(100..=2000).contains(&height) {
        return None;
    }
    // A box is never narrower than `width`, nor than its share of the most columns allowed.
    let gaps = columns - 1;
    Some(format!(
        ".grid-panels.auto {{ grid-template-columns: repeat(auto-fill, minmax(max(min({width}px, 100%), \
         (100% - {gaps} * var(--panel-gap)) / {columns}), 1fr)); }}\n\
         .auto > .panel {{ height: {height}px; }}\n\
         .auto > .panel.fold-row {{ grid-column: 1 / -1; height: auto; }}\n\
         .auto > .panel.grows {{ height: auto; min-height: {height}px; }}\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(panels: &[Value]) -> Vec<[u64; 4]> {
        let mut list: Vec<Placed> = panels
            .iter()
            .map(|panel| Placed {
                panel: panel.clone(),
                row: None,
                rule: None,
                hidden: false,
            })
            .collect();
        compact(&mut list);
        let number = |p: &Placed, key: &str| p.panel["gridPos"][key].as_u64().unwrap();
        list.iter()
            .map(|p| ["x", "y", "w", "h"].map(|key| number(p, key)))
            .collect()
    }

    #[test]
    fn panels_keep_their_column_and_float_up() {
        let at = |x: u64, y: u64, w: u64, h: u64| json!({ "gridPos": { "x": x, "y": y, "w": w, "h": h } });
        // A tall panel on the left, two short ones stacked beside it, one below with a gap above.
        let found = placed(&[at(0, 0, 8, 10), at(8, 0, 16, 4), at(8, 4, 16, 3), at(0, 30, 24, 2)]);
        assert_eq!(found, [[0, 0, 8, 10], [8, 0, 16, 4], [8, 4, 16, 3], [0, 10, 24, 2]]);
        // Without an `x` a panel takes the highest gap, so two halves stand side by side.
        let free = json!({ "gridPos": { "w": 12 } });
        assert_eq!(placed(&[free.clone(), free]), [[0, 0, 12, 8], [12, 0, 12, 8]]);
        // A position past the edge is pulled back onto the grid.
        assert_eq!(placed(&[at(20, 0, 12, 1)]), [[12, 0, 12, 1]]);
    }

    #[test]
    fn an_auto_grid_reads_its_settings_and_writes_its_sheet() {
        assert!(auto(&json!({})).is_none());
        let found = auto(&json!({ "layout": { "kind": "AutoGridLayout" } })).unwrap();
        assert_eq!(found.spec(), "3.448.320");
        let spec =
            json!({ "maxColumnCount": 40, "columnWidthMode": "custom", "columnWidth": 9, "rowHeightMode": "tall" });
        let found = auto(&json!({ "layout": { "kind": "AutoGridLayout", "spec": spec } })).unwrap();
        assert_eq!(found.spec(), "10.100.512");
        let css = auto_sheet("3.448.320").unwrap();
        assert!(
            css.contains("(100% - 2 * var(--panel-gap)) / 3") && css.contains("height: 320px"),
            "{css}"
        );
        for bad in ["", "0.448.320", "3.448", "3.448.9", "3.448.320}a{"] {
            assert_eq!(auto_sheet(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_sheet_places_only_well_formed_positions() {
        let css = sheet("0.0.12.8-12.0.12.4").unwrap();
        assert!(css.starts_with("@media (min-width: 56rem)"), "{css}");
        assert!(
            css.contains(".at1 { grid-column: 13 / span 12; grid-row: 1 / span 4; }"),
            "{css}"
        );
        for bad in [
            "",
            "1.2.3",
            "a.0.1.1",
            "0.0.25.1",
            "20.0.8.1",
            "0.0.1.0",
            "0.0.1.1}body{",
        ] {
            assert_eq!(sheet(bad), None, "{bad}");
        }
    }
}
