//! Links to dashboards: the starred ones and a search by name, tags or folder.
//! Dependencies: search API. Main: `draw`. Side effects: None.

use askama::Template;
use axum::{
    Json,
    extract::{Query, State},
};
use serde_json::Value;

use super::listing::{Listing, render};
use crate::{dashboards::search, error::Error};

const MAX_HITS: usize = 100;

struct Hit {
    title: String,
    folder: String,
    url: String,
}

#[derive(Template)]
#[template(path = "panel_dashlist.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    headings: bool,
    folders: bool,
    /// (heading, dashboards and whether more match).
    sections: Vec<(&'static str, (Vec<Hit>, bool))>,
}

/// The parts of the dashboard address a link takes along.
fn carried(l: &Listing) -> String {
    let (time, vars) = (l.flag("keepTime", false), l.flag("includeVars", false));
    let parts: Vec<&str> = l
        .page("query")
        .split('&')
        .filter(|p| (time && (p.starts_with("from=") || p.starts_with("to="))) || (vars && p.starts_with("var-")))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

/// The dashboards of one search, read with the viewer's permissions.
async fn hits(l: &Listing<'_>, mut params: Vec<(String, String)>) -> Result<(Vec<Hit>, bool), Error> {
    params.push(("type".to_owned(), "dash-db".to_owned()));
    // One more than shown, to know whether any are left out.
    let limit = l.count("maxItems", 10, MAX_HITS);
    params.push(("limit".to_owned(), (limit + 1).to_string()));
    let Json(found) = search::search(l.me.clone(), State(l.pool.clone()), Query(params)).await?;
    let carried = carried(l);
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut hits: Vec<Hit> = found
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| Hit {
            title: text(&item["title"]),
            folder: text(&item["folderTitle"]),
            url: l.url(&format!("{}{carried}", text(&item["url"]))),
        })
        .collect();
    let cut = hits.len() > limit;
    hits.truncate(limit);
    Ok((hits, cut))
}

/// The dashboards this person opened last. The search drops what they may no longer see.
async fn recent(l: &Listing<'_>) -> Result<(Vec<Hit>, bool), Error> {
    let uids: Vec<String> = sqlx::query_scalar(
        "SELECT d.uid FROM dashboard_view v JOIN dashboard d ON d.id = v.dashboard_id
         WHERE v.account_id = $1 AND d.org_id = $2 ORDER BY v.viewed_at DESC LIMIT $3",
    )
    .bind(l.me.account_id)
    .bind(l.me.org_id)
    .bind(l.count("maxItems", 10, MAX_HITS) as i64)
    .fetch_all(l.pool)
    .await?;
    if uids.is_empty() {
        return Ok((Vec::new(), false));
    }
    let params = uids
        .iter()
        .map(|uid| ("dashboardUIDs".to_owned(), uid.clone()))
        .collect();
    let (mut found, cut) = hits(l, params).await?;
    let own = format!("/d/{}", l.page("uid"));
    // Newest first, without the dashboard being looked at.
    let at = |hit: &Hit| {
        uids.iter()
            .position(|uid| hit.url.contains(&format!("/d/{uid}/")))
            .unwrap_or(uids.len())
    };
    found.sort_by_key(at);
    found.retain(|hit| !hit.url.contains(&format!("{own}/")));
    Ok((found, cut))
}

pub async fn draw(l: &Listing<'_>) -> Result<String, Error> {
    let mut sections = Vec::new();
    if l.flag("showStarred", true) {
        let starred = vec![("starred".to_owned(), "true".to_owned())];
        sections.push(("Starred", hits(l, starred).await?));
    }
    if l.flag("showRecentlyViewed", false) {
        sections.push(("Recently viewed", recent(l).await?));
    }
    if l.flag("showSearch", false) {
        let mut params = vec![("query".to_owned(), l.text("query").to_owned())];
        let tags = l.option("tags").as_array().into_iter().flatten();
        params.extend(tags.filter_map(Value::as_str).map(|t| ("tag".to_owned(), t.to_owned())));
        if !l.text("folderUID").is_empty() {
            params.push(("folderUIDs".to_owned(), l.text("folderUID").to_owned()));
        }
        sections.push(("Found", hits(l, params).await?));
    }
    render(&View {
        id: l.id,
        title: l.title,
        headings: l.flag("showHeadings", true),
        folders: l.flag("showFolderNames", true),
        sections,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use crate::{
        tests::call,
        ui::{dashboards::tests::send, panels::listing::tests::page_with},
    };

    #[sqlx::test]
    async fn lists_found_dashboards_with_the_parts_of_the_address(pool: PgPool) {
        for (uid, title, tag) in [("web", "Web <edge>", "edge"), ("db", "Database", "data")] {
            let body = json!({ "dashboard": { "uid": uid, "title": title, "tags": [tag] } });
            call(&pool, "POST", "/api/dashboards/db", Some("superadmin"), Some(body)).await;
        }
        let options = json!({ "showStarred": false, "showSearch": true, "tags": ["edge"], "keepTime": true, "includeVars": true });
        let html = page_with(&pool, "user", "dashlist", options).await;
        assert!(
            html.contains("Web &#60;edge&#62;") && !html.contains(">Database<"),
            "{html}"
        );
        assert!(
            html.contains("/d/web/web-edge?from=now-1h&#38;to=now&#38;var-env=prod"),
            "{html}"
        );
        let html = page_with(&pool, "user", "dashlist", json!({})).await;
        assert!(html.contains("No dashboards") && html.contains("Starred"));
        let options = json!({ "showStarred": false, "showSearch": true, "maxItems": 1 });
        let html = page_with(&pool, "user", "dashlist", options).await;
        assert!(html.contains("More dashboards match"), "{html}");
        let options = json!({ "showStarred": false, "showRecentlyViewed": true });
        let html = page_with(&pool, "user", "dashlist", options.clone()).await;
        assert!(html.contains("No dashboards"), "nothing opened yet: {html}");
        send(&pool, "user", "/d/db", None).await;
        send(&pool, "user", "/d/web", None).await;
        let html = page_with(&pool, "user", "dashlist", options).await;
        let at = |part: &str| html.find(part).unwrap_or_else(|| panic!("{part} in {html}"));
        // The dashboard being looked at counts as viewed too, and comes first.
        assert!(at("/d/host/") < at("/d/web/") && at("/d/web/") < at("/d/db/"), "{html}");
    }
}
