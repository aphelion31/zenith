//! The panel kinds whose picture is taken from what the page draws, so nothing is laid out twice:
//! the page's own `<svg>` elements in the colours of the image, or its words line by line.
//! Dependencies: none. Main: `draw`, `words_of`. Side effects: None.

use std::fmt::Write as _;

/// What a picture needs from its theme.
pub struct Paint {
    pub back: &'static str,
    pub text: &'static str,
    pub muted: &'static str,
    pub grid: &'static str,
    pub series: [&'static str; 4],
}

const OK: &str = "#2e9e5b";
const WARN: &str = "#d98a1f";
const BAD: &str = "#d64545";

/// The classes of the page's stylesheet, with plain colours instead of variables.
fn style(p: &Paint) -> String {
    let Paint {
        back,
        text,
        muted,
        grid,
        series: [s0, s1, s2, s3],
    } = p;
    format!(
        "<style>.page {{ color: {s0} }} .page text {{ fill: {text}; font-family: 'DejaVu Sans'; font-size: 11px }} \
         .page .grid {{ stroke: {grid} }} \
         .page .s0 {{ color: {s0} }} .page .s1 {{ color: {s1} }} .page .s2 {{ color: {s2} }} .page .s3 {{ color: {s3} }} \
         .page .line {{ fill: none; stroke: currentColor; stroke-width: 3 }} \
         .page .mark, .page .bar {{ fill: currentColor }} .page .area {{ fill: currentColor; fill-opacity: 0.15 }} \
         .page .candle {{ stroke: currentColor; stroke-width: 1.5 }} \
         .page .candle.up {{ color: {OK}; fill: none }} .page .candle.down {{ color: {BAD}; fill: currentColor }} \
         .page .candle.tint-ok {{ color: {OK} }} .page .candle.tint-bad {{ color: {BAD} }} \
         .page .candle.tint-warn {{ color: {WARN} }} .page .candle.tint-1 {{ color: {s0} }} \
         .page .candle.tint-4 {{ color: {s3} }} .page .candle.down.volume {{ fill-opacity: 0.5 }} \
         .page .tone-0 {{ color: {s0} }} .page .tone-1 {{ color: {s1} }} .page .tone-2 {{ color: {s2} }} \
         .page .tone-3 {{ color: {s3} }} .page .hover {{ fill: none; stroke: none }} \
         .page .event {{ stroke: {muted}; stroke-dasharray: 2 3 }} .page pattern line {{ stroke: {muted} }} \
         .page .threshold {{ stroke: currentColor; stroke-width: 1.5; stroke-dasharray: 6 4 }} \
         .page .zone-band {{ fill: currentColor; fill-opacity: 0.12 }} .page .axis-border {{ stroke: {muted} }} \
         .page .line.ls-solid {{ stroke-dasharray: none }} .page .line.ls-dash {{ stroke-dasharray: 8 5 }} \
         .page .line.ls-dot {{ stroke-dasharray: 1 4; stroke-linecap: round }} .page .line.lw-1 {{ stroke-width: 1 }} \
         .page .line.lw-4 {{ stroke-width: 4 }} .page .line.lw-5 {{ stroke-width: 5 }} .page .line.lw-6 {{ stroke-width: 6 }} \
         .page .block {{ fill: {grid}; stroke: {muted} }} .page .block.shade-1 {{ fill-opacity: 0.75 }} \
         .page .block.shade-2 {{ fill-opacity: 0.5 }} .page .block.shade-3 {{ fill-opacity: 0.25 }} \
         .page .node {{ fill: {back}; stroke: {s0}; stroke-width: 2 }} .page .link-line {{ stroke: {muted} }} \
         .page marker path {{ fill: {muted} }} \
         .page .land {{ fill: {grid}; stroke: {muted}; stroke-width: 0.2 }} \
         .page .place {{ fill: currentColor; fill-opacity: 0.6 }} \
         .page .board-canvas rect, .page .board-canvas ellipse {{ fill: {back}; stroke: currentColor; stroke-width: 1.5 }} \
         .page .level-ok {{ color: {OK} }} .page .level-warn {{ color: {WARN} }} .page .level-bad {{ color: {BAD} }}</style>"
    )
}

/// The value of an attribute in an opening tag.
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    tag[start..].split('"').next()
}

/// The first `<svg>` of a class: its opening tag and what is inside, nested drawings included.
fn svg_of<'a>(html: &'a str, class: &str) -> Option<(&'a str, &'a str)> {
    let start = html.find(&format!("<svg class=\"{class}\""))?;
    let rest = &html[start..];
    let open = rest.find('>')? + 1;
    let mut depth = 1;
    let mut at = open;
    loop {
        let close = at + rest[at..].find("</svg>")?;
        depth += rest[at..close].matches("<svg").count();
        depth -= 1;
        if depth == 0 {
            return Some((&rest[..open], &rest[open..close]));
        }
        at = close + "</svg>".len();
    }
}

/// Places the drawing of a class in the box, false when the page has none.
fn place(out: &mut String, html: &str, class: &str, (x, y, w, h): (f64, f64, f64, f64)) -> bool {
    let Some((tag, inside)) = svg_of(html, class) else {
        return false;
    };
    // Sized drawings without a view box are scaled from their own size.
    let own = || {
        let size = |name| attr(tag, name)?.parse::<f64>().ok();
        Some(format!("0 0 {} {}", size("width")?, size("height")?))
    };
    let view = attr(tag, "viewBox").map(str::to_owned).or_else(own);
    let view = view.map_or_else(String::new, |v| format!(r#" viewBox="{v}""#));
    let _ = write!(
        out,
        r#"<svg class="{class}" x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}"{view}>{inside}</svg>"#
    );
    true
}

/// The words of a piece of the page, one line per block or table row.
pub fn words_of(html: &str) -> Vec<String> {
    let mut plain = String::new();
    for (i, chunk) in html.split('<').enumerate() {
        let (tag, after) = match chunk.split_once('>') {
            Some(parts) if i > 0 => parts,
            _ => ("", chunk),
        };
        match tag.split([' ', '\n']).next().unwrap_or_default() {
            "/td" | "/th" => plain.push_str(" | "),
            "/tr" | "/li" | "/p" | "/div" | "/h1" | "/h2" | "/h3" | "/h4" | "/h5" | "/h6" | "/caption"
            | "/figcaption" | "/summary" | "br" => {
                plain.push('\0');
            }
            _ => plain.push(' '),
        }
        plain.push_str(after);
    }
    plain
        .split('\0')
        .map(|line| {
            let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
            unescape(line.trim_end_matches([' ', '|']))
        })
        .filter(|line| !line.is_empty())
        .collect()
}

/// The entities the templates write, each decoded once.
fn unescape(text: &str) -> String {
    const ENTITIES: [(&str, char); 9] = [
        ("&#60;", '<'),
        ("&lt;", '<'),
        ("&#62;", '>'),
        ("&gt;", '>'),
        ("&#34;", '"'),
        ("&quot;", '"'),
        ("&#39;", '\''),
        ("&#38;", '&'),
        ("&amp;", '&'),
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let (entity, plain) = ENTITIES
            .into_iter()
            .find(|(entity, _)| rest.starts_with(entity))
            .unwrap_or(("&", '&'));
        out.push(plain);
        rest = &rest[entity.len()..];
    }
    out + rest
}

/// Text that is safe inside an SVG element.
fn escape(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn say(out: &mut String, x: f64, y: f64, words: &str) {
    let _ = write!(out, r#"<text x="{x:.1}" y="{y:.1}">{}</text>"#, escape(words));
}

/// Time series of states: a row per series, a cell per reading with its state in words.
fn history(out: &mut String, html: &str, (x, y, w, h): (f64, f64, f64, f64)) -> bool {
    let rows: Vec<&str> = html.split("<tr>").skip(2).collect();
    let each = (h / rows.len().max(1) as f64).clamp(2.0, 32.0);
    for (i, row) in rows.iter().enumerate() {
        let top = y + each * i as f64;
        let name = row.split("</th>").next().and_then(|th| words_of(th).pop());
        say(out, x, top + each / 2.0 + 4.0, &name.unwrap_or_default());
        let cells: Vec<&str> = row.split("<td").skip(1).collect();
        let wide = (w - 90.0).max(1.0) / cells.len().max(1) as f64;
        for (n, cell) in cells.iter().enumerate() {
            let left = x + 90.0 + wide * n as f64;
            let Some(state) = attr(cell, "title").map(unescape) else {
                continue;
            };
            let classes = svg_of(cell, "swatch").and_then(|(_, inside)| attr(inside, "class"));
            let _ = write!(
                out,
                r#"<rect class="block {}" x="{left:.1}" y="{:.1}" width="{:.1}" height="{:.1}" style="fill: currentColor"/>"#,
                classes.unwrap_or_default().trim_start_matches("state"),
                top + 1.0,
                (wide - 1.0).max(0.5),
                (each - 2.0).max(1.0)
            );
            if wide > state.len() as f64 * 7.0 + 4.0 {
                say(out, left + 2.0, top + each / 2.0 + 4.0, &state);
            }
        }
    }
    !rows.is_empty()
}

/// A trace: each span in words above its bar.
fn waterfall(out: &mut String, html: &str, (x, y, w, h): (f64, f64, f64, f64)) -> bool {
    let spans: Vec<&str> = html.split("<li class=\"depth-").skip(1).collect();
    for (i, span) in spans.iter().take((h / 22.0) as usize).enumerate() {
        let top = y + 22.0 * i as f64;
        let depth: f64 = span.split('"').next().and_then(|d| d.parse().ok()).unwrap_or(0.0);
        let summary = span
            .split_once("<summary>")
            .and_then(|(_, rest)| rest.split_once("</summary>"));
        let words = summary
            .map(|(inside, _)| words_of(inside).join(" "))
            .unwrap_or_default();
        say(out, x + depth * 10.0, top + 11.0, &words);
        place(out, span, "track-bar thin", (x, top + 14.0, w, 6.0));
    }
    !spans.is_empty()
}

/// The width of the y axis of a plot drawn for this area.
fn axis_width(html: &str) -> f64 {
    // The page gives the width in em, a letter here is 12 pixels high.
    svg_of(html, "y-axis")
        .and_then(|(tag, _)| attr(tag, "width")?.strip_suffix("em")?.parse::<f64>().ok())
        .map_or(48.0, |em| (em * 12.0).max(48.0))
}

/// The first and last second a chart over time covers.
pub fn span(html: &str) -> Option<(i64, i64)> {
    let said = html.split_once(" data-span=\"")?.1.split('"').next()?;
    let (first, last) = said.split_once(' ')?;
    Some((first.parse().ok()?, last.parse().ok()?))
}

/// Where the columns of a candlestick or status history picture are, as (x, y, width, height).
pub fn time_area(kind: &str, html: &str, (x, y, w, h): (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    if kind == "status-history" {
        let rows = html.split("<tr>").skip(2).count();
        let each = (h / rows.max(1) as f64).clamp(2.0, 32.0);
        return (x + 90.0, y, (w - 90.0).max(1.0), each * rows as f64);
    }
    let left = axis_width(html) + 8.0;
    (x + left, y, w - left, (h - 44.0).max(1.0))
}

/// Draws what the page wrote for a panel of this kind, false when there is nothing to show.
pub fn draw(out: &mut String, kind: &str, title: &str, html: &str, paint: &Paint, area: (f64, f64, f64, f64)) -> bool {
    let (x, y, w, h) = area;
    let mut body = String::new();
    let drawn = match kind {
        "timeseries" | "barchart" | "trend" | "xychart" | "candlestick" => {
            let height = (h - 44.0).max(1.0);
            let axis = axis_width(html);
            let left = axis + 8.0;
            // A highlighting chart carries a second class on its drawing.
            let canvas = if html.contains("<svg class=\"canvas highlight\"") {
                "canvas highlight"
            } else {
                "canvas"
            };
            let drawn = place(&mut body, html, canvas, (x + left, y, w - left, height));
            if drawn {
                place(&mut body, html, "y-axis", (x, y, axis, height));
                place(&mut body, html, "x-axis", (x + left, y + height, w - left, 22.0));
                let legend = html
                    .split_once("<ul class=\"legend\">")
                    .and_then(|p| p.1.split_once("</ul>"));
                let table = html
                    .split_once("<table class=\"table legend-table\">")
                    .and_then(|p| p.1.split_once("</table>"));
                if let Some((list, _)) = legend.or(table) {
                    say(&mut body, x, y + h - 6.0, &words_of(list).join(", "));
                }
            }
            drawn
        }
        "flamegraph" => place(&mut body, html, "flame", area),
        "nodeGraph" => place(&mut body, html, "graph", area),
        "canvas" => place(&mut body, html, "board-canvas", area),
        "geomap" => place(&mut body, html, "map", area),
        "status-history" => history(&mut body, html, area),
        "traces" => waterfall(&mut body, html, area),
        _ => false,
    };
    if !drawn {
        // Lists, logs and whatever a drawing says when it has no data.
        let mut lines = words_of(html);
        if lines.first().is_some_and(|first| first.starts_with(title)) {
            lines.remove(0);
        }
        for (i, words) in lines.iter().take((h / 16.0) as usize).enumerate() {
            say(&mut body, x, y + 14.0 + i as f64 * 16.0, words);
        }
        if lines.is_empty() {
            return false;
        }
    }
    let _ = write!(out, r#"<g class="page">{}{body}</g>"#, style(paint));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_answers_the_pointer_stays_unpainted_and_thresholds_are_seen() {
        let paint = Paint {
            back: "#fff",
            text: "#000",
            muted: "#888",
            grid: "#ccc",
            series: ["#111", "#222", "#333", "#444"],
        };
        let css = style(&paint);
        for rule in [
            ".page .hover { fill: none",
            ".page .threshold { stroke",
            ".page .tone-2 { color: #333",
        ] {
            assert!(css.contains(rule), "{rule}");
        }
    }

    #[test]
    fn words_of_the_page_keep_rows_and_cells() {
        let html = "<h3>Logs</h3><table><tr><th>Time</th><th>Line</th></tr>\n<tr><td>10:00</td>\
                    <td>a &#60;b&#62; &#38;amp;</td></tr></table><p></p>";
        assert_eq!(words_of(html), ["Logs", "Time | Line", "10:00 | a <b> &amp;"]);
    }

    #[test]
    fn a_drawing_keeps_its_nested_parts() {
        let html = r#"<p><svg class="a" width="10" height="5"><svg><rect/></svg><g/></svg><svg class="b"/></p>"#;
        let mut out = String::new();
        assert!(place(&mut out, html, "a", (0.0, 0.0, 100.0, 50.0)));
        assert!(
            out.contains(r#"viewBox="0 0 10 5""#) && out.ends_with("<svg><rect/></svg><g/></svg>"),
            "{out}"
        );
        assert!(!place(&mut out, html, "none", (0.0, 0.0, 1.0, 1.0)));
    }
}
