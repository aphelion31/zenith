//! Messages of one live channel as they arrive. The browser subscribes (static/app.js).
//! Dependencies: askama. Main: `draw`. Side effects: None.

use askama::Template;

use super::listing::{Listing, render};
use crate::{error::Error, ui::dashboards::encode};

#[derive(Template)]
#[template(path = "panel_live.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    channel: Option<String>,
    socket: String,
    display: &'a str,
    /// Where a typed message goes, for a stream the panel may publish to.
    publish: Option<String>,
}

/// `stream/<name>` or `dashboard/<uid>`, the two kinds of channel Zenith has.
fn channel(l: &Listing) -> Option<String> {
    let channel = l.option("channel");
    let part = |name: &str| channel[name].as_str().unwrap_or_default();
    let (scope, namespace, path) = (part("scope"), part("namespace"), part("path"));
    if scope == "stream" && !namespace.is_empty() {
        Some(format!("stream/{namespace}"))
    } else if namespace == "dashboard" || scope == "dashboard" {
        let uid = path.trim_start_matches("uid/");
        (!uid.is_empty()).then(|| format!("dashboard/{uid}"))
    } else {
        None
    }
}

pub async fn draw(l: &Listing<'_>) -> Result<String, Error> {
    let display = match l.text("display") {
        shown @ ("json" | "none") => shown,
        _ => "raw",
    };
    let channel = channel(l);
    let publish = channel
        .as_deref()
        .and_then(|c| c.strip_prefix("stream/"))
        .filter(|_| l.option("publish").as_bool() == Some(true))
        .map(|name| l.url(&format!("/api/live/push/{}", encode(name))));
    render(&View {
        id: l.id,
        title: l.title,
        publish,
        channel,
        socket: l.url("/api/live/ws"),
        display,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use crate::ui::panels::listing::tests::page_with;

    #[sqlx::test]
    async fn names_the_channel_it_waits_on(pool: PgPool) {
        let html = page_with(&pool, "user", "live", json!({})).await;
        assert!(html.contains("No channel yet"));
        let options = json!({ "channel": { "scope": "stream", "namespace": "cpu" }, "display": "json" });
        let html = page_with(&pool, "user", "live", options).await;
        assert!(
            html.contains("data-channel=\"stream/cpu\"") && html.contains("data-display=\"json\""),
            "{html}"
        );
        assert!(html.contains("<noscript>") && !html.contains("data-publish"));
        let options = json!({ "channel": { "scope": "stream", "namespace": "cpu" }, "publish": true });
        let html = page_with(&pool, "user", "live", options).await;
        assert!(
            html.contains("data-publish=") && html.contains("/api/live/push/cpu"),
            "{html}"
        );
    }
}
