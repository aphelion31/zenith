//! A profile as stacked boxes: each function under its caller, as wide as the time spent in it.
//! Dependencies: columns, askama. Main: `draw`. Side effects: None.

use std::collections::HashMap;

use askama::Template;

use super::{Panel, columns, pct};
use crate::{frame::Frame, ui::chart::number};

const MAX_ROWS: usize = 20_000;
const MAX_BOXES: usize = 1500;
const MAX_TOP: usize = 50;
/// Pixels per level.
const ROW: usize = 18;

struct Block {
    x: String,
    y: usize,
    width: String,
    shade: usize,
    name: String,
    tip: String,
    /// Wide enough to carry its name.
    labelled: bool,
}

struct Top {
    name: String,
    own: String,
    total: String,
}

#[derive(Template)]
#[template(path = "panel_flamegraph.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    unit: &'a str,
    height: usize,
    boxes: Vec<Block>,
    top: Vec<Top>,
    cut: bool,
    slivers: bool,
    /// Functions the table does not list.
    more: usize,
}

/// Rows come depth first, so a box starts where its earlier siblings end.
#[derive(Default)]
struct Drawing {
    boxes: Vec<Block>,
    top: Vec<Top>,
    height: usize,
    cut: bool,
    slivers: bool,
    more: usize,
}

fn layout(frame: &Frame) -> Drawing {
    let rows = columns::length(frame);
    let mut next: Vec<f64> = vec![0.0];
    let mut total = 0.0;
    let mut boxes = Vec::new();
    let mut depth = 0;
    let mut cut = rows > MAX_ROWS;
    let mut slivers = false;
    // (own, total) per function.
    let mut by_name: HashMap<String, (f64, f64)> = HashMap::new();
    let mut callers: Vec<String> = Vec::new();
    for i in 0..rows.min(MAX_ROWS) {
        let level = columns::number(frame, "level", i).unwrap_or(0.0).max(0.0) as usize;
        let value = columns::number(frame, "value", i).unwrap_or(0.0).max(0.0);
        let own = columns::number(frame, "self", i).unwrap_or(0.0);
        let name = columns::text(frame, "label", i);
        // A level can only be one below the one before.
        let level = level.min(next.len() - 1);
        let x = next[level];
        next[level] = x + value;
        next.truncate(level + 1);
        next.push(x);
        if level == 0 {
            total += value;
        }
        let entry = by_name.entry(name.clone()).or_default();
        entry.0 += own;
        callers.truncate(level);
        // A function that calls itself already has this time in its outer box.
        if !callers.contains(&name) {
            entry.1 += value;
        }
        callers.push(name.clone());
        if total <= 0.0 {
            continue;
        }
        let share = value / total * 100.0;
        // Slivers cannot be seen or pointed at, the table still counts them.
        if share < 0.2 {
            slivers = true;
            continue;
        }
        if boxes.len() == MAX_BOXES {
            cut = true;
            continue;
        }
        depth = depth.max(level + 1);
        boxes.push(Block {
            x: pct(x / total * 100.0),
            y: level * ROW,
            width: pct(share),
            shade: name.bytes().map(usize::from).sum::<usize>() % 4,
            tip: format!("{name}: {} total, {} itself, {share:.1}%", number(value), number(own)),
            labelled: share > 4.0,
            name,
        });
    }
    let mut top: Vec<(String, (f64, f64))> = by_name.into_iter().collect();
    top.sort_by(|a, b| b.1.0.total_cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    let more = top.len().saturating_sub(MAX_TOP);
    let top = top
        .into_iter()
        .take(MAX_TOP)
        .map(|(name, (own, total))| Top {
            name,
            own: number(own),
            total: number(total),
        })
        .collect();
    Drawing {
        boxes,
        top,
        height: depth * ROW,
        cut,
        slivers,
        more,
    }
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let drawing = columns::find(panel.frames, &["level", "value", "self", "label"])
        .map(layout)
        .unwrap_or_default();
    View {
        id: panel.id,
        title: panel.title,
        unit: panel.unit,
        height: drawing.height,
        boxes: drawing.boxes,
        top: drawing.top,
        cut: drawing.cut,
        slivers: drawing.slivers,
        more: drawing.more,
    }
    .render()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        frame::{Field, Values},
        ui::panels::traces::tests::text,
    };

    #[test]
    fn a_function_counts_everywhere_it_is_called_but_not_inside_itself() {
        let number = |name: &str, v: &[f64]| Field::new(name, Values::Number(v.iter().copied().map(Some).collect()));
        let top = layout(&Frame::new(
            "",
            vec![
                number("level", &[0.0, 1.0, 2.0, 1.0, 2.0]),
                number("value", &[100.0, 60.0, 50.0, 40.0, 30.0]),
                number("self", &[0.0, 10.0, 50.0, 10.0, 30.0]),
                text("label", &["total", "f", "f", "g", "f"]),
            ],
        ))
        .top;
        assert_eq!(
            (top[0].name.as_str(), top[0].own.as_str(), top[0].total.as_str()),
            ("f", "90", "90")
        );
    }

    #[test]
    fn places_callees_under_their_caller_side_by_side() {
        let number = |name: &str, v: &[f64]| Field::new(name, Values::Number(v.iter().copied().map(Some).collect()));
        let frame = Frame::new(
            "",
            vec![
                number("level", &[0.0, 1.0, 2.0, 1.0]),
                number("value", &[100.0, 60.0, 60.0, 40.0]),
                number("self", &[0.0, 0.0, 60.0, 40.0]),
                text("label", &["total", "a", "<b>", "c"]),
            ],
        );
        let Drawing {
            boxes,
            top,
            height,
            cut,
            ..
        } = layout(&frame);
        let at: Vec<(&str, usize, &str)> = boxes.iter().map(|b| (b.x.as_str(), b.y, b.width.as_str())).collect();
        assert_eq!(
            at,
            [
                ("0.00%", 0, "100.00%"),
                ("0.00%", 18, "60.00%"),
                ("0.00%", 36, "60.00%"),
                ("60.00%", 18, "40.00%")
            ]
        );
        assert_eq!((top[0].name.as_str(), height, cut), ("<b>", 54, false));
        let frames = [("A".to_owned(), frame)];
        let json = json!({});
        let html = draw(&Panel {
            page: &Default::default(),
            id: "p",
            title: "Profile",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 1),
        })
        .unwrap();
        assert!(
            !html.contains("<b>") && !html.contains("style=") && html.contains("height=\"54\""),
            "{html}"
        );
    }
}
