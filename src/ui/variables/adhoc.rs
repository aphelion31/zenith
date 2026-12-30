//! Ad hoc filters: label matchers a viewer adds, written into every selector of the Prometheus and
//! Loki queries of one data source, and labels their sums and averages are split by.

use std::{collections::BTreeSet, ops::Range, sync::LazyLock};

use regex::Regex;

/// `job=api`, `job=~"a.*"` or `job|=~|a.*` as label, operator and value.
pub(crate) fn parse(typed: &str) -> Option<(String, &'static str, String)> {
    let typed = typed.trim();
    let end = typed.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
    let (label, rest) = typed.split_at(end);
    if label.is_empty() || label.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let rest = rest.trim_start();
    let piped = rest.strip_prefix('|');
    let rest = piped.unwrap_or(rest);
    let operator = ["=~", "!~", "!=", "="].into_iter().find(|op| rest.starts_with(op))?;
    let mut value = &rest[operator.len()..];
    if piped.is_some() {
        value = value.strip_prefix('|')?;
    } else {
        value = value.trim();
        value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
    }
    Some((label.to_owned(), operator, value.to_owned()))
}

/// The matcher `job="api"`, quoted and escaped.
pub(crate) fn written(label: &str, operator: &str, value: &str) -> String {
    let value = value.replace('\\', r"\\").replace('"', "\\\"").replace('\n', r"\n");
    format!("{label}{operator}\"{value}\"")
}

pub(super) fn matcher(typed: &str) -> Option<String> {
    parse(typed).map(|(label, operator, value)| written(&label, operator, &value))
}

/// The label of `by job`, or of `job|groupBy|` as other tools write it into addresses.
pub(super) fn grouping(typed: &str) -> Option<String> {
    let typed = typed.trim();
    let label = match typed.split_once('|') {
        Some((label, rest)) => rest.split('|').next().filter(|op| *op == "groupBy").map(|_| label)?,
        None => typed.strip_prefix("by ")?.trim(),
    };
    let named = !label.is_empty() && label.bytes().all(|b| word(b) && b != b':');
    (named && !label.starts_with(|c: char| c.is_ascii_digit())).then(|| label.to_owned())
}

const AGGREGATIONS: [&str; 15] = [
    "sum",
    "min",
    "max",
    "avg",
    "group",
    "stddev",
    "stdvar",
    "count",
    "count_values",
    "bottomk",
    "topk",
    "approx_topk",
    "quantile",
    "limitk",
    "limit_ratio",
];

/// The labels in the parentheses of `by (..)` or `without (..)`, which starts at `from`.
struct List {
    without: bool,
    inner: Range<usize>,
}

impl List {
    fn at(expr: &str, from: usize) -> Option<Self> {
        let rest = expr.get(from..)?;
        let length = rest.bytes().take_while(|b| word(*b)).count();
        let without = match rest[..length].to_ascii_lowercase().as_str() {
            "by" => false,
            "without" => true,
            _ => return None,
        };
        let open = from + length + rest[length..].len() - rest[length..].trim_start().len();
        let text = expr.as_bytes();
        let end = (text.get(open) == Some(&b'(')).then(|| skip(text, open))?;
        (end > open + 1 && text.get(end - 1) == Some(&b')')).then_some(Self {
            without,
            inner: open + 1..end - 1,
        })
    }

    /// The labels with `keys` kept apart too.
    fn with(&self, expr: &str, keys: &[String]) -> String {
        let named = expr[self.inner.clone()].split(',').map(str::trim);
        let mut labels: Vec<&str> = named.filter(|label| !label.is_empty()).collect();
        if self.without {
            labels.retain(|label| !keys.iter().any(|key| key == label));
        } else {
            let missing: Vec<&str> = keys
                .iter()
                .map(String::as_str)
                .filter(|k| !labels.contains(k))
                .collect();
            labels.extend(missing);
        }
        labels.join(", ")
    }
}

/// Splits every aggregation of a query by `keys` too: they join its `by` list, leave its
/// `without` list, or become its list.
pub(super) fn grouped(expr: &str, keys: &[String]) -> String {
    nested(expr, keys, 50)
}

/// `left` more aggregations inside each other are read, what is deeper stays as written.
fn nested(expr: &str, keys: &[String], left: u8) -> String {
    if left == 0 {
        return expr.to_owned();
    }
    let text = expr.as_bytes();
    let next = |from: usize| (from..text.len()).find(|&i| !text[i].is_ascii_whitespace());
    let mut out = String::new();
    let (mut copied, mut at) = (0, 0);
    while at < text.len() {
        match text[at] {
            b'"' | b'\'' | b'`' | b'[' | b'{' => at = skip(text, at),
            b'#' => at = expr[at..].find('\n').map_or(text.len(), |end| at + end),
            byte if word(byte) => {
                let from = at;
                while at < text.len() && word(text[at]) {
                    at += 1;
                }
                let name = expr[from..at].to_ascii_lowercase();
                let aggregates = AGGREGATIONS.contains(&name.as_str());
                // Loki can split these as well, but keeps every label when they have no list.
                if !aggregates && !name.ends_with("_over_time") {
                    continue;
                }
                let Some(open) = next(at) else {
                    break;
                };
                if let Some(list) = List::at(expr, open) {
                    out.push_str(&expr[copied..list.inner.start]);
                    out.push_str(&list.with(expr, keys));
                    copied = list.inner.end;
                    at = copied;
                    continue;
                }
                let close = if text[open] == b'(' { skip(text, open) } else { open };
                if close < open + 2 || text[close - 1] != b')' {
                    continue;
                }
                out.push_str(&expr[copied..=open]);
                out.push_str(&nested(&expr[open + 1..close - 1], keys, left - 1));
                out.push(')');
                (copied, at) = (close, close);
                if let Some(list) = next(close).and_then(|from| List::at(expr, from)) {
                    out.push_str(&expr[close..list.inner.start]);
                    out.push_str(&list.with(expr, keys));
                    copied = list.inner.end;
                    at = copied;
                } else if aggregates {
                    out.push_str(&format!(" by ({})", keys.join(", ")));
                }
            }
            _ => at += 1,
        }
    }
    out.push_str(&expr[copied..]);
    out
}

const LISTS: [&str; 6] = ["by", "without", "on", "ignoring", "group_left", "group_right"];
const WORDS: [&str; 10] = [
    "and", "or", "unless", "bool", "offset", "atan2", "inf", "nan", "start", "end",
];

fn word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b':'
}

/// The position after the string, bracket or parenthesis that starts at `from`.
fn skip(text: &[u8], from: usize) -> usize {
    let open = text[from];
    let close = match open {
        b'{' => b'}',
        b'[' => b']',
        b'(' => b')',
        quote => quote,
    };
    let quoted = close == open;
    let (mut at, mut inside) = (from + 1, 0);
    while at < text.len() {
        match text[at] {
            found if found == close && inside == 0 => return at + 1,
            found if found == close => (at, inside) = (at + 1, inside - 1),
            found if found == open => (at, inside) = (at + 1, inside + 1),
            b'\\' if quoted && open != b'`' => at += 2,
            b'"' | b'\'' | b'`' if !quoted => at = skip(text, at),
            _ => at += 1,
        }
    }
    text.len()
}

/// One place of a query that picks series or lines: `name{inner}`, either half may be missing.
struct Selector<'a> {
    name: &'a str,
    /// What the braces hold.
    inner: Option<Range<usize>>,
    end: usize,
}

/// Every selector of a Prometheus or Loki query. Loki selectors always have braces, a Prometheus
/// metric may be a bare name.
fn selectors(expr: &str, loki: bool) -> Vec<Selector<'_>> {
    let text = expr.as_bytes();
    let next = |from: usize| (from..text.len()).find(|&i| !text[i].is_ascii_whitespace());
    let mut found = Vec::new();
    // The word before the braces.
    let mut name = "";
    let mut at = 0;
    while at < text.len() {
        match text[at] {
            b'"' | b'\'' | b'`' | b'[' => at = skip(text, at),
            b'#' => at = expr[at..].find('\n').map_or(text.len(), |end| at + end),
            b'{' => {
                let end = skip(text, at);
                if text[end - 1] == b'}' {
                    let inner = Some(at + 1..end - 1);
                    found.push(Selector { name, inner, end });
                }
                name = "";
                at = end;
            }
            // Numbers, durations and references nobody filled.
            byte if byte.is_ascii_digit() || byte == b'$' => {
                at += 1;
                while at < text.len() && (word(text[at]) || text[at] == b'.') {
                    at += 1;
                }
            }
            byte if word(byte) => {
                let from = at;
                while at < text.len() && word(text[at]) {
                    at += 1;
                }
                let lower = expr[from..at].to_ascii_lowercase();
                let after = next(at);
                if LISTS.contains(&lower.as_str()) {
                    if let Some(open) = after.filter(|&i| text[i] == b'(') {
                        at = skip(text, open);
                    }
                    continue;
                }
                let following = after.map(|i| {
                    let length = text[i..].iter().take_while(|&&b| word(b)).count();
                    expr[i..i + length].to_ascii_lowercase()
                });
                let braced = after.is_some_and(|i| text[i] == b'{');
                let called = after.is_some_and(|i| text[i] == b'(');
                // `sum by (x) (...)`
                let grouped = matches!(following.as_deref(), Some("by" | "without"));
                let keyword = WORDS.contains(&lower.as_str());
                name = if braced && !keyword { &expr[from..at] } else { "" };
                if !(loki || braced || called || grouped || keyword) {
                    found.push(Selector {
                        name: &expr[from..at],
                        inner: None,
                        end: at,
                    });
                }
            }
            _ => at += 1,
        }
    }
    found
}

/// Adds `matchers` (comma separated) to every selector.
pub(crate) fn matched(expr: &str, matchers: &str, loki: bool) -> String {
    let mut out = String::new();
    let mut copied = 0;
    for selector in selectors(expr, loki) {
        let Some(inner) = selector.inner else {
            out.push_str(&expr[copied..selector.end]);
            out.push_str(&format!("{{{matchers}}}"));
            copied = selector.end;
            continue;
        };
        out.push_str(&expr[copied..inner.end]);
        let held = expr[inner.clone()].trim_end();
        if !(held.is_empty() || held.ends_with(',')) {
            out.push(',');
        }
        out.push_str(matchers);
        copied = inner.end;
    }
    out.push_str(&expr[copied..]);
    out
}

/// The metrics a Prometheus query reads, by name. One picked by a pattern or a variable has none.
pub(crate) fn metrics(expr: &str) -> BTreeSet<String> {
    static NAMED: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#"(?:^|,)\s*(?:__name__\s*=\s*)?"([^"\\$]+)"\s*(?:,|$)"#).ok());
    let within = |inner: Range<usize>| {
        let found = NAMED.as_ref()?.captures(&expr[inner])?;
        Some(found[1].to_owned())
    };
    selectors(expr, false)
        .into_iter()
        .filter(|s| !expr[..s.end - s.name.len()].ends_with('$'))
        .filter_map(|s| match s.name {
            "" => s.inner.and_then(within),
            name => Some(name.to_owned()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matchers_are_quoted() {
        assert_eq!(matcher(" job = api ").as_deref(), Some(r#"job="api""#));
        assert_eq!(matcher(r#"env!~"dev.*""#).as_deref(), Some(r#"env!~"dev.*""#));
        assert_eq!(matcher(r#"a|=~|x"}y\"#).as_deref(), Some(r#"a=~"x\"}y\\""#));
        for bad in ["", "job", "1a=b", "=b", r#"a"}=b"#] {
            assert_eq!(matcher(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_label_to_group_by_joins_every_aggregation() {
        assert_eq!(grouping(" by job ").as_deref(), Some("job"));
        assert_eq!(grouping("job|groupBy|").as_deref(), Some("job"));
        for bad in ["job", "by", "by 1a", "by a b", "job|=|x", "a\"|groupBy|"] {
            assert_eq!(grouping(bad), None, "{bad}");
        }
        let by = |expr| grouped(expr, &["job".to_owned()]);
        for (query, wanted) in [
            ("up", "up"),
            ("sum(up)", "sum(up) by (job)"),
            (
                "sum by (a) (rate(x{b=\"sum(\"}[5m]))",
                "sum by (a, job) (rate(x{b=\"sum(\"}[5m]))",
            ),
            (
                "sum(avg(x) by (job)) BY(a) / count without(job, b) (y)",
                "sum(avg(x) by (job)) BY(a, job) / count without(b) (y)",
            ),
            (
                "topk(5, sum(x)) or sum + count",
                "topk(5, sum(x) by (job)) by (job) or sum + count",
            ),
            ("a / on (sum) b", "a / on (sum) b"),
            (
                "max_over_time({a=\"b\"} | unwrap c [1m]) by (d)",
                "max_over_time({a=\"b\"} | unwrap c [1m]) by (d, job)",
            ),
            ("sum(", "sum("),
            ("sum by", "sum by"),
            ("sum by (é", "sum by (é"),
        ] {
            assert_eq!(by(query), wanted);
        }
        // Too deep to follow, but it comes back whole.
        let deep = format!("{}up{}", "sum(".repeat(20_000), ")".repeat(20_000));
        assert_eq!(by(&deep).matches("sum(").count(), 20_000);
    }

    #[test]
    fn the_metrics_of_a_query_are_found() {
        let of = |expr: &str| metrics(expr).into_iter().collect::<Vec<_>>().join(" ");
        assert_eq!(
            of("sum by (code) (rate(http_total{a=\"b{c\"}[5m])) / on (x) up > 1e3"),
            "http_total up"
        );
        assert_eq!(
            of(r#"{__name__="a:b", job="x"} or {"c.d", e="f"} or {job="y"}"#),
            "a:b c.d"
        );
        assert_eq!(of("rate($metric[5m]) + $other{a=\"b\"} + time()"), "");
        assert_eq!(of("node_load1 offset 5m # up"), "node_load1");
    }

    #[test]
    fn every_selector_gets_the_matchers() {
        let prom = |expr| matched(expr, "j=\"a\"", false);
        assert_eq!(prom("up"), r#"up{j="a"}"#);
        assert_eq!(
            prom(r#"sum by (code) (rate(http_total{code!="}"}[5m] offset 1h)) / on (x) group_left (y) up{} > 1e3"#),
            r#"sum by (code) (rate(http_total{code!="}",j="a"}[5m] offset 1h)) / on (x) group_left (y) up{j="a"} > 1e3"#
        );
        assert_eq!(
            prom(r#"count(a:b and c) without (d) or vector($x)"#),
            r#"count(a:b{j="a"} and c{j="a"}) without (d) or vector($x)"#
        );
        assert_eq!(
            matched(
                r#"sum(count_over_time({app="x"} |= "{y}" | json [1m]))"#,
                "j=\"a\"",
                true
            ),
            r#"sum(count_over_time({app="x",j="a"} |= "{y}" | json [1m]))"#
        );
    }
}
