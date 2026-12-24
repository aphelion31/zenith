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
        _ if panel["options"]["code"]["showLineNumbers"] == true => Some(numbered(raw)),
        _ => None,
    };
    (raw, html)
}

/// Code with a number in front of every line, as an ordered list.
fn numbered(source: &str) -> String {
    let lines: String = source
        .lines()
        .map(|line| format!("<li><code>{}</code></li>", ammonia::clean_text(line)))
        .collect();
    format!("<ol class=\"code-lines\">{lines}</ol>")
}

fn safe(url: CowStr) -> CowStr {
    let lower = url.to_ascii_lowercase();
    let known = ["http://", "https://", "mailto:", "#", "/"];
    let ordinary = known.iter().any(|start| lower.starts_with(start)) || !lower.contains(':');
    if ordinary { url } else { "#".into() }
}

pub fn render(source: &str) -> String {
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
            Event::Start(Tag::Image {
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
            Event::End(TagEnd::Image) => Event::End(TagEnd::Link),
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
