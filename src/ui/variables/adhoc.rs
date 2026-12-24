//! Ad hoc filters: label matchers a viewer adds, written into every selector of the Prometheus and
//! Loki queries of one data source.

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
    let mut at = from + 1;
    while at < text.len() {
        match text[at] {
            found if found == close => return at + 1,
            b'\\' if quoted && open != b'`' => at += 2,
            b'"' | b'\'' | b'`' if !quoted => at = skip(text, at),
            _ => at += 1,
        }
    }
    text.len()
}

/// Adds `matchers` (comma separated) to every selector. Loki selectors always have braces, a
/// Prometheus metric may be a bare name.
pub(crate) fn matched(expr: &str, matchers: &str, loki: bool) -> String {
    let text = expr.as_bytes();
    let next = |from: usize| (from..text.len()).find(|&i| !text[i].is_ascii_whitespace());
    let mut out = String::new();
    let mut copied = 0;
    let mut at = 0;
    while at < text.len() {
        match text[at] {
            b'"' | b'\'' | b'`' | b'[' => at = skip(text, at),
            b'#' => at = expr[at..].find('\n').map_or(text.len(), |end| at + end),
            b'{' => {
                let end = skip(text, at);
                if text[end - 1] == b'}' {
                    let inner = expr[at + 1..end - 1].trim_end();
                    let comma = if inner.is_empty() || inner.ends_with(',') {
                        ""
                    } else {
                        ","
                    };
                    out.push_str(&expr[copied..end - 1]);
                    out.push_str(comma);
                    out.push_str(matchers);
                    copied = end - 1;
                }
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
                let name = expr[from..at].to_ascii_lowercase();
                let after = next(at);
                if LISTS.contains(&name.as_str()) {
                    if let Some(open) = after.filter(|&i| text[i] == b'(') {
                        at = skip(text, open);
                    }
                    continue;
                }
                let following = after.map(|i| {
                    let length = text[i..].iter().take_while(|&&b| word(b)).count();
                    expr[i..i + length].to_ascii_lowercase()
                });
                let called = after.is_some_and(|i| matches!(text[i], b'(' | b'{'));
                // `sum by (x) (...)`
                let grouped = matches!(following.as_deref(), Some("by" | "without"));
                if !(loki || called || grouped || WORDS.contains(&name.as_str())) {
                    out.push_str(&expr[copied..at]);
                    out.push_str(&format!("{{{matchers}}}"));
                    copied = at;
                }
            }
            _ => at += 1,
        }
    }
    out.push_str(&expr[copied..]);
    out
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
