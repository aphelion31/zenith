//! Things and what connects them: nodes in columns, callers left of what they call.
//! Dependencies: columns, askama. Main: `draw`. Side effects: None.

use std::collections::HashMap;

use askama::Template;

use super::{Panel, columns, plot::tint};
use crate::ui::options::Options;

const MAX_NODES: usize = 100;
const MAX_EDGES: usize = 300;
const COLUMN: usize = 190;
const ROW: usize = 76;

struct Node {
    title: String,
    subtitle: String,
    main: String,
    second: String,
    tint: &'static str,
    /// (series style, length, start) of each share around the circle, out of 100.
    arcs: Vec<(usize, f64, f64, &'static str)>,
    /// The shares as text.
    shares: String,
    x: usize,
    y: usize,
    /// The first data link of the panel for this node: (address, title, in a new tab).
    link: Option<(String, String, bool)>,
}

struct Edge {
    from: String,
    to: String,
    stat: String,
    x1: usize,
    y1: usize,
    x2: usize,
    y2: usize,
}

#[derive(Template)]
#[template(path = "panel_nodegraph.html")]
struct View<'a> {
    /// How the wheel zooms: `cooperative` with a key held, `greedy` always.
    wheel: &'static str,
    id: &'a str,
    title: &'a str,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    width: usize,
    height: usize,
    cut: bool,
    /// What was asked for that is drawn another way.
    note: Option<String>,
}

/// Places nodes so that linked ones sit close and the others apart. The same data gives the same
/// picture, since it starts on a circle and not at random.
fn forces(count: usize, links: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let side = (count as f64).sqrt().max(1.0) * COLUMN as f64;
    let apart = COLUMN as f64 * 0.8;
    let mut at: Vec<(f64, f64)> = (0..count)
        .map(|i| {
            let turn = i as f64 / count as f64 * std::f64::consts::TAU;
            (turn.cos() * side / 2.0, turn.sin() * side / 2.0)
        })
        .collect();
    // At most MAX_NODES squared times this many steps.
    for round in 0..150 {
        let mut push = vec![(0.0, 0.0); count];
        for a in 0..count {
            for b in 0..count {
                if a == b {
                    continue;
                }
                let (dx, dy) = (at[a].0 - at[b].0, at[a].1 - at[b].1);
                let far = dx.hypot(dy).max(1.0);
                let by = apart * apart / (far * far);
                push[a].0 += dx * by;
                push[a].1 += dy * by;
            }
        }
        for &(a, b) in links {
            let (dx, dy) = (at[a].0 - at[b].0, at[a].1 - at[b].1);
            let by = dx.hypot(dy) / apart;
            push[a].0 -= dx * by;
            push[a].1 -= dy * by;
            push[b].0 += dx * by;
            push[b].1 += dy * by;
        }
        let most = apart * (1.0 - f64::from(round) / 150.0) / 4.0;
        for (spot, push) in at.iter_mut().zip(push) {
            let length = push.0.hypot(push.1).max(1.0);
            spot.0 += push.0 / length * length.min(most);
            spot.1 += push.1 / length * length.min(most);
        }
    }
    let left = at.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let top = at.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    at.into_iter()
        .map(|p| ((p.0 - left) as usize + 70, (p.1 - top) as usize + 24))
        .collect()
}

/// The column of each node: one right of its furthest caller. Loops stop after a full round.
fn levels(count: usize, links: &[(usize, usize)]) -> Vec<usize> {
    let mut level = vec![0; count];
    // ponytail: at most 20 rounds, enough for any graph this size can draw.
    for _ in 0..count.min(20) {
        let mut moved = false;
        for &(a, b) in links {
            if a != b && level[b] < level[a] + 1 && level[a] + 1 < count {
                level[b] = level[a] + 1;
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }
    level
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let edge_frame = columns::find(panel.frames, &["source", "target"]);
    let node_frame = panel.frames.iter().map(|f| &f.1).find(|f| {
        let has = |n: &str| f.fields.iter().any(|x| x.name.eq_ignore_ascii_case(n));
        has("id") && !has("source")
    });
    let mut nodes: Vec<Node> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut cut = false;
    let node = |id: String| Node {
        title: id,
        subtitle: String::new(),
        main: String::new(),
        second: String::new(),
        tint: "",
        arcs: Vec::new(),
        shares: String::new(),
        x: 0,
        y: 0,
        link: None,
    };
    let links_of = Options::read(panel.json).with(panel.frames, panel.page.root.as_deref());
    if let Some(frame) = node_frame {
        for i in 0..columns::length(frame) {
            let id = columns::text(frame, "id", i);
            if id.is_empty() || index.contains_key(&id) {
                continue;
            }
            if nodes.len() == MAX_NODES {
                cut = true;
                break;
            }
            index.insert(id.clone(), nodes.len());
            let mut found = node(id);
            let title = columns::text(frame, "title", i);
            if !title.is_empty() {
                found.title = title;
            }
            found.subtitle = columns::text(frame, "subtitle", i);
            let stat = |name: &str, option: &str| match panel.json["options"]["nodes"][option].as_str() {
                Some(unit) if columns::number(frame, name, i).is_some() => {
                    let options =
                        Options::read(&serde_json::json!({ "fieldConfig": { "defaults": { "unit": unit } } }));
                    columns::number(frame, name, i).map_or_else(String::new, |v| options.number(v))
                }
                _ => columns::text(frame, name, i),
            };
            found.main = stat("mainstat", "mainStatUnit");
            found.second = stat("secondarystat", "secondaryStatUnit");
            found.tint = tint(&columns::text(frame, "color", i).into());
            let mut used = 0.0;
            let mut shares = Vec::new();
            let arcs = frame.fields.iter().filter(|f| f.name.starts_with("arc__"));
            for (n, field) in arcs.enumerate() {
                let share = columns::number(frame, &field.name, i).unwrap_or(0.0).clamp(0.0, 1.0) * 100.0;
                let share = share.min(100.0 - used);
                let colored = panel.json["options"]["nodes"]["arcs"].as_array().into_iter().flatten();
                let tone = colored
                    .into_iter()
                    .find(|a| a["field"] == field.name.as_str())
                    .map_or("", |a| tint(&a["color"]));
                found.arcs.push((n % 4, share, used, tone));
                shares.push(format!("{} {share:.0}%", field.name.trim_start_matches("arc__")));
                used += share;
            }
            found.shares = shares.join(", ");
            let id = columns::text(frame, "id", i);
            let more = [("__data.fields.id".to_owned(), id.clone())];
            let jumps = links_of.jumps("id", &id, &found.title, &more);
            found.link = jumps.into_iter().next().map(|j| (j.url, j.title, j.new_tab));
            nodes.push(found);
        }
    }
    let mut links = Vec::new();
    let mut stats = Vec::new();
    if let Some(frame) = edge_frame {
        for i in 0..columns::length(frame) {
            if links.len() == MAX_EDGES {
                cut = true;
                break;
            }
            let ends = ["source", "target"].map(|end| {
                let id = columns::text(frame, end, i);
                // Without a list of nodes the edges name them.
                if !id.is_empty() && !index.contains_key(&id) && node_frame.is_none() && nodes.len() < MAX_NODES {
                    index.insert(id.clone(), nodes.len());
                    nodes.push(node(id.clone()));
                }
                index.get(&id).copied()
            });
            let [Some(a), Some(b)] = ends else {
                cut |= nodes.len() == MAX_NODES;
                continue;
            };
            links.push((a, b));
            let stat = |name: &str, option: &str| match panel.json["options"]["edges"][option].as_str() {
                Some(unit) if columns::number(frame, name, i).is_some() => {
                    let options =
                        Options::read(&serde_json::json!({ "fieldConfig": { "defaults": { "unit": unit } } }));
                    columns::number(frame, name, i).map_or_else(String::new, |v| options.number(v))
                }
                _ => columns::text(frame, name, i),
            };
            let both = [
                stat("mainstat", "mainStatUnit"),
                stat("secondarystat", "secondaryStatUnit"),
            ];
            stats.push(
                both.iter()
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
    }
    let layout = panel.json["options"]["layoutAlgorithm"].as_str().unwrap_or("layered");
    if layout == "force" {
        let spots = forces(nodes.len(), &links);
        for (node, (x, y)) in nodes.iter_mut().zip(spots) {
            (node.x, node.y) = (x, y);
        }
    } else if layout == "grid" {
        let across = (nodes.len() as f64).sqrt().ceil().max(1.0) as usize;
        for (i, node) in nodes.iter_mut().enumerate() {
            (node.x, node.y) = (i % across * COLUMN + 70, i / across * ROW + 24);
        }
    } else {
        let level = levels(nodes.len(), &links);
        let mut filled: HashMap<usize, usize> = HashMap::new();
        for (node, level) in nodes.iter_mut().zip(level) {
            let row = filled.entry(level).or_default();
            (node.x, node.y) = (level * COLUMN + 70, *row * ROW + 24);
            *row += 1;
        }
    }
    let edges = links
        .iter()
        .zip(stats)
        .map(|(&(a, b), stat)| {
            let (a, b) = (&nodes[a], &nodes[b]);
            Edge {
                from: a.title.clone(),
                to: b.title.clone(),
                stat,
                x1: a.x,
                y1: a.y,
                x2: b.x,
                y2: b.y,
            }
        })
        .collect();
    View {
        wheel: match panel.json["options"]["zoomMode"] == "greedy" {
            true => "greedy",
            false => "cooperative",
        },
        id: panel.id,
        title: panel.title,
        width: nodes.iter().map(|n| n.x + 120).max().unwrap_or(0),
        height: nodes.iter().map(|n| n.y + 52).max().unwrap_or(0),
        nodes,
        edges,
        cut,
        note: (!matches!(layout, "layered" | "grid" | "force"))
            .then(|| format!("The layout {layout} is not available, the nodes are drawn in layers.")),
    }
    .render()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        frame::{Field, Frame, Values},
        ui::panels::traces::tests::text,
    };

    #[test]
    fn puts_callers_left_of_what_they_call() {
        assert_eq!(levels(3, &[(1, 2), (0, 1)]), [0, 1, 2]);
        // A loop must end.
        assert!(levels(2, &[(0, 1), (1, 0)]).iter().all(|l| *l < 2));
        let frames = [(
            "A".to_owned(),
            Frame::new(
                "edges",
                vec![text("source", &["web", "web"]), text("target", &["<db>", "cache"])],
            ),
        )];
        let number = |name: &str, v: f64| Field::new(name, Values::Number(vec![Some(v)]));
        let nodes = vec![
            text("id", &["a"]),
            text("color", &["red"]),
            number("arc__ok", 0.25),
            number("arc__bad", 2.0),
        ];
        let with_arcs = [("B".to_owned(), Frame::new("nodes", nodes))];
        let json = json!({});
        let drawn = draw(&Panel {
            page: &Default::default(),
            id: "n",
            title: "Nodes",
            unit: "",
            json: &json,
            series: &[],
            frames: &with_arcs,
            range: (0, 1),
        })
        .unwrap();
        assert!(
            drawn.contains("tint-bad") && drawn.contains("ok 25%, bad 75%"),
            "{drawn}"
        );
        let json = json!({});
        let html = draw(&Panel {
            page: &Default::default(),
            id: "p",
            title: "Services",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 1),
        })
        .unwrap();
        assert_eq!(html.matches("<circle").count(), 3);
        assert_eq!(html.matches("class=\"link-line\"").count(), 2);
        assert!(!html.contains("<db>") && !html.contains("style="), "{html}");
        for (layout, wanted) in [
            ("grid", "cx=\"70\" cy=\"100\""),
            ("tree", "drawn in layers"),
            ("force", "data-zoom"),
        ] {
            let json = json!({ "options": { "layoutAlgorithm": layout } });
            let html = draw(&Panel {
                page: &Default::default(),
                id: "p",
                title: "Services",
                unit: "",
                json: &json,
                series: &[],
                frames: &frames,
                range: (0, 1),
            })
            .unwrap();
            assert!(html.contains(wanted) && html.contains("data-zoom"), "{html}");
        }
    }
}
