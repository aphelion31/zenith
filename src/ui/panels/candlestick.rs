//! Open, high, low and close per moment, with volume below. A rising candle is hollow and a
//! falling one filled, so direction never rests on colour.
//! Dependencies: plot. Main: `draw`. Side effects: None.

use std::fmt::Write as _;

use askama::Template as _;
use serde_json::Value;

use super::plot::tint;
use super::{
    Panel, pct,
    plot::{Plot, Scale, Shape, Tick, numbers},
};
use crate::ui::shared::Tooltip;
use crate::{
    frame::{Frame, Values},
    ui::{
        chart::{Event, clock, number},
        options::Options,
        shared::Annotations,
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
    let written = Options::read(panel.json);
    let options = &panel.json["options"];
    let (candles, cut) = candles(panel.frames, options);
    let mut plot = Plot {
        id: panel.id.to_owned(),
        title: panel.title.to_owned(),
        unit: panel.unit.to_owned(),
        ..Plot::default()
    };
    let mode = options["mode"].as_str().unwrap_or("candles+volume");
    let prices = mode != "volume";
    let top = candles.iter().filter_map(|c| c.volume).fold(0.0, f64::max);
    let volume = mode != "candles" && top > 0.0;
    let others = if options["includeAllFields"] == true && prices {
        extras(panel.frames, options, &candles)
    } else {
        Vec::new()
    };
    let scale = if prices {
        let lines = others.iter().flat_map(|o| o.1.iter().flatten().copied());
        Scale::bounded(candles.iter().flat_map(|c| [c.low, c.high]).chain(lines), panel.json)
    } else {
        Scale::of(candles.iter().filter_map(|c| c.volume).chain([0.0]))
    };
    let Some(scale) = scale.filter(|_| prices || volume) else {
        plot.note = "No close column, or no volume, to draw".into();
        return plot.render();
    };
    // Prices carry the unit of the panel, a volume is a plain count.
    match prices {
        true => plot.y_axis(&scale, &|v| written.number(v)),
        false => plot.y_axis(&scale, &number),
    }
    let slot = 100.0 / candles.len() as f64;
    let bars = options["candleStyle"] == "ohlcbars";
    let close_to_close = options["colorStrategy"] == "close-close";
    let mut before = None;
    let y = |v: f64| 100.0 - scale.at(v);
    for (i, c) in candles.iter().enumerate() {
        let up = if close_to_close {
            c.close >= before.unwrap_or(c.open)
        } else {
            c.close >= c.open
        };
        before = Some(c.close);
        let direction = if up {
            format!("candle up{}", tint(&options["colors"]["up"]))
        } else {
            format!("candle down{}", tint(&options["colors"]["down"]))
        };
        let (left, middle) = (i as f64 * slot, (i as f64 + 0.5) * slot);
        if let Some(v) = c.volume.filter(|v| volume && *v > 0.0) {
            // Under the candles volume keeps to the bottom fifth.
            let height = if prices { v / top * 20.0 } else { scale.at(v) };
            plot.boxes.push(Shape {
                class: format!("{direction} volume"),
                x: pct(left + slot * 0.2),
                y: pct(100.0 - height),
                width: pct(slot * 0.6),
                height: pct(height),
            });
        }
        if !prices {
            continue;
        }
        let mut line = |x1: f64, y1: f64, x2: f64, y2: f64| {
            plot.segments
                .push((direction.clone(), pct(x1), pct(y1), pct(x2), pct(y2)));
        };
        if bars {
            line(middle, y(c.high), middle, y(c.low));
            line(left + slot * 0.2, y(c.open), middle, y(c.open));
            line(middle, y(c.close), left + slot * 0.8, y(c.close));
            continue;
        }
        // Two wicks, so none shows through a hollow body.
        line(middle, y(c.high), middle, y(c.open.max(c.close)));
        line(middle, y(c.open.min(c.close)), middle, y(c.low));
        plot.boxes.push(Shape {
            class: direction.clone(),
            x: pct(left + slot * 0.2),
            y: pct(y(c.open.max(c.close))),
            width: pct(slot * 0.6),
            height: pct((y(c.open.min(c.close)) - y(c.open.max(c.close))).max(0.5)),
        });
    }
    for (n, (name, values)) in others.iter().enumerate() {
        let mut path = String::new();
        let mut pen = false;
        for (i, v) in values.iter().enumerate() {
            let Some(v) = v else {
                pen = false;
                continue;
            };
            let command = if pen { 'L' } else { 'M' };
            let _ = write!(
                path,
                "{command}{:.1} {:.1}",
                (i as f64 + 0.5) * slot * 10.0,
                y(*v) * 10.0
            );
            pen = true;
        }
        plot.paths.push((n % 4, path));
        plot.legend
            .push((n % 4, written.field(name, "number", "").title(name), Vec::new()));
    }
    let dated = candles.first().map(|c| c.t / 86_400_000) != candles.last().map(|c| c.t / 86_400_000);
    let mut ticks = vec![(0, "start"), (candles.len() / 2, "middle"), (candles.len() - 1, "end")];
    ticks.dedup_by_key(|t| t.0);
    plot.x = ticks
        .into_iter()
        .map(|(i, anchor)| Tick {
            at: pct((i as f64 + 0.5) * slot),
            label: clock(candles[i].t / 1000, dated),
            anchor,
        })
        .collect();
    let tooltip = Tooltip::read(panel.json);
    plot.hovers = candles
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut rows: Vec<(Option<f64>, String)> = [
                ("Open", Some(c.open)),
                ("High", Some(c.high)),
                ("Low", Some(c.low)),
                ("Close", Some(c.close)),
                ("Volume", c.volume),
            ]
            .into_iter()
            .filter_map(|(name, v)| {
                let written = if name == "Volume" {
                    number(v?)
                } else {
                    written.number(v?)
                };
                Some((v, format!("{name}: {written}")))
            })
            .collect();
            tooltip.arrange(&mut rows);
            let lines: Vec<String> = rows.into_iter().map(|row| row.1).collect();
            let text = format!("{} UTC\n{}", clock(c.t / 1000, true), lines.join("\n"));
            (pct(i as f64 * slot), pct(slot), tooltip.fit(&text))
        })
        .collect();
    plot.desc = format!("{} periods. The data table lists each one.", candles.len());
    plot.note = "Times in UTC. Hollow rose, filled fell.".into();
    if cut {
        plot.note.push_str(" Only the latest 150 periods are drawn.");
    }
    plot.heads = ["Time", "Open", "High", "Low", "Close", "Volume"]
        .map(str::to_owned)
        .into();
    plot.heads.extend(others.iter().map(|o| o.0.clone()));
    plot.rows = candles
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut row = vec![clock(c.t / 1000, true)];
            row.extend([c.open, c.high, c.low, c.close].map(|v| written.number(v)));
            row.push(c.volume.map_or_else(|| "No data".into(), number));
            row.extend(others.iter().map(|o| o.1[i].map_or_else(|| "No data".into(), number)));
            row
        })
        .collect();
    let values: Vec<Vec<Option<f64>>> = others.iter().map(|o| o.1.clone()).collect();
    plot.shared(panel.json, &values);
    // Candles sit in equal slots, so the ends of the axis are half a step beyond the first and last.
    if let (Some(first), Some(last)) = (candles.first(), candles.last()) {
        let half = (last.t - first.t) / (2 * 1000 * (candles.len() as i64 - 1).max(1));
        let marks: Vec<Event> = panel.json["__events"]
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
        let annotations = Annotations::read(panel.json);
        plot.events = annotations.place(&marks, first.t / 1000 - half, last.t / 1000 + half);
    }
    plot.render()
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
