//! One box that finds pages, dashboards, folders, sources and alert rules by name.
//! Dependencies: dashboards::search, data, ui::bookmarks (the pages). Main functions: router.
//! Side effects: None.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::Response,
    routing::get,
};
use serde_json::Value;
use sqlx::PgPool;

use super::{Base, Shell, bookmarks::PAGES, open, page, problem};
use crate::{
    AppState,
    dashboards::search,
    data::{self, Key},
    error::Error,
    session::Session,
};

/// Listed of each kind.
const MOST: usize = 10;

pub fn router() -> Router<AppState> {
    Router::new().route("/find", get(find))
}

struct Hit {
    name: String,
    address: String,
    /// The folder or kind it belongs to, may be empty.
    of: String,
    tags: Vec<String>,
}

#[derive(Template)]
#[template(path = "find.html")]
struct Find {
    shell: Shell,
    q: String,
    /// (heading, hits), only those with hits.
    groups: Vec<(&'static str, Vec<Hit>)>,
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// Dashboards by title, or by a tag that is exactly the words, and folders by title.
async fn boards(me: &Session, pool: &PgPool, q: &str) -> Result<(Vec<Hit>, Vec<Hit>), Error> {
    let (mut dashboards, mut folders) = (Vec::new(), Vec::new());
    for name in ["query", "tag"] {
        let wanted = vec![(name.to_owned(), q.to_owned()), ("limit".to_owned(), "50".to_owned())];
        let Json(found) = search::search(me.clone(), State(pool.clone()), Query(wanted)).await?;
        for item in found.as_array().into_iter().flatten() {
            let hit = Hit {
                name: text(&item["title"]),
                address: text(&item["url"]),
                of: text(&item["folderTitle"]),
                tags: item["tags"].as_array().into_iter().flatten().map(text).collect(),
            };
            let folder = item["type"] == "dash-folder";
            let list = if folder { &mut folders } else { &mut dashboards };
            // Folders have no tags of their own.
            if (name == "query" || !folder) && !list.iter().any(|known: &Hit| known.address == hit.address) {
                list.push(hit);
            }
        }
    }
    Ok((dashboards, folders))
}

async fn sources(me: &Session, pool: &PgPool, q: &str) -> Result<Vec<Hit>, Error> {
    let Json(found) = data::list(me.clone(), State(pool.clone()), Extension(Key::from_env())).await?;
    let found = found.as_array().into_iter().flatten();
    let named = found.filter(|s| text(&s["name"]).to_lowercase().contains(q));
    let hits = named.map(|s| Hit {
        name: text(&s["name"]),
        address: format!("/sources/edit/{}", text(&s["uid"])),
        of: text(&s["type"]),
        tags: Vec::new(),
    });
    Ok(hits.collect())
}

async fn rules(me: &Session, pool: &PgPool, q: &str) -> Result<Vec<Hit>, Error> {
    let found: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT r.title, r.uid, f.title FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE r.org_id = $1 AND access_level(NULL, f.id, $2, $3) > 0 AND strpos(lower(r.title), $4) > 0
         ORDER BY lower(r.title), r.uid LIMIT 10",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(q)
    .fetch_all(pool)
    .await?;
    let hits = found.into_iter().map(|(name, uid, of)| Hit {
        name,
        address: format!("/alerting/rules/{uid}"),
        of,
        tags: Vec::new(),
    });
    Ok(hits.collect())
}

async fn find(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    let (mut shell, me) = match open(&base, &pool, me, "find").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    shell.keep(&pairs);
    let q = params.get("q").map(|q| q.trim().to_owned()).unwrap_or_default();
    let wanted = q.to_lowercase();
    let mut groups = Vec::new();
    if !wanted.is_empty() {
        let found = async {
            let (dashboards, folders) = boards(&me, &pool, &q).await?;
            let rules = rules(&me, &pool, &wanted).await?;
            Ok::<_, Error>((dashboards, folders, sources(&me, &pool, &wanted).await?, rules))
        };
        let (dashboards, folders, sources, rules) = match found.await {
            Ok(found) => found,
            Err(error) => return problem(base, error.status()),
        };
        let pages = PAGES.iter().filter(|page| page.1.to_lowercase().contains(&wanted));
        let pages = pages.map(|(address, name)| Hit {
            name: (*name).to_owned(),
            address: (*address).to_owned(),
            of: String::new(),
            tags: Vec::new(),
        });
        groups = vec![
            ("Dashboards", dashboards),
            ("Folders", folders),
            ("Alert rules", rules),
            ("Sources", sources),
            ("Pages", pages.collect()),
        ];
        groups.retain(|group| !group.1.is_empty());
        groups.iter_mut().for_each(|group| group.1.truncate(MOST));
        let kept = shell.carried("?");
        for (heading, hits) in &mut groups {
            if matches!(*heading, "Dashboards" | "Folders") {
                hits.iter_mut().for_each(|hit| hit.address.push_str(&kept));
            }
        }
    }
    page(StatusCode::OK, &Find { shell, q, groups })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use crate::{
        tests::call,
        ui::dashboards::tests::{save, send},
    };

    #[sqlx::test]
    async fn one_box_finds_every_kind(pool: PgPool) {
        let admin = Some("superadmin");
        let source = json!({ "uid": "s", "name": "Payments database", "type": "testdata" });
        assert_eq!(
            call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
            200
        );
        let folder = json!({ "uid": "f", "title": "Payments team" });
        assert_eq!(call(&pool, "POST", "/api/folders", admin, Some(folder)).await.0, 200);
        let rule = json!({ "title": "Payments are slow", "folderUID": "f", "ruleGroup": "g", "condition": "A",
            "for": "0", "noDataState": "OK", "execErrState": "Error", "data": [{ "refId": "A",
                "datasourceUid": "s", "relativeTimeRange": { "from": 60, "to": 0 },
                "model": { "scenarioId": "random_walk" } }] });
        let rules = "/api/v1/provisioning/alert-rules";
        assert_eq!(call(&pool, "POST", rules, admin, Some(rule)).await.0, 201);
        save(
            &pool,
            json!({ "uid": "a", "title": "Payments per minute", "panels": [] }),
        )
        .await;
        save(
            &pool,
            json!({ "uid": "b", "title": "Queue", "tags": ["payments"], "panels": [] }),
        )
        .await;

        let (status, _, html) = send(&pool, "user", "/find?q=payments", None).await;
        assert_eq!(status, 200, "{html}");
        for name in [
            "Payments database",
            "Payments team",
            "Payments are slow",
            "Payments per minute",
            "Queue",
        ] {
            assert!(html.contains(name), "no {name} in {html}");
        }
        let (_, _, html) = send(&pool, "user", "/find?q=silenc", None).await;
        assert!(
            html.contains("/alerting/silences") && !html.contains("Payments"),
            "{html}"
        );
        let (_, _, html) = send(&pool, "user", "/find?q=nothing+here", None).await;
        assert!(html.contains("Nothing has"), "{html}");
        let (_, _, html) = send(&pool, "user", "/dashboards", None).await;
        assert!(html.contains("data-find"), "the header leads there: {html}");
    }

    #[sqlx::test]
    async fn going_to_another_dashboard_keeps_the_time_range_and_variables(pool: PgPool) {
        save(&pool, json!({ "uid": "a", "title": "Payments", "panels": [] })).await;
        let state = "from=now-2d&to=now&var-host=a%26b&var-host=c&refresh=5s";
        let kept = "from=now-2d&#38;to=now&#38;var-host=a%26b&#38;var-host=c";
        // The dashboard passes its state to the list and the search through the menu.
        let (_, _, html) = send(&pool, "user", &format!("/d/a?{state}"), None).await;
        assert!(html.contains(&format!("/dashboards?{kept}")), "{html}");
        assert!(html.contains(&format!("/find?{kept}")), "{html}");
        for path in ["/dashboards", "/find?q=payments"] {
            let joined = if path.contains('?') { '&' } else { '?' };
            let (_, _, html) = send(&pool, "user", &format!("{path}{joined}{state}"), None).await;
            assert!(html.contains(&format!("/d/a/payments?{kept}\"")), "{path} {html}");
            assert!(html.contains("name=\"var-host\" value=\"c\""), "{path} {html}");
            assert!(!html.contains("name=\"refresh\""), "{path}");
        }
        let (_, _, html) = send(&pool, "user", "/dashboards", None).await;
        assert!(html.contains("/d/a/payments\""), "{html}");
    }
}
