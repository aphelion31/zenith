//! How a value with a unit is written: scaled, suffixed or as a date.
//! Dependencies: chrono. Main: `format`, `date`. Side effects: None.

use chrono::{DateTime, Utc};

use super::chart::number;

/// How the number of a unit is scaled and where its letters go.
#[derive(Clone, Copy)]
enum Kind<'a> {
    /// Never scaled, the letters follow after a space.
    Fixed(&'a str),
    /// Scaled by 1000 with SI prefixes; the number is the prefix the unit starts at.
    Si(&'a str, i32),
    /// Scaled by 1024, likewise.
    Bin(&'a str, i32),
    /// A rate of things, scaled to K, M, B and T.
    Count(&'a str),
    /// A symbol before the amount, or after it when true.
    Money(&'a str, bool),
}
use Kind::{Bin, Count, Fixed, Money, Si};

const UNITS: &[(&str, Kind<'static>)] = &[
    ("sishort", Si("", 0)),
    ("humidity", Fixed("%H")),
    ("dB", Fixed("dB")),
    ("candela", Si("cd", 0)),
    ("pixel", Fixed("px")),
    ("accMS2", Fixed("m/sec²")),
    ("accFS2", Fixed("f/sec²")),
    ("accG", Fixed("g")),
    ("degree", Fixed("°")),
    ("radian", Fixed("rad")),
    ("grad", Fixed("grad")),
    ("arcmin", Fixed("arcmin")),
    ("arcsec", Fixed("arcsec")),
    ("areaM2", Fixed("m²")),
    ("areaF2", Fixed("ft²")),
    ("areaMI2", Fixed("mi²")),
    ("acres", Fixed("ac")),
    ("hectares", Fixed("ha")),
    ("flops", Si("FLOPS", 0)),
    ("mflops", Si("FLOPS", 2)),
    ("gflops", Si("FLOPS", 3)),
    ("tflops", Si("FLOPS", 4)),
    ("pflops", Si("FLOPS", 5)),
    ("eflops", Si("FLOPS", 6)),
    ("zflops", Si("FLOPS", 7)),
    ("yflops", Si("FLOPS", 8)),
    ("ppm", Fixed("ppm")),
    ("conppb", Fixed("ppb")),
    ("conngm3", Fixed("ng/m³")),
    ("conngNm3", Fixed("ng/Nm³")),
    ("conμgm3", Fixed("μg/m³")),
    ("conμgNm3", Fixed("μg/Nm³")),
    ("conmgm3", Fixed("mg/m³")),
    ("conmgNm3", Fixed("mg/Nm³")),
    ("congm3", Fixed("g/m³")),
    ("congNm3", Fixed("g/Nm³")),
    ("conmgdL", Fixed("mg/dL")),
    ("conmmolL", Fixed("mmol/L")),
    ("currencyUSD", Money("$", false)),
    ("currencyGBP", Money("£", false)),
    ("currencyEUR", Money("€", false)),
    ("currencyJPY", Money("¥", false)),
    ("currencyRUB", Money("₽", false)),
    ("currencyUAH", Money("₴", false)),
    ("currencyBRL", Money("R$", false)),
    ("currencyDKK", Money("kr", true)),
    ("currencyISK", Money("kr", true)),
    ("currencyNOK", Money("kr", true)),
    ("currencySEK", Money("kr", true)),
    ("currencyCZK", Money("czk", false)),
    ("currencyCHF", Money("CHF", false)),
    ("currencyPLN", Money("PLN", false)),
    ("currencyBTC", Money("฿", false)),
    ("currencymBTC", Money("mBTC", false)),
    ("currencyμBTC", Money("μBTC", false)),
    ("currencyZAR", Money("R", false)),
    ("currencyINR", Money("₹", false)),
    ("currencyKRW", Money("₩", false)),
    ("currencyIDR", Money("Rp", false)),
    ("currencyPHP", Money("PHP", false)),
    ("currencyVND", Money("đ", true)),
    ("currencyTRY", Money("₺", true)),
    ("currencyMYR", Money("RM", false)),
    ("currencyXPF", Money("XPF", false)),
    ("currencyBGN", Money("BGN", false)),
    ("currencyPYG", Money("₲", false)),
    ("currencyUYU", Money("UYU", false)),
    ("currencyILS", Money("₪", false)),
    ("bytes", Bin("B", 0)),
    ("decbytes", Si("B", 0)),
    ("bits", Bin("b", 0)),
    ("decbits", Si("b", 0)),
    ("kbytes", Bin("B", 1)),
    ("deckbytes", Si("B", 1)),
    ("mbytes", Bin("B", 2)),
    ("decmbytes", Si("B", 2)),
    ("gbytes", Bin("B", 3)),
    ("decgbytes", Si("B", 3)),
    ("tbytes", Bin("B", 4)),
    ("dectbytes", Si("B", 4)),
    ("pbytes", Bin("B", 5)),
    ("decpbytes", Si("B", 5)),
    ("pps", Si("p/s", 0)),
    ("binBps", Bin("B/s", 0)),
    ("Bps", Si("B/s", 0)),
    ("binbps", Bin("b/s", 0)),
    ("bps", Si("b/s", 0)),
    ("KiBs", Bin("B/s", 1)),
    ("Kibits", Bin("b/s", 1)),
    ("KBs", Si("B/s", 1)),
    ("Kbits", Si("b/s", 1)),
    ("MiBs", Bin("B/s", 2)),
    ("Mibits", Bin("b/s", 2)),
    ("MBs", Si("B/s", 2)),
    ("Mbits", Si("b/s", 2)),
    ("GiBs", Bin("B/s", 3)),
    ("Gibits", Bin("b/s", 3)),
    ("GBs", Si("B/s", 3)),
    ("Gbits", Si("b/s", 3)),
    ("TiBs", Bin("B/s", 4)),
    ("Tibits", Bin("b/s", 4)),
    ("TBs", Si("B/s", 4)),
    ("Tbits", Si("b/s", 4)),
    ("PiBs", Bin("B/s", 5)),
    ("Pibits", Bin("b/s", 5)),
    ("PBs", Si("B/s", 5)),
    ("Pbits", Si("b/s", 5)),
    ("watt", Si("W", 0)),
    ("kwatt", Si("W", 1)),
    ("megwatt", Si("W", 2)),
    ("gwatt", Si("W", 3)),
    ("mwatt", Si("W", -1)),
    ("Wm2", Si("W/m²", 0)),
    ("voltamp", Si("VA", 0)),
    ("kvoltamp", Si("VA", 1)),
    ("voltampreact", Si("VAr", 0)),
    ("kvoltampreact", Si("VAr", 1)),
    ("watth", Si("Wh", 0)),
    ("watthperkg", Si("Wh/kg", 0)),
    ("kwatth", Si("Wh", 1)),
    ("kwattm", Si("W-Min", 1)),
    ("mwatth", Si("Wh", 2)),
    ("amph", Si("Ah", 0)),
    ("kamph", Si("Ah", 1)),
    ("mamph", Si("Ah", -1)),
    ("joule", Si("J", 0)),
    ("ev", Si("eV", 0)),
    ("amp", Si("A", 0)),
    ("kamp", Si("A", 1)),
    ("mamp", Si("A", -1)),
    ("volt", Si("V", 0)),
    ("kvolt", Si("V", 1)),
    ("mvolt", Si("V", -1)),
    ("dBm", Fixed("dBm")),
    ("mohm", Si("Ω", -1)),
    ("ohm", Si("Ω", 0)),
    ("kohm", Si("Ω", 1)),
    ("Mohm", Si("Ω", 2)),
    ("farad", Si("F", 0)),
    ("µfarad", Si("F", -2)),
    ("nfarad", Si("F", -3)),
    ("pfarad", Si("F", -4)),
    ("ffarad", Si("F", -5)),
    ("henry", Si("H", 0)),
    ("mhenry", Si("H", -1)),
    ("µhenry", Si("H", -2)),
    ("lumens", Si("Lm", 0)),
    ("flowgpm", Fixed("gpm")),
    ("flowcms", Fixed("cms")),
    ("flowcfs", Fixed("cfs")),
    ("flowcfm", Fixed("cfm")),
    ("litreh", Fixed("L/h")),
    ("flowlpm", Fixed("L/min")),
    ("flowmlpm", Fixed("mL/min")),
    ("lux", Fixed("lux")),
    ("forceNm", Si("Nm", 0)),
    ("forcekNm", Si("Nm", 1)),
    ("forceN", Si("N", 0)),
    ("forcekN", Si("N", 1)),
    ("Hs", Si("H/s", 0)),
    ("KHs", Si("H/s", 1)),
    ("MHs", Si("H/s", 2)),
    ("GHs", Si("H/s", 3)),
    ("THs", Si("H/s", 4)),
    ("PHs", Si("H/s", 5)),
    ("EHs", Si("H/s", 6)),
    ("massmg", Si("g", -1)),
    ("massg", Si("g", 0)),
    ("masslb", Fixed("lb")),
    ("masskg", Si("g", 1)),
    ("masst", Fixed("t")),
    ("lengthmm", Si("m", -1)),
    ("lengthcm", Fixed("cm")),
    ("lengthin", Fixed("in")),
    ("lengthft", Fixed("ft")),
    ("lengthm", Si("m", 0)),
    ("lengthkm", Si("m", 1)),
    ("lengthmi", Fixed("mi")),
    ("pressurembar", Si("bar", -1)),
    ("pressurebar", Si("bar", 0)),
    ("pressurekbar", Si("bar", 1)),
    ("pressurepa", Si("Pa", 0)),
    ("pressurehpa", Fixed("hPa")),
    ("pressurekpa", Fixed("kPa")),
    ("pressurehg", Fixed("\"Hg")),
    ("radbq", Si("Bq", 0)),
    ("radci", Si("Ci", 0)),
    ("radgy", Si("Gy", 0)),
    ("radrad", Si("rad", 0)),
    ("radsv", Si("Sv", 0)),
    ("radmsv", Si("Sv", -1)),
    ("radusv", Si("Sv", -2)),
    ("radrem", Si("rem", 0)),
    ("radexpckg", Si("C/kg", 0)),
    ("radr", Si("R", 0)),
    ("radsvh", Si("Sv/h", 0)),
    ("radmsvh", Si("Sv/h", -1)),
    ("radusvh", Si("Sv/h", -2)),
    ("rotrpm", Fixed("rpm")),
    ("rothz", Si("Hz", 0)),
    ("rotkhz", Si("Hz", 1)),
    ("rotmhz", Si("Hz", 2)),
    ("rotghz", Si("Hz", 3)),
    ("rotrads", Fixed("rad/s")),
    ("rotdegs", Fixed("°/s")),
    ("celsius", Fixed("°C")),
    ("fahrenheit", Fixed("°F")),
    ("kelvin", Fixed("K")),
    ("hertz", Si("Hz", 0)),
    ("cps", Count("c/s")),
    ("ops", Count("ops/s")),
    ("reqps", Count("req/s")),
    ("rps", Count("rd/s")),
    ("wps", Count("wr/s")),
    ("iops", Count("io/s")),
    ("eps", Count("evt/s")),
    ("mps", Count("msg/s")),
    ("recps", Count("rec/s")),
    ("rowsps", Count("rows/s")),
    ("cpm", Count("c/m")),
    ("opm", Count("ops/m")),
    ("reqpm", Count("req/m")),
    ("rpm", Count("rd/m")),
    ("wpm", Count("wr/m")),
    ("epm", Count("evts/m")),
    ("mpm", Count("msgs/m")),
    ("recpm", Count("rec/m")),
    ("rowspm", Count("rows/m")),
    ("velocityms", Fixed("m/s")),
    ("velocitykmh", Fixed("km/h")),
    ("velocitymph", Fixed("mph")),
    ("velocityknot", Fixed("kn")),
    ("mlitre", Si("L", -1)),
    ("litre", Si("L", 0)),
    ("m3", Fixed("m³")),
    ("Nm3", Fixed("Nm³")),
    ("dm3", Fixed("dm³")),
    ("gallons", Fixed("gal")),
];

const SI: [&str; 14] = ["f", "p", "n", "µ", "m", "", "k", "M", "G", "T", "P", "E", "Z", "Y"];
const SI_ONE: i32 = 5;
const BINARY: [&str; 9] = ["", "Ki", "Mi", "Gi", "Ti", "Pi", "Ei", "Zi", "Yi"];
const COUNTED: [&str; 5] = ["", "K", "M", "B", "T"];
const SHORT: [&str; 9] = ["", " K", " Mil", " Bil", " Tri", " Quadr", " Quint", " Sext", " Sept"];

/// As few digits as still tell the value apart, or exactly as many as asked for.
fn digits(v: f64, decimals: Option<usize>) -> String {
    if !v.is_finite() {
        return match v {
            _ if v.is_nan() => "NaN".into(),
            _ if v > 0.0 => "∞".into(),
            _ => "-∞".into(),
        };
    }
    let decimals = decimals.map_or_else(|| usual_decimals(v), |d| d.min(100));
    if v == 0.0 {
        return format!("{:.decimals$}", 0.0);
    }
    let factor = 10f64.powi(decimals.min(300) as i32);
    let rounded = (v * factor + 0.5).floor() / factor;
    if rounded != 0.0 && (rounded.abs() < 1e-6 || rounded.abs() >= 1e21) {
        return format!("{rounded:e}");
    }
    let mut text = format!("{}", if rounded == 0.0 { 0.0 } else { rounded });
    let held = text.find('.').map_or(0, |at| text.len() - at - 1);
    if held < decimals {
        if held == 0 {
            text.push('.');
        }
        text.extend(std::iter::repeat_n('0', decimals - held));
    }
    text
}

/// Two or three figures: none for a whole number.
fn usual_decimals(v: f64) -> usize {
    if v == 0.0 || v % 1.0 == 0.0 {
        return 0;
    }
    let log = v.abs().log10().floor() as i32;
    let mut decimals = 1 - log;
    if v.abs() / 10f64.powi(-decimals) > 2.25 {
        decimals += 1;
    }
    decimals.max(0) as usize
}

/// `v` moved by powers of `base` until it is readable, and the step of `count` it landed on,
/// counting from `first`.
fn scaled(v: f64, base: f64, first: i32, count: usize, decimals: Option<usize>) -> (String, usize) {
    if !v.is_finite() {
        return (digits(v, None), first as usize);
    }
    let power = match v == 0.0 {
        true => 0,
        // The small push keeps an exact power of the base in its own step.
        false => (v.abs().log10() / base.log10() + 1e-12).floor() as i32,
    };
    let last = count as i32 - 1;
    let moved = power.clamp(-first, last - first);
    let at = (first + power).clamp(0, last) as usize;
    (digits(v / base.powi(moved), decimals), at)
}

fn written(kind: Kind, v: f64, decimals: Option<usize>) -> String {
    match kind {
        Fixed(unit) => format!("{} {unit}", digits(v, decimals)),
        Si(unit, offset) => {
            let (text, at) = scaled(v, 1000.0, SI_ONE + offset, SI.len(), decimals);
            format!("{text} {}{unit}", SI[at]).trim_end().to_owned()
        }
        Bin(unit, offset) => {
            let (text, at) = scaled(v, 1024.0, offset, BINARY.len(), decimals);
            format!("{text} {}{unit}", BINARY[at])
        }
        Count(unit) => {
            let (text, at) = scaled(v, 1000.0, 0, COUNTED.len(), decimals);
            format!("{text}{} {unit}", COUNTED[at])
        }
        Money(symbol, after) => {
            let sign = if v < 0.0 { "-" } else { "" };
            let (text, at) = scaled(v.abs(), 1000.0, 0, COUNTED.len(), decimals);
            match after {
                true => format!("{sign}{text}{}{symbol}", COUNTED[at]),
                false => format!("{sign}{symbol}{text}{}", COUNTED[at]),
            }
        }
    }
}

/// A length already moved into `unit`, which takes an "s" above one.
fn many(v: f64, decimals: Option<usize>, unit: &str) -> String {
    let plural = v.abs() > 1.0 && matches!(unit, "min" | "hour" | "day" | "week" | "year");
    format!("{} {unit}{}", digits(v, decimals), if plural { "s" } else { "" })
}

/// The first step whose limit `size` stays under gives the unit: (limit, divisor, name).
fn stepped(v: f64, decimals: Option<usize>, steps: &[(f64, f64, &str)]) -> String {
    let step = steps.iter().find(|s| v.abs() < s.0).unwrap_or(&steps[steps.len() - 1]);
    many(v / step.1, decimals, step.2)
}

/// The units of time, which move to the next larger one as they grow.
fn elapsed(unit: &str, v: f64, decimals: Option<usize>) -> Option<String> {
    const INF: f64 = f64::INFINITY;
    // The unit the value is in is written without a plural.
    let own = |name: &str| format!("{} {name}", digits(v, decimals));
    Some(match unit {
        "ns" if v.abs() < 1e3 => own("ns"),
        "ns" => stepped(
            v,
            decimals,
            &[
                (1e6, 1e3, "µs"),
                (1e9, 1e6, "ms"),
                (6e10, 1e9, "s"),
                (3.6e12, 6e10, "min"),
                (8.64e13, 3.6e12, "hour"),
                (INF, 8.64e13, "day"),
            ],
        ),
        "µs" if v.abs() < 1e3 => own("µs"),
        "µs" => stepped(v, decimals, &[(1e6, 1e3, "ms"), (INF, 1e6, "s")]),
        "ms" if v.abs() < 1e3 => own("ms"),
        "ms" => stepped(
            v,
            decimals,
            &[
                (6e4, 1e3, "s"),
                (3.6e6, 6e4, "min"),
                (8.64e7, 3.6e6, "hour"),
                (3.1536e10, 8.64e7, "day"),
                (INF, 3.1536e10, "year"),
            ],
        ),
        "s" | "timeticks" => return Some(seconds(if unit == "s" { v } else { v / 100.0 }, decimals)),
        "m" if v.abs() < 60.0 => own("min"),
        "m" => stepped(
            v,
            decimals,
            &[
                (1440.0, 60.0, "hour"),
                (10080.0, 1440.0, "day"),
                (604_800.0, 10080.0, "week"),
                (INF, 525_948.0, "year"),
            ],
        ),
        "h" if v.abs() < 24.0 => own("hour"),
        "h" => stepped(
            v,
            decimals,
            &[(168.0, 24.0, "day"), (8760.0, 168.0, "week"), (INF, 8760.0, "year")],
        ),
        "d" => stepped(
            v,
            decimals,
            &[(7.0, 1.0, "day"), (365.0, 7.0, "week"), (INF, 365.0, "year")],
        ),
        "dtdurationms" => spelled(v, 1.0, "millisecond", decimals),
        "dtdurations" => spelled(v, 1000.0, "second", decimals),
        "dtdurationcompactms" => compact(v, 1.0, "ms", decimals),
        "dtdurationcompacts" => compact(v, 1000.0, "s", decimals),
        "dthms" => hms(v),
        "dtdhms" => {
            let days = (v.abs() / 86_400.0).floor();
            let rest = hms(v.abs() - days * 86_400.0);
            let sign = if v < 0.0 { " ago" } else { "" };
            match days > 0.0 {
                true => format!("{days} d {rest}{sign}"),
                false => format!("{rest}{sign}"),
            }
        }
        "clockms" => clock_face(v, decimals),
        "clocks" => clock_face(v * 1000.0, decimals),
        _ => return None,
    })
}

fn seconds(v: f64, decimals: Option<usize>) -> String {
    let size = v.abs();
    if size == 0.0 {
        return "0 s".into();
    }
    if (1.0..60.0).contains(&size) {
        return format!("{} s", digits(v, decimals));
    }
    let (factor, unit) = match size {
        s if s < 1e-6 => (1e9, "ns"),
        s if s < 1e-3 => (1e6, "µs"),
        s if s < 1.0 => (1e3, "ms"),
        s if s < 3600.0 => (1.0 / 60.0, "min"),
        s if s < 86_400.0 => (1.0 / 3600.0, "hour"),
        s if s < 604_800.0 => (1.0 / 86_400.0, "day"),
        s if s < 31_536_000.0 => (1.0 / 604_800.0, "week"),
        _ => (1.0 / 3.155_69e7, "year"),
    };
    many(v * factor, decimals, unit)
}

/// Year, month, week, day, hour, minute, second and millisecond, in milliseconds.
const SPANS: [(f64, &str, &str); 8] = [
    (3.1536e10, "year", "y"),
    (2.592e9, "month", "mo"),
    (6.048e8, "week", "w"),
    (8.64e7, "day", "d"),
    (3.6e6, "hour", "h"),
    (6e4, "minute", "m"),
    (1e3, "second", "s"),
    (1.0, "millisecond", "ms"),
];

/// The whole spans in `size` milliseconds from the largest one on, as many as `decimals` adds
/// to the first.
fn spans(size: f64, decimals: Option<usize>) -> Vec<(f64, usize)> {
    let (mut rest, mut left) = (size, decimals.unwrap_or(0) as i64);
    let mut found = Vec::new();
    for (i, (span, ..)) in SPANS.iter().enumerate() {
        if left < 0 {
            break;
        }
        if rest / span >= 1.0 || !found.is_empty() {
            found.push(((rest / span).floor(), i));
            rest %= span;
            left -= 1;
        }
    }
    found
}

/// Less than one millisecond, with the decimals it takes to show it.
fn fraction(size: f64, decimals: Option<usize>) -> String {
    let text = digits(size, decimals);
    match text.parse() == Ok(0.0) {
        true => digits(size, None),
        false => text,
    }
}

fn spelled(v: f64, scale: f64, unit: &str, decimals: Option<usize>) -> String {
    if v == 0.0 {
        return format!("0 {unit}s");
    }
    if v < 0.0 {
        return format!("{} ago", spelled(-v, scale, unit, decimals));
    }
    let size = v * scale;
    let parts: Vec<String> = spans(size, decimals)
        .into_iter()
        .map(|(n, i)| format!("{n} {}{}", SPANS[i].1, if n == 1.0 { "" } else { "s" }))
        .collect();
    if !parts.is_empty() {
        return parts.join(", ");
    }
    let text = fraction(size, decimals);
    let plural = if text.parse() == Ok(1.0) { "" } else { "s" };
    format!("{text} millisecond{plural}")
}

fn compact(v: f64, scale: f64, unit: &str, decimals: Option<usize>) -> String {
    if v == 0.0 {
        return format!("0{unit}");
    }
    let sign = if v < 0.0 { " ago" } else { "" };
    let size = (v.abs() * scale * 1e6).round() / 1e6;
    let parts: Vec<String> = spans(size, decimals)
        .into_iter()
        .filter(|p| p.0 > 0.0)
        .map(|(n, i)| format!("{n}{}", SPANS[i].2))
        .collect();
    match parts.is_empty() {
        true => format!("{}ms{sign}", fraction(size, decimals)),
        false => format!("{}{sign}", parts.join(" ")),
    }
}

/// Hours, minutes and seconds, two figures each.
fn hms(seconds: f64) -> String {
    let total = seconds.abs().floor() as u64;
    let sign = if seconds < 0.0 { " ago" } else { "" };
    format!("{:02}:{:02}:{:02}{sign}", total / 3600, total % 3600 / 60, total % 60)
}

/// A length in milliseconds as a clock with its letters; fewer `decimals` drop the small parts.
fn clock_face(ms: f64, decimals: Option<usize>) -> String {
    if ms < 0.0 {
        return format!("{} ago", clock_face(-ms, decimals));
    }
    let total = ms.floor() as u64;
    let (h, m, s, l) = (total / 3_600_000, total / 60_000 % 60, total / 1000 % 60, total % 1000);
    let full = format!("{m:02}m:{s:02}s:{l:03}ms");
    match total {
        0..1000 => format!("{l:03}ms"),
        1000..60_000 if decimals == Some(0) => format!("{s:02}s"),
        1000..60_000 => format!("{s:02}s:{l:03}ms"),
        60_000..3_600_000 => match decimals {
            Some(0) => format!("{m:02}m"),
            Some(1) => format!("{m:02}m:{s:02}s"),
            _ => full,
        },
        _ => match decimals {
            Some(0) => format!("{h}h"),
            Some(1) => format!("{h}h:{m:02}m"),
            Some(2) => format!("{h}h:{m:02}m:{s:02}s"),
            _ => format!("{h}h:{full}"),
        },
    }
}

/// How long ago, or how far ahead, in words.
fn from_now(seconds_ago: f64) -> String {
    let s = seconds_ago.abs();
    let (minutes, hours, days) = ((s / 60.0).round(), (s / 3600.0).round(), (s / 86_400.0).round());
    let length = match () {
        () if s < 45.0 => "a few seconds".into(),
        () if s < 90.0 => "a minute".into(),
        () if minutes < 45.0 => format!("{minutes} minutes"),
        () if minutes < 90.0 => "an hour".into(),
        () if hours < 22.0 => format!("{hours} hours"),
        () if hours < 36.0 => "a day".into(),
        () if days < 26.0 => format!("{days} days"),
        () if days < 46.0 => "a month".into(),
        () if days < 320.0 => format!("{} months", (days / 30.44).round()),
        () if days < 548.0 => "a year".into(),
        () => format!("{} years", (days / 365.25).round()),
    };
    match seconds_ago < 0.0 {
        true => format!("in {length}"),
        false => format!("{length} ago"),
    }
}

/// Words written the way dashboards spell date patterns, turned into chrono's. Read once from
/// the left, the longest word first, so nothing already turned is read again.
pub(crate) fn pattern(wanted: &str) -> String {
    const WORDS: [(&str, &str); 15] = [
        ("YYYY", "%Y"),
        ("MMMM", "%B"),
        ("dddd", "%A"),
        ("MMM", "%b"),
        ("ddd", "%a"),
        ("SSS", "%3f"),
        ("YY", "%y"),
        ("MM", "%m"),
        ("DD", "%d"),
        ("HH", "%H"),
        ("hh", "%I"),
        ("mm", "%M"),
        ("ss", "%S"),
        ("A", "%p"),
        ("%", "%%"),
    ];
    let mut out = String::new();
    let mut rest = wanted;
    while let Some(next) = rest.chars().next() {
        match WORDS.iter().find(|w| rest.starts_with(w.0)) {
            Some((theirs, ours)) => {
                out.push_str(ours);
                rest = &rest[theirs.len()..];
            }
            None => {
                out.push(next);
                rest = &rest[next.len_utf8()..];
            }
        }
    }
    out
}

/// A moment in milliseconds written as the unit asks, `None` when the unit is not a date.
pub fn date(unit: &str, millis: f64, now: DateTime<Utc>) -> Option<String> {
    let wanted = match unit {
        "dateTimeAsIso" | "dateTimeAsIsoNoDateIfToday" => "%Y-%m-%d %H:%M:%S",
        "dateTimeAsUS" | "dateTimeAsUSNoDateIfToday" => "%m/%d/%Y %-I:%M:%S %P",
        "dateTimeAsLocal" | "dateTimeAsLocalNoDateIfToday" => "%d %b %Y %H:%M:%S",
        "dateTimeAsSystem" => "%Y-%m-%d %H:%M:%S",
        "dateTimeFromNow" => "",
        _ => unit.strip_prefix("time:")?,
    };
    let when = DateTime::from_timestamp_millis(millis as i64)?;
    if unit == "dateTimeFromNow" {
        let ago = (now - when).num_milliseconds() as f64 / 1000.0;
        return Some(from_now(ago));
    }
    if unit.ends_with("IfToday") && when.date_naive() == now.date_naive() {
        let time = if unit.starts_with("dateTimeAsUS") {
            "%-I:%M:%S %P"
        } else {
            "%H:%M:%S"
        };
        return Some(when.format(time).to_string());
    }
    let wanted = match unit.starts_with("time:") {
        true => pattern(wanted),
        false => wanted.to_owned(),
    };
    let mut out = String::new();
    // A pattern chrono cannot read must not end the page.
    std::fmt::Write::write_fmt(&mut out, format_args!("{}", when.format(&wanted))).ok()?;
    Some(format!("{out} UTC"))
}

/// A value with its unit, as every panel writes it.
pub fn format(unit: &str, decimals: Option<usize>, v: f64) -> String {
    // Without a unit the number is written the way charts write theirs.
    let plain = || match decimals {
        Some(_) => digits(v, decimals),
        None => number(v),
    };
    let text = || digits(v, decimals);
    if let Some(date) = date(unit, v, Utc::now()) {
        return date;
    }
    if let Some((kind, own)) = unit.split_once(':') {
        return match kind {
            "prefix" => format!("{own}{}", text()),
            "suffix" => format!("{} {own}", text()),
            "currency" => written(Money(own, false), v, decimals),
            "si" => {
                // A leading prefix letter says where the unit starts, as in `si:mF`.
                let mut letters = own.chars();
                let first = letters.next().map(String::from).unwrap_or_default();
                let at = SI.iter().position(|p| !p.is_empty() && *p == first);
                let (offset, name) = match at {
                    Some(at) if !letters.as_str().is_empty() => (at as i32 - SI_ONE, letters.as_str()),
                    _ => (0, own),
                };
                let (number, step) = scaled(v, 1000.0, SI_ONE + offset, SI.len(), decimals);
                format!("{number} {}{name}", SI[step]).trim_end().to_owned()
            }
            "count" => {
                let (number, step) = scaled(v, 1000.0, 0, COUNTED.len(), decimals);
                format!("{number}{} {own}", COUNTED[step])
            }
            _ => format!("{} {unit}", text()),
        };
    }
    if let Some((_, kind)) = UNITS.iter().find(|u| u.0 == unit) {
        return written(*kind, v, decimals);
    }
    if let Some(length) = elapsed(unit, v, decimals) {
        return length;
    }
    match unit {
        "" | "string" => plain(),
        "none" => text(),
        "short" => {
            let (number, step) = scaled(v, 1000.0, 0, SHORT.len(), decimals);
            format!("{number}{}", SHORT[step])
        }
        "percent" => format!("{}%", text()),
        "percentunit" => format!("{}%", digits(v * 100.0, decimals)),
        "pressurepsi" => {
            let (number, step) = scaled(v, 1000.0, 0, 3, decimals);
            format!("{number}{}", ["psi", "ksi", "Mpsi"][step])
        }
        "sci" => {
            let written = match decimals {
                Some(decimals) => format!("{v:.decimals$e}"),
                None => format!("{v:e}"),
            };
            match written.contains("e-") {
                true => written,
                false => written.replace('e', "e+"),
            }
        }
        "locale" => {
            let mut said = format!("{:.*}", decimals.unwrap_or(3).min(100), v);
            if decimals.is_none() && said.contains('.') {
                said.truncate(said.trim_end_matches('0').trim_end_matches('.').len());
            }
            grouped(&said)
        }
        "ordinal" => {
            let n = v.round() as i64;
            let letters = match (n % 10, n % 100) {
                (_, 11..=13) => "th",
                (1, _) => "st",
                (2, _) => "nd",
                (3, _) => "rd",
                _ => "th",
            };
            format!("{n}{letters}")
        }
        "hex" | "hex0x" => {
            let shown: f64 = digits(v, decimals).parse().unwrap_or(v);
            let prefix = if unit == "hex0x" { "0x" } else { "" };
            format!("{}{prefix}{}", if shown < 0.0 { "-" } else { "" }, hex(shown.abs()))
        }
        "bool" => (if v == 0.0 { "False" } else { "True" }).into(),
        "bool_yes_no" => (if v == 0.0 { "No" } else { "Yes" }).into(),
        "bool_on_off" => (if v == 0.0 { "Off" } else { "On" }).into(),
        // A unit nobody listed is written after the number.
        other => format!("{} {other}", text()),
    }
}

/// `v`, not negative, in base 16 with up to eight places after the point.
fn hex(v: f64) -> String {
    let mut out = format!("{:X}", v.trunc() as u64);
    let mut rest = v.fract();
    if rest > 0.0 {
        out.push('.');
        for _ in 0..8 {
            rest *= 16.0;
            out.push_str(&format!("{:X}", rest.trunc() as u8));
            rest = rest.fract();
            if rest == 0.0 {
                break;
            }
        }
    }
    out
}

/// Thousands set apart by commas.
fn grouped(text: &str) -> String {
    let (sign, rest) = text.strip_prefix('-').map_or(("", text), |r| ("-", r));
    let (whole, tail) = rest.split_at(rest.find('.').unwrap_or(rest.len()));
    let mut out = String::new();
    for (i, c) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{sign}{out}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_unit_of_the_list_writes_a_small_and_a_large_value() {
        let mut seen = 0;
        let mut wrong = Vec::new();
        for line in include_str!("../../docs/parity/units.tsv").lines() {
            let columns: Vec<&str> = line.split('\t').collect();
            // Without a value the text changes with the clock, another test writes it.
            if line.starts_with('#') || columns[1] != "done" || columns[2].is_empty() {
                continue;
            }
            for (value, said) in [(columns[2], columns[3]), (columns[4], columns[5])] {
                let found = format(columns[0], None, value.parse().unwrap());
                if found != said {
                    wrong.push(format!("{} {value}: '{found}' not '{said}'", columns[0]));
                }
            }
            seen += 1;
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert!(seen > 260);
    }

    #[test]
    fn custom_units_and_decimals_are_followed() {
        for (unit, v, said) in [
            ("", 1234.5, "1234.5"),
            ("bytes", 0.0, "0 B"),
            ("kbytes", 2048.0, "2 MiB"),
            ("currencyUSD", -2500.0, "-$2.50K"),
            ("currency:Fr", 5.0, "Fr5"),
            ("si:mF", 1500.0, "1.50 F"),
            ("count:cars", 2000.0, "2K cars"),
            ("suffix:apples", 3.0, "3 apples"),
            ("prefix:#", 3.0, "#3"),
            ("widgets", 3.0, "3 widgets"),
        ] {
            assert_eq!(format(unit, None, v), said, "{unit}");
        }
        assert_eq!(format("percent", Some(2), 12.0), "12.00%");
    }

    #[test]
    fn dates_follow_the_pattern_and_survive_a_bad_one() {
        let now = DateTime::from_timestamp(1_798_070_400 + 7200, 0).unwrap();
        let at = 1_798_070_400_000.0;
        assert_eq!(date("dateTimeAsIso", at, now).unwrap(), "2026-12-24 00:00:00 UTC");
        assert_eq!(date("time:DD/MM/YYYY HH:mm", at, now).unwrap(), "24/12/2026 00:00 UTC");
        assert_eq!(date("dateTimeFromNow", at, now).unwrap(), "2 hours ago");
        let long = date("time:dddd DD MMM YYYY hh:mm A", at, now).unwrap();
        assert_eq!(long, "Thursday 24 Dec 2026 12:00 AM UTC");
        assert_eq!(date("ms", at, now), None);
        assert!(date("time:%", at, now).is_some());
    }
}
