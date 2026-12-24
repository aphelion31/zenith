//! How a value with a unit is written: scaled, suffixed or as a date.
//! Dependencies: chrono. Main: `format`, `date`. Side effects: None.

use chrono::{DateTime, Utc};

use super::chart::number;

const BINARY: [&str; 6] = ["", "Ki", "Mi", "Gi", "Ti", "Pi"];
const DECIMAL: [&str; 6] = ["", "k", "M", "G", "T", "P"];
const SHORT: [&str; 6] = ["", " K", " Mil", " Bil", " Tri", " Quad"];

fn digits(v: f64, decimals: Option<usize>) -> String {
    match decimals {
        Some(decimals) => format!("{v:.decimals$}"),
        None => number(v),
    }
}

/// `v` moved down by `base` until it is readable, with the prefix it took.
fn scaled(v: f64, base: f64, prefixes: &[&str], first: usize, decimals: Option<usize>) -> (String, String) {
    let (mut v, mut at) = (v, first.min(prefixes.len() - 1));
    while v.abs() >= base && at + 1 < prefixes.len() {
        v /= base;
        at += 1;
    }
    (digits(v, decimals), prefixes[at].to_owned())
}

/// A length of time given in seconds, in the largest unit that keeps it at least one.
fn duration(seconds: f64, decimals: Option<usize>) -> String {
    let size = seconds.abs();
    let (factor, suffix) = match size {
        0.0 => (1.0, "s"),
        s if s < 1e-6 => (1e9, "ns"),
        s if s < 1e-3 => (1e6, "µs"),
        s if s < 1.0 => (1e3, "ms"),
        s if s < 60.0 => (1.0, "s"),
        s if s < 3600.0 => (1.0 / 60.0, "min"),
        s if s < 86_400.0 => (1.0 / 3600.0, "h"),
        s if s < 31_536_000.0 => (1.0 / 86_400.0, "d"),
        _ => (1.0 / 31_536_000.0, "y"),
    };
    format!("{} {suffix}", digits(seconds * factor, decimals))
}

/// The hours, minutes and seconds of a length of time, as a clock shows them.
fn clock_face(seconds: f64, millis: bool) -> String {
    let sign = if seconds < 0.0 { "-" } else { "" };
    let total = (seconds.abs() * 1000.0).round() as u64;
    let (h, m, s) = (total / 3_600_000, total / 60_000 % 60, total / 1000 % 60);
    let tail = if millis {
        format!(".{:03}", total % 1000)
    } else {
        String::new()
    };
    match h {
        0 => format!("{sign}{m:02}:{s:02}{tail}"),
        _ => format!("{sign}{h:02}:{m:02}:{s:02}{tail}"),
    }
}

/// Words written the way dashboards spell date patterns, turned into chrono's. Read once from
/// the left, the longest word first, so nothing already turned is read again.
fn pattern(wanted: &str) -> String {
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
        "dateTimeAsUS" | "dateTimeAsUSNoDateIfToday" => "%m/%d/%Y %I:%M:%S %p",
        "dateTimeAsLocal" | "dateTimeAsLocalNoDateIfToday" => "%d %b %Y %H:%M:%S",
        "dateTimeAsSystem" => "%Y-%m-%d %H:%M:%S",
        "dateTimeFromNow" => "",
        _ => unit.strip_prefix("time:")?,
    };
    let when = DateTime::from_timestamp_millis(millis as i64)?;
    if unit == "dateTimeFromNow" {
        let ago = (now - when).num_milliseconds() as f64 / 1000.0;
        let length = duration(ago.abs().round(), Some(0));
        return Some(if ago < 0.0 {
            format!("in {length}")
        } else {
            format!("{length} ago")
        });
    }
    if unit.ends_with("IfToday") && when.date_naive() == now.date_naive() {
        return Some(when.format("%H:%M:%S").to_string());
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
    let plain = || digits(v, decimals);
    let with = |suffix: &str| format!("{} {suffix}", digits(v, decimals));
    let prefixed = |base, prefixes: &[&str], first, suffix: &str| {
        let (value, prefix) = scaled(v, base, prefixes, first, decimals);
        format!("{value} {}{suffix}", prefix.trim_start()).trim_end().to_owned()
    };
    if let Some(date) = date(unit, v, Utc::now()) {
        return date;
    }
    if let Some((kind, text)) = unit.split_once(':') {
        return match kind {
            "prefix" => format!("{text}{}", plain()),
            "suffix" => format!("{}{text}", plain()),
            "currency" => format!("{text}{}", prefixed(1000.0, &SHORT, 0, "")),
            "si" => prefixed(1000.0, &DECIMAL, 0, text),
            "count" => with(text),
            _ => with(unit),
        };
    }
    match unit {
        "" | "none" | "string" => plain(),
        "short" => prefixed(1000.0, &SHORT, 0, ""),
        "percent" => format!("{}%", plain()),
        "percentunit" => format!("{}%", digits(v * 100.0, decimals)),
        "humidity" => format!("{}%H", plain()),
        "bytes" => prefixed(1024.0, &BINARY, 0, "B"),
        "kbytes" => prefixed(1024.0, &BINARY, 1, "B"),
        "mbytes" => prefixed(1024.0, &BINARY, 2, "B"),
        "gbytes" => prefixed(1024.0, &BINARY, 3, "B"),
        "tbytes" => prefixed(1024.0, &BINARY, 4, "B"),
        "pbytes" => prefixed(1024.0, &BINARY, 5, "B"),
        "bits" => prefixed(1024.0, &BINARY, 0, "b"),
        "decbytes" => prefixed(1000.0, &DECIMAL, 0, "B"),
        "deckbytes" => prefixed(1000.0, &DECIMAL, 1, "B"),
        "decmbytes" => prefixed(1000.0, &DECIMAL, 2, "B"),
        "decgbytes" => prefixed(1000.0, &DECIMAL, 3, "B"),
        "dectbytes" => prefixed(1000.0, &DECIMAL, 4, "B"),
        "decpbytes" => prefixed(1000.0, &DECIMAL, 5, "B"),
        "decbits" => prefixed(1000.0, &DECIMAL, 0, "b"),
        "pps" => prefixed(1000.0, &DECIMAL, 0, "p/s"),
        "binBps" => prefixed(1024.0, &BINARY, 0, "B/s"),
        "Bps" => prefixed(1000.0, &DECIMAL, 0, "B/s"),
        "binbps" => prefixed(1024.0, &BINARY, 0, "b/s"),
        "bps" => prefixed(1000.0, &DECIMAL, 0, "b/s"),
        "KiBs" => prefixed(1024.0, &BINARY, 1, "B/s"),
        "MiBs" => prefixed(1024.0, &BINARY, 2, "B/s"),
        "GiBs" => prefixed(1024.0, &BINARY, 3, "B/s"),
        "KBs" => prefixed(1000.0, &DECIMAL, 1, "B/s"),
        "MBs" => prefixed(1000.0, &DECIMAL, 2, "B/s"),
        "GBs" => prefixed(1000.0, &DECIMAL, 3, "B/s"),
        "Kibits" => prefixed(1024.0, &BINARY, 1, "b/s"),
        "Mibits" => prefixed(1024.0, &BINARY, 2, "b/s"),
        "Gibits" => prefixed(1024.0, &BINARY, 3, "b/s"),
        "Kbits" => prefixed(1000.0, &DECIMAL, 1, "b/s"),
        "Mbits" => prefixed(1000.0, &DECIMAL, 2, "b/s"),
        "Gbits" => prefixed(1000.0, &DECIMAL, 3, "b/s"),
        "hertz" => prefixed(1000.0, &DECIMAL, 0, "Hz"),
        "rothz" => prefixed(1000.0, &DECIMAL, 0, "rpm"),
        "watt" => prefixed(1000.0, &DECIMAL, 0, "W"),
        "kwatt" => prefixed(1000.0, &DECIMAL, 1, "W"),
        "watth" => prefixed(1000.0, &DECIMAL, 0, "Wh"),
        "kwatth" => prefixed(1000.0, &DECIMAL, 1, "Wh"),
        "joule" => prefixed(1000.0, &DECIMAL, 0, "J"),
        "volt" => prefixed(1000.0, &DECIMAL, 0, "V"),
        "amp" => prefixed(1000.0, &DECIMAL, 0, "A"),
        "lengthm" => prefixed(1000.0, &DECIMAL, 0, "m"),
        "lengthkm" => prefixed(1000.0, &DECIMAL, 1, "m"),
        "lengthmm" => with("mm"),
        "massg" => prefixed(1000.0, &DECIMAL, 0, "g"),
        "masskg" => prefixed(1000.0, &DECIMAL, 1, "g"),
        "ns" => duration(v / 1e9, decimals),
        "µs" => duration(v / 1e6, decimals),
        "ms" => duration(v / 1e3, decimals),
        "s" | "dtdurations" => duration(v, decimals),
        "m" => duration(v * 60.0, decimals),
        "h" => duration(v * 3600.0, decimals),
        "d" => duration(v * 86_400.0, decimals),
        "dtdurationms" => duration(v / 1e3, decimals),
        "timeticks" => duration(v / 100.0, decimals),
        "clocks" => clock_face(v, false),
        "clockms" => clock_face(v / 1e3, true),
        "reqps" => with("req/s"),
        "ops" => with("ops/s"),
        "rps" => with("reads/s"),
        "wps" => with("writes/s"),
        "iops" => with("IO/s"),
        "cps" => with("counts/s"),
        "opm" => with("ops/min"),
        "reqpm" => with("req/min"),
        "eps" => with("events/s"),
        "mps" => with("msg/s"),
        "recps" => with("records/s"),
        "rowsps" => with("rows/s"),
        "celsius" => with("°C"),
        "fahrenheit" => with("°F"),
        "kelvin" => with("K"),
        "velocityms" => with("m/s"),
        "velocitykmh" => with("km/h"),
        "velocitymph" => with("mph"),
        "velocityknot" => with("kn"),
        "pressurembar" => with("mbar"),
        "pressurebar" => with("bar"),
        "pressurehpa" => with("hPa"),
        "pressurekpa" => with("kPa"),
        "pressurepsi" => with("psi"),
        "degree" => format!("{}°", plain()),
        "radian" => with("rad"),
        "grad" => with("gon"),
        "sci" => format!("{:.*e}", decimals.unwrap_or(2), v),
        "locale" => grouped(&digits(v, decimals.or(Some(0)))),
        "hex" => format!("{:X}", v.round() as i64),
        "hex0x" => format!("0x{:X}", v.round() as i64),
        "bool" => (if v == 0.0 { "False" } else { "True" }).into(),
        "bool_yes_no" => (if v == 0.0 { "No" } else { "Yes" }).into(),
        "bool_on_off" => (if v == 0.0 { "Off" } else { "On" }).into(),
        other => match other.strip_prefix("currency").and_then(symbol) {
            Some(symbol) => format!("{symbol}{}", prefixed(1000.0, &SHORT, 0, "")),
            // A unit nobody listed is written after the number.
            None => with(other),
        },
    }
}

fn symbol(code: &str) -> Option<&'static str> {
    Some(match code {
        "USD" => "$",
        "GBP" => "£",
        "EUR" => "€",
        "JPY" | "CNY" => "¥",
        "IDR" => "Rp",
        "INR" => "₹",
        "KRW" => "₩",
        "BRL" => "R$",
        "CHF" => "CHF ",
        "SEK" | "NOK" | "DKK" | "ISK" => "kr ",
        "RUB" => "₽",
        "UAH" => "₴",
        "PLN" => "zł ",
        "BTC" => "₿",
        "ZAR" => "R",
        "PHP" => "₱",
        "VND" => "₫",
        "TRY" => "₺",
        _ => return None,
    })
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
    fn units_scale_and_name_themselves() {
        for (unit, v, said) in [
            ("", 1234.5, "1234.5"),
            ("short", 1500.0, "1.5 K"),
            ("percent", 12.0, "12%"),
            ("percentunit", 0.125, "12.5%"),
            ("bytes", 1536.0, "1.5 KiB"),
            ("decbytes", 1500.0, "1.5 kB"),
            ("kbytes", 2048.0, "2 MiB"),
            ("bps", 2_000_000.0, "2 Mb/s"),
            ("ms", 1500.0, "1.5 s"),
            ("s", 0.002, "2 ms"),
            ("s", 7200.0, "2 h"),
            ("clocks", 3725.0, "01:02:05"),
            ("reqps", 3.0, "3 req/s"),
            ("currencyUSD", 2500.0, "$2.5 K"),
            ("currencyIDR", 5.0, "Rp5"),
            ("celsius", 21.0, "21 °C"),
            ("locale", 1_234_567.0, "1,234,567"),
            ("bool_yes_no", 1.0, "Yes"),
            ("suffix: apples", 3.0, "3 apples"),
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
        assert_eq!(date("dateTimeFromNow", at, now).unwrap(), "2 h ago");
        let long = date("time:dddd DD MMM YYYY hh:mm A", at, now).unwrap();
        assert_eq!(long, "Thursday 24 Dec 2026 12:00 AM UTC");
        assert_eq!(date("ms", at, now), None);
        assert!(date("time:%", at, now).is_some());
    }
}
