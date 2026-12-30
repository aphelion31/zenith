//! The latest entries of an RSS or Atom feed, fetched by the server from a public address.
//! Dependencies: roxmltree, data::http (guarded client). Main: `draw`. Side effects: Network.

use crate::data::egress::Outgoing as _;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use askama::Template;
use chrono::DateTime;
use roxmltree::{Document, Node};

use super::listing::{Listing, render};
use crate::{data::http, error::Error, ui::chart::clock};

const MAX_BYTES: usize = 1 << 20;
const MAX_ITEMS: usize = 20;
const MAX_SUMMARY: usize = 300;
const MAX_CACHED: usize = 64;
/// A dashboard reloads often, the feed's owner should not notice.
const FRESH: Duration = Duration::from_secs(300);
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Entry {
    title: String,
    /// Only `http` and `https` addresses.
    url: Option<String>,
    /// Unix seconds.
    t: Option<i64>,
    at: String,
    summary: String,
    /// The address of the entry's picture, linked since pictures from elsewhere are blocked.
    image: Option<String>,
}

type Cache = HashMap<String, (Instant, Arc<Vec<Entry>>)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

/// The words of a piece of HTML, without tags.
fn plain(html: &str) -> String {
    let mut text = String::new();
    let mut tag = false;
    for c in html.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => {
                tag = false;
                text.push(' ');
            }
            c if !tag => text.push(c),
            _ => {}
        }
    }
    let text = [
        ("&nbsp;", " "),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&amp;", "&"),
    ]
    .iter()
    .fold(text, |text, (from, to)| text.replace(from, to));
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match words.char_indices().nth(MAX_SUMMARY) {
        Some((end, _)) => format!("{}...", &words[..end]),
        None => words,
    }
}

fn child<'a>(node: Node<'a, 'a>, names: &[&str]) -> Option<String> {
    let found = names
        .iter()
        .find_map(|name| node.children().find(|c| c.is_element() && c.tag_name().name() == *name))?;
    let text: String = found
        .descendants()
        .filter_map(|d| d.is_text().then(|| d.text()).flatten())
        .collect();
    Some(text.trim().to_owned()).filter(|t| !t.is_empty())
}

/// Entries of RSS 2.0, RSS 1.0 and Atom, in the order of the feed.
fn parse(xml: &str) -> Result<Vec<Entry>, &'static str> {
    // roxmltree refuses a DTD, so entities cannot be expanded without bound.
    let feed = Document::parse(xml).map_err(|_| "The feed is not valid XML")?;
    let root = feed.root_element().tag_name().name();
    if !matches!(root, "rss" | "feed" | "RDF") {
        return Err("The address is not an RSS or Atom feed");
    }
    Ok(feed
        .descendants()
        .filter(|n| matches!(n.tag_name().name(), "item" | "entry"))
        // One more than shown, to know whether any are left out.
        .take(MAX_ITEMS + 1)
        .map(|item| {
            let atom = item
                .children()
                .find(|c| c.tag_name().name() == "link" && matches!(c.attribute("rel"), None | Some("alternate")))
                .and_then(|c| c.attribute("href").map(str::to_owned));
            let url = atom
                .or_else(|| child(item, &["link"]))
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
            let t = child(item, &["pubDate", "published", "updated", "date"]).and_then(|date| {
                let read = DateTime::parse_from_rfc2822(&date).or_else(|_| DateTime::parse_from_rfc3339(&date));
                read.ok().map(|d| d.timestamp())
            });
            let image = item
                .children()
                .find(|c| {
                    let picture = c.attribute("type").is_none_or(|t| t.starts_with("image/"));
                    matches!(c.tag_name().name(), "enclosure" | "thumbnail" | "content") && picture
                })
                .and_then(|c| c.attribute("url"))
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
                .map(str::to_owned);
            Entry {
                image,
                title: child(item, &["title"]).map_or_else(|| "Untitled".into(), |t| plain(&t)),
                url,
                t,
                at: t.map(|t| format!("{} UTC", clock(t, true))).unwrap_or_default(),
                summary: plain(&child(item, &["description", "summary", "content"]).unwrap_or_default()),
            }
        })
        .collect())
}

async fn download(url: &str) -> Result<String, String> {
    let client = http::public_client(url).await?;
    let failed = |_| "The feed did not answer".to_owned();
    let mut response = client.get(url).send_cleaned().await.map_err(failed)?;
    if !response.status().is_success() {
        return Err(format!("The feed answered {}", response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if body.len() + chunk.len() > MAX_BYTES {
            return Err("The feed is larger than 1 MB".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

async fn entries(url: &str) -> Result<Arc<Vec<Entry>>, String> {
    let cached = CACHE.lock().ok().and_then(|c| c.get(url).cloned());
    if let Some((at, found)) = cached
        && at.elapsed() < FRESH
    {
        return Ok(found);
    }
    let body = tokio::time::timeout(TIMEOUT, download(url))
        .await
        .map_err(|_| "The feed took too long to answer".to_owned())??;
    let found = Arc::new(parse(&body)?);
    if let Ok(mut cache) = CACHE.lock() {
        if cache.len() >= MAX_CACHED {
            cache.clear();
        }
        cache.insert(url.to_owned(), (Instant::now(), found.clone()));
    }
    Ok(found)
}

#[derive(Template)]
#[template(path = "panel_news.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    problem: Option<String>,
    entries: &'a [Entry],
    cut: bool,
    pictures: bool,
}

pub async fn draw(l: &Listing<'_>) -> Result<String, Error> {
    let url = l.text("feedUrl").trim();
    let (problem, found) = if url.is_empty() {
        (
            Some("No feed yet. Add its address in the panel.".to_owned()),
            Arc::default(),
        )
    } else {
        match entries(url).await {
            Ok(found) => (None, found),
            Err(problem) => (Some(problem), Arc::default()),
        }
    };
    render(&View {
        id: l.id,
        title: l.title,
        problem,
        entries: &found[..found.len().min(MAX_ITEMS)],
        cut: found.len() > MAX_ITEMS,
        pictures: l.flag("showImage", true),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;
    use crate::ui::panels::listing::tests::page_with;

    #[test]
    fn reads_rss_and_atom_as_plain_text() {
        let rss = r#"<rss version="2.0"><channel><title>x</title><item><title>One</title>
            <link>https://example.com/1</link><pubDate>Thu, 24 Dec 2026 09:00:00 GMT</pubDate>
            <description><![CDATA[<p>Hello <b>there</b> &amp; all</p><script>x()</script>]]></description>
            </item><item><title>Two</title><link>javascript:alert(1)</link></item></channel></rss>"#;
        let found = parse(rss).unwrap();
        assert_eq!(found[0].summary, "Hello there & all x()");
        assert_eq!(found[0].url.as_deref(), Some("https://example.com/1"));
        assert!(found[0].at.contains("24 Dec 09:00"));
        assert!(found[1].url.is_none() && found[1].t.is_none());
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><title>A</title>
            <link rel="self" href="https://example.com/self"/><link href="https://example.com/a"/>
            <updated>2026-12-24T09:00:00Z</updated><summary>s</summary></entry></feed>"#;
        let found = parse(atom).unwrap();
        assert_eq!(found[0].url.as_deref(), Some("https://example.com/a"));
        assert_eq!(found[0].summary, "s");
        let long = format!("<rss>{}</rss>", "<item><title>t</title></item>".repeat(30));
        assert_eq!(parse(&long).unwrap().len(), MAX_ITEMS + 1);
        assert!(parse("<html></html>").is_err() && parse("nonsense").is_err());
        assert!(parse(r#"<!DOCTYPE r [<!ENTITY a "a">]><rss>&a;</rss>"#).is_err());
    }

    #[sqlx::test]
    async fn says_why_there_is_nothing_and_refuses_private_addresses(pool: PgPool) {
        let html = page_with(&pool, "user", "news", json!({})).await;
        assert!(html.contains("No feed yet"));
        let html = page_with(&pool, "user", "news", json!({ "feedUrl": "http://127.0.0.1:9/feed" })).await;
        assert!(html.contains("is not a public address"), "{html}");
    }
}
