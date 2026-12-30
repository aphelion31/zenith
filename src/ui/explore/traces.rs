//! What Explore adds above a trace: its header, an overview to choose a part of it, the span
//! filter, and the trace and its services as node graphs.
//! Dependencies: ui::panels (node graph, columns of a frame). Main: `ask`, `above`, `linked`.
//! Side effects: None.

use std::collections::{BTreeMap, HashMap};

use askama::Template;
use serde_json::{Map, Value, json};

use super::{Asked, encode};
use crate::{
    frame::{Field, Frame, Values},
    ui::{chart::number, options::Jump, panels},
};

const MAX_BARS: usize = 300;
/// The boxes of the form, by name, without the pane they belong to.
const BOXES: [&str; 6] = [
    "span_service",
    "span_name",
    "span_text",
    "span_only",
    "span_from",
    "span_to",
];

/// Puts what the trace boxes say on the panel that is about to be drawn.
pub(super) fn ask(panel: &mut Value, asked: &Asked, params: &HashMap<String, String>, at: usize) {
    if asked.view != "trace" {
        return;
    }
    let said = |name: &str| params.get(&format!("{name}{at}")).map(|v| v.trim()).unwrap_or_default();
    let number = |name: &str| said(name).parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0);
    panel["options"]["spanFilters"] = json!({
        "serviceName": said("span_service"),
        "spanName": said("span_name"),
        "query": said("span_text"),
        "matchesOnly": said("span_only") == "1",
        "from": number("span_from"),
        "to": number("span_to"),
    });
    // The other pane's boxes stay as they are when this form is sent.
    let other = 1 - at.min(1);
    let kept = BOXES.iter().filter_map(|name| {
        let name = format!("{name}{other}");
        params.get(&name).map(|value| (name.clone(), value.clone()))
    });
    let said: Map<String, Value> = BOXES
        .iter()
        .map(|name| ((*name).to_owned(), json!(said(name))))
        .collect();
    panel["__explore"] = json!({
        "pane": at,
        "said": said,
        "pairs": asked.pairs().into_iter().chain(kept).collect::<Vec<_>>(),
    });
}

struct Bar {
    x: f64,
    y: f64,
    width: f64,
    style: usize,
}

#[derive(Template)]
#[template(path = "explore_trace.html")]
struct Above<'a> {
    id: &'a str,
    name: String,
    started: String,
    total: String,
    spans: usize,
    services: Vec<(usize, String, usize)>,
    bars: Vec<Bar>,
    height: f64,
    length: f64,
    /// The chosen part, as (left, width) out of 100.
    window: Option<(f64, f64)>,
    hidden: Vec<(String, String)>,
    pane: u64,
    said: &'a Value,
    graph: String,
    map: String,
}

impl Above<'_> {
    fn said(&self, name: &str) -> &str {
        self.said[name].as_str().unwrap_or_default()
    }
}

struct Row {
    id: String,
    parent: String,
    service: String,
    name: String,
    start: f64,
    duration: f64,
}

fn rows(frame: &Frame) -> Vec<Row> {
    let text = |field: &str, i: usize| panels::cell_text(frame, field, i);
    let count = frame.fields.first().map_or(0, |f| f.values.len());
    (0..count)
        .map(|i| Row {
            id: text("spanID", i),
            parent: text("parentSpanID", i),
            service: text("serviceName", i),
            name: text("operationName", i),
            start: panels::cell_number(frame, "startTime", i).unwrap_or(0.0),
            duration: panels::cell_number(frame, "duration", i).unwrap_or(0.0).max(0.0),
        })
        .collect()
}

fn texts(name: &str, values: Vec<String>) -> Field {
    Field::new(name, Values::Text(values.into_iter().map(Some).collect()))
}

/// The nodes and edges of a graph as the node graph panel reads them.
fn graph(panel: &panels::Panel, id: &str, nodes: Vec<[String; 3]>, edges: Vec<[String; 3]>) -> askama::Result<String> {
    let column = |list: &[[String; 3]], at: usize| list.iter().map(|row| row[at].clone()).collect();
    let frames = [
        (
            "A".to_owned(),
            Frame::new(
                "nodes",
                vec![
                    texts("id", column(&nodes, 0)),
                    texts("title", column(&nodes, 1)),
                    texts("mainstat", column(&nodes, 2)),
                ],
            ),
        ),
        (
            "A".to_owned(),
            Frame::new(
                "edges",
                vec![
                    texts("source", column(&edges, 0)),
                    texts("target", column(&edges, 1)),
                    texts("mainstat", column(&edges, 2)),
                ],
            ),
        ),
    ];
    panels::node_graph(&panels::Panel {
        id,
        title: "",
        json: &Value::Null,
        series: &[],
        frames: &frames,
        ..*panel
    })
}

/// Who calls whom between the services: (nodes, edges) with how many spans and calls.
fn service_map(rows: &[Row]) -> (Vec<[String; 3]>, Vec<[String; 3]>) {
    let by_id: HashMap<&str, &str> = rows.iter().map(|r| (r.id.as_str(), r.service.as_str())).collect();
    let mut nodes: BTreeMap<&str, (usize, f64)> = BTreeMap::new();
    let mut edges: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    for row in rows {
        let found = nodes.entry(&row.service).or_default();
        found.0 += 1;
        found.1 += row.duration;
        if let Some(&parent) = by_id.get(row.parent.as_str())
            && parent != row.service
        {
            *edges.entry((parent, &row.service)).or_default() += 1;
        }
    }
    let nodes = nodes.into_iter().map(|(service, (count, took))| {
        let mean = number(took / count as f64);
        [service.to_owned(), service.to_owned(), format!("{count} x {mean} ms")]
    });
    let edges = edges
        .into_iter()
        .map(|((from, to), count)| [from.to_owned(), to.to_owned(), count.to_string()]);
    (nodes.collect(), edges.collect())
}

pub(in crate::ui) fn above(panel: &panels::Panel, frame: &Frame, explore: &Value) -> askama::Result<String> {
    let rows = rows(frame);
    let first = rows.iter().map(|r| r.start).fold(f64::INFINITY, f64::min);
    let end = rows.iter().map(|r| r.start + r.duration).fold(first, f64::max);
    let length = (end - first).max(f64::MIN_POSITIVE);
    let mut services: Vec<(usize, String, usize)> = Vec::new();
    for row in &rows {
        match services.iter_mut().find(|s| s.1 == row.service) {
            Some(found) => found.2 += 1,
            None => services.push((services.len() % 4, row.service.clone(), 1)),
        }
    }
    let mut order: Vec<&Row> = rows.iter().collect();
    order.sort_by(|a, b| a.start.total_cmp(&b.start));
    let shown = order.len().min(MAX_BARS);
    let bars: Vec<Bar> = order
        .iter()
        .take(MAX_BARS)
        .enumerate()
        .map(|(i, row)| Bar {
            x: (row.start - first) / length * 100.0,
            y: i as f64 * 40.0 / shown.max(1) as f64,
            width: (row.duration / length * 100.0).max(0.3),
            style: services.iter().find(|s| s.1 == row.service).map_or(0, |s| s.0),
        })
        .collect();
    let root = order
        .iter()
        .find(|r| r.parent.is_empty())
        .or(order.first())
        .map(|r| format!("{}: {}", r.service, r.name))
        .unwrap_or_default();
    let said = &explore["said"];
    let part = |name: &str| said[name].as_str().and_then(|v| v.parse::<f64>().ok());
    let window = (part("span_from").is_some() || part("span_to").is_some()).then(|| {
        let from = part("span_from").unwrap_or(0.0).clamp(0.0, length);
        let to = part("span_to").unwrap_or(length).clamp(from, length);
        (from / length * 100.0, (to - from) / length * 100.0)
    });
    let pane = explore["pane"].as_u64().unwrap_or(0);
    let own: Vec<String> = BOXES.iter().map(|name| format!("{name}{pane}")).collect();
    let hidden = explore["pairs"].as_array().into_iter().flatten();
    let hidden = hidden
        .filter_map(|p| Some((p[0].as_str()?.to_owned(), p[1].as_str()?.to_owned())))
        .filter(|(name, _)| !own.contains(name))
        .collect();
    let nodes = rows
        .iter()
        .take(MAX_BARS)
        .map(|r| {
            [
                r.id.clone(),
                format!("{}: {}", r.service, r.name),
                format!("{} ms", number(r.duration)),
            ]
        })
        .collect();
    let edges = rows
        .iter()
        .take(MAX_BARS)
        .filter(|r| !r.parent.is_empty())
        .map(|r| [r.parent.clone(), r.id.clone(), String::new()])
        .collect();
    let (map_nodes, map_edges) = service_map(&rows);
    let started = chrono::DateTime::from_timestamp_millis(if first.is_finite() { first as i64 } else { 0 })
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    Above {
        id: panel.id,
        name: root,
        started,
        total: number(end - first),
        spans: rows.len(),
        services,
        bars,
        height: 40.0,
        length,
        window,
        hidden,
        pane,
        said,
        graph: graph(panel, &format!("{}-graph", panel.id), nodes, edges)?,
        map: graph(panel, &format!("{}-services", panel.id), map_nodes, map_edges)?,
    }
    .render()
}

/// Links from a span to the spans it points at, opened as their trace.
pub(in crate::ui) fn linked(frame: &Frame, row: usize, explore: &Value) -> Vec<Jump> {
    let listed = panels::cell_text(frame, "references", row);
    let listed: Vec<Value> = serde_json::from_str(&listed).unwrap_or_default();
    let pairs = explore["pairs"].as_array().into_iter().flatten();
    let kept: Vec<(&str, &str)> = pairs
        .filter_map(|p| Some((p[0].as_str()?, p[1].as_str()?)))
        .filter(|p| p.0 != "q")
        .collect();
    listed
        .iter()
        .filter_map(|reference| {
            let id = reference["traceID"].as_str()?;
            let span = reference["spanID"].as_str().unwrap_or_default();
            let query: Vec<String> = kept
                .iter()
                .copied()
                .chain([("q", id)])
                .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
                .collect();
            Some(Jump {
                url: format!("?{}", query.join("&")),
                title: format!("Linked span {span} of trace {id}"),
                new_tab: false,
                one_click: false,
            })
        })
        .collect()
}
