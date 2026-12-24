//! Markdown of text panels as safe HTML: raw HTML is shown as text and only ordinary links stay.
//! Dependencies: pulldown-cmark. Main: render. Side effects: None.

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd, html};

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
}
