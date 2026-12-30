//! One trace as a waterfall: each span under its parent, with its bar, time, tags and logs.
//! Dependencies: columns, askama. Main: `draw`. Side effects: None.

use std::collections::{HashMap, HashSet};

use askama::Template;
use serde_json::Value;

use super::{Panel, columns, pct};
use crate::{
    frame::Frame,
    ui::{chart::number, options::Jump},
};

const MAX_SPANS: usize = 500;
/// Deeper spans keep this indent.
const MAX_DEPTH: usize = 8;

struct Span {
    name: String,
    service: String,
    start: f64,
    duration: f64,
    depth: usize,
    x: String,
    width: String,
    took: String,
    after: String,
    style: usize,
    failed: bool,
    /// On the chain of spans that set how long the trace took.
    critical: bool,
    /// Passes the panel's span filter.
    matched: bool,
    /// (key, value) of tags, then of log entries.
    details: Vec<(String, String)>,
    /// The logs, metrics and profiles around it, as its source says.
    links: Vec<Jump>,
    /// What its row says besides its name: how long it took, or a tag its source picks.
    beside: String,
    /// Its row in the result.
    row: usize,
    /// Its place among the matches, and those of the matches before and after it.
    nth: Option<usize>,
    before: Option<usize>,
    after_match: Option<usize>,
}

#[derive(Template)]
#[template(path = "panel_traces.html")]
struct View<'a> {
    /// What Explore adds above the waterfall.
    above: String,
    id: &'a str,
    title: &'a str,
    spans: Vec<Span>,
    total: String,
    cut: bool,
}

fn show(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

/// Tags and log entries travel as JSON text.
fn details(tags: &str, logs: &str) -> (Vec<(String, String)>, bool) {
    let read = |text: &str| serde_json::from_str::<Vec<Value>>(text).unwrap_or_default();
    let mut out: Vec<(String, String)> = read(tags)
        .iter()
        .map(|t| (show(&t["key"]), show(&t["value"])))
        .collect();
    let failed = out
        .iter()
        .any(|(k, v)| (k == "error" && v == "true") || (k.ends_with("status_code") && v.eq_ignore_ascii_case("error")));
    for log in read(logs) {
        let fields = log["fields"].as_array().into_iter().flatten();
        let text: Vec<String> = fields
            .map(|f| format!("{}={}", show(&f["key"]), show(&f["value"])))
            .collect();
        out.push(("log".into(), text.join(", ")));
    }
    (out, failed)
}

/// From the longest root: the child that ends last, then the child that ends before it began, and so on.
fn critical(children: &HashMap<String, Vec<usize>>, ids: &[String], times: &[(f64, f64)]) -> HashSet<usize> {
    let mut path = HashSet::new();
    let roots = children.get("").into_iter().flatten().copied();
    let mut todo: Vec<(usize, f64)> = roots
        .max_by(|a, b| times[*a].1.total_cmp(&times[*b].1))
        .map(|root| (root, times[root].1))
        .into_iter()
        .collect();
    while let Some((i, end)) = todo.pop() {
        if !path.insert(i) {
            continue;
        }
        let mut cursor = end.min(times[i].1);
        let mut below = children.get(&ids[i]).cloned().unwrap_or_default();
        below.sort_by(|a, b| times[*b].1.total_cmp(&times[*a].1));
        for c in below {
            if times[c].1 <= cursor {
                todo.push((c, cursor));
                cursor = times[c].0;
            }
        }
    }
    path
}

/// Spans in tree order, children by start time.
fn spans(frame: &Frame) -> Vec<Span> {
    let rows = columns::length(frame).min(MAX_SPANS);
    let ids: Vec<String> = (0..rows).map(|i| columns::text(frame, "spanID", i)).collect();
    let known: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let start = |i: usize| columns::number(frame, "startTime", i).unwrap_or(0.0);
    let mut children: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, id) in ids.iter().enumerate() {
        let parent = columns::text(frame, "parentSpanID", i);
        // A span whose parent is not here stands on its own.
        let parent = if known.contains(parent.as_str()) && parent != *id {
            parent
        } else {
            String::new()
        };
        children.entry(parent).or_default().push(i);
    }
    for list in children.values_mut() {
        list.sort_by(|a, b| start(*b).total_cmp(&start(*a)));
    }
    let first = (0..rows).map(start).fold(f64::INFINITY, f64::min);
    let end = (0..rows)
        .map(|i| start(i) + columns::number(frame, "duration", i).unwrap_or(0.0))
        .fold(first, f64::max);
    let length = (end - first).max(f64::MIN_POSITIVE);
    let times: Vec<(f64, f64)> = (0..rows)
        .map(|i| {
            (
                start(i),
                start(i) + columns::number(frame, "duration", i).unwrap_or(0.0),
            )
        })
        .collect();
    let path = critical(&children, &ids, &times);
    let mut services: Vec<String> = Vec::new();
    let mut open: Vec<(usize, usize)> = children
        .remove("")
        .unwrap_or_default()
        .into_iter()
        .map(|i| (i, 0))
        .collect();
    let mut out = Vec::new();
    while let Some((i, depth)) = open.pop() {
        // Removing the list means a loop in the parents cannot go round twice.
        open.extend(
            children
                .remove(&ids[i])
                .unwrap_or_default()
                .into_iter()
                .map(|c| (c, depth + 1)),
        );
        let service = columns::text(frame, "serviceName", i);
        if !services.contains(&service) {
            services.push(service.clone());
        }
        let duration = columns::number(frame, "duration", i).unwrap_or(0.0).max(0.0);
        let (details, failed) = details(&columns::text(frame, "tags", i), &columns::text(frame, "logs", i));
        out.push(Span {
            name: columns::text(frame, "operationName", i),
            style: services.iter().position(|s| *s == service).unwrap_or(0) % 4,
            service,
            start: start(i) - first,
            duration,
            depth: depth.min(MAX_DEPTH),
            x: pct((start(i) - first) / length * 100.0),
            // Short spans stay visible.
            width: pct((duration / length * 100.0).max(0.3)),
            took: number(duration),
            after: number(start(i) - first),
            failed,
            critical: path.contains(&i),
            details,
            links: Vec::new(),
            beside: String::new(),
            row: i,
            nth: None,
            before: None,
            after_match: None,
            matched: false,
        });
    }
    out
}

/// Marks the spans the panel's filter asks for, and keeps only those when it says so.
fn filtered(mut spans: Vec<Span>, filter: &Value) -> Vec<Span> {
    let part = |key: &str| filter[key].as_str().unwrap_or_default().to_lowercase();
    let (service, name, query) = (part("serviceName"), part("spanName"), part("query"));
    // The part of the trace chosen on the overview, in milliseconds from its start.
    if let Some(from) = filter["from"].as_f64() {
        spans.retain(|s| s.start + s.duration >= from);
    }
    if let Some(to) = filter["to"].as_f64() {
        spans.retain(|s| s.start <= to);
    }
    if filter["criticalPathOnly"] == true {
        spans.retain(|s| s.critical);
    }
    if service.is_empty() && name.is_empty() && query.is_empty() {
        return spans;
    }
    // `!=` asks for every span but that one.
    let is = |wanted: &str, found: &str, operator: &str| {
        wanted.is_empty() || (found.to_lowercase() == wanted) != (filter[operator] == "!=")
    };
    for span in &mut spans {
        let words = std::iter::once(&span.name)
            .chain([&span.service])
            .chain(span.details.iter().flat_map(|(k, v)| [k, v]));
        span.matched = is(&service, &span.service, "serviceNameOperator")
            && is(&name, &span.name, "spanNameOperator")
            && (query.is_empty() || words.into_iter().any(|w| w.to_lowercase().contains(&query)));
    }
    if filter["matchesOnly"] == true {
        spans.retain(|s| s.matched);
    }
    spans
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let frame = columns::find(panel.frames, &["spanID", "startTime", "duration"]);
    let mut spans = frame.map(spans).unwrap_or_default();
    let total = spans.iter().map(|s| s.start + s.duration).fold(0.0, f64::max);
    let name = spans
        .first()
        .map(|s| format!("{}: {}", s.service, s.name))
        .unwrap_or_default();
    let ref_id = panel
        .frames
        .iter()
        .find(|f| frame.is_some_and(|frame| std::ptr::eq(&f.1, frame)));
    let ref_id = ref_id.map_or("", |f| f.0.as_str());
    let follow = &panel.page.follow;
    let bar = &follow.settings(ref_id)["spanBar"];
    for span in &mut spans {
        span.beside = match bar["type"].as_str() {
            Some("None") => String::new(),
            Some("Tag") => {
                let tag = span.details.iter().find(|(k, _)| bar["tag"] == k.as_str());
                tag.map(|(_, v)| v.clone()).unwrap_or_default()
            }
            _ => format!("{} ms", span.took),
        };
        if let Some(frame) = frame {
            span.links = follow.span(ref_id, frame, span.row, (&name, total));
        }
    }
    let explore = &panel.json["__explore"];
    let above = match frame {
        Some(frame) if !explore.is_null() => crate::ui::explore::traces::above(panel, frame, explore)?,
        _ => String::new(),
    };
    if let Some(frame) = frame.filter(|_| !explore.is_null()) {
        for span in &mut spans {
            let links = crate::ui::explore::traces::linked(frame, span.row, explore);
            span.links.extend(links);
        }
    }
    let mut spans = filtered(spans, &panel.json["options"]["spanFilters"]);
    let matches = spans.iter().filter(|s| s.matched).count();
    for (n, span) in spans.iter_mut().filter(|s| s.matched).enumerate() {
        span.nth = Some(n);
        span.before = n.checked_sub(1);
        span.after_match = Some(n + 1).filter(|n| *n < matches);
    }
    View {
        above,
        id: panel.id,
        title: panel.title,
        total: number(total),
        cut: frame.is_some_and(|f| columns::length(f) > MAX_SPANS),
        spans,
    }
    .render()
}

#[cfg(test)]
pub(super) mod tests {
    use serde_json::json;

    use super::*;
    use crate::frame::{Field, Values};

    pub fn text(name: &str, values: &[&str]) -> Field {
        Field::new(
            name,
            Values::Text(values.iter().map(|v| Some((*v).to_owned())).collect()),
        )
    }

    #[test]
    fn a_span_filter_marks_or_keeps_what_matches() {
        let number = |name: &str, v: &[f64]| Field::new(name, Values::Number(v.iter().copied().map(Some).collect()));
        let frame = Frame::new(
            "Trace",
            vec![
                text("spanID", &["a", "b"]),
                text("operationName", &["root", "query"]),
                text("serviceName", &["web", "db"]),
                number("startTime", &[0.0, 1.0]),
                number("duration", &[5.0, 1.0]),
            ],
        );
        let found = filtered(spans(&frame), &serde_json::json!({ "serviceName": "DB" }));
        assert_eq!(found.iter().map(|s| s.matched).collect::<Vec<_>>(), [false, true]);
        let only = serde_json::json!({ "serviceName": "db", "serviceNameOperator": "!=", "matchesOnly": true });
        assert_eq!(filtered(spans(&frame), &only)[0].service, "web");
    }

    #[test]
    fn orders_spans_as_a_tree_and_marks_failures() {
        let number = |name: &str, v: &[f64]| Field::new(name, Values::Number(v.iter().copied().map(Some).collect()));
        let frame = Frame::new(
            "Trace",
            vec![
                text("spanID", &["c", "a", "b"]),
                text("parentSpanID", &["a", "", "a"]),
                text("operationName", &["later", "root <x>", "sooner"]),
                text("serviceName", &["db", "web", "db"]),
                number("startTime", &[1050.0, 1000.0, 1010.0]),
                number("duration", &[50.0, 100.0, 20.0]),
                text("tags", &["[{\"key\":\"error\",\"value\":true}]", "[]", "[]"]),
                text(
                    "logs",
                    &["[]", "[{\"fields\":[{\"key\":\"event\",\"value\":\"retry\"}]}]", "[]"],
                ),
            ],
        );
        let frames = [("A".to_owned(), frame)];
        let json = json!({});
        let html = draw(&Panel {
            page: &Default::default(),
            id: "p",
            title: "Trace",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 1),
        })
        .unwrap();
        let at = |part: &str| html.find(part).unwrap_or_else(|| panic!("{part} in {html}"));
        assert!(at("root &#60;x&#62;") < at("sooner") && at("sooner") < at("later"));
        assert!(html.contains("event=retry") && html.contains("Failed") && html.contains("width=\"50.00%\""));
        assert!(html.contains("depth-1") && !html.contains("style="));
        // "later" ends the trace after "sooner" is done, so both set its length.
        assert_eq!(html.matches("Critical path</em>").count(), 3);
    }
}
