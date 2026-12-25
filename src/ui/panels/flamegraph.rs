//! A profile as stacked boxes: each function under its caller, as wide as the time spent in it.
//! Dependencies: columns, askama. Main: `draw`. Side effects: None.

use std::{collections::HashMap, fmt::Write as _};

use askama::Template;

use super::{Panel, columns, pct};
use crate::{
    frame::Frame,
    ui::{chart::number, options::Options},
};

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
    /// Whether the second profile spends more or less of its time here.
    change: &'static str,
}

struct Top {
    name: String,
    own: String,
    total: String,
    /// The share in the second profile and how it differs, empty without one.
    other: String,
    change: String,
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
    compared: bool,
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
    /// Share of the whole each function takes, callees included.
    shares: HashMap<String, f64>,
}

fn layout(frame: &Frame, written: &dyn Fn(f64) -> String) -> Drawing {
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
            tip: format!("{name}: {} total, {} itself, {share:.1}%", written(value), written(own)),
            labelled: share > 4.0,
            change: "",
            name,
        });
    }
    let shares = by_name
        .iter()
        .map(|(name, v)| (name.clone(), v.1 / total.max(f64::MIN_POSITIVE) * 100.0))
        .collect();
    let mut top: Vec<(String, (f64, f64))> = by_name.into_iter().collect();
    top.sort_by(|a, b| b.1.0.total_cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    let more = top.len().saturating_sub(MAX_TOP);
    let top = top
        .into_iter()
        .take(MAX_TOP)
        .map(|(name, (own, total))| Top {
            name,
            own: written(own),
            total: written(total),
            other: String::new(),
            change: String::new(),
        })
        .collect();
    Drawing {
        boxes,
        top,
        height: depth * ROW,
        cut,
        slivers,
        more,
        shares,
    }
}

/// Marks how the second profile differs from the first, by the share of each function.
fn compare(first: &mut Drawing, second: &Drawing) {
    let base = std::mem::take(&mut first.shares);
    let delta = |name: &str| {
        let share = |of: &HashMap<String, f64>| of.get(name).copied().unwrap_or_default();
        (share(&second.shares), share(&second.shares) - share(&base))
    };
    let deltas: Vec<(f64, f64)> = first.top.iter().map(|t| delta(&t.name)).collect();
    for (top, (other, change)) in first.top.iter_mut().zip(deltas) {
        top.other = format!("{other:.1}%");
        top.change = format!("{change:+.1} points");
    }
    let changes: Vec<f64> = first.boxes.iter().map(|b| delta(&b.name).1).collect();
    for (block, change) in first.boxes.iter_mut().zip(changes) {
        block.change = match change {
            c if c >= 0.1 => "grew",
            c if c <= -0.1 => "shrank",
            _ => "",
        };
        let _ = write!(block.tip, ", {change:+.1} points in the second profile");
    }
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let wanted = ["level", "value", "self", "label"];
    let options = Options::read(panel.json);
    let defaults = &panel.json["fieldConfig"]["defaults"];
    let chosen = !defaults["unit"].is_null() || !defaults["decimals"].is_null();
    let written = |value: f64| if chosen { options.number(value) } else { number(value) };
    let mut drawing = columns::find(panel.frames, &wanted)
        .map(|frame| layout(frame, &written))
        .unwrap_or_default();
    let second = panel
        .frames
        .iter()
        .enumerate()
        .filter(|(i, _)| columns::find(&panel.frames[*i..=*i], &wanted).is_some())
        .nth(1)
        .map(|(_, f)| layout(&f.1, &written));
    if let Some(second) = &second {
        compare(&mut drawing, second);
    }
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
        compared: second.is_some(),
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
        let top = layout(
            &Frame::new(
                "",
                vec![
                    number("level", &[0.0, 1.0, 2.0, 1.0, 2.0]),
                    number("value", &[100.0, 60.0, 50.0, 40.0, 30.0]),
                    number("self", &[0.0, 10.0, 50.0, 10.0, 30.0]),
                    text("label", &["total", "f", "f", "g", "f"]),
                ],
            ),
            &crate::ui::chart::number,
        )
        .top;
        assert_eq!(
            (top[0].name.as_str(), top[0].own.as_str(), top[0].total.as_str()),
            ("f", "90", "90")
        );
    }

    #[test]
    fn a_second_profile_is_compared_by_share() {
        let number = |name: &str, v: &[f64]| Field::new(name, Values::Number(v.iter().copied().map(Some).collect()));
        let profile = |f: f64| {
            Frame::new(
                "",
                vec![
                    number("level", &[0.0, 1.0]),
                    number("value", &[100.0, f]),
                    number("self", &[100.0 - f, f]),
                    text("label", &["total", "f"]),
                ],
            )
        };
        let frames = [("A".to_owned(), profile(20.0)), ("B".to_owned(), profile(50.0))];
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
            html.contains("&#43;30.0 points") || html.contains("+30.0 points"),
            "{html}"
        );
        assert!(html.contains("grew") && html.contains(">50.0%<"), "{html}");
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
        } = layout(&frame, &crate::ui::chart::number);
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
