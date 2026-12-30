//! Rewrites the texts of finished HTML: text nodes and the attributes people read. Markup, scripts,
//! styles and addresses come out as they went in.
//! Dependencies: None. Main functions: rewrite. Side effects: None.

use super::Catalogue;

const VOID: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr", "param",
];
/// Elements that hold what a machine wrote or a person typed, never words of ours.
const LITERAL: [&str; 5] = ["script", "style", "pre", "code", "textarea"];
const READ: [&str; 5] = ["title", "aria-label", "placeholder", "alt", "data-name"];

/// The five escapes askama writes, plus the named ones our templates use.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let found = rest.find(';').filter(|end| *end <= 8).and_then(|end| {
            let name = &rest[1..end];
            let found = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => name
                    .strip_prefix("#x")
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|number| number.parse().ok()))
                    .and_then(char::from_u32),
            };
            found.map(|found| (found, end + 1))
        });
        match found {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn escape(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&#38;"),
            '<' => out.push_str("&#60;"),
            '>' => out.push_str("&#62;"),
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
}

/// Writes `raw`, translated when the catalogue knows it. The space around it stays.
fn say(raw: &str, words: &Catalogue, out: &mut String) {
    let text = raw.trim();
    let found = (!text.is_empty()).then(|| words.find(&unescape(text))).flatten();
    match found {
        Some(found) => {
            let start = raw.len() - raw.trim_start().len();
            out.push_str(&raw[..start]);
            escape(&found, out);
            out.push_str(&raw[start + text.len()..]);
        }
        None => out.push_str(raw),
    }
}

/// Where a tag that starts at the first byte ends, past quoted `>`.
fn tag_end(html: &str) -> Option<usize> {
    let mut quote = None;
    for (at, c) in html.char_indices() {
        match (quote, c) {
            (Some(open), c) if open == c => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(at + 1),
            (None, _) => {}
        }
    }
    None
}

struct Attribute<'a> {
    name: &'a str,
    /// Where the value stands in the tag, without its quotes.
    value: std::ops::Range<usize>,
}

/// The attributes of `<name a="1" b>`.
fn attributes(tag: &str) -> Vec<Attribute<'_>> {
    let bytes = tag.as_bytes();
    let space = |b: u8| b.is_ascii_whitespace() || b == b'/' || b == b'>';
    let mut at = 1;
    while at < bytes.len() && !space(bytes[at]) {
        at += 1;
    }
    let mut out = Vec::new();
    while at < bytes.len() {
        if space(bytes[at]) {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && !space(bytes[at]) && bytes[at] != b'=' {
            at += 1;
        }
        let name = &tag[start..at];
        let mut value = at..at;
        if bytes.get(at) == Some(&b'=') {
            at += 1;
            match bytes.get(at) {
                Some(&quote @ (b'"' | b'\'')) => {
                    at += 1;
                    let from = at;
                    while at < bytes.len() && bytes[at] != quote {
                        at += 1;
                    }
                    value = from..at;
                    at += 1;
                }
                _ => {
                    let from = at;
                    while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'>' {
                        at += 1;
                    }
                    value = from..at;
                }
            }
        }
        out.push(Attribute { name, value });
    }
    out
}

struct Open {
    name: String,
    /// Nothing inside is translated.
    kept: bool,
    /// Elements inside are, the text directly in this one is not.
    own_kept: bool,
    /// The text directly inside is a value, written as the language writes numbers.
    number: bool,
}

/// Puts the decimal comma into a value such as `-1.5 MB`. A text with more marks than the one
/// decimal point, such as a version or an address, stays as it is.
fn decimal_comma(text: &str, out: &mut String) {
    let bytes = text.as_bytes();
    let point = text.find('.').filter(|&at| {
        !text.contains(',')
            && text.rfind('.') == Some(at)
            && at > 0
            && bytes[at - 1].is_ascii_digit()
            && bytes.get(at + 1).is_some_and(u8::is_ascii_digit)
    });
    match point {
        Some(at) => {
            out.push_str(&text[..at]);
            out.push(',');
            out.push_str(&text[at + 1..]);
        }
        None => out.push_str(text),
    }
}

fn tag(tag: &str, name: &str, kept: bool, lang: &str, words: &Catalogue, out: &mut String) {
    let found = attributes(tag);
    // A submit button's value is its caption; the value of any other control is data.
    let caption = name == "input"
        && found
            .iter()
            .any(|a| a.name == "type" && matches!(&tag[a.value.clone()], "submit" | "button" | "reset"));
    let mut done = 0;
    for attribute in &found {
        let value = &tag[attribute.value.clone()];
        let read = !kept && (READ.contains(&attribute.name) || (caption && attribute.name == "value"));
        if name == "html" && attribute.name == "lang" {
            out.push_str(&tag[done..attribute.value.start]);
            out.push_str(lang);
        } else if read && !value.is_empty() {
            out.push_str(&tag[done..attribute.value.start]);
            say(value, words, out);
        } else {
            continue;
        }
        done = attribute.value.end;
    }
    let end = &tag[done..];
    if name == "html" && !words.script.is_empty() {
        out.push_str(end.trim_end_matches('>'));
        out.push_str(" data-words=\"");
        escape(&words.script, out);
        out.push_str("\">");
    } else {
        out.push_str(end);
    }
}

/// The page or fragment in the language of `words`.
pub fn rewrite(html: &str, lang: &str, words: &Catalogue) -> String {
    let primary = lang.split('-').next().unwrap_or_default();
    let comma = !["en", "ja", "ko", "zh"].contains(&primary);
    let mut out = String::with_capacity(html.len() + html.len() / 8);
    let mut open: Vec<Open> = Vec::new();
    let mut rest = html;
    while !rest.is_empty() {
        let at = rest.find('<').unwrap_or(rest.len());
        let (text, after) = rest.split_at(at);
        if comma && open.last().is_some_and(|o| o.number) {
            decimal_comma(text, &mut out);
        } else if open.last().is_some_and(|o| o.kept || o.own_kept) {
            out.push_str(text);
        } else {
            say(text, words, &mut out);
        }
        rest = after;
        if rest.is_empty() {
            break;
        }
        if rest.starts_with("<!--") {
            let end = rest.find("-->").map_or(rest.len(), |end| end + 3);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
            continue;
        }
        let Some(end) = tag_end(rest) else {
            out.push_str(rest);
            break;
        };
        let (whole, after) = rest.split_at(end);
        rest = after;
        if let Some(closing) = whole.strip_prefix("</") {
            let name = closing.trim_end_matches('>').trim().to_ascii_lowercase();
            if let Some(at) = open.iter().rposition(|o| o.name == name) {
                open.truncate(at);
            }
            out.push_str(whole);
            continue;
        }
        if whole.starts_with("<!") {
            out.push_str(whole);
            continue;
        }
        let name: String = whole[1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect::<String>()
            .to_ascii_lowercase();
        if name.is_empty() {
            out.push_str(whole);
            continue;
        }
        let marked = attributes(whole)
            .iter()
            .any(|a| a.name == "translate" && &whole[a.value.clone()] == "no");
        let above = open.last().is_some_and(|o| o.kept);
        let drawing = open.iter().any(|o| o.name == "svg");
        // An area box is data, its label and placeholder are ours.
        tag(whole, &name, above || marked, lang, words, &mut out);
        if VOID.contains(&name.as_str()) || whole.ends_with("/>") {
            continue;
        }
        if matches!(name.as_str(), "script" | "style" | "textarea") {
            // Their content is not markup.
            let close = format!("</{name}");
            let end = rest.find(&close).unwrap_or(rest.len());
            out.push_str(&rest[..end]);
            rest = &rest[end..];
        }
        open.push(Open {
            // Series names and values are drawn as text inside charts.
            kept: above
                || marked
                || LITERAL.contains(&name.as_str())
                || (drawing && matches!(name.as_str(), "text" | "title")),
            // A cell holds data. What is inside an element of it may still be a button of ours.
            own_kept: name == "td",
            number: attributes(whole).iter().any(|a| a.name == "data-num"),
            name,
        });
    }
    out
}
