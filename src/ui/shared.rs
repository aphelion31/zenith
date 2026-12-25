//! The options that several panel kinds share: legend, tooltip, axis and what is hidden. Read
//! them here, so that every kind gives them the same meaning. The editor boxes for them are the
//! `LEGEND`, `TOOLTIP` and `AXIS` lists of `panels::fields`.
//! Dependencies: serde_json, options. Main: `Legend`, `Tooltip`, `Axis`, `Hide`. Side effects:
//! None.

use serde_json::Value;

use super::{chart::Event, options};

/// Pixels one letter and one line of a tooltip take, to turn its largest size into text.
const LETTER: u64 = 7;
const LINE: u64 = 16;

/// `options.legend` of a panel.
#[derive(Clone, Default)]
pub struct Legend {
    pub hidden: bool,
    pub table: bool,
    pub right: bool,
    /// Reducers shown next to each name.
    pub calcs: Vec<String>,
    /// Most entries listed.
    pub limit: Option<usize>,
    /// `Name`, or the reducer the entries are ordered by.
    pub sort_by: String,
    pub descending: bool,
    /// The class for names that do not fit: `ellipsis`, `wrap` or none.
    pub overflow: &'static str,
    /// Pixels of a legend on the right.
    pub width: Option<u32>,
}

impl Legend {
    pub fn read(panel: &Value) -> Self {
        let legend = &panel["options"]["legend"];
        Self {
            hidden: legend["showLegend"] == false || legend["isVisible"] == false || legend["displayMode"] == "hidden",
            table: legend["displayMode"] == "table" || legend["asTable"] == true,
            right: legend["placement"] == "right",
            calcs: legend["calcs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c.as_str().map(str::to_owned))
                .collect(),
            limit: legend["limit"]
                .as_u64()
                .filter(|n| *n > 0)
                .map(|n| n.min(1000) as usize),
            sort_by: legend["sortBy"].as_str().unwrap_or_default().to_owned(),
            descending: legend["sortDesc"] == true,
            overflow: match legend["overflow"].as_str() {
                Some("ellipsis") => "ellipsis",
                Some("wrap") => "wrap",
                _ => "",
            },
            width: legend["width"]
                .as_u64()
                .filter(|w| *w > 0)
                .map(|w| w.clamp(40, 2000) as u32),
        }
    }

    /// Orders and limits the entries, and says how many were left out. `name` and `values` give
    /// what an entry is called and the readings its reducers are taken from.
    pub fn arrange<T>(
        &self,
        entries: &mut Vec<T>,
        name: impl Fn(&T) -> String,
        values: impl Fn(&T) -> Vec<Option<f64>>,
    ) -> usize {
        // The column is named as shown, such as `Max` or `Last *`.
        let wanted = self.sort_by.trim_end_matches([' ', '*']).to_lowercase();
        if wanted == "name" {
            entries.sort_by_key(|e| name(e).to_lowercase());
        } else if !wanted.is_empty() {
            let calc = match wanted.as_str() {
                "last" | "latest" => "last",
                "first" => "first",
                "min" | "lowest" => "min",
                "max" | "highest" => "max",
                "mean" | "average" => "mean",
                "total" | "sum" => "sum",
                "change" | "difference" => "diff",
                other => other,
            };
            entries.sort_by_key(|e| {
                // Missing readings come first going up.
                let value = options::reduce(calc, &values(e)).unwrap_or(f64::NEG_INFINITY);
                // The bits of a float in its total order.
                let bits = value.to_bits() as i64;
                bits ^ (((bits >> 63) as u64) >> 1) as i64
            });
        }
        if self.descending && !wanted.is_empty() {
            entries.reverse();
        }
        let left_out = self.limit.map_or(0, |most| entries.len().saturating_sub(most));
        entries.truncate(entries.len() - left_out);
        left_out
    }
}

/// `options.tooltip` of a panel.
#[derive(Clone, Default)]
pub struct Tooltip {
    pub off: bool,
    /// One series at a time rather than all of them.
    pub single: bool,
    /// By value: `Some(true)` puts the highest first.
    pub descending: Option<bool>,
    pub hide_zeros: bool,
    pub max_width: Option<u64>,
    pub max_height: Option<u64>,
}

impl Tooltip {
    pub fn read(panel: &Value) -> Self {
        let tooltip = &panel["options"]["tooltip"];
        let size = |key: &str| tooltip[key].as_u64().filter(|n| *n > 0);
        Self {
            off: tooltip["mode"] == "none",
            single: tooltip["mode"] == "single",
            descending: match tooltip["sort"].as_str() {
                Some("asc") => Some(false),
                Some("desc") => Some(true),
                _ => None,
            },
            hide_zeros: tooltip["hideZeros"] == true,
            max_width: size("maxWidth"),
            max_height: size("maxHeight"),
        }
    }

    /// Leaves out zeros if asked and orders the rows, each a value with what is said of it.
    pub fn arrange(&self, rows: &mut Vec<(Option<f64>, String)>) {
        if self.hide_zeros {
            rows.retain(|row| row.0 != Some(0.0));
        }
        if let Some(descending) = self.descending {
            rows.sort_by(|a, b| {
                let by =
                    a.0.unwrap_or(f64::NEG_INFINITY)
                        .total_cmp(&b.0.unwrap_or(f64::NEG_INFINITY));
                if descending { by.reverse() } else { by }
            });
        }
    }

    /// The text of a tooltip within its largest size: long lines wrap, what is too much is
    /// counted.
    pub fn fit(&self, text: &str) -> String {
        let wide = self.max_width.map_or(usize::MAX, |w| (w / LETTER).max(8) as usize);
        let mut lines = Vec::new();
        for line in text.lines() {
            let letters: Vec<char> = line.chars().collect();
            lines.extend(letters.chunks(wide).map(|part| part.iter().collect::<String>()));
        }
        let tall = self.max_height.map_or(usize::MAX, |h| (h / LINE).max(2) as usize);
        if lines.len() > tall {
            let more = lines.len() - (tall - 1);
            lines.truncate(tall - 1);
            lines.push(format!("+{more}"));
        }
        lines.join("\n")
    }
}

/// The axis settings of `fieldConfig.defaults.custom`. The scale itself is `Style::scale`.
#[derive(Clone, Default)]
pub struct Axis {
    pub hidden: bool,
    pub right: bool,
    pub label: String,
    pub soft_min: Option<f64>,
    pub soft_max: Option<f64>,
    pub centered_zero: bool,
    /// A line along the axis.
    pub border: bool,
    /// The labels take the colour of the series.
    pub colored: bool,
    /// Lines across the plot at the ticks, `None` when the panel leaves it open.
    pub grid: Option<bool>,
    /// Pixels the axis takes.
    pub width: Option<u32>,
}

impl Axis {
    pub fn read(panel: &Value) -> Self {
        let custom = &panel["fieldConfig"]["defaults"]["custom"];
        Self {
            hidden: custom["axisPlacement"] == "hidden",
            right: custom["axisPlacement"] == "right",
            label: custom["axisLabel"].as_str().unwrap_or_default().to_owned(),
            soft_min: custom["axisSoftMin"].as_f64(),
            soft_max: custom["axisSoftMax"].as_f64(),
            centered_zero: custom["axisCenteredZero"] == true,
            border: custom["axisBorderShow"] == true,
            colored: custom["axisColorMode"] == "series",
            grid: custom["axisGridShow"].as_bool(),
            width: custom["axisWidth"]
                .as_u64()
                .filter(|w| *w > 0)
                .map(|w| w.clamp(10, 600) as u32),
        }
    }
}

/// `fieldConfig.defaults.custom.hideFrom`: where a field is left out.
#[derive(Clone, Copy, Default)]
pub struct Hide {
    pub legend: bool,
    pub tooltip: bool,
    pub viz: bool,
}

impl Hide {
    pub fn read(panel: &Value) -> Self {
        let hide = &panel["fieldConfig"]["defaults"]["custom"]["hideFrom"];
        Self {
            legend: hide["legend"] == true,
            tooltip: hide["tooltip"] == true,
            viz: hide["viz"] == true,
        }
    }
}

/// `options.annotations` of a panel: how events are marked on its time axis.
#[derive(Clone, Default)]
pub struct Annotations {
    /// Pixels of the line at the start of an event, 0 draws none.
    width: Option<f64>,
    /// Opacity of the band an event with an end covers, 0 draws none.
    opacity: Option<f64>,
    /// Bars in lanes under the drawing instead of marks across it.
    lanes: bool,
    /// Moments close together become one span.
    cluster: bool,
}

/// One mark: everything in percent of the plot.
pub struct Note {
    pub x: String,
    pub width: Option<String>,
    pub text: String,
    pub level: &'static str,
    pub line: Option<f64>,
    pub band: Option<f64>,
    /// How far above the bottom edge a bar in a lane sits, in pixels.
    pub lane: Option<usize>,
}

/// Moments nearer than this share of the plot are one cluster, and lanes repeat after this many.
const CLUSTER: f64 = 2.0;
const LANES: usize = 4;

impl Annotations {
    pub fn read(panel: &Value) -> Self {
        let set = &panel["options"]["annotations"];
        Self {
            width: set["lines"]["width"].as_f64().map(|w| w.clamp(0.0, 10.0)),
            opacity: set["regions"]["opacity"].as_f64().map(|o| o.clamp(0.0, 1.0)),
            lanes: set["multiLane"] == true,
            cluster: set["clustering"].as_f64().is_some_and(|c| c > 0.0),
        }
    }

    /// Places the events that fall within `first..=last`, in Unix seconds.
    pub fn place(&self, events: &[Event], first: i64, last: i64) -> Vec<Note> {
        if first >= last {
            return Vec::new();
        }
        let at = |t: i64| (t.clamp(first, last) - first) as f64 / (last - first) as f64 * 100.0;
        let mut found: Vec<(f64, Option<f64>, String, &'static str)> = events
            .iter()
            .filter(|e| e.from <= last && e.to.unwrap_or(e.from) >= first)
            .map(|e| (at(e.from), e.to.map(at), e.text.clone(), e.level))
            .collect();
        if self.cluster {
            found.sort_by(|a, b| a.0.total_cmp(&b.0));
            let (moments, mut spans): (Vec<_>, Vec<_>) = found.into_iter().partition(|f| f.1.is_none());
            let mut joined: Vec<(f64, Option<f64>, String, &'static str)> = Vec::new();
            for next in moments {
                match joined.last_mut() {
                    Some(last) if next.0 - last.1.unwrap_or(last.0) < CLUSTER => {
                        last.1 = Some(next.0);
                        last.2 = format!("{}\n{}", last.2, next.2);
                    }
                    _ => joined.push(next),
                }
            }
            spans.append(&mut joined);
            found = spans;
        }
        let pct = |v: f64| format!("{v:.2}%");
        found
            .into_iter()
            .enumerate()
            .map(|(i, (from, to, text, level))| Note {
                x: pct(from),
                width: to.map(|to| pct((to - from).max(0.0))),
                text,
                level,
                line: self.width,
                band: self.opacity,
                lane: self.lanes.then(|| (i % LANES + 1) * 6),
            })
            .collect()
    }
}

/// The time zones `options.timezone` asks the time axis to be written in, besides the reader's.
pub fn zones(panel: &Value) -> Vec<chrono_tz::Tz> {
    let asked = &panel["options"]["timezone"];
    asked
        .as_array()
        .into_iter()
        .flatten()
        .chain(asked.is_string().then_some(asked))
        .filter_map(|zone| match zone.as_str()? {
            "utc" => Some(chrono_tz::Tz::UTC),
            name => name.parse().ok(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_legend_is_ordered_and_limited_and_a_tooltip_fits_its_box() {
        let legend = Legend::read(&json!({ "options": { "legend": {
            "sortBy": "Max", "sortDesc": true, "limit": 2, "asTable": true } } }));
        assert!(legend.table && !legend.hidden);
        let mut entries = vec![("a", 1.0), ("b", -3.0), ("c", 7.0)];
        let left_out = legend.arrange(&mut entries, |e| e.0.into(), |e| vec![Some(e.1)]);
        assert_eq!((left_out, entries), (1, vec![("c", 7.0), ("a", 1.0)]));
        assert!(Legend::read(&json!({ "options": { "legend": { "isVisible": false } } })).hidden);

        let tooltip = Tooltip::read(&json!({ "options": { "tooltip": {
            "sort": "asc", "hideZeros": true, "maxWidth": 70, "maxHeight": 48 } } }));
        let mut rows = vec![
            (Some(5.0), "five".into()),
            (Some(0.0), "zero".into()),
            (Some(-1.0), "less".into()),
        ];
        tooltip.arrange(&mut rows);
        assert_eq!(rows.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), ["less", "five"]);
        assert_eq!(tooltip.fit("abcdefghijkl\nb\nc"), "abcdefghij\nkl\n+2");
        assert_eq!(Tooltip::default().fit("a\nb"), "a\nb");
    }
}
