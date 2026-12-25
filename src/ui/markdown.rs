//! The text of text panels and notebooks as safe HTML. In markdown, raw HTML is shown as text and
//! only ordinary links stay. In HTML, everything that could run or restyle the page is taken out.
//! Dependencies: pulldown-cmark, ammonia. Main: render, panel. Side effects: None.

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd, html};
use serde_json::Value;

/// How a text panel reads its text, the first one unless it says otherwise.
pub const MODES: [(&str, &str); 3] = [("markdown", "Markdown"), ("html", "HTML"), ("code", "Code")];

/// The text of a text panel as written, and as HTML unless it is code.
pub fn panel(panel: &Value) -> (&str, Option<String>) {
    let content = panel["options"]["content"].as_str().or(panel["content"].as_str());
    let raw = content.unwrap_or_default();
    let html = match panel["options"]["mode"].as_str().unwrap_or(MODES[0].0) {
        "markdown" => Some(render(raw)),
        "html" => Some(ammonia::clean(raw)),
        _ => {
            let code = &panel["options"]["code"];
            let language = code["language"].as_str().filter(|l| *l != "plaintext");
            let numbers = code["showLineNumbers"] == true;
            let map = code["showMiniMap"] == true;
            (numbers || language.is_some() || map).then(|| {
                let shown = listing(raw, language, numbers);
                if !map {
                    return shown;
                }
                // The whole text in very small letters beside it, to see where one is.
                let small = ammonia::clean_text(raw);
                format!(
                    "<div class=\"code-mapped\">{shown}<pre class=\"code-map\" aria-hidden=\"true\">{small}</pre></div>"
                )
            })
        }
    };
    (raw, html)
}

/// Code with its words marked, and numbered lines when asked.
fn listing(source: &str, language: Option<&str>, numbers: bool) -> String {
    let lines = source.lines().map(|line| match language {
        Some(language) => highlight(line, language),
        None => ammonia::clean_text(line),
    });
    if numbers {
        let lines: String = lines.map(|line| format!("<li><code>{line}</code></li>")).collect();
        format!("<ol class=\"code-lines\">{lines}</ol>")
    } else {
        format!("<pre><code>{}</code></pre>", lines.collect::<Vec<_>>().join("\n"))
    }
}

const KEYWORDS: &str = " and as async await break by case class const continue def default else enum export \
     false fn for from func function group if impl import in interface let match mod new nil not null or order pub \
     return select static struct switch this throw true try type use var where while SELECT FROM WHERE GROUP BY ORDER \
     AND OR NOT AS JOIN ON LIMIT INSERT UPDATE DELETE ";

/// One line with comments, strings, numbers and keywords wrapped in spans.
// ponytail: line by line and one keyword list for all languages, so block comments stay plain.
fn highlight(line: &str, language: &str) -> String {
    let comment = match language {
        "sql" => "--",
        "yaml" | "yml" | "shell" | "bash" | "python" | "toml" => "#",
        "json" | "xml" | "html" | "markdown" => "",
        _ => "//",
    };
    let span = |class: &str, text: &str| format!("<span class=\"{class}\">{}</span>", ammonia::clean_text(text));
    let mut out = String::new();
    let mut rest = line;
    while let Some(first) = rest.chars().next() {
        let (class, end) = if !comment.is_empty() && rest.starts_with(comment) {
            ("tok-c", rest.len())
        } else if matches!(first, '"' | '\'' | '`') {
            let mut skip = false;
            let close = rest.char_indices().skip(1).find(|&(_, c)| {
                let found = c == first && !skip;
                skip = c == '\\' && !skip;
                found
            });
            ("tok-s", close.map_or(rest.len(), |(i, c)| i + c.len_utf8()))
        } else if first.is_alphanumeric() || first == '_' {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            let word = &rest[..end];
            let class = if first.is_ascii_digit() {
                "tok-n"
            } else if KEYWORDS.split_ascii_whitespace().any(|k| k == word) {
                "tok-k"
            } else {
                ""
            };
            (class, end)
        } else {
            ("", first.len_utf8())
        };
        let text = &rest[..end];
        out.push_str(&if class.is_empty() {
            ammonia::clean_text(text)
        } else {
            span(class, text)
        });
        rest = &rest[end..];
    }
    out
}

fn safe(url: CowStr) -> CowStr {
    let lower = url.to_ascii_lowercase();
    let known = ["http://", "https://", "mailto:", "#", "/"];
    let ordinary = known.iter().any(|start| lower.starts_with(start)) || !lower.contains(':');
    if ordinary { url } else { "#".into() }
}

/// A picture that was uploaded here.
fn uploaded(event: &Event) -> bool {
    matches!(event, Event::Start(Tag::Image { dest_url, .. }) if dest_url.starts_with("/files/"))
}

pub fn render(source: &str) -> String {
    let mut linked = false;
    let events =
        Parser::new_ext(source, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH).map(|event| match event {
            Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => Event::Start(Tag::Link {
                link_type,
                dest_url: safe(dest_url),
                title,
                id,
            }),
            // The CSP keeps pictures from elsewhere out, so an image becomes a link to it.
            own if uploaded(&own) => own,
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                linked = true;
                Event::Start(Tag::Link {
                    link_type,
                    dest_url: safe(dest_url),
                    title,
                    id,
                })
            }
            Event::End(TagEnd::Image) if std::mem::take(&mut linked) => Event::End(TagEnd::Link),
            other => other,
        });
    let mut out = String::new();
    html::push_html(&mut out, events);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_markdown_and_neutralises_the_rest() {
        let html =
            render("# Head\n\n**bold** [ok](https://example.com) | \n\n<script>x()</script>\n\n<img src=x onerror=y>");
        assert!(html.contains("<h1>Head</h1>") && html.contains("<strong>bold</strong>"));
        assert!(html.contains("href=\"https://example.com\""));
        assert!(!html.contains("<script") && !html.contains("<img"), "{html}");
        let html = render("[a](javascript:alert(1)) [b](DATA:text/html,x) ![pic](vbscript:x)");
        assert_eq!(html.matches("href=\"#\"").count(), 3, "{html}");
        assert!(!render("![pic](https://example.com/a.png)").contains("<img"));
        assert!(render("![pic](/files/ab)").contains("<img src=\"/files/ab\""));
    }

    #[test]
    fn code_of_a_named_language_is_marked() {
        let json = serde_json::json!({ "options": { "mode": "code", "content": "let a = \"<\\\"b>\"; // é 1",
            "code": { "language": "rust" } } });
        let html = panel(&json).1.unwrap();
        assert!(
            html.starts_with("<pre><code><span class=\"tok-k\">let</span>"),
            "{html}"
        );
        assert!(
            html.contains("tok-s") && html.contains("tok-c") && !html.contains("<b>"),
            "{html}"
        );
    }

    #[test]
    fn code_can_number_its_lines() {
        let json = serde_json::json!({ "options": { "mode": "code", "content": "a <b>\nc",
            "code": { "showLineNumbers": true } } });
        let html = panel(&json).1.unwrap();
        assert!(html.starts_with("<ol class=\"code-lines\">") && html.matches("<li>").count() == 2);
        assert!(!html.contains("<b>"), "{html}");
    }

    #[test]
    fn html_panels_keep_their_markup_but_nothing_that_acts() {
        let json = |mode: &str| {
            serde_json::json!({ "options": { "mode": mode, "content": "<h2 onclick=\"x()\" style=\"position:fixed\">Hi</h2><script>x()</script>\
                <a href=\"javascript:x()\">a</a><iframe src=\"https://example.com\"></iframe><form action=\"/api\"><input></form>" } })
        };
        let html = panel(&json("html")).1.unwrap();
        assert!(html.starts_with("<h2>Hi</h2>"), "{html}");
        for bad in ["script", "onclick", "style", "iframe", "<form", "<input"] {
            assert!(!html.contains(bad), "{bad}: {html}");
        }
        assert_eq!(panel(&json("code")).1, None);
        assert!(panel(&json("markdown")).1.unwrap().contains("&lt;h2"));
    }
}
