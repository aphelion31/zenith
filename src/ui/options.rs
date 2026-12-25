//! What a panel says about its numbers: the reducer, thresholds, value mappings and bounds.
//! Dependencies: serde_json, regex. Main: `Options::read`. Side effects: None.

use crate::data::{matchers, reducers};
use std::borrow::Cow;

use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use super::{
    dashboards::encode,
    links,
    shared::{self, Annotations, Axis, Hide, Legend, Tooltip},
    units,
};
use crate::frame::{Frame, Values};

/// Most data links shown for one value, and most text fields a panel reads.
const MAX_LINKS: usize = 5;
const MAX_TEXTS: usize = 50;

/// How urgent a value is. Always shown with words too, never by colour alone.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Level {
    #[default]
    Plain,
    Ok,
    Warn,
    Bad,
}

impl Level {
    pub fn class(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Ok => "level-ok",
            Self::Warn => "level-warn",
            Self::Bad => "level-bad",
        }
    }

    /// Dashboard JSON names colours, Zenith reads them as urgency.
    pub fn of(color: &str, fallback: Self) -> Self {
        let color = color.to_ascii_lowercase();
        let has = |part: &str| color.contains(part);
        if has("red") {
            Self::Bad
        } else if has("orange") || has("yellow") {
            Self::Warn
        } else if has("green") {
            Self::Ok
        } else if has("blue") || has("purple") || has("text") || has("transparent") {
            Self::Plain
        } else {
            fallback
        }
    }
}

#[derive(Clone, Debug)]
pub struct Step {
    /// `None` is the base step, below every other one.
    pub from: Option<f64>,
    pub level: Level,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Draw {
    #[default]
    Line,
    Bars,
    Points,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Interpolation {
    #[default]
    Linear,
    Smooth,
    StepBefore,
    StepAfter,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Stack {
    #[default]
    None,
    Normal,
    Percent,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Scale {
    #[default]
    Linear,
    /// Base of the logarithm.
    Log(f64),
    /// Base, and how far from zero the scale stays linear.
    SymLog(f64, f64),
}

/// How a chart over time is drawn.
#[derive(Clone, Default)]
pub struct Style {
    pub annotations: Annotations,
    /// Zones the time axis is also written in.
    pub zones: Vec<chrono_tz::Tz>,
    /// The drawing is not walked with the arrow keys.
    pub no_keys: bool,
    /// A chart over time with time running down.
    pub vertical: bool,
    /// The column along the bottom, when a chart is over a number rather than time.
    pub along: Option<String>,
    /// Candles drawn under the series.
    pub overlay: Option<super::chart::Overlay>,
    /// The chosen time range in Unix seconds, which the time axis covers from end to end.
    pub range: Option<(i64, i64)>,
    pub draw: Draw,
    pub interpolation: Interpolation,
    pub stack: Stack,
    pub scale: Scale,
    /// Opacity of the area under a line or inside a bar, 0 to 100.
    pub fill: u8,
    pub width: Option<f64>,
    /// Pixels of the values written on bars.
    pub value_px: Option<u64>,
    pub dash: Option<String>,
    /// Classes of the colours asked for instead of the series colour.
    pub line_color: Option<&'static str>,
    pub fill_color: Option<&'static str>,
    pub point_color: Option<&'static str>,
    /// Which mark, else one per series.
    pub point_symbol: Option<usize>,
    /// Values written at the points.
    pub point_values: bool,
    /// Widest a bar gets, in pixels.
    pub bar_max_width: Option<f64>,
    /// Series stack on those of the same group only.
    pub stack_group: String,
    /// The field the area of a line reaches down to.
    pub fill_below_to: String,
    /// Milliseconds between readings past which the line breaks.
    pub insert_nulls: Option<i64>,
    /// Marks on every point: `None` decides by the number of points.
    pub points: Option<bool>,
    pub point_size: Option<f64>,
    /// Join the line over missing values.
    pub span_gaps: bool,
    /// The options shared with other kinds.
    pub axis: Axis,
    pub legend: Legend,
    pub tooltip: Tooltip,
    pub hide: Hide,
    pub threshold_area: bool,
    /// Share of a slot that a group of bars takes, and of its place that each bar fills.
    pub group_width: f64,
    pub bar_width: f64,
    /// Degrees the category names under bars are turned.
    pub turn: i32,
    /// Longest name under a bar, the least room between two, and the roundness of bars.
    pub label_length: Option<usize>,
    pub label_spacing: Option<usize>,
    pub bar_radius: f64,
    /// The whole slot under the pointer is marked.
    pub full_highlight: bool,
    /// `negative-Y`, `constant` or empty.
    pub transform: &'static str,
    /// Where bars sit around their time: before it (-1), on it (0) or after it (1).
    pub bar_alignment: f64,
    /// The area under a line fades out.
    pub fade: bool,
    /// Line and area take the colours of the thresholds.
    pub graded: bool,
}

impl Style {
    pub(super) fn read(panel: &Value) -> Self {
        let custom = &panel["fieldConfig"]["defaults"]["custom"];
        let word = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let distribution = &custom["scaleDistribution"];
        let base = distribution["log"].as_f64().filter(|b| *b > 1.0).unwrap_or(10.0);
        Self {
            draw: match word(&custom["drawStyle"]).as_str() {
                "bars" => Draw::Bars,
                "points" => Draw::Points,
                _ => Draw::Line,
            },
            interpolation: match word(&custom["lineInterpolation"]).as_str() {
                "smooth" => Interpolation::Smooth,
                "stepBefore" => Interpolation::StepBefore,
                "stepAfter" => Interpolation::StepAfter,
                _ => Interpolation::Linear,
            },
            stack: match word(&custom["stacking"]["mode"]).as_str() {
                "normal" => Stack::Normal,
                "percent" => Stack::Percent,
                _ => Stack::None,
            },
            scale: match word(&distribution["type"]).as_str() {
                "log" => Scale::Log(base),
                "symlog" => Scale::SymLog(
                    base,
                    distribution["linearThreshold"]
                        .as_f64()
                        .filter(|t| *t > 0.0)
                        .unwrap_or(1.0),
                ),
                _ => Scale::Linear,
            },
            fill: custom["fillOpacity"].as_f64().map_or(0, |f| f.clamp(0.0, 100.0) as u8),
            width: custom["lineWidth"].as_f64().map(|w| w.clamp(0.0, 10.0)),
            value_px: panel["options"]["text"]["valueSize"]
                .as_u64()
                .filter(|s| *s > 0)
                .map(|s| s.clamp(6, 48)),
            // Solid keeps the pattern of each series, so they differ without colour.
            dash: match word(&custom["lineStyle"]["fill"]).as_str() {
                fill @ ("dash" | "dot") => {
                    let own: Vec<String> = custom["lineStyle"]["dash"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|n| n.as_f64().filter(|n| *n >= 0.0))
                        .take(8)
                        .map(|n| n.to_string())
                        .collect();
                    let usual = if fill == "dash" { "10 10" } else { "2 6" };
                    Some(if own.is_empty() {
                        usual.to_owned()
                    } else {
                        own.join(" ")
                    })
                }
                _ => None,
            },
            line_color: custom["lineColor"].as_str().filter(|c| !c.is_empty()).map(tone),
            fill_color: custom["fillColor"].as_str().filter(|c| !c.is_empty()).map(tone),
            point_color: custom["pointColor"].as_str().filter(|c| !c.is_empty()).map(tone),
            point_symbol: match custom["pointSymbol"].as_str() {
                Some("circle") => Some(0),
                Some("square") => Some(1),
                Some("triangle") => Some(2),
                Some("diamond") => Some(3),
                _ => None,
            },
            point_values: custom["showValues"] == true,
            bar_max_width: custom["barMaxWidth"].as_f64().filter(|w| *w > 0.0),
            stack_group: word(&custom["stacking"]["group"]),
            fill_below_to: word(&custom["fillBelowTo"]),
            insert_nulls: custom["insertNulls"].as_i64().filter(|ms| *ms > 0),
            points: match word(&custom["showPoints"]).as_str() {
                "always" => Some(true),
                "never" => Some(false),
                _ => None,
            },
            point_size: custom["pointSize"].as_f64().map(|s| s.clamp(1.0, 40.0)),
            span_gaps: custom["spanNulls"] == true || custom["spanNulls"].is_number(),
            axis: Axis::read(panel),
            annotations: Annotations::read(panel),
            zones: shared::zones(panel),
            no_keys: panel["options"]["disableKeyboardEvents"] == true,
            vertical: panel["type"] != "barchart" && panel["options"]["orientation"] == "vertical",
            along: None,
            overlay: None,
            range: None,
            legend: Legend::read(panel),
            tooltip: Tooltip::read(panel),
            hide: Hide::read(panel),
            threshold_area: word(&custom["thresholdsStyle"]["mode"]).contains("area"),
            bar_alignment: custom["barAlignment"].as_f64().map_or(0.0, |a| a.clamp(-1.0, 1.0)),
            fade: matches!(custom["gradientMode"].as_str(), Some("opacity" | "hue")),
            graded: custom["gradientMode"] == "scheme",
            group_width: panel["options"]["groupWidth"]
                .as_f64()
                .map_or(0.8, |w| w.clamp(0.1, 1.0)),
            bar_width: panel["options"]["barWidth"]
                .as_f64()
                .map_or(1.0, |w| w.clamp(0.05, 1.0))
                * custom["barWidthFactor"].as_f64().map_or(1.0, |w| w.clamp(0.1, 1.0)),
            label_length: panel["options"]["xTickLabelMaxLength"]
                .as_u64()
                .filter(|n| *n > 0)
                .map(|n| n.min(200) as usize),
            label_spacing: panel["options"]["xTickLabelSpacing"]
                .as_u64()
                .filter(|n| *n > 0)
                .map(|n| n.min(1000) as usize),
            transform: match custom["transform"].as_str() {
                Some("negative-Y") => "negative-Y",
                Some("constant") => "constant",
                _ => "",
            },
            full_highlight: panel["options"]["fullHighlight"] == true,
            bar_radius: panel["options"]["barRadius"]
                .as_f64()
                .map_or(0.0, |r| r.clamp(0.0, 0.5)),
            turn: panel["options"]["xTickLabelRotation"]
                .as_i64()
                .map_or(0, |t| t.clamp(-90, 90) as i32),
        }
    }
}

/// How single values are laid out: stat, gauge, bar gauge and pie.
#[derive(Clone, Default)]
pub struct Look {
    /// A small chart of the period under a stat.
    pub trend: bool,
    pub change: bool,
    /// How the change is coloured: `standard`, `inverted` or as the value.
    pub change_colors: &'static str,
    /// Name and value side by side.
    pub wide: bool,
    /// The round gauge: ends, thickness in fifths, mark at the value, where its fill starts and the
    /// pieces it is cut into.
    pub rounded: bool,
    /// A whole ring, and what shines around it.
    pub circle: bool,
    pub glow: &'static str,
    pub thickness: Option<u8>,
    pub marker: bool,
    pub neutral: Option<f64>,
    pub pieces: Option<(u32, f64)>,
    /// The level colours the whole block, or nothing at all.
    pub background: bool,
    pub plain: bool,
    pub centered: bool,
    /// Set only when the panel names a direction: true for one item above the other.
    pub stacked: Option<bool>,
    pub hide_name: bool,
    /// The panel leaves it open whether names show: one reading alone needs none, its title says it.
    pub auto_name: bool,
    pub hide_value: bool,
    /// Every reading as its own item instead of one per series.
    pub all_values: bool,
    pub limit: Option<usize>,
    pub value_size: &'static str,
    pub title_size: &'static str,
    /// Threshold bands of a gauge, and their values under it.
    pub bands: bool,
    pub band_labels: bool,
    /// Cells instead of one solid bar.
    pub segments: bool,
    pub unfilled: bool,
    /// Bars shade from threshold to threshold.
    pub gradient: bool,
    /// Height and width of a meter in pixels, when the panel asks for a smallest or largest size.
    pub meter_height: Option<u32>,
    pub meter_width: Option<u32>,
    pub name_left: bool,
    /// What a pie writes on its slices and in its legend.
    pub slice_labels: Vec<String>,
    pub legend_values: Vec<String>,
    /// A tooltip of a pie that lists every slice, and the order of the slices.
    pub tip_all: bool,
    pub slice_order: String,
    /// A round gauge that shades from threshold to threshold.
    pub arc_gradient: bool,
    /// The size of the change of a stat.
    pub percent_size: &'static str,
    /// Legend of a bar gauge, shown only when asked for.
    pub bar_legend: bool,
    /// Values written on bars and state spans: `None` when there is room.
    pub show_values: Option<bool>,
    /// Neighbouring equal states become one span.
    pub merge: bool,
    /// Milliseconds after which a state no longer counts as held.
    pub gap_after: Option<i64>,
    /// Longest run of nulls a state carries on over, in milliseconds.
    pub span_nulls: Option<i64>,
    /// Height in pixels, opacity and outline of state spans, and where their words sit.
    pub row_height: u32,
    pub span_opacity: String,
    pub span_line: Option<f64>,
    pub span_align: &'static str,
    /// The fields single values are read from: a pattern, empty for every numeric one.
    fields: String,
}

impl Look {
    fn read(panel: &Value) -> Self {
        let options = &panel["options"];
        let word = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let words = |v: &Value| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|w| w.as_str().map(str::to_owned))
                .collect()
        };
        // Sizes are named steps, the CSP has no room for a size per panel.
        let size = |v: &Value| match v.as_f64() {
            None => "",
            Some(px) if px <= 18.0 => "size-s",
            Some(px) if px <= 32.0 => "size-m",
            Some(px) if px <= 56.0 => "size-l",
            Some(_) => "size-xl",
        };
        let text = word(&options["textMode"]);
        let shown = word(&options["valueMode"]);
        let reduce = &options["reduceOptions"];
        Self {
            trend: matches!(word(&options["graphMode"]).as_str(), "area" | "line") || options["sparkline"] == true,
            change: options["showPercentChange"] == true,
            change_colors: match options["percentChangeColorMode"].as_str() {
                Some("inverted") => "inverted",
                Some("same_as_value") => "same",
                _ => "standard",
            },
            wide: options["wideLayout"] == true,
            rounded: options["barShape"] == "rounded",
            circle: options["shape"] == "circle",
            glow: match (
                options["effects"]["barGlow"] == true,
                options["effects"]["centerGlow"] == true,
            ) {
                (true, true) => " bar-glow center-glow",
                (true, false) => " bar-glow",
                (false, true) => " center-glow",
                (false, false) => "",
            },
            thickness: options["barWidthFactor"]
                .as_f64()
                .map(|f| (f.clamp(0.1, 1.0) * 5.0).round().max(1.0) as u8),
            marker: matches!(options["endpointMarker"].as_str(), Some("point" | "glow")),
            neutral: options["neutral"].as_f64(),
            pieces: options["segmentCount"].as_u64().filter(|n| *n > 1).map(|n| {
                let n = n.min(100) as u32;
                let spacing = options["segmentSpacing"].as_f64().unwrap_or(0.3).clamp(0.0, 1.0);
                (n, spacing)
            }),
            background: word(&options["colorMode"]).starts_with("background"),
            plain: options["colorMode"] == "none" || shown == "text",
            centered: options["justifyMode"] == "center",
            stacked: match word(&options["orientation"]).as_str() {
                "horizontal" => Some(true),
                "vertical" => Some(false),
                _ => None,
            },
            hide_name: matches!(text.as_str(), "value" | "none") || options["namePlacement"] == "hidden",
            auto_name: matches!(text.as_str(), "" | "auto"),
            hide_value: matches!(text.as_str(), "name" | "none") || shown == "hidden",
            all_values: reduce["values"] == true,
            limit: reduce["limit"].as_u64().map(|n| n as usize),
            value_size: size(&options["text"]["valueSize"]),
            title_size: size(&options["text"]["titleSize"]),
            bands: options["showThresholdMarkers"] != false,
            band_labels: options["showThresholdLabels"] == true,
            segments: options["displayMode"] == "lcd",
            unfilled: options["showUnfilled"] != false,
            gradient: options["displayMode"] == "gradient",
            // "auto" sizing leaves the meters to the page.
            meter_height: match (options["minVizHeight"].as_f64(), options["maxVizHeight"].as_f64()) {
                _ if options["sizing"] == "auto" => None,
                (None, None) => None,
                (least, most) => Some(least.unwrap_or(16.0).min(most.unwrap_or(300.0)).clamp(8.0, 200.0) as u32),
            },
            meter_width: options["minVizWidth"]
                .as_f64()
                .filter(|_| options["sizing"] != "auto")
                .map(|w| w.clamp(8.0, 400.0) as u32),
            name_left: options["namePlacement"] == "left",
            slice_labels: words(&options["displayLabels"]),
            legend_values: words(&options["legend"]["values"]),
            tip_all: options["tooltip"]["mode"] == "multi",
            slice_order: word(&options["sort"]),
            arc_gradient: options["effects"]["gradient"] == true,
            percent_size: size(&options["text"]["percentSize"]),
            bar_legend: options["legend"]["showLegend"] == true || options["legend"]["isVisible"] == true,
            show_values: match word(&options["showValue"]).as_str() {
                "always" => Some(true),
                "never" => Some(false),
                _ => None,
            },
            merge: options["mergeValues"] != false,
            gap_after: options["insertNulls"].as_i64().filter(|ms| *ms > 0),
            span_nulls: match &options["spanNulls"] {
                Value::Bool(true) => Some(i64::MAX),
                other => other.as_i64().filter(|ms| *ms > 0),
            },
            row_height: (options["rowHeight"].as_f64().unwrap_or(0.9).clamp(0.1, 1.0) * 27.0).round() as u32,
            span_opacity: panel["fieldConfig"]["defaults"]["custom"]["fillOpacity"]
                .as_f64()
                .map(|f| format!("{:.2}", f.clamp(20.0, 100.0) / 100.0))
                .unwrap_or_default(),
            span_line: panel["fieldConfig"]["defaults"]["custom"]["lineWidth"]
                .as_f64()
                .map(|w| w.clamp(0.0, 10.0)),
            span_align: match options["alignValue"].as_str() {
                Some("center") => "middle",
                Some("right") => "end",
                _ => "start",
            },
            fields: word(&reduce["fields"]),
        }
    }
}

/// What a table does with one column.
#[derive(Clone, Default)]
pub struct Column {
    pub hidden: bool,
    pub filterable: bool,
    /// The column whose JSON styles the cells.
    pub style_field: String,
    pub inspect: bool,
    pub width: Option<u64>,
    pub align: String,
    /// The cell type: colour, gauge or JSON.
    pub kind: String,
    /// Reducers under the column.
    pub footer: Vec<String>,
    /// `fieldConfig.defaults.custom` as written, for what only a table reads.
    pub custom: Value,
    /// Every value offers to show only the rows that hold it.
    pub narrow: bool,
}

impl Column {
    fn read(defaults: &Value) -> Self {
        let custom = &defaults["custom"];
        let word = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        Self {
            custom: custom.clone(),
            narrow: defaults["filterable"] == true,
            hidden: custom["hidden"] == true || custom["hideFrom"]["viz"] == true,
            filterable: custom["filterable"] == true,
            style_field: word(&custom["styleField"]),
            inspect: custom["inspect"] == true,
            width: custom["width"].as_u64().filter(|w| (1..=2000).contains(w)),
            align: word(&custom["align"]),
            kind: word(match &custom["cellOptions"]["type"] {
                Value::Null => &custom["displayMode"],
                chosen => chosen,
            }),
            footer: custom["footer"]["reducers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r.as_str().map(str::to_owned))
                .collect(),
        }
    }
}

/// A data link of a field, filled in for one value.
#[derive(Clone, Debug, PartialEq)]
pub struct Jump {
    pub url: String,
    pub title: String,
    pub new_tab: bool,
    /// The value itself leads there.
    pub one_click: bool,
}

/// What the colour scheme of a field says.
#[derive(Clone, Default, PartialEq)]
enum Scheme {
    /// By thresholds, as when nothing is chosen.
    #[default]
    Thresholds,
    Fixed(&'static str),
    Palette(Assign),
    /// Classes from the lowest value to the highest.
    Ramp(Vec<&'static str>),
}

/// What decides which colour of a palette a field takes.
#[derive(Clone, Copy, PartialEq)]
enum Assign {
    Index,
    Name,
    /// The same value has the same colour wherever it is shown.
    Value,
}

fn hashed(text: &str) -> &'static str {
    let sum: usize = text.bytes().map(usize::from).sum();
    TONES[sum % TONES.len()]
}

const TONES: [&str; 4] = ["tone-0", "tone-1", "tone-2", "tone-3"];

/// The class closest to a colour name.
pub(super) fn tone(color: &str) -> &'static str {
    let level = Level::of(color, Level::Plain);
    if level != Level::Plain {
        return level.class();
    }
    let color = color.to_ascii_lowercase();
    if color.contains("purple") {
        TONES[0]
    } else if color.contains("blue") {
        TONES[1]
    } else {
        TONES[3]
    }
}

/// The scheme of a field, with what to tell the reader when it is only approximated.
/// Every colour mode `scheme` draws, with the name the panel editor offers it by.
pub const SCHEMES: &[(&str, &str)] = &[
    ("thresholds", "From the thresholds"),
    ("fixed", "One colour"),
    ("shades", "Shades of one colour"),
    ("palette-classic", "Palette, by series"),
    ("palette-classic-by-name", "Palette, by name"),
    ("palette-colorblind", "Palette, safe for colour blindness"),
    ("palette-categorical-next", "Palette, categorical"),
    ("palette-categorical-next-2", "Palette, categorical 2"),
    ("palette-categorical-next-3", "Palette, categorical 3"),
    ("gradient", "Between two colours"),
    ("continuous-viridis", "Viridis"),
    ("continuous-cividis", "Cividis"),
    ("continuous-magma", "Magma"),
    ("continuous-inferno", "Inferno"),
    ("continuous-plasma", "Plasma"),
    ("continuous-GrYlRd", "Green, yellow, red"),
    ("continuous-RdYlGr", "Red, yellow, green"),
    ("continuous-BlYlRd", "Blue, yellow, red"),
    ("continuous-YlRd", "Yellow, red"),
    ("continuous-BlPu", "Blue, purple"),
    ("continuous-YlBl", "Yellow, blue"),
    ("continuous-blues", "Blues"),
    ("continuous-greens", "Greens"),
    ("continuous-reds", "Reds"),
    ("continuous-purples", "Purples"),
];

fn scheme(color: &Value) -> (Scheme, Option<String>) {
    let mode = color["mode"].as_str().unwrap_or_default();
    let fixed = || tone(color["fixedColor"].as_str().unwrap_or_default());
    let palette = |usual: Assign| {
        let assign = match color["assignment"].as_str() {
            Some("seriesIndex") => Assign::Index,
            Some("seriesName") => Assign::Name,
            Some("value") => Assign::Value,
            _ => usual,
        };
        (Scheme::Palette(assign), None)
    };
    let ramp: &[&'static str] = match mode {
        "" | "thresholds" => return (Scheme::Thresholds, None),
        "fixed" | "shades" => return (Scheme::Fixed(fixed()), None),
        "palette-classic"
        | "palette-colorblind"
        | "palette-categorical-next"
        | "palette-categorical-next-2"
        | "palette-categorical-next-3" => return palette(Assign::Index),
        "palette-classic-by-name" => return palette(Assign::Name),
        // Perceptual ramps, safe for colour blindness: each step also differs in lightness.
        "continuous-viridis" | "continuous-cividis" => &["tone-0", "tone-1", "tone-2", "tone-3"],
        "continuous-magma" | "continuous-inferno" | "continuous-plasma" => &["tone-3", "tone-0", "tone-2"],
        "continuous-GrYlRd" => &["level-ok", "level-warn", "level-bad"],
        "continuous-RdYlGr" => &["level-bad", "level-warn", "level-ok"],
        "continuous-BlYlRd" => &["tone-1", "level-warn", "level-bad"],
        "continuous-YlRd" => &["level-warn", "level-bad"],
        "continuous-BlPu" => &["tone-1", "tone-0"],
        "continuous-YlBl" => &["level-warn", "tone-1"],
        "continuous-blues" => &["tone-1"],
        "continuous-greens" => &["level-ok"],
        "continuous-reds" => &["level-bad"],
        "continuous-purples" => &["tone-0"],
        // From the colour of the lowest value to that of the highest.
        "gradient" => {
            let to = tone(color["gradientColorTo"].as_str().unwrap_or_default());
            return (Scheme::Ramp(reversed(vec![to, fixed()], color)), None);
        }
        other => {
            let note = format!("Zenith has no colour scheme {other}, it draws one colour instead.");
            return (Scheme::Fixed(TONES[0]), Some(note));
        }
    };
    (Scheme::Ramp(reversed(ramp.to_vec(), color)), None)
}

fn reversed(mut ramp: Vec<&'static str>, color: &Value) -> Vec<&'static str> {
    if color["reverse"] == true {
        ramp.reverse();
    }
    ramp
}

/// What a panel knows from its results, kept through field overrides.
#[derive(Clone, Default)]
struct Found {
    /// Lowest and highest value, for bounds the panel does not set.
    span: Option<(f64, f64)>,
    /// Turns a path of this server into an address.
    root: Option<String>,
    /// (field name, value) of the text fields the panel picks.
    texts: Vec<(String, String)>,
    /// For each override that decides by the readings or the place of a field, the names it took.
    matched: Vec<(usize, Vec<String>)>,
}

/// A series name without the ref id it carries when two queries name a series alike.
pub(super) fn bare(name: &str) -> &str {
    let split = name.split_once(": ");
    // A label such as `note=a: b` is not a ref id.
    split.filter(|p| !p.0.contains('=')).map_or(name, |p| p.1)
}

/// `${name}` replaced once by what `vars` knows, so that a value is never read as a template.
fn fill(template: &str, vars: &[(&str, &str)], escape: impl Fn(&str) -> String) -> String {
    let labels = vars.iter().find(|v| v.0 == "__series.name").map_or("", |v| v.1);
    // ponytail: labels are read back from the series name, a value holding ", " is cut there.
    let labels = bare(labels);
    let mut out = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once("${")
        && let Some((key, after)) = after.split_once('}')
    {
        out.push_str(before);
        let found = vars.iter().find(|v| v.0 == key).map(|v| v.1).or_else(|| {
            // Outside a table the fields beside a value are the labels of its series.
            let label = key
                .strip_prefix("__field.labels.")
                .or_else(|| key.strip_prefix("__data.fields."))?;
            labels
                .split(", ")
                .find_map(|pair| pair.split_once('=').filter(|p| p.0 == label).map(|p| p.1))
        });
        match found {
            Some(value) => out.push_str(&escape(value)),
            None => out.push_str(&format!("${{{key}}}")),
        }
        rest = after;
    }
    out + rest
}

/// What a column is called in a list of fields: its labels, else its name.
pub fn field_name(frame: &Frame, field: &crate::frame::Field) -> String {
    match field.labels.values().next() {
        Some(_) => field.labels.values().cloned().collect::<Vec<_>>().join(", "),
        None if field.name.eq_ignore_ascii_case("value") && !frame.name.is_empty() => frame.name.clone(),
        None => field.name.clone(),
    }
}

#[derive(Clone, Default)]
pub struct Options {
    found: Found,
    scheme: Scheme,
    /// What the reader is told about a colour scheme Zenith only approximates.
    pub color_note: Option<String>,
    /// The reading that decides the colour of a series, the latest when empty.
    series_by: String,
    /// Colours run over the field's own lowest and highest value.
    field_min_max: bool,
    /// The data links of the field, as written.
    links: Vec<Value>,
    pub column: Column,
    /// The panel as read, to read it again with the overrides of a field.
    source: Value,
    /// The name an override or the panel gives a field.
    pub name: Option<String>,
    /// The field is kept out of the drawing, its numbers stay in the data table.
    pub hidden: bool,
    pub look: Look,
    pub style: Style,
    calc: String,
    pub steps: Vec<Step>,
    percentage: bool,
    /// Whether a chart over time draws the threshold lines.
    pub lines: bool,
    mappings: Vec<Value>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    decimals: Option<usize>,
    pub unit: String,
    /// The words for a value that is missing.
    pub no_value: Option<String>,
}

impl Options {
    pub fn read(panel: &Value) -> Self {
        let defaults = &panel["fieldConfig"]["defaults"];
        let steps = defaults["thresholds"]["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, step)| {
                let fallback = [Level::Ok, Level::Warn, Level::Bad][i.min(2)];
                Step {
                    from: step["value"].as_f64(),
                    level: Level::of(step["color"].as_str().unwrap_or_default(), fallback),
                }
            })
            .collect();
        let (scheme, color_note) = scheme(&defaults["color"]);
        Self {
            found: Found::default(),
            scheme,
            color_note,
            series_by: defaults["color"]["seriesBy"].as_str().unwrap_or_default().to_owned(),
            field_min_max: defaults["fieldMinMax"] == true,
            links: defaults["links"].as_array().cloned().unwrap_or_default(),
            calc: panel["options"]["reduceOptions"]["calcs"][0]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            steps,
            percentage: defaults["thresholds"]["mode"] == "percentage",
            lines: defaults["custom"]["thresholdsStyle"]["mode"]
                .as_str()
                .is_some_and(|m| m.contains("line") || m.contains("dashed")),
            source: json!({ "fieldConfig": panel["fieldConfig"], "options": panel["options"] }),
            // What the data source calls a field counts when the panel gives no name of its own.
            name: [&defaults["displayName"], &defaults["displayNameFromDS"]]
                .into_iter()
                .filter_map(Value::as_str)
                .find(|n| !n.is_empty())
                .map(str::to_owned),
            hidden: Hide::read(panel).viz,
            style: Style::read(panel),
            look: Look::read(panel),
            column: Column::read(defaults),
            mappings: defaults["mappings"].as_array().cloned().unwrap_or_default(),
            min: defaults["min"].as_f64(),
            max: defaults["max"].as_f64(),
            decimals: defaults["decimals"].as_u64().map(|d| d.min(12) as usize),
            unit: defaults["unit"].as_str().unwrap_or_default().to_owned(),
            no_value: defaults["noValue"].as_str().map(str::to_owned),
        }
    }

    /// A value as the panel writes it.
    pub fn number(&self, value: f64) -> String {
        let raw = value.to_string();
        match self.map(Some(&raw)) {
            // A mapping that only colours leaves the number to be written as usual.
            Some((text, _)) if text != raw => text,
            _ => units::format(&self.unit, self.decimals, value),
        }
    }

    /// What is written for a reading that is missing, if the panel says.
    pub fn missing(&self) -> Option<String> {
        self.map(None).map(|m| m.0).or_else(|| self.no_value.clone())
    }

    /// The options of one field: the defaults with every override that matches it, in order.
    pub fn field(&self, name: &str, kind: &str, ref_id: &str) -> Cow<'_, Self> {
        let overrides = self.source["fieldConfig"]["overrides"].as_array().into_iter().flatten();
        let mut properties = overrides
            .enumerate()
            .filter(|(i, o)| match self.found.matched.iter().find(|m| m.0 == *i) {
                Some((_, names)) => names.iter().any(|n| n == name),
                None => matches_field(&o["matcher"], name, kind, ref_id),
            })
            .map(|(_, o)| o)
            .flat_map(|o| o["properties"].as_array().into_iter().flatten())
            .peekable();
        if properties.peek().is_none() {
            return Cow::Borrowed(self);
        }
        let mut source = self.source.clone();
        for property in properties {
            let mut at = &mut source["fieldConfig"]["defaults"];
            for part in property["id"].as_str().unwrap_or_default().split('.') {
                if !at.is_object() {
                    *at = json!({});
                }
                at = &mut at[part];
            }
            *at = property["value"].clone();
        }
        let mut own = Self::read(&source);
        own.found = self.found.clone();
        Cow::Owned(own)
    }

    /// Adds what the results say: where this server is, and the text fields the panel picks.
    pub fn with(mut self, frames: &[(String, Frame)], root: Option<&str>) -> Self {
        self.found.root = root.map(str::to_owned);
        if !frames.is_empty() {
            let overrides = self.source["fieldConfig"]["overrides"].as_array().into_iter().flatten();
            self.found.matched = overrides
                .enumerate()
                .filter(|(_, o)| matchers::needs_data(&o["matcher"]))
                .map(|(i, o)| (i, taken(&o["matcher"], frames)))
                .collect();
        }
        if self.look.fields.is_empty() {
            return self;
        }
        let first = self.calc.starts_with("first");
        for (_, frame) in frames {
            for field in &frame.fields {
                let name = field_name(frame, field);
                if !self.picks(&name) && !self.picks(&field.name) {
                    continue;
                }
                let words: Vec<String> = match &field.values {
                    Values::Text(v) => v.iter().flatten().cloned().collect(),
                    Values::Bool(v) => v.iter().flatten().map(bool::to_string).collect(),
                    _ => continue,
                };
                let word = if first { words.first() } else { words.last() };
                if let Some(word) = word.filter(|_| self.found.texts.len() < MAX_TEXTS) {
                    self.found.texts.push((name, word.clone()));
                }
            }
        }
        self
    }

    /// (field name, value) of the picked text fields.
    pub fn texts(&self) -> &[(String, String)] {
        &self.found.texts
    }

    /// Whether single values are read from this field.
    pub fn picks(&self, name: &str) -> bool {
        let wanted = self.look.fields.as_str();
        if wanted.is_empty() {
            return true;
        }
        regex(wanted).is_some_and(|p| p.is_match(name) || p.is_match(bare(name)))
    }

    /// Whether a colour ramp runs over each field's own values.
    pub fn per_field(&self) -> bool {
        self.field_min_max
    }

    /// The same options knowing the values they stand next to, for thresholds in percent and
    /// colour ramps of a panel that sets no bounds.
    pub fn spanned(&self, values: impl Iterator<Item = f64>) -> Cow<'_, Self> {
        let needed = self.percentage || matches!(self.scheme, Scheme::Ramp(_));
        if !needed || (self.min.is_some() && self.max.is_some()) {
            return Cow::Borrowed(self);
        }
        let span = values.filter(|v| v.is_finite()).fold(None, |span, v| {
            let (low, high) = span.unwrap_or((v, v));
            Some((f64::min(low, v), f64::max(high, v)))
        });
        let mut own = self.clone();
        own.found.span = span;
        Cow::Owned(own)
    }

    fn range(&self) -> (f64, f64) {
        let span = self.found.span;
        let min = self.min.or(span.map(|s| s.0)).unwrap_or(0.0);
        let max = self.max.or(span.map(|s| s.1)).unwrap_or(100.0);
        (min, max)
    }

    /// The colour class the scheme gives the `index`th field, `None` when thresholds decide.
    pub fn paint(&self, name: &str, value: Option<f64>, index: usize) -> Option<&'static str> {
        Some(match &self.scheme {
            Scheme::Thresholds => return None,
            Scheme::Fixed(class) => *class,
            Scheme::Palette(Assign::Name) => hashed(name),
            Scheme::Palette(Assign::Value) if value.is_some() => hashed(&value.unwrap_or_default().to_string()),
            Scheme::Palette(_) => TONES[index % TONES.len()],
            Scheme::Ramp(classes) => {
                let (min, max) = self.range();
                let part = (value? - min) / (max - min).max(f64::MIN_POSITIVE);
                classes[((part.clamp(0.0, 1.0) * classes.len() as f64) as usize).min(classes.len() - 1)]
            }
        })
    }

    /// Whether the colour depends on the whole series, see `paint_series`.
    pub fn by_series(&self) -> bool {
        !self.series_by.is_empty() || self.field_min_max
    }

    /// The options of a field whose scale is its own readings.
    pub fn of_series(&self, values: &[Option<f64>]) -> Cow<'_, Self> {
        if !self.field_min_max || self.min.is_some() || self.max.is_some() {
            return Cow::Borrowed(self);
        }
        let known = values.iter().copied().flatten();
        let mut own = self.clone();
        own.min = known.clone().reduce(f64::min);
        own.max = known.reduce(f64::max);
        Cow::Owned(own)
    }

    /// `paint` for a whole series.
    pub fn paint_series(&self, name: &str, values: &[Option<f64>], index: usize) -> Option<&'static str> {
        let known = values.iter().copied().flatten();
        let by = match self.series_by.as_str() {
            "min" => known.clone().reduce(f64::min),
            "max" => known.clone().reduce(f64::max),
            _ => known.clone().next_back(),
        };
        if self.field_min_max && self.min.is_none() && self.max.is_none() {
            let mut own = self.clone();
            own.min = known.clone().reduce(f64::min);
            own.max = known.reduce(f64::max);
            return own.paint(name, by, index);
        }
        self.paint(name, by, index)
    }

    /// The name a field is shown with, the display name may hold variables.
    pub fn title(&self, series: &str) -> String {
        let Some(template) = &self.name else {
            return series.to_owned();
        };
        let vars = [("__series.name", series), ("__field.name", series)];
        fill(template, &vars, str::to_owned)
    }

    pub fn linked(&self) -> bool {
        !self.links.is_empty()
    }

    /// The data links of one value. `more` adds variables, `__data.fields.x` of a table row.
    pub fn jumps(&self, field: &str, raw: &str, text: &str, more: &[(String, String)]) -> Vec<Jump> {
        if self.links.is_empty() {
            return Vec::new();
        }
        let mut vars = vec![
            ("__value", text),
            ("__field", field),
            ("__value.raw", raw),
            ("__value.numeric", raw),
            ("__value.text", text),
            ("__field.name", field),
            ("__series.name", field),
        ];
        let shown = self.title(field);
        vars.push(("__field.displayName", shown.as_str()));
        vars.extend(more.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let root = |path: &str| format!("{}{path}", self.found.root.as_deref().unwrap_or_default());
        let mut jumps: Vec<Jump> = self
            .links
            .iter()
            .filter_map(|link| {
                // Values are encoded, so data can fill an address in but never change where it leads.
                let url = fill(link["url"].as_str()?, &vars, encode);
                if url.starts_with('/') && self.found.root.is_none() {
                    return None;
                }
                let title = link["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Link");
                Some(Jump {
                    url: links::safe(&url, &root)?,
                    title: fill(title, &vars, str::to_owned),
                    new_tab: link["targetBlank"] == true,
                    one_click: link["oneClick"] == true,
                })
            })
            .take(MAX_LINKS)
            .collect();
        // First, where a table cell puts it on its own words.
        jumps.sort_by_key(|jump| !jump.one_click);
        jumps
    }

    /// Whether the panel chose a reducer other than the plain latest value.
    pub fn named_calc(&self) -> bool {
        matches!(self.calc.as_str(), "lastNotNull")
    }

    /// The name of the reducer, when it is not simply the latest value.
    pub fn calc_label(&self) -> Option<&'static str> {
        label(&self.calc)
    }

    /// One number for a series, `None` when it has nothing to say.
    pub fn reduce(&self, values: &[Option<f64>]) -> Option<f64> {
        reduce(&self.calc, values)
    }

    /// The threshold value of a step in the units of the data.
    pub fn bound(&self, step: &Step) -> Option<f64> {
        let value = step.from?;
        if !self.percentage {
            return Some(value);
        }
        let (min, max) = self.range();
        Some(min + (max - min) * value / 100.0)
    }

    /// The level of a value, with the words that go with it.
    pub fn level(&self, value: f64) -> (Level, String) {
        // With only a base step there is nothing to compare against.
        if self.steps.len() < 2 {
            return (Level::Plain, String::new());
        }
        let mut found = (Level::Plain, String::new());
        for (i, step) in self.steps.iter().enumerate() {
            match self.bound(step) {
                None => {
                    let next = self.steps.get(i + 1).and_then(|s| self.bound(s));
                    found = (step.level, next.map(|n| format!("below {n}")).unwrap_or_default());
                }
                Some(bound) if value >= bound => found = (step.level, format!("at or above {bound}")),
                Some(_) => {}
            }
        }
        found
    }

    /// The text a value mapping gives, with its level. `None` value is a missing reading.
    pub fn map(&self, value: Option<&str>) -> Option<(String, Level)> {
        let number = value.and_then(|v| v.parse::<f64>().ok());
        let shown = |result: &Value| {
            let level = Level::of(result["color"].as_str().unwrap_or_default(), Level::Plain);
            let text = result["text"].as_str().or(value).unwrap_or("No data");
            (text.to_owned(), level)
        };
        for mapping in &self.mappings {
            let options = &mapping["options"];
            let hit = match mapping["type"].as_str().unwrap_or_default() {
                "value" => value.and_then(|v| options.get(v)).map(shown),
                "range" => number
                    .filter(|n| {
                        options["from"].as_f64().is_none_or(|from| *n >= from)
                            && options["to"].as_f64().is_none_or(|to| *n <= to)
                    })
                    .map(|_| shown(&options["result"])),
                // A result text can carry what the pattern captured, as `$1`.
                "regex" => value.and_then(|v| {
                    let found = regex(options["pattern"].as_str().unwrap_or_default())?.captures(v)?;
                    let (mut text, level) = shown(&options["result"]);
                    if let Some(wanted) = options["result"]["text"].as_str().filter(|t| t.contains('$')) {
                        text.clear();
                        found.expand(wanted, &mut text);
                    }
                    Some((text, level))
                }),
                "special" => {
                    let wanted = options["match"].as_str().unwrap_or_default();
                    let matched = match wanted {
                        "null" => value.is_none(),
                        "nan" => number.is_some_and(f64::is_nan),
                        "null+nan" => value.is_none() || number.is_some_and(f64::is_nan),
                        "empty" => value == Some(""),
                        "true" => value == Some("true"),
                        "false" => value == Some("false"),
                        _ => false,
                    };
                    matched.then(|| shown(&options["result"]))
                }
                _ => None,
            };
            if hit.is_some() {
                return hit;
            }
        }
        None
    }
}

/// A pattern written bare or between slashes, with `i` for any case.
fn regex(pattern: &str) -> Option<Regex> {
    let (body, flags) = pattern
        .strip_prefix('/')
        .and_then(|p| p.rsplit_once('/'))
        .unwrap_or((pattern, ""));
    RegexBuilder::new(body)
        .case_insensitive(flags.contains('i'))
        .build()
        .ok()
}

/// Whether an override speaks about this field.
pub(super) fn matches_field(matcher: &Value, name: &str, kind: &str, ref_id: &str) -> bool {
    let subject = matchers::Subject {
        names: [name, bare(name)],
        kind,
        ref_id,
        ..Default::default()
    };
    // A matcher Zenith does not know takes nothing.
    matchers::field(matcher, &subject).unwrap_or(false)
}

/// The names of the fields a matcher that needs the data takes, in every way a panel may call
/// them: the field, the series with its labels, and either behind its query.
fn taken(matcher: &Value, frames: &[(String, Frame)]) -> Vec<String> {
    let mut names = Vec::new();
    for (ref_id, frame) in frames {
        let time = frame.fields.iter().position(|f| matches!(f.values, Values::Time(_)));
        for (i, field) in frame.fields.iter().enumerate() {
            let (kind, readings): (_, Vec<Option<f64>>) = match &field.values {
                Values::Number(values) => ("number", values.clone()),
                Values::Time(values) => ("time", values.iter().map(|v| v.map(|v| v as f64)).collect()),
                Values::Text(values) => ("string", vec![None; values.len()]),
                Values::Bool(values) => ("boolean", vec![None; values.len()]),
                Values::Nested(values) => ("frame", vec![None; values.len()]),
            };
            let generic = field.name.eq_ignore_ascii_case("value");
            let labels: Vec<String> = field.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let shown = if !labels.is_empty() {
                labels.join(", ")
            } else if generic && !frame.name.is_empty() {
                frame.name.clone()
            } else {
                field.name.clone()
            };
            let subject = matchers::Subject {
                names: [&field.name, &shown],
                kind,
                ref_id,
                values: &readings,
                first: i == 0,
                first_time: time == Some(i),
            };
            if matchers::field(matcher, &subject).unwrap_or(false) {
                if !generic {
                    names.push(field.name.clone());
                }
                names.push(format!("{ref_id}: {shown}"));
                names.push(shown);
            }
        }
    }
    names
}

pub(crate) use crate::data::reducers::label;

/// `calc` applied to a series, the latest known value for a name Zenith does not know.
pub fn reduce(calc: &str, values: &[Option<f64>]) -> Option<f64> {
    // A series without one reading says nothing, not even how many it lacks.
    values.iter().copied().flatten().next()?;
    match reducers::apply(calc, values) {
        Some(found) => found,
        None => values.iter().copied().flatten().last(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn options(defaults: Value, calc: &str) -> Options {
        Options::read(
            &json!({ "fieldConfig": { "defaults": defaults }, "options": { "reduceOptions": { "calcs": [calc] } } }),
        )
    }

    #[test]
    fn schemes_reverse_and_assign_by_value() {
        let with = |color: Value| {
            Options::read(&json!({ "fieldConfig": { "defaults": { "min": 0, "max": 90, "color": color } } }))
        };
        let turned = with(json!({ "mode": "continuous-GrYlRd", "reverse": true }));
        assert_eq!(turned.paint("a", Some(1.0), 0), Some("level-bad"));
        let by_value = with(json!({ "mode": "palette-classic", "assignment": "value" }));
        assert_eq!(by_value.paint("a", Some(7.0), 0), by_value.paint("b", Some(7.0), 3));
        // `gradientColorTo` colours the smallest value.
        let two = with(json!({ "mode": "gradient", "fixedColor": "green", "gradientColorTo": "red" }));
        assert_eq!(two.paint("a", Some(89.0), 0), Some("level-ok"));
        assert_eq!(two.paint("a", Some(1.0), 0), Some("level-bad"));
        assert!(
            with(json!({ "mode": "palette-categorical-next-2" }))
                .color_note
                .is_none()
        );
    }

    #[test]
    fn an_override_can_pick_fields_by_their_readings() {
        use crate::frame::Field;
        let series = |name: &str, value: f64| {
            let mut field = Field::new(name, Values::Number(vec![Some(value)]));
            field.labels.insert("job".into(), name.into());
            ("A".to_owned(), Frame::new("", vec![field]))
        };
        let panel = json!({ "fieldConfig": { "overrides": [{
            "matcher": { "id": "byValue", "options": { "reducer": "max", "op": "gt", "value": 5 } },
            "properties": [{ "id": "custom.hideFrom.viz", "value": true }]
        }] } });
        let set = Options::read(&panel).with(&[series("low", 1.0), series("high", 9.0)], None);
        assert!(set.field("job=high", "number", "A").hidden);
        assert!(!set.field("job=low", "number", "A").hidden);
    }

    #[test]
    fn a_one_click_link_is_the_value_itself() {
        let set = options(
            json!({ "links": [{ "title": "a", "url": "https://a.test" },
            { "title": "b", "url": "https://b.test", "oneClick": true }] }),
            "",
        );
        let jumps = set.jumps("f", "1", "1", &[]);
        assert_eq!(
            (jumps[0].title.as_str(), jumps[0].one_click, jumps[1].one_click),
            ("b", true, false)
        );
    }

    #[test]
    fn a_data_source_may_name_a_field() {
        let named = options(json!({ "displayNameFromDS": "From source" }), "");
        assert_eq!(named.name.as_deref(), Some("From source"));
        let own = options(json!({ "displayName": "Own", "displayNameFromDS": "From source" }), "");
        assert_eq!(own.name.as_deref(), Some("Own"));
    }

    #[test]
    fn reducers_skip_missing_values() {
        let values = [Some(4.0), None, Some(10.0), Some(1.0), None];
        for (calc, expected) in [
            ("", Some(1.0)),
            ("lastNotNull", Some(1.0)),
            ("last", None),
            ("first", Some(4.0)),
            ("min", Some(1.0)),
            ("max", Some(10.0)),
            ("mean", Some(5.0)),
            ("median", Some(4.0)),
            ("sum", Some(15.0)),
            ("count", Some(3.0)),
            ("range", Some(9.0)),
            ("diff", Some(-3.0)),
        ] {
            assert_eq!(options(json!({}), calc).reduce(&values), expected, "{calc}");
        }
        assert_eq!(options(json!({}), "max").reduce(&[None]), None);
    }

    #[test]
    fn thresholds_give_a_level_and_words() {
        let steps = json!([{ "color": "green", "value": null }, { "color": "#EAB839", "value": 50 }, { "color": "dark-red", "value": 80 }]);
        let set = options(json!({ "thresholds": { "steps": steps } }), "");
        assert_eq!(set.level(10.0), (Level::Ok, "below 50".into()));
        assert_eq!(set.level(50.0), (Level::Warn, "at or above 50".into()));
        assert_eq!(set.level(99.0), (Level::Bad, "at or above 80".into()));
        let percent = options(
            json!({ "max": 200, "thresholds": { "mode": "percentage", "steps": steps } }),
            "",
        );
        assert_eq!(percent.level(120.0).0, Level::Warn);
        assert_eq!(options(json!({}), "").level(1.0).0, Level::Plain);
    }

    #[test]
    fn percent_thresholds_follow_the_data_without_bounds() {
        let steps = json!([{ "color": "green", "value": null }, { "color": "red", "value": 50 }]);
        let set = options(json!({ "thresholds": { "mode": "percentage", "steps": steps } }), "");
        assert_eq!(set.level(60.0).0, Level::Bad);
        let set = set.spanned([0.0, 1000.0].into_iter());
        assert_eq!(set.level(60.0).0, Level::Ok);
        assert_eq!(set.level(600.0), (Level::Bad, "at or above 500".into()));
        assert_eq!(set.field("a", "number", "A").level(600.0).0, Level::Bad);
    }

    #[test]
    fn colour_schemes_become_classes() {
        let with = |color: Value| options(json!({ "color": color, "min": 0, "max": 90 }), "");
        assert_eq!(with(json!({})).paint("a", Some(1.0), 0), None);
        let fixed = with(json!({ "mode": "fixed", "fixedColor": "dark-red" }));
        assert_eq!(fixed.paint("a", None, 0), Some("level-bad"));
        let palette = with(json!({ "mode": "palette-classic" }));
        assert_eq!(palette.paint("a", None, 5), Some("tone-1"));
        let ramp = with(json!({ "mode": "continuous-GrYlRd" }));
        let at = |v| ramp.paint("a", Some(v), 0);
        assert_eq!(
            [at(0.0), at(45.0), at(90.0)],
            [Some("level-ok"), Some("level-warn"), Some("level-bad")]
        );
        assert!(with(json!({ "mode": "continuous-viridis" })).color_note.is_none());
        for (mode, _) in super::SCHEMES {
            assert!(with(json!({ "mode": mode })).color_note.is_none(), "{mode}");
        }
        assert!(with(json!({ "mode": "rainbow" })).color_note.is_some());
    }

    #[test]
    fn names_and_data_links_are_filled_from_the_field() {
        let set = options(
            json!({ "displayName": "${__field.labels.host} load", "links": [
                { "title": "Open ${__value.text}", "url": "/d/x?h=${__field.labels.host}&v=${__value.raw}&${nope}" },
                { "title": "bad", "url": "javascript:alert(1)" }] }),
            "",
        );
        assert_eq!(set.title("A: host=db 1, job=n"), "db 1 load");
        // A path needs to know where the server is.
        assert!(set.jumps("host=a&b", "5", "5 ms", &[]).is_empty());
        let set = set.with(&[], Some("/z"));
        let links = set.jumps("host=a&b", "5", "5 ms", &[]);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "/z/d/x?h=a%26b&v=5&${nope}");
        assert_eq!(links[0].title, "Open 5 ms");
    }

    #[test]
    fn a_link_reads_the_value_and_the_labels_beside_it() {
        let set = options(
            json!({ "links": [{ "url": "https://x.test/?v=${__value}&f=${__field}&h=${__data.fields.host}" }] }),
            "",
        );
        assert_eq!(
            set.jumps("host=a", "5", "5ms", &[])[0].url,
            "https://x.test/?v=5ms&f=host%3Da&h=a"
        );
    }

    #[test]
    fn field_selection_picks_numbers_and_reads_text_fields() {
        let frames = vec![(
            "A".to_owned(),
            Frame::new(
                "r",
                vec![
                    crate::frame::Field::new("host", Values::Text(vec![Some("a".into()), Some("b".into())])),
                    crate::frame::Field::new("load", Values::Number(vec![Some(1.0), Some(2.0)])),
                ],
            ),
        )];
        let read = |fields: &str| {
            Options::read(&json!({ "options": { "reduceOptions": { "fields": fields } } })).with(&frames, None)
        };
        assert!(read("").texts().is_empty() && read("").picks("host"));
        assert_eq!(read("/.*/").texts(), [("host".to_owned(), "b".to_owned())]);
        let load = read("/^load$/");
        assert!(load.texts().is_empty() && load.picks("A: load") && !load.picks("host"));
    }

    #[test]
    fn mappings_replace_values() {
        let set = options(
            json!({ "mappings": [
                { "type": "value", "options": { "1": { "text": "Up", "color": "green" } } },
                { "type": "range", "options": { "from": 5, "to": 9, "result": { "text": "Busy", "color": "orange" } } },
                { "type": "special", "options": { "match": "null", "result": { "text": "Silent" } } },
                { "type": "regex", "options": { "pattern": "/^err/", "result": { "text": "Failed", "color": "red" } } },
            ]}),
            "",
        );
        assert_eq!(set.map(Some("1")), Some(("Up".into(), Level::Ok)));
        assert_eq!(set.map(Some("7")), Some(("Busy".into(), Level::Warn)));
        assert_eq!(set.map(None), Some(("Silent".into(), Level::Plain)));
        assert_eq!(set.map(Some("error 2")), Some(("Failed".into(), Level::Bad)));
        assert_eq!(set.map(Some("2")), None);
    }

    #[test]
    fn overrides_change_only_the_fields_they_match() {
        let set = Options::read(&json!({ "fieldConfig": { "defaults": { "max": 10 }, "overrides": [
            { "matcher": { "id": "byName", "options": "api" }, "properties": [
                { "id": "max", "value": 50 }, { "id": "displayName", "value": "API" },
                { "id": "custom.stacking.mode", "value": "normal" }] },
            { "matcher": { "id": "byRegexp", "options": "/^DB/i" }, "properties": [{ "id": "custom.hideFrom.viz", "value": true }] },
            { "matcher": { "id": "byType", "options": "string" }, "properties": [{ "id": "max", "value": 1 }] },
        ] } }));
        let api = set.field("api", "number", "A");
        assert_eq!((api.max, api.name.as_deref()), (Some(50.0), Some("API")));
        assert!(api.style.stack == Stack::Normal);
        assert!(set.field("db-1", "number", "A").hidden);
        assert_eq!(set.field("web", "string", "A").max, Some(1.0));
        assert_eq!(set.field("web", "number", "A").max, Some(10.0));
    }

    #[test]
    fn a_wild_number_of_decimals_is_capped_wherever_it_comes_from() {
        let set = Options::read(
            &json!({ "fieldConfig": { "defaults": { "decimals": 70000 }, "overrides": [
            { "matcher": { "id": "byName", "options": "api" }, "properties": [{ "id": "decimals", "value": 1e9 }] },
            { "matcher": { "id": "byName", "options": "db" }, "properties": [{ "id": "decimals", "value": 100000 }] },
        ] } }),
        );
        for name in ["api", "db", "web"] {
            assert!(set.field(name, "number", "A").number(1.5).len() < 20, "{name}");
        }
    }
}
