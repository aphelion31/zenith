//! Open, high, low and close per moment, with volume below. A rising candle is hollow and a
//! falling one filled, so direction never rests on colour.
//! Dependencies: plot. Main: `draw`. Side effects: None.

use askama::Template as _;
use serde_json::Value;

use super::{
    Panel,
    plot::{Plot, numbers, tint},
};
use crate::{
    frame::{Frame, Values},
    ui::{
        chart::{Chart, Event, Kind, Overlay, Period, Series},
        options::Options,
    },
};

const MAX_CANDLES: usize = 150;

struct Candle {
    /// Milliseconds.
    t: i64,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: Option<f64>,
}

/// The column a part is read from: the configured name, else a usual one.
fn column(frame: &Frame, options: &Value, part: &str, usual: &[&str]) -> Option<Vec<Option<f64>>> {
    let chosen = options["fields"][part].as_str().filter(|n| !n.is_empty());
    let field = frame.fields.iter().find(|f| match chosen {
        Some(name) => f.name == name,
        None => usual.iter().any(|u| f.name.eq_ignore_ascii_case(u)),
    })?;
    numbers(field)
}

/// The number columns that are no part of a candle, as (name, value per drawn period).
fn extras(frames: &[(String, Frame)], options: &Value, candles: &[Candle]) -> Vec<(String, Vec<Option<f64>>)> {
    let parts = [
        "open", "o", "high", "h", "max", "low", "l", "min", "close", "c", "volume", "v",
    ];
    let chosen: Vec<&str> = options["fields"]
        .as_object()
        .into_iter()
        .flat_map(|map| map.values().filter_map(Value::as_str))
        .collect();
    let mut out = Vec::new();
    for (_, frame) in frames {
        let Some(times) = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(t) => Some(t),
            _ => None,
        }) else {
            continue;
        };
        for field in &frame.fields {
            let used =
                chosen.contains(&field.name.as_str()) || parts.iter().any(|p| field.name.eq_ignore_ascii_case(p));
            let Some(values) = numbers(field).filter(|_| !used) else {
                continue;
            };
            let at: std::collections::HashMap<i64, f64> = times
                .iter()
                .zip(values)
                .filter_map(|(t, v)| Some(((*t)?, v?)))
                .collect();
            out.push((
                field.name.clone(),
                candles.iter().map(|c| at.get(&c.t).copied()).collect(),
            ));
            if out.len() == 4 {
                return out;
            }
        }
    }
    out
}

/// The latest periods, and whether older ones were left out.
fn candles(frames: &[(String, Frame)], options: &Value) -> (Vec<Candle>, bool) {
    for (_, frame) in frames {
        let Some(times) = frame.fields.iter().find_map(|f| match &f.values {
            Values::Time(t) => Some(t),
            _ => None,
        }) else {
            continue;
        };
        let open = column(frame, options, "open", &["open", "o"]);
        let high = column(frame, options, "high", &["high", "h", "max"]);
        let low = column(frame, options, "low", &["low", "l", "min"]);
        let Some(close) = column(frame, options, "close", &["close", "c"]) else {
            continue;
        };
        let volume = column(frame, options, "volume", &["volume", "v"]);
        let get =
            |column: &Option<Vec<Option<f64>>>, i: usize| column.as_ref().and_then(|c| c.get(i).copied().flatten());
        let mut before = None;
        let mut out: Vec<Candle> = times
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let (t, close) = ((*t)?, close.get(i).copied().flatten()?);
                // Without an open column a period starts where the one before it ended.
                let open = get(&open, i).or(before).unwrap_or(close);
                before = Some(close);
                Some(Candle {
                    t,
                    open,
                    close,
                    high: get(&high, i).unwrap_or(open.max(close)),
                    low: get(&low, i).unwrap_or(open.min(close)),
                    volume: get(&volume, i),
                })
            })
            .collect();
        out.sort_by_key(|c| c.t);
        let older = out.len().saturating_sub(MAX_CANDLES);
        out.drain(..older);
        return (out, older > 0);
    }
    (Vec::new(), false)
}

/// The moments of the candles that are drawn, in milliseconds.
pub(in crate::ui) fn times(frames: &[(String, Frame)], json: &Value) -> Vec<i64> {
    candles(frames, &json["options"]).0.iter().map(|c| c.t).collect()
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let mut written = Options::read(panel.json).with(panel.frames, panel.page.root.as_deref());
    let options = &panel.json["options"];
    let (candles, cut) = candles(panel.frames, options);
    let mode = options["mode"].as_str().unwrap_or("candles+volume");
    let prices = mode != "volume";
    let volume = mode != "candles" && candles.iter().any(|c| c.volume.is_some_and(|v| v > 0.0));
    if candles.is_empty() || !(prices || volume) {
        let plot = Plot {
            id: panel.id.to_owned(),
            title: panel.title.to_owned(),
            note: "No close column, or no volume, to draw".into(),
            ..Plot::default()
        };
        return plot.render();
    }
    let close_to_close = options["colorStrategy"] == "close-close";
    let mut before = None;
    let periods = candles
        .iter()
        .map(|c| {
            let from = if close_to_close {
                before.unwrap_or(c.open)
            } else {
                c.open
            };
            before = Some(c.close);
            let (way, chosen) = if c.close >= from {
                ("up", "up")
            } else {
                ("down", "down")
            };
            // A period that ends where it started can have a colour of its own.
            let flat = Some(tint(&options["colors"]["flat"])).filter(|t| c.close == from && !t.is_empty());
            Period {
                t: c.t / 1000,
                class: format!(
                    "candle {way}{}",
                    flat.unwrap_or_else(|| tint(&options["colors"][chosen]))
                ),
                open: c.open,
                high: c.high,
                low: c.low,
                close: c.close,
                volume: c.volume,
            }
        })
        .collect();
    // The other number columns are series of an ordinary chart over time.
    let series = if options["includeAllFields"] == true && prices {
        extras(panel.frames, options, &candles)
    } else {
        Vec::new()
    };
    let mut series: Vec<Series> = series
        .into_iter()
        .map(|(name, values)| Series {
            row_of: None,
            name,
            points: candles.iter().map(|c| c.t / 1000).zip(values).collect(),
        })
        .collect();
    super::transformed(panel.json, &mut series);
    written.style.overlay = Some(Overlay {
        periods,
        bars: options["candleStyle"] == "ohlcbars",
        prices,
        volume,
    });
    let unit = match prices {
        true => panel.unit,
        false => {
            written.unit.clear();
            ""
        }
    };
    let events: Vec<Event> = panel.json["__events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some(Event {
                from: e[0].as_i64()?,
                to: e[1].as_i64(),
                text: e[2].as_str()?.to_owned(),
                panel: 0,
                level: "",
                filter: None,
            })
        })
        .collect();
    let mut html = Chart {
        id: panel.id.into(),
        title: panel.title.into(),
        unit: unit.into(),
        kind: Kind::Line,
        series,
        options: written,
    }
    .render_with(&events)?;
    html.push_str(r#"<p class="muted">Hollow rose, filled fell.</p>"#);
    if cut {
        html.push_str(r#"<p class="muted">Only the latest 150 periods are drawn.</p>"#);
    }
    Ok(html)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        frame::Field,
        ui::panels::xychart::tests::{column, drawn},
    };

    fn fields() -> Vec<Field> {
        vec![
            Field::new("time", Values::Time(vec![Some(0), Some(60_000)])),
            column("open", &[10.0, 14.0]),
            column("high", &[15.0, 16.0]),
            column("low", &[9.0, 11.0]),
            column("close", &[14.0, 12.0]),
            column("volume", &[5.0, 10.0]),
        ]
    }

    #[test]
    fn rising_is_hollow_falling_filled_and_every_period_is_in_the_table() {
        let html = drawn(draw, json!({}), fields());
        assert_eq!(html.matches("<rect class=\"candle up\"").count(), 1);
        assert_eq!(html.matches("<rect class=\"candle down\"").count(), 1);
        assert_eq!(html.matches(" volume\"").count(), 2);
        assert!(
            html.contains("<td>14</td><td>16</td><td>11</td><td>12</td><td>10</td>"),
            "{html}"
        );
        let html = drawn(draw, json!({ "candleStyle": "ohlcbars", "mode": "candles" }), fields());
        assert!(!html.contains("<rect class=\"candle") && html.matches("<line class=\"candle").count() == 6);
        let renamed = json!({ "fields": { "close": "low", "open": "high" } });
        assert!(drawn(draw, renamed, fields()).contains("<td>15</td><td>15</td><td>9</td><td>9</td>"));
        assert!(drawn(draw, json!({}), vec![column("x", &[1.0])]).contains("No close column"));
        let mut with_average = fields();
        with_average.push(column("average", &[12.0, 13.0]));
        let options = json!({ "includeAllFields": true, "colors": { "up": "blue", "down": "orange" } });
        let html = drawn(draw, options, with_average);
        assert!(
            html.contains("candle up tint-1") && html.contains("candle down tint-warn"),
            "{html}"
        );
        assert!(
            html.contains(">average</li>") && html.contains("<td>12</td></tr>"),
            "{html}"
        );
        let long = vec![
            Field::new("time", Values::Time((0..151).map(|i| Some(i * 60_000)).collect())),
            column("close", &[1.0; 151]),
        ];
        assert!(drawn(draw, json!({}), long).contains("latest 150 periods"));
    }
}
