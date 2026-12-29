//! Panels as PNG, drawn inside Zenith: the data is laid out as a plain SVG and rasterized with a
//! bundled font. No browser is involved.

use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{Arc, LazyLock},
};

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use resvg::{tiny_skia, usvg};
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::Semaphore;

use crate::frame::Frame;

use super::{
    chart::{Chart, Kind, Series, clock, reading},
    conditions,
    dashboards::{cells, default_source, lists_values, panels as all_panels, queries, series_of, when, zone},
    files, image_page, layout, markdown,
    options::{Level, Options},
    panels, variables,
};
use crate::dashboards::library;
use crate::{
    AppState, access,
    dashboards::require_dashboard,
    data::query::{configure, finish_panel, run_queries},
    error::Error,
    session::Session,
};

const MAX_SIDE: u32 = 2000;
const MAX_PIXELS: u64 = 16_000_000;
const MAX_PANELS: usize = 20;
/// Renders at once, further ones are told to come back.
static RENDERS: Semaphore = Semaphore::const_new(4);
/// Height of one grid unit of a dashboard, at a width of 24 units of 40 pixels.
const ROW: u32 = 36;
const COLORS: [&str; 6] = ["#2f9e8f", "#e8853a", "#6c7ae0", "#d9536f", "#8fae3b", "#9b6bc4"];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/render/d-solo/{uid}/{slug}", get(solo))
        .route("/render/d/{uid}/{slug}", get(board))
}

struct Theme {
    back: &'static str,
    text: &'static str,
    muted: &'static str,
    grid: &'static str,
    /// Values that no threshold speaks about.
    plain: &'static str,
}

const LIGHT: Theme = Theme {
    back: "#ffffff",
    text: "#1f2430",
    muted: "#6b7280",
    grid: "#e5e7eb",
    plain: "#2f9e8f",
};
const DARK: Theme = Theme {
    back: "#161a22",
    text: "#e6e8ee",
    muted: "#9aa1ae",
    grid: "#2c3240",
    plain: "#4fc3b3",
};

/// One panel, ready to be laid out.
struct Picture {
    title: String,
    unit: String,
    kind: String,
    json: Value,
    options: Options,
    series: Vec<Series>,
    frames: Vec<(String, Frame)>,
    range: (i64, i64),
    /// What the page writes, for the kinds drawn from it.
    page: String,
    /// Said instead of the data.
    error: Option<String>,
    /// (Unix seconds, new state) of the alerts on this panel.
    marks: Vec<(i64, String)>,
}

/// Most state changes marked on one picture.
const MAX_MARKS: i64 = 50;

/// The latest state changes, in the range, of the alert rules that name this panel.
async fn state_changes(
    pool: &PgPool,
    org_id: i64,
    uid: &str,
    panel_id: u64,
    range: (i64, i64),
) -> Result<Vec<(i64, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT extract(epoch FROM h.at)::bigint, h.current
         FROM alert_history h JOIN alert_rule r ON r.org_id = h.org_id AND r.uid = h.rule_uid
         WHERE h.org_id = $1 AND r.spec -> 'annotations' ->> '__dashboardUid__' = $2
             AND r.spec -> 'annotations' ->> '__panelId__' = $3
             AND h.at BETWEEN to_timestamp($4) AND to_timestamp($5)
         ORDER BY h.at DESC LIMIT $6",
    )
    .bind(org_id)
    .bind(uid)
    .bind(panel_id.to_string())
    .bind(range.0 as f64 / 1000.0)
    .bind(range.1 as f64 / 1000.0)
    .bind(MAX_MARKS)
    .fetch_all(pool)
    .await
}

pub(super) fn escape(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .fold(String::new(), |mut out, c| {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                c => out.push(c),
            }
            out
        })
}

fn text(out: &mut String, x: f64, y: f64, size: u32, color: &str, anchor: &str, words: &str) {
    let _ = write!(
        out,
        r#"<text x="{x:.1}" y="{y:.1}" font-family="DejaVu Sans" font-size="{size}" fill="{color}" text-anchor="{anchor}">{}</text>"#,
        escape(words)
    );
}

/// The colour of an urgency class. The words beside it say the same.
fn color_of(level: &str, theme: &Theme) -> &'static str {
    match level {
        "level-ok" => "#2e9e5b",
        "level-warn" => "#d98a1f",
        "level-bad" => "#d64545",
        _ => theme.plain,
    }
}

fn rect(out: &mut String, x: f64, y: f64, w: f64, h: f64, color: &str, opacity: f64) {
    let _ = write!(
        out,
        r#"<rect x="{x:.1}" y="{y:.1}" width="{:.1}" height="{:.1}" fill="{color}" fill-opacity="{opacity:.2}"/>"#,
        w.max(0.0),
        h.max(0.0)
    );
}

/// The elements of one panel inside the box at (x, y).
fn draw(out: &mut String, picture: &Picture, theme: &Theme, (x, y, w, h): (f64, f64, f64, f64)) {
    let _ = write!(
        out,
        r#"<svg x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" viewBox="0 0 {w:.1} {h:.1}">"#
    );
    let unit = if picture.unit.is_empty() {
        String::new()
    } else {
        format!(" ({})", picture.unit)
    };
    text(
        out,
        12.0,
        22.0,
        15,
        theme.text,
        "start",
        &format!("{}{unit}", picture.title),
    );
    let inside = (12.0, 34.0, (w - 24.0).max(1.0), (h - 42.0).max(1.0));
    let said = if let Some(error) = &picture.error {
        Some(error.as_str())
    } else if !body(out, picture, theme, inside) {
        Some("No data")
    } else {
        None
    };
    if let Some(said) = said {
        text(out, w / 2.0, h / 2.0, 13, theme.muted, "middle", said);
    }
    out.push_str("</svg>");
}

/// Draws what the panel is about, false when there is nothing to draw.
fn body(out: &mut String, picture: &Picture, theme: &Theme, area: (f64, f64, f64, f64)) -> bool {
    let (x, y, w, h) = area;
    let options = &picture.options;
    let series = &picture.series;
    let line = |i: usize| y + 14.0 + i as f64 * 16.0;
    let fits = (h / 16.0) as usize;
    match picture.kind.as_str() {
        "text" => {
            let (raw, html) = markdown::panel(&picture.json);
            let lines = match html {
                Some(html) => image_page::words_of(&html),
                None => raw.lines().map(str::to_owned).collect(),
            };
            for (i, words) in lines.iter().take(fits).enumerate() {
                text(out, x, line(i), 12, theme.text, "start", words);
            }
            // The uploaded pictures of the text share what is left below the words.
            let pictures: Vec<&str> = picture
                .page
                .split("=\"data:image/")
                .skip(1)
                .filter_map(|part| part.split_once('"').map(|p| p.0))
                .collect();
            let top = line(lines.len().min(fits));
            let each = (y + h - top) / pictures.len().max(1) as f64;
            for (i, data) in pictures.iter().enumerate().filter(|_| each >= 8.0) {
                let _ = write!(
                    out,
                    r#"<image href="data:image/{data}" x="{x:.1}" y="{:.1}" width="{w:.1}" height="{each:.1}" preserveAspectRatio="xMinYMin meet"/>"#,
                    top + each * i as f64
                );
            }
            !lines.is_empty() || !pictures.is_empty()
        }
        "timeseries" | "barchart"
            if picture.page.is_empty() || !picture.marks.is_empty() && image_page::span(&picture.page).is_none() =>
        {
            chart(out, picture, theme, area)
        }
        "stat" => {
            let shown = series.len().min(6);
            let each = h / shown.max(1) as f64;
            for (i, one) in series.iter().take(shown).enumerate() {
                let values: Vec<Option<f64>> = one.points.iter().map(|p| p.1.filter(|v| v.is_finite())).collect();
                let (value, level, words) = reading(options, &values);
                let size = (each * 0.5).clamp(12.0, 56.0) as u32;
                let middle = y + each * (i as f64 + 0.5);
                let value = value.unwrap_or_else(|| "No data".into());
                let color = color_of(level.class(), theme);
                text(
                    out,
                    x + w / 2.0,
                    middle + f64::from(size) / 3.0,
                    size,
                    color,
                    "middle",
                    &value,
                );
                let note = [if series.len() > 1 { one.name.as_str() } else { "" }, &words].join(" ");
                text(out, x, middle + 4.0, 11, theme.muted, "start", note.trim());
            }
            shown > 0
        }
        "gauge" | "bargauge" => {
            let (bars, min, max) = panels::bars(series, options);
            let each = (h / bars.len().max(1) as f64).min(56.0);
            let percent = |text: &str| text.trim_end_matches('%').parse::<f64>().unwrap_or(0.0) / 100.0;
            for (i, bar) in bars.iter().enumerate() {
                let top = y + each * i as f64;
                if top + each > y + h + 1.0 {
                    break;
                }
                let item = &bar.item;
                let color = color_of(item.level, theme);
                text(out, x, top + 12.0, 11, theme.text, "start", &item.name);
                let words = format!("{} {}", item.text, item.words);
                text(out, x + w, top + 12.0, 12, color, "end", words.trim());
                let thick = (each - 22.0).clamp(4.0, 24.0);
                rect(out, x, top + 16.0, w, thick, theme.grid, 1.0);
                rect(out, x, top + 16.0, w * percent(&bar.fill), thick, color, 1.0);
                for (left, width, level) in &bar.bands {
                    let (left, width) = (percent(left), percent(width));
                    rect(
                        out,
                        x + w * left,
                        top + 17.0 + thick,
                        w * width,
                        3.0,
                        color_of(level, theme),
                        1.0,
                    );
                }
            }
            if !bars.is_empty() {
                text(out, x, y + h, 10, theme.muted, "start", &min);
                text(out, x + w, y + h, 10, theme.muted, "end", &max);
            }
            !bars.is_empty()
        }
        "piechart" => {
            let slices = panels::slices(series, options, picture.json["options"]["pieType"] == "donut");
            let radius = (h / 2.0).min(w / 4.0).max(1.0);
            for (i, slice) in slices.iter().enumerate() {
                let color = COLORS[slice.index % COLORS.len()];
                let _ = write!(
                    out,
                    r#"<path d="{}" transform="translate({:.1} {:.1}) scale({radius:.1})" fill="{color}"/>"#,
                    slice.path,
                    x + radius,
                    y + radius
                );
                if i < fits {
                    let left = x + radius * 2.0 + 14.0;
                    rect(out, left, line(i) - 9.0, 10.0, 10.0, color, 1.0);
                    let words = format!("{} {} ({})", slice.name, slice.text, slice.share);
                    text(out, left + 16.0, line(i), 11, theme.text, "start", &words);
                }
            }
            !slices.is_empty()
        }
        "histogram" => {
            let bins = panels::histogram(series, picture.json["options"]["bucketSize"].as_f64());
            let slot = w / bins.len().max(1) as f64;
            let most = bins.iter().map(|b| b.count).max().unwrap_or(1).max(1) as f64;
            let tall = (h - 18.0).max(1.0);
            for (i, bin) in bins.iter().enumerate() {
                let height = bin.count as f64 / most * (tall - 12.0).max(1.0);
                let left = x + slot * i as f64;
                rect(out, left, y + tall - height, slot * 0.92, height, COLORS[0], 1.0);
                let middle = left + slot / 2.0;
                text(
                    out,
                    middle,
                    y + tall - height - 2.0,
                    10,
                    theme.text,
                    "middle",
                    &bin.count.to_string(),
                );
                if bins.len() <= 12 {
                    text(out, middle, y + tall + 12.0, 10, theme.muted, "middle", &bin.from);
                }
            }
            if let (true, Some(first), Some(last)) = (bins.len() > 12, bins.first(), bins.last()) {
                text(out, x, y + h, 10, theme.muted, "start", &first.from);
                text(out, x + w, y + h, 10, theme.muted, "end", &last.to);
            }
            !bins.is_empty()
        }
        "heatmap" => {
            let heat = panels::heatmap(series, 1.0);
            let (left, columns) = (x + 90.0, heat.times.len().max(1) as f64);
            let cell = (w - 90.0).max(1.0) / columns;
            let each = ((h - 16.0) / heat.rows.len().max(1) as f64).clamp(2.0, 40.0);
            for (i, (name, row)) in heat.rows.iter().enumerate() {
                let top = y + each * i as f64;
                text(out, left - 6.0, top + each / 2.0 + 4.0, 10, theme.text, "end", name);
                for (n, (strength, value)) in row.iter().enumerate() {
                    let from = left + cell * n as f64;
                    let opacity = strength.map_or(0.0, |s| 0.15 + 0.2 * s as f64);
                    rect(out, from, top, cell - 1.0, each - 1.0, COLORS[0], opacity);
                    if cell > 36.0 && each > 14.0 {
                        text(
                            out,
                            from + cell / 2.0,
                            top + each / 2.0 + 4.0,
                            10,
                            theme.text,
                            "middle",
                            value,
                        );
                    }
                }
            }
            let tall = each * heat.rows.len() as f64;
            let starts: Vec<i64> = heat.times.iter().map(|t| t.0).collect();
            for (at, state) in &picture.marks {
                if let Some(share) = column_of(&starts, *at) {
                    mark(out, theme, left + cell * columns * share, y, tall, state);
                }
            }
            if let (Some(first), Some(last)) = (heat.times.first(), heat.times.last()) {
                text(out, left, y + h, 10, theme.muted, "start", &first.1);
                text(out, x + w, y + h, 10, theme.muted, "end", &last.1);
            }
            !heat.times.is_empty()
        }
        "state-timeline" => {
            let tracks = panels::timeline(&picture.frames, options, picture.range, None);
            let (left, wide) = (x + 90.0, (w - 90.0).max(1.0));
            let each = (h / tracks.len().max(1) as f64).clamp(2.0, 40.0);
            let percent = |text: &str| text.trim_end_matches('%').parse::<f64>().unwrap_or(0.0) / 100.0;
            for (i, track) in tracks.iter().enumerate() {
                let top = y + each * i as f64;
                text(
                    out,
                    left - 6.0,
                    top + each / 2.0 + 4.0,
                    10,
                    theme.text,
                    "end",
                    &track.name,
                );
                for span in &track.spans {
                    let (from, width) = (left + wide * percent(&span.x), wide * percent(&span.width));
                    let color = match span.level {
                        "" => COLORS[span.shade % COLORS.len()],
                        level => color_of(level, theme),
                    };
                    rect(out, from, top + 1.0, width - 1.0, each - 3.0, color, 0.55);
                    // The state in words, so that colour is not the only sign.
                    if width > span.state.len() as f64 * 6.0 + 6.0 {
                        text(
                            out,
                            from + 3.0,
                            top + each / 2.0 + 4.0,
                            10,
                            theme.text,
                            "start",
                            &span.state,
                        );
                    }
                }
            }
            let (from, to) = picture.range;
            let tall = each * tracks.len() as f64;
            for (at, state) in &picture.marks {
                let share = (at * 1000 - from) as f64 / (to - from).max(1) as f64;
                if (0.0..=1.0).contains(&share) {
                    mark(out, theme, left + wide * share, y, tall, state);
                }
            }
            !tracks.is_empty()
        }
        "logs" => {
            let lines = panels::lines(&picture.frames);
            for (i, entry) in lines.iter().take(fits).enumerate() {
                let words = format!("{}  {}  {}", entry.at, entry.severity, entry.text);
                let color = color_of(entry.level, theme);
                let color = if entry.level.is_empty() { theme.text } else { color };
                text(out, x, line(i), 11, color, "start", &words);
            }
            !lines.is_empty()
        }
        "table" => {
            let Some((_, frame)) = picture.frames.first() else {
                return false;
            };
            let rows = cells(frame, options);
            let column = w / frame.fields.len().max(1) as f64;
            // Text that would run into the next column is cut.
            let cut = |words: &str| words.chars().take((column / 7.0).max(1.0) as usize).collect::<String>();
            for (i, field) in frame.fields.iter().enumerate() {
                text(
                    out,
                    x + column * i as f64,
                    line(0),
                    11,
                    theme.muted,
                    "start",
                    &cut(&field.name),
                );
            }
            for (n, row) in rows.iter().take(fits.saturating_sub(1)).enumerate() {
                for (i, cell) in row.iter().enumerate() {
                    let color = match cell.level {
                        "" => theme.text,
                        level => color_of(level, theme),
                    };
                    let words = cell.text.as_deref().unwrap_or("No data");
                    text(out, x + column * i as f64, line(n + 1), 11, color, "start", &cut(words));
                }
            }
            !rows.is_empty()
        }
        kind => {
            let paint = image_page::Paint {
                back: theme.back,
                text: theme.text,
                muted: theme.muted,
                grid: theme.grid,
                series: [COLORS[0], COLORS[1], COLORS[2], COLORS[3]],
            };
            let drawn =
                !picture.page.is_empty() && image_page::draw(out, kind, &picture.title, &picture.page, &paint, area);
            // The kinds drawn from the page that run along time, one column per reading.
            let times = match kind {
                "candlestick" => panels::candle_times(&picture.frames, &picture.json),
                "status-history" => panels::reading_times(&picture.frames),
                _ => Vec::new(),
            };
            // A chart over time says what it spans, a later change stays at its end.
            if let Some((first, last)) = image_page::span(&picture.page).filter(|_| drawn) {
                let (left, top, wide, tall) = image_page::time_area(kind, &picture.page, area);
                for (at, state) in &picture.marks {
                    let share = (at - first).clamp(0, last - first) as f64 / (last - first).max(1) as f64;
                    mark(out, theme, left + wide * share, top, tall, state);
                }
            }
            if drawn && !times.is_empty() {
                let (left, top, wide, tall) = image_page::time_area(kind, &picture.page, area);
                for (at, state) in &picture.marks {
                    if let Some(share) = column_of(&times, at * 1000) {
                        mark(out, theme, left + wide * share, top, tall, state);
                    }
                }
            }
            drawn
        }
    }
}

/// The middle of the column a moment falls in, as a share of the width. `starts` are sorted
/// and in the unit of `at`. None before the first column.
fn column_of(starts: &[i64], at: i64) -> Option<f64> {
    let after = starts.partition_point(|start| *start <= at);
    (after > 0).then_some((after as f64 - 0.5) / starts.len() as f64)
}

/// A state change of the alert: a dashed line, and the word so that it does not rest on colour.
fn mark(out: &mut String, theme: &Theme, x: f64, y: f64, height: f64, state: &str) {
    let color = color_of(state_level(state).class(), theme);
    let _ = write!(
        out,
        r#"<line class="state" x1="{x:.1}" x2="{x:.1}" y1="{y:.1}" y2="{:.1}" stroke="{color}" stroke-dasharray="4 3"/>"#,
        y + height
    );
    text(out, x + 3.0, y + 10.0, 10, color, "start", state);
}

/// How urgent a state of the alert history is.
fn state_level(state: &str) -> Level {
    if state.starts_with("Alerting") || state.starts_with("Error") {
        Level::Bad
    } else if state.starts_with("Normal") {
        Level::Ok
    } else {
        Level::Warn
    }
}

/// Lines or bars over time, with the bounds and threshold lines of the panel.
fn chart(out: &mut String, picture: &Picture, theme: &Theme, (x, y, w, h): (f64, f64, f64, f64)) -> bool {
    let options = &picture.options;
    let bars = picture.kind == "barchart";
    let values: Vec<(i64, f64)> = picture
        .series
        .iter()
        .flat_map(|s| s.points.iter())
        .filter_map(|&(t, v)| v.filter(|v| v.is_finite()).map(|v| (t, v)))
        .collect();
    if values.is_empty() {
        return false;
    }
    let left = x + 52.0;
    // The legend of the page: its switch, what is left out of it, its order and its limit.
    let style = &options.style;
    let owns: Vec<_> = picture
        .series
        .iter()
        .map(|s| options.field(&s.name, "number", ""))
        .collect();
    let mut listed: Vec<usize> = (0..picture.series.len())
        .filter(|i| !style.legend.hidden && !owns[*i].hidden && !owns[*i].style.hide.legend)
        .collect();
    style.legend.arrange(
        &mut listed,
        |i| picture.series[*i].name.clone(),
        |i| picture.series[*i].points.iter().map(|p| p.1).collect(),
    );
    listed.truncate(4);
    let legend = listed.len() as f64 * 16.0;
    let (width, height) = ((w - 52.0).max(1.0), (h - 24.0 - legend).max(1.0));
    let mut low = values.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let mut high = values.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
    if bars {
        (low, high) = (low.min(0.0), high.max(0.0));
    }
    low = style.axis.soft_min.map_or(low, |v| low.min(v));
    high = style.axis.soft_max.map_or(high, |v| high.max(v));
    if style.axis.centered_zero {
        let far = low.abs().max(high.abs());
        (low, high) = (-far, far);
    }
    (low, high) = (options.min.unwrap_or(low), options.max.unwrap_or(high));
    if high <= low {
        (low, high) = (low - 1.0, low + 1.0);
    }
    // A change after the last reading still has its place.
    let times = || values.iter().map(|p| p.0).chain(picture.marks.iter().map(|m| m.0));
    let first = times().min().unwrap_or_default();
    let last = times().max().unwrap_or_default();
    let across = |t: i64| left + (t - first) as f64 / (last - first).max(1) as f64 * width;
    let up = |v: f64| y + height - (v.clamp(low, high) - low) / (high - low) * height;
    let rule = |out: &mut String, v: f64, color: &str| {
        let _ = write!(
            out,
            r#"<line x1="{left:.1}" x2="{:.1}" y1="{:.1}" y2="{:.1}" stroke="{color}"/>"#,
            left + width,
            up(v),
            up(v)
        );
    };
    for step in 0..=4 {
        let v = low + (high - low) * f64::from(step) / 4.0;
        rule(out, v, theme.grid);
        if !style.axis.hidden {
            text(out, left - 6.0, up(v) + 4.0, 11, theme.muted, "end", &options.number(v));
        }
    }
    if options.lines {
        for step in &options.steps {
            if let Some(bound) = options.bound(step).filter(|b| (low..=high).contains(b)) {
                let color = color_of(step.level.class(), theme);
                rule(out, bound, color);
                text(
                    out,
                    left + width,
                    up(bound) - 3.0,
                    10,
                    color,
                    "end",
                    &options.number(bound),
                );
            }
        }
    }
    for (at, state) in &picture.marks {
        mark(out, theme, across(*at), y, height, state);
    }
    let dated = first.div_euclid(86_400) != last.div_euclid(86_400);
    let at = y + height + 16.0;
    text(out, left, at, 11, theme.muted, "start", &clock(first, dated));
    text(
        out,
        left + width,
        at,
        11,
        theme.muted,
        "end",
        &format!("{} UTC", clock(last, dated)),
    );
    let count = picture.series.len().max(1) as f64;
    let slots = picture.series.iter().map(|s| s.points.len()).max().unwrap_or(1).max(1) as f64;
    let bar = (width / slots / count * 0.8).clamp(1.0, 40.0);
    for (i, series) in picture.series.iter().enumerate() {
        let color = COLORS[i % COLORS.len()];
        if owns[i].hidden {
            continue;
        }
        let mut path = String::new();
        let mut drawing = false;
        for &(t, v) in &series.points {
            let Some(v) = v.filter(|v| v.is_finite()) else {
                drawing = false;
                continue;
            };
            if bars {
                let from = across(t).min(left + width - bar * count) + bar * i as f64;
                let (a, b) = (up(v), up(0.0));
                rect(out, from, a.min(b), bar, (a - b).abs(), color, 1.0);
            } else {
                let step = if drawing { 'L' } else { 'M' };
                // The short stroke makes a lone point show.
                let _ = write!(path, "{step}{:.1} {:.1}l0.1 0", across(t), up(v));
                drawing = true;
            }
        }
        if !bars {
            let _ = write!(
                out,
                r#"<path d="{path}" fill="none" stroke="{color}" stroke-width="1.8"/>"#
            );
        }
    }
    for (row, &i) in listed.iter().enumerate() {
        let line = y + height + 34.0 + row as f64 * 16.0;
        rect(out, left, line - 6.0, 12.0, 4.0, COLORS[i % COLORS.len()], 1.0);
        let name = owns[i].title(&picture.series[i].name);
        text(out, left + 18.0, line, 11, theme.text, "start", &name);
    }
    true
}

/// Pictures inside a drawing come with it as `data:` URLs. Nothing is read from disk.
fn embedded() -> usvg::ImageHrefResolver<'static> {
    usvg::ImageHrefResolver {
        resolve_data: Box::new(|mime, data, _, _| match mime {
            "image/png" => Some(usvg::ImageKind::PNG(data)),
            "image/jpeg" | "image/jpg" => Some(usvg::ImageKind::JPEG(data)),
            "image/gif" => Some(usvg::ImageKind::GIF(data)),
            "image/webp" => Some(usvg::ImageKind::WEBP(data)),
            _ => None,
        }),
        resolve_string: Box::new(|_, _, _| None),
    }
}

pub(crate) fn parse(svg: &str) -> Result<usvg::Tree, usvg::Error> {
    static FONTS: LazyLock<usvg::FontdbResolver> = LazyLock::new(|| {
        usvg::FontdbResolver::new(|| {
            let mut fonts = usvg::fontdb::Database::new();
            let built_in = [crate::fonts::sans(), crate::fonts::japanese()];
            for font in built_in.into_iter().chain(crate::fonts::extra()) {
                fonts.load_font_source(usvg::fontdb::Source::Binary(Arc::new(font)));
            }
            fonts
        })
    });
    let resolvers = usvg::Resolvers {
        font: &*FONTS,
        image_href: embedded(),
    };
    usvg::Tree::from_str(svg, &usvg::Options::default(), &resolvers)
}

fn png(svg: &str, scale: u32) -> Result<Vec<u8>, Error> {
    let failed = || Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The image could not be drawn");
    let tree = parse(svg).map_err(|_| failed())?;
    let size = tree.size().to_int_size();
    let mut pixels = tiny_skia::Pixmap::new(size.width() * scale, size.height() * scale).ok_or_else(failed)?;
    let zoom = tiny_skia::Transform::from_scale(scale as f32, scale as f32);
    resvg::render(&tree, zoom, &mut pixels.as_mut());
    pixels.encode_png().map_err(|_| failed())
}

/// The largest side of an uploaded drawing that is turned into pixels.
const MAX_RASTER: f32 = 2000.0;

/// An uploaded SVG as PNG, which pictures can hold.
pub(super) fn rasterized(svg: &str) -> Option<Vec<u8>> {
    let size = parse(svg).ok()?.size();
    if size.width().max(size.height()) > MAX_RASTER {
        return None;
    }
    png(svg, 1).ok()
}

/// What to render, from the address of the request.
pub struct Wanted {
    pub width: u32,
    pub height: u32,
    pub scale: u32,
    pub dark: bool,
    /// Every panel on a row of its own, as wide as the picture.
    pub stacked: bool,
    /// `from`, `to` and `var-` parameters, as for the page.
    pub pairs: Vec<(String, String)>,
    /// Mark the state changes of the panel's alert rules on its chart.
    pub history: bool,
}

impl Wanted {
    fn read(pairs: Vec<(String, String)>, width: u32, height: u32) -> Result<Self, Error> {
        let find = |name: &str| pairs.iter().find(|p| p.0 == name).map(|p| p.1.as_str());
        let bad = Error::new(StatusCode::BAD_REQUEST, "The image size is not allowed");
        let size = |name: &str, default: u32, least: u32, most: u32| match find(name) {
            None => Some(default),
            Some(text) => text.parse().ok().filter(|n| (least..=most).contains(n)),
        };
        let (Some(width), Some(height), Some(scale)) = (
            size("width", width, 100, MAX_SIDE),
            size("height", height, 100, MAX_SIDE),
            size("scale", 1, 1, 3),
        ) else {
            return Err(bad);
        };
        if u64::from(width) * u64::from(height) * u64::from(scale * scale) > MAX_PIXELS {
            return Err(bad);
        }
        let dark = find("theme") == Some("dark");
        Ok(Self {
            width,
            height,
            scale,
            dark,
            stacked: false,
            pairs,
            history: false,
        })
    }
}

/// Runs a panel's queries with the permissions of the session.
async fn picture(pool: &PgPool, me: &Session, panel: &Value, range: crate::data::query::Range) -> Picture {
    let (range, _) = conditions::panel_range(panel, range, chrono::Utc::now().timestamp_millis());
    let kind = panel["type"].as_str().unwrap_or("timeseries").to_owned();
    let mut picture = Picture {
        title: panel["title"].as_str().unwrap_or_default().to_owned(),
        unit: String::new(),
        options: Options::read(panel),
        json: panel.clone(),
        series: Vec::new(),
        frames: Vec::new(),
        range: (range.from, range.to),
        page: String::new(),
        error: None,
        marks: Vec::new(),
        kind: if kind == "graph" { "timeseries".into() } else { kind },
    };
    if picture.kind == "text"
        && let Some(html) = markdown::panel(panel).1
    {
        picture.page = files::inline(pool, me.org_id, html, true).await;
    }
    if panels::LISTS.contains(&picture.kind.as_str()) {
        // Drawn by the code of the page, with the same permissions.
        let listing = panels::Listing {
            pool,
            me: me.clone(),
            id: "image",
            title: &picture.title,
            panel,
            range,
        };
        match panels::list(&picture.kind, &listing).await {
            Ok(html) => picture.page = html,
            Err(error) => picture.error = Some(error.to_string()),
        }
        return picture;
    }
    let queried =
        matches!(picture.kind.as_str(), "timeseries" | "barchart" | "stat" | "table") || panels::draws(&picture.kind);
    if !queried {
        if picture.kind != "text" {
            picture.error = Some(format!("Zenith cannot draw {} panels yet.", picture.kind));
        }
        return picture;
    }
    let frames = async {
        let default = default_source(pool, me.org_id).await?;
        let (queries, hidden) = queries(panel, default.as_deref(), range);
        access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &queries).await?;
        let mut results = run_queries(pool, me.org_id, queries, range).await?;
        let found = finish_panel(&mut results, &hidden, panel)
            .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "A transformation of this panel failed"))?;
        let mut frames = Vec::new();
        for (ref_id, outcome) in results {
            match outcome {
                Ok(found) => frames.extend(found.into_iter().map(|frame| (ref_id.clone(), frame))),
                Err(_) => return Err(Error::new(StatusCode::BAD_REQUEST, "A query of this panel failed")),
            }
        }
        Ok::<_, Error>((frames, found))
    };
    match frames.await {
        Ok((frames, found)) => {
            configure(&mut picture.json, found);
            let timed = matches!(picture.kind.as_str(), "timeseries" | "barchart");
            picture.series = series_of(&frames, range.to, timed, lists_values(&picture.json));
            picture.series.truncate(20);
            picture.frames = frames;
            // A chart over time is pictured from what the page draws, so it shows the same options.
            if picture.kind == "timeseries" && !picture.series.is_empty() {
                let mut series = series_of(&picture.frames, range.to, true, false);
                series.truncate(20);
                panels::transformed(&picture.json, &mut series);
                let drawn = Chart {
                    id: format!("image{}", panel["id"].as_u64().unwrap_or_default()),
                    title: picture.title.clone(),
                    unit: String::new(),
                    kind: Kind::Line,
                    series,
                    options: Options::read(&picture.json).with(&picture.frames, None),
                }
                .render();
                match drawn {
                    Ok(html) => picture.page = html,
                    Err(error) => picture.error = Some(error.to_string()),
                }
            }
            if !panels::KINDS.contains(&picture.kind.as_str()) && panels::draws(&picture.kind) {
                // Ids inside a drawing must differ between the panels of one image.
                let id = format!("image{}", panel["id"].as_u64().unwrap_or_default());
                let drawn = panels::draw(&panels::Panel {
                    page: &Default::default(),
                    id: &id,
                    title: &picture.title,
                    unit: &picture.unit,
                    json: &picture.json,
                    series: &picture.series,
                    frames: &picture.frames,
                    range: picture.range,
                });
                match drawn {
                    Ok(html) => picture.page = files::inline(pool, me.org_id, html, true).await,
                    Err(error) => picture.error = Some(error.to_string()),
                }
            }
        }
        Err(error) => picture.error = Some(error.to_string()),
    }
    picture
}

/// One panel of a dashboard, or with `None` all of them, as PNG. The session must see the
/// dashboard, as for its page.
pub async fn render(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    panel_id: Option<u64>,
    wanted: &Wanted,
) -> Result<Vec<u8>, Error> {
    require_dashboard(pool, me, uid, 1).await?;
    let board: Value = sqlx::query_scalar("SELECT data FROM dashboard WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(uid)
        .fetch_one(pool)
        .await?;
    render_board(pool, me, board, uid, panel_id, wanted).await
}

/// As `render`, of a dashboard that need not be saved here. Its queries run as the session.
pub async fn render_board(
    pool: &PgPool,
    me: &Session,
    mut board: Value,
    uid: &str,
    panel_id: Option<u64>,
    wanted: &Wanted,
) -> Result<Vec<u8>, Error> {
    library::expand(pool, me, &mut board).await?;
    let turn = RENDERS
        .try_acquire()
        .map_err(|_| Error::new(StatusCode::TOO_MANY_REQUESTS, "Too many images are being drawn"))?;
    let params: HashMap<String, String> = wanted.pairs.iter().cloned().collect();
    crate::data::query::borrow_panels(&mut board);
    let zone = zone(pool, me, &board).await?;
    let range = when(&params, &board, chrono::Utc::now().timestamp_millis(), zone).range;
    let vars = variables::resolve(pool, me, &board, &wanted.pairs, range).await?;
    let theme = if wanted.dark { &DARK } else { &LIGHT };
    let mut body = String::new();
    let width = f64::from(wanted.width);
    let mut height = f64::from(wanted.height);
    if let Some(id) = panel_id {
        let panel = all_panels(&board)
            .into_iter()
            .find(|panel| panel["type"] != "row" && panel["id"].as_u64() == Some(id))
            .ok_or(Error::new(StatusCode::NOT_FOUND, "No such panel"))?;
        let mut picture = picture(pool, me, &vars.apply(panel), range).await;
        if wanted.history {
            picture.marks = state_changes(pool, me.org_id, uid, id, picture.range).await?;
        }
        draw(&mut body, &picture, theme, (0.0, 0.0, width, height));
    } else {
        // As the page does: every panel at its place on 24 columns, repeats and rows included.
        let cell = width / 24.0;
        let mut bottom = 0.0f64;
        for placed in layout::arrange(&board, &vars, &params, MAX_PANELS, range) {
            if placed.hidden {
                continue;
            }
            let grid = |key: &str| placed.panel["gridPos"][key].as_u64().unwrap_or(0);
            let (mut x, mut wide) = (grid("x") as f64 * cell, grid("w") as f64 * cell);
            let mut top = (grid("y") * u64::from(ROW)) as f64;
            if wanted.stacked {
                (x, wide, top) = (0.0, width, bottom);
            }
            let tall = (grid("h") * u64::from(ROW)) as f64;
            if (top + tall) * width > MAX_PIXELS as f64 / f64::from(wanted.scale.pow(2)) {
                return Err(Error::new(
                    StatusCode::BAD_REQUEST,
                    "This dashboard is too large for one image",
                ));
            }
            if placed.row.is_some() {
                let title = placed.panel["title"].as_str().unwrap_or_default();
                text(&mut body, x + 12.0, top + 24.0, 16, theme.text, "start", title);
            } else {
                let picture = picture(pool, me, &placed.panel, range).await;
                let has_data = !picture.frames.is_empty() || !picture.series.is_empty();
                if placed.rule.is_some_and(|rule| !rule.shows(Some(has_data))) {
                    continue;
                }
                draw(&mut body, &picture, theme, (x, top, wide, tall));
            }
            bottom = bottom.max(top + tall);
        }
        height = bottom.max(100.0);
    }
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}"><rect width="100%" height="100%" fill="{}"/>{body}</svg>"#,
        theme.back
    );
    let scale = wanted.scale;
    // Rasterizing keeps a core busy, so it stays off the threads that answer requests.
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        png(&svg, scale)
    })
    .await
    .map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The image could not be drawn"))?
}

fn image(bytes: Vec<u8>) -> Response {
    (
        [(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")],
        bytes,
    )
        .into_response()
}

async fn solo(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, _)): Path<(String, String)>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, Error> {
    let panel = pairs
        .iter()
        .find(|p| p.0 == "panelId" || p.0 == "viewPanel")
        .and_then(|p| p.1.trim_start_matches("panel-").parse().ok())
        .ok_or(Error::new(StatusCode::BAD_REQUEST, "Name a panel with panelId"))?;
    let wanted = Wanted::read(pairs, 1000, 500)?;
    Ok(image(render(&pool, &me, &uid, Some(panel), &wanted).await?))
}

async fn board(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, _)): Path<(String, String)>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, Error> {
    let wanted = Wanted::read(pairs, 1200, 800)?;
    Ok(image(render(&pool, &me, &uid, None, &wanted).await?))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::json;
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        access::testing::{root, viewer},
        frame::{Field, Values},
        sso,
    };

    async fn fetch(pool: &PgPool, role: &str, path: &str) -> (u16, Vec<u8>) {
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut claims = sso::tests::claims(role, now + 60);
        claims["email"] = json!(format!("{role}@example.com"));
        let ticket = sso::tests::sign(sso::tests::SECRET, &claims);
        let request = Request::get(path)
            .header(sso::HEADER, ticket)
            .body(Body::empty())
            .unwrap();
        let state = AppState {
            pool: pool.clone(),
            secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
        };
        let response = crate::app(state).oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 24).await.unwrap();
        (status, bytes.to_vec())
    }

    fn size(png: &[u8]) -> (u32, u32) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let number = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
        (number(16), number(20))
    }

    #[sqlx::test]
    async fn panels_and_dashboards_render_to_png(pool: PgPool) {
        let source = json!({ "name": "t", "uid": "t", "type": "testdata" });
        root(&pool, "POST", "/api/datasources", source).await;
        let panel = |id: u64, kind: &str, x: u64| {
            json!({ "id": id, "title": "<Load>", "type": kind, "datasource": { "uid": "t" },
                "gridPos": { "x": x, "y": 0, "w": 12, "h": 8 },
                "targets": [{ "refId": "A", "scenarioId": "random_walk" }] })
        };
        let board = json!({ "dashboard": { "uid": "d1", "title": "Board",
            "panels": [panel(1, "timeseries", 0), panel(2, "stat", 12)] } });
        root(&pool, "POST", "/api/dashboards/db", board).await;
        let solo = "/render/d-solo/d1/board?panelId=1&width=400&height=200&scale=2&theme=dark";
        let (status, image) = fetch(&pool, "superadmin", solo).await;
        assert_eq!((status, size(&image)), (200, (800, 400)));
        let (status, image) = fetch(&pool, "superadmin", "/render/d/d1/board?width=960").await;
        assert_eq!((status, size(&image)), (200, (960, 288)));
        for (path, expected) in [
            ("/render/d-solo/d1/board?panelId=9", 404),
            ("/render/d-solo/d1/board", 400),
            ("/render/d-solo/d1/board?panelId=1&width=99999", 400),
            ("/render/d-solo/d1/board?panelId=1&width=2000&height=2000&scale=3", 400),
            ("/render/d-solo/none/board?panelId=1", 404),
        ] {
            assert_eq!(fetch(&pool, "superadmin", path).await.0, expected, "{path}");
        }
        // Repeated panels and collapsed rows are laid out as on the page.
        let repeated = json!({ "dashboard": { "uid": "d2", "title": "Hosts",
            "templating": { "list": [{ "name": "host", "type": "custom", "query": "a,b,c,d,e", "multi": true,
                "includeAll": true, "current": { "value": ["$__all"] } }] },
            "panels": [
                { "id": 1, "type": "text", "title": "$host", "repeat": "host", "maxPerRow": 4,
                    "gridPos": { "x": 0, "y": 0, "w": 6, "h": 4 } },
                { "id": 2, "type": "row", "title": "More", "collapsed": true, "gridPos": { "x": 0, "y": 4, "w": 24, "h": 1 },
                    "panels": [panel(3, "stat", 0)] },
            ] } });
        root(&pool, "POST", "/api/dashboards/db", repeated).await;
        // Five copies take two lines of 4 units, then the closed row takes one.
        let (_, image) = fetch(&pool, "superadmin", "/render/d/d2/x?width=960").await;
        assert_eq!(size(&image), (960, 9 * ROW));
        let (_, image) = fetch(&pool, "superadmin", "/render/d/d2/x?width=960&row-1-0=open").await;
        assert_eq!(size(&image), (960, 17 * ROW));
        // A panel inside a closed row renders on its own.
        assert_eq!(fetch(&pool, "superadmin", "/render/d-solo/d2/x?panelId=3").await.0, 200);
        // A viewer of the org sees it, someone of another org does not.
        viewer(&pool).await;
        assert_eq!(fetch(&pool, "user", solo).await.0, 200);
        crate::access::testing::other_org(&pool).await;
        assert_eq!(fetch(&pool, "superadmin", solo).await.0, 404);
    }

    #[test]
    fn every_panel_kind_says_what_the_page_says() {
        let frame = |values: Vec<Option<f64>>, words: &str| Frame {
            logs: false,
            exemplar: false,
            instant_vector: false,
            name: "api".into(),
            fields: vec![
                Field::new(
                    "time",
                    Values::Time((0..values.len()).map(|i| Some(i as i64 * 60_000)).collect()),
                ),
                Field::new("line", Values::Text(vec![Some(words.to_owned()); values.len()])),
                Field::new("value", Values::Number(values)),
            ],
            notice: None,
            ref_id: "A".into(),
            channel: None,
        };
        let drawn = |kind: &str| {
            let json = json!({ "type": kind, "options": { "content": "Read me" }, "fieldConfig": { "defaults": {
                "decimals": 1, "thresholds": { "steps": [{ "color": "green", "value": null },
                    { "color": "red", "value": 80 }] } } } });
            let frames = vec![("A".to_owned(), frame(vec![Some(10.0), Some(90.0)], "error: disk"))];
            let picture = Picture {
                title: "T".into(),
                unit: "ms".into(),
                kind: kind.into(),
                options: Options::read(&json),
                json,
                series: series_of(&frames, 60_000, false, false),
                frames,
                range: (0, 120_000),
                page: String::new(),
                error: None,
                marks: vec![(60, "Alerting".into())],
            };
            let mut out = String::new();
            draw(&mut out, &picture, &LIGHT, (0.0, 0.0, 600.0, 300.0));
            assert!(!out.contains("No data") && !out.contains("NaN"), "{kind}: {out}");
            if ["heatmap", "state-timeline", "timeseries"].contains(&kind) {
                assert!(out.contains("class=\"state\""), "{kind}: {out}");
            }
            out
        };
        for (kind, said) in [
            ("stat", "90.0"),
            ("gauge", "at or above 80"),
            ("bargauge", "90.0"),
            ("piechart", "100.0%"),
            ("histogram", "<rect"),
            ("heatmap", "#2f9e8f"),
            ("state-timeline", "api"),
            ("logs", "error: disk"),
            ("table", "90.0"),
            ("text", "Read me"),
            ("timeseries", "<path"),
            ("barchart", "<rect"),
        ] {
            let out = drawn(kind);
            assert!(out.contains(said), "{kind} missing {said}: {out}");
        }
    }

    #[test]
    fn pictures_name_series_and_rows_as_the_page_does() {
        let column = |name: &str, v: f64| Field::new(name, Values::Number(vec![Some(v), Some(v + 1.0)]));
        let rows = Frame::new(
            "",
            vec![
                Field::new("town", Values::Text(vec![Some("Bogor".into()), Some("Depok".into())])),
                column("people", 11.0),
            ],
        );
        let named = |name: &str, ref_id: &str| (ref_id.to_owned(), Frame::new(name, vec![column("value", 1.0)]));
        let names = |frames: &[(String, Frame)], each| {
            let series = series_of(frames, 60_000, false, each);
            series.into_iter().map(|s| s.name).collect::<Vec<_>>()
        };
        assert_eq!(
            names(&[named("disk_a", "A"), named("net_a", "B")], false),
            ["disk_a", "net_a"]
        );
        assert_eq!(
            names(&[named("disk", "A"), named("disk", "B")], false),
            ["A: disk", "B: disk"]
        );
        for kind in ["stat", "gauge", "bargauge"] {
            let json = json!({ "type": kind,
                "options": { "reduceOptions": { "values": true, "fields": "/^people$/" } } });
            let frames = vec![("A".to_owned(), rows.clone())];
            let picture = Picture {
                title: "T".into(),
                unit: String::new(),
                kind: kind.into(),
                options: Options::read(&json),
                json,
                series: series_of(&frames, 60_000, false, true),
                frames,
                range: (0, 120_000),
                page: String::new(),
                error: None,
                marks: Vec::new(),
            };
            let mut out = String::new();
            draw(&mut out, &picture, &LIGHT, (0.0, 0.0, 600.0, 300.0));
            for said in ["Bogor", "Depok", ">11<", ">12<"] {
                assert!(out.contains(said), "{kind} missing {said}: {out}");
            }
        }
    }

    #[test]
    fn newer_kinds_are_drawn_from_the_page() {
        let number = |name: &str, v: &[f64]| Field::new(name, Values::Number(v.iter().copied().map(Some).collect()));
        let words =
            |name: &str, v: &[&str]| Field::new(name, Values::Text(v.iter().map(|v| Some((*v).to_owned())).collect()));
        let time = || Field::new("time", Values::Time(vec![Some(0), Some(60_000)]));
        let prices = vec![
            time(),
            number("open", &[1.0, 3.0]),
            number("high", &[4.0, 5.0]),
            number("low", &[0.0, 2.0]),
            number("close", &[3.0, 2.0]),
        ];
        let spans = vec![
            words("spanID", &["a", "b"]),
            words("parentSpanID", &["", "a"]),
            words("operationName", &["GET /x", "query"]),
            number("startTime", &[0.0, 1.0]),
            number("duration", &[5.0, 2.0]),
        ];
        for (kind, fields, said) in [
            ("candlestick", prices, "class=\"candle"),
            (
                "trend",
                vec![number("x", &[1.0, 2.0]), number("y", &[3.0, 4.0])],
                "class=\"line",
            ),
            (
                "xychart",
                vec![number("x", &[1.0, 2.0]), number("y", &[3.0, 4.0])],
                "class=\"mark",
            ),
            ("status-history", vec![time(), words("state", &["up", "down"])], "down"),
            ("traces", spans, "GET /x"),
            (
                "flamegraph",
                vec![
                    number("level", &[0.0, 1.0]),
                    words("label", &["total", "work"]),
                    number("value", &[10.0, 4.0]),
                    number("self", &[6.0, 4.0]),
                ],
                "class=\"block",
            ),
            (
                "nodeGraph",
                vec![words("source", &["a"]), words("target", &["b"])],
                "class=\"node",
            ),
            (
                "geomap",
                vec![number("latitude", &[1.0]), number("longitude", &[2.0])],
                "class=\"place",
            ),
        ] {
            let json = json!({ "type": kind });
            let frames = vec![("A".to_owned(), Frame::new("api", fields))];
            let html = panels::draw(&panels::Panel {
                page: &Default::default(),
                id: "p",
                title: "T",
                unit: "",
                json: &json,
                series: &[],
                frames: &frames,
                range: (0, 120_000),
            })
            .unwrap();
            let picture = Picture {
                title: "T".into(),
                unit: String::new(),
                kind: kind.into(),
                options: Options::read(&json),
                json,
                series: Vec::new(),
                frames,
                range: (0, 120_000),
                page: html,
                error: None,
                marks: vec![(1, "Alerting".into())],
            };
            let mut out = String::new();
            draw(&mut out, &picture, &LIGHT, (0.0, 0.0, 600.0, 300.0));
            assert!(out.contains(said) && !out.contains("NaN"), "{kind}: {out}");
            // Only the kinds that run along time carry the marks.
            let timed = ["candlestick", "status-history"].contains(&kind);
            assert_eq!(out.contains("class=\"state\""), timed, "{kind}: {out}");
            // The whole has to be a drawing that rasterizes.
            let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="600" height="300">{out}</svg>"#);
            assert!(png(&svg, 1).is_ok(), "{kind}: {out}");
        }
    }

    #[test]
    fn an_uploaded_drawing_turns_into_pixels_that_are_drawn() {
        let drawing = r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4" fill="#ff0000"/></svg>"##;
        let data = STANDARD.encode(rasterized(drawing).unwrap());
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="data:image/png;base64,{data}" width="8" height="8"/></svg>"#
        );
        let drawn = tiny_skia::Pixmap::decode_png(&png(&svg, 1).unwrap()).unwrap();
        let pixel = drawn.pixel(4, 4).unwrap();
        assert_eq!((pixel.red(), pixel.green()), (255, 0));
        let huge = drawing.replacen(r#"width="4" height="4""#, r#"width="9999" height="9999""#, 1);
        assert!(rasterized(&huge).is_none());
    }

    #[sqlx::test]
    async fn list_and_log_panels_are_drawn(pool: PgPool) {
        let source = json!({ "name": "t", "uid": "t", "type": "testdata" });
        root(&pool, "POST", "/api/datasources", source).await;
        for kind in [
            "alertlist",
            "annolist",
            "dashlist",
            "news",
            "logstable",
            "debug",
            "live",
        ] {
            let panel = json!({ "id": 1, "type": kind, "title": "P", "datasource": { "uid": "t" },
                "targets": [{ "refId": "A", "scenarioId": "random_walk" }],
                "gridPos": { "x": 0, "y": 0, "w": 24, "h": 8 } });
            let board = json!({ "dashboard": { "uid": "k", "title": "K", "panels": [panel] }, "overwrite": true });
            root(&pool, "POST", "/api/dashboards/db", board).await;
            let org: i64 = sqlx::query_scalar("SELECT org_id FROM dashboard WHERE uid = 'k'")
                .fetch_one(&pool)
                .await
                .unwrap();
            let me = Session {
                account_id: 0,
                email: String::new(),
                name: String::new(),
                is_admin: false,
                org_id: org,
                org_role: "Admin".into(),
            };
            let range = crate::data::query::Range { from: 0, to: 60_000 };
            let drawn = picture(&pool, &me, &panel, range).await;
            assert_eq!(drawn.error, None, "{kind}");
            let mut out = String::new();
            draw(&mut out, &drawn, &LIGHT, (0.0, 0.0, 600.0, 300.0));
            assert!(!out.contains("cannot draw"), "{kind}: {out}");
        }
    }

    #[test]
    fn a_drawing_cannot_read_files() {
        let holds = |href: &str| {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"><image href="{href}" width="9" height="9"/></svg>"#
            );
            parse(&svg).unwrap().root().has_children()
        };
        let dot = tiny_skia::Pixmap::new(1, 1).unwrap().encode_png().unwrap();
        let file = std::env::temp_dir().join(format!("zenith-href-{}.png", std::process::id()));
        std::fs::write(&file, &dot).unwrap();
        assert!(!holds(file.to_str().unwrap()));
        assert!(!holds("/etc/hosts"));
        assert!(!holds("https://example.com/a.png"));
        // A drawing inside a drawing could name files again.
        assert!(!holds("data:image/svg+xml;base64,PHN2Zy8+"));
        assert!(holds(&format!("data:image/png;base64,{}", STANDARD.encode(&dot))));
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn text_is_drawn_with_the_bundled_font() {
        let svg = |words: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="40"><text x="4" y="30" font-family="DejaVu Sans" font-size="24">{words}</text></svg>"#
            )
        };
        assert_ne!(png(&svg("Zenith"), 1).unwrap(), png(&svg(""), 1).unwrap());
        assert_eq!(escape("<a & \"b\">\u{1}"), "&lt;a &amp; &quot;b&quot;&gt;");
    }
}
