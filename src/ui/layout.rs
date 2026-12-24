//! What a dashboard shows where: rows, collapsed rows, repeated panels and the 24 column grid.
//! Dependencies: ui::variables.
//! Main functions: arrange, sheet. Side effects: None.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::variables::Variables;

/// Panels one stylesheet may place.
const MAX_PLACED: usize = 100;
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
                break;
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
    compact(&mut out);
    out
}

/// Writes each panel's final place into its `gridPos`. Panels float up as far as the ones before
/// them allow, so closed rows and repeats leave no holes. One without `x` takes the highest gap.
fn compact(placed: &mut [Placed]) {
    // The first free grid row under each of the 24 columns.
    let mut free = [0u64; 24];
    for item in placed {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(panels: &[Value]) -> Vec<[u64; 4]> {
        let mut list: Vec<Placed> = panels
            .iter()
            .map(|panel| Placed {
                panel: panel.clone(),
                row: None,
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
