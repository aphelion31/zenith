//! What a dashboard shows in which order: rows, collapsed rows and repeated panels.
//! Dependencies: ui::variables.
//! Main functions: arrange. Side effects: None.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::variables::Variables;

/// How many copies of a repeated panel sit side by side unless the panel says otherwise.
const PER_LINE: u64 = 4;

pub struct Placed {
    /// The panel with its variables already filled in.
    pub panel: Value,
    /// Set for a row heading: the address parameter of the row and whether it is open.
    pub row: Option<(String, bool)>,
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

fn place(panels: &[&Value], vars: &Variables, out: &mut Vec<Placed>, limit: usize) {
    for item in panels {
        if out.len() >= limit {
            return;
        }
        let copies = scopes(item, vars, limit - out.len());
        let across = item["maxPerRow"].as_u64().unwrap_or(PER_LINE).max(1);
        let side_by_side = copies.len() > 1 && item["repeatDirection"] != "v";
        for scope in &copies {
            if out.len() >= limit {
                return;
            }
            let mut panel = scope.apply(item);
            if side_by_side {
                panel["gridPos"]["w"] = json!(24 / across.min(copies.len() as u64));
            }
            out.push(Placed { panel, row: None });
        }
    }
}

/// At most `limit` headings and panels. `chosen` holds the `row-<n>` address parameters.
pub fn arrange(board: &Value, vars: &Variables, chosen: &HashMap<String, String>, limit: usize) -> Vec<Placed> {
    // A row owns the panels after it, or keeps them inside itself while collapsed.
    let mut groups: Vec<(Option<&Value>, Vec<&Value>)> = vec![(None, Vec::new())];
    for panel in sorted(&board["panels"]) {
        if panel["type"] == "row" {
            groups.push((Some(panel), sorted(&panel["panels"])));
        } else if let Some(group) = groups.last_mut() {
            group.1.push(panel);
        }
    }
    let mut out = Vec::new();
    for (i, (row, inside)) in groups.into_iter().enumerate() {
        let Some(row) = row else {
            place(&inside, vars, &mut out, limit);
            continue;
        };
        let left = limit.saturating_sub(out.len()).max(1);
        for (n, scope) in scopes(row, vars, left).iter().enumerate() {
            if out.len() >= limit {
                return out;
            }
            let key = format!("row-{i}-{n}");
            let open = chosen
                .get(&key)
                .map_or(row["collapsed"] != true, |state| state == "open");
            let mut panel = scope.apply(row);
            panel["type"] = json!("row");
            out.push(Placed {
                panel,
                row: Some((key, open)),
            });
            if open {
                place(&inside, scope, &mut out, limit);
            }
        }
    }
    out
}
