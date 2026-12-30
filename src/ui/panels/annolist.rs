//! The annotations the viewer may read, newest first, each leading to its moment.
//! Dependencies: annotations API. Main: `draw`. Side effects: None.

use askama::Template;
use axum::{
    Json,
    extract::{Query, State},
};
use serde_json::Value;

use super::listing::{Listing, render};
use crate::{dashboards::annotations, data::query::duration, error::Error, ui::chart::clock};

const MAX_NOTES: usize = 100;

struct Note {
    text: String,
    /// Unix seconds.
    t: i64,
    at: String,
    user: String,
    tags: Vec<String>,
    url: Option<String>,
}

#[derive(Template)]
#[template(path = "panel_annolist.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    time: bool,
    notes: Vec<Note>,
    cut: bool,
}

fn around(l: &Listing, name: &str) -> i64 {
    let span = duration(l.text(name)).map(|d| d.as_millis() as i64);
    span.unwrap_or(600_000)
}

pub async fn draw(l: &Listing<'_>) -> Result<String, Error> {
    let limit = l.count("limit", 10, MAX_NOTES);
    // One more than shown, to know whether any are left out.
    let mut params = vec![("limit".to_owned(), (limit + 1).to_string())];
    let tags = l.option("tags").as_array().into_iter().flatten();
    params.extend(
        tags.filter_map(Value::as_str)
            .map(|t| ("tags".to_owned(), t.to_owned())),
    );
    if l.flag("onlyFromThisDashboard", false) {
        params.push(("dashboardUID".to_owned(), l.page("uid").to_owned()));
    }
    if l.flag("onlyInTimeRange", false) {
        params.push(("from".to_owned(), l.range.from.to_string()));
        params.push(("to".to_owned(), l.range.to.to_string()));
    }
    // The annotations API drops notes of dashboards this viewer may not open.
    let Json(found) = annotations::list(l.me.clone(), State(l.pool.clone()), Query(params)).await?;
    let (before, after) = (around(l, "navigateBefore"), around(l, "navigateAfter"));
    let (user, tagged) = (l.flag("showUser", true), l.flag("showTags", true));
    let one_panel = l.flag("navigateToPanel", true);
    let mut notes: Vec<Note> = found
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            let time = item["time"].as_i64().unwrap_or(0);
            let end = item["timeEnd"].as_i64().unwrap_or(time).max(time);
            let url = item["dashboardUID"].as_str().map(|uid| {
                let (from, to) = (time.saturating_sub(before), end.saturating_add(after));
                let panel = item["panelId"].as_i64().filter(|p| one_panel && *p > 0);
                let panel = panel.map(|p| format!("&viewPanel={p}")).unwrap_or_default();
                l.url(&format!("/d/{uid}?from={from}&to={to}{panel}"))
            });
            let tags = item["tags"].as_array().into_iter().flatten();
            Note {
                text: item["text"].as_str().unwrap_or_default().to_owned(),
                t: time / 1000,
                at: format!("{} UTC", clock(time / 1000, true)),
                user: item["email"].as_str().filter(|_| user).unwrap_or_default().to_owned(),
                tags: tags
                    .filter_map(Value::as_str)
                    .filter(|_| tagged)
                    .map(str::to_owned)
                    .collect(),
                url,
            }
        })
        .collect();
    let cut = notes.len() > limit;
    notes.truncate(limit);
    render(&View {
        id: l.id,
        title: l.title,
        time: l.flag("showTime", true),
        notes,
        cut,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use crate::{tests::call, ui::panels::listing::tests::page_with};

    #[sqlx::test]
    async fn lists_matching_annotations_and_links_to_their_moment(pool: PgPool) {
        let html = page_with(&pool, "user", "annolist", json!({})).await;
        assert!(html.contains("No annotations match this panel"));
        for (text, tag) in [("Deploy <v2>", "deploy"), ("Lunch", "other")] {
            let body = json!({ "text": text, "tags": [tag], "dashboardUID": "host", "time": 3_600_000 });
            let (status, out) = call(&pool, "POST", "/api/annotations", Some("superadmin"), Some(body)).await;
            assert_eq!(status, 200, "{out}");
        }
        let options = json!({ "tags": ["deploy"], "navigateBefore": "1m", "navigateAfter": "2m" });
        let html = page_with(&pool, "user", "annolist", options).await;
        assert!(
            html.contains("Deploy &#60;v2&#62;") && !html.contains("Lunch"),
            "{html}"
        );
        assert!(html.contains("/d/host?from=3540000&#38;to=3720000"), "{html}");
        let html = page_with(&pool, "user", "annolist", json!({ "limit": 1 })).await;
        assert!(html.contains("More annotations match"), "{html}");
        let body =
            json!({ "text": "Spike", "tags": ["spike"], "dashboardUID": "host", "panelId": 1, "time": 3_600_000 });
        call(&pool, "POST", "/api/annotations", Some("superadmin"), Some(body)).await;
        // The dashboard has its own viewPanel links, so look for the one of this note.
        let around = json!({ "tags": ["spike"], "navigateBefore": "1m", "navigateAfter": "2m" });
        let html = page_with(&pool, "user", "annolist", around.clone()).await;
        assert!(html.contains("from=3540000&#38;to=3720000&#38;viewPanel=1"), "{html}");
        let mut whole = around;
        whole["navigateToPanel"] = json!(false);
        let html = page_with(&pool, "user", "annolist", whole).await;
        assert!(!html.contains("to=3720000&#38;viewPanel"), "{html}");
    }
}
