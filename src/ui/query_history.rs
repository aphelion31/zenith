//! The queries a person ran in Explore: find, comment, star, share, save or forget them.
//! Dependencies: history, dashboards::sharing and preferences (API handlers), ui::explore (addresses).
//! Main functions: router. Side effects: Changes the person's own history, adds short links.

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use chrono::{Days, NaiveDate, TimeZone as _};
use chrono_tz::Tz;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::HashMap;

use super::{
    Base, Shell,
    dashboards::zone,
    explore::{Asked, Source, encode, sources, text_of},
    open, page, problem, saved_queries,
};
use crate::{
    AppState,
    dashboards::{preferences, sharing},
    error::Error,
    history,
    session::Session,
};

const PER_PAGE: u64 = 50;

pub fn router() -> Router<AppState> {
    Router::new().route("/explore/history", get(list).post(change))
}

type Pair = (String, String);
type Pairs = Vec<Pair>;

fn first<'a>(pairs: &'a [Pair], name: &str) -> &'a str {
    pairs.iter().find(|p| p.0 == name).map_or("", |p| p.1.trim())
}

/// The first second of a day, or of the day `after` days later, as a Unix time.
fn day(text: &str, zone: Tz, after: u64) -> Option<String> {
    let day = text.parse::<NaiveDate>().ok()?.checked_add_days(Days::new(after))?;
    let start = zone.from_local_datetime(&day.and_hms_opt(0, 0, 0)?).earliest()?;
    Some(start.timestamp().to_string())
}

/// What the form asks, in the words of the history API.
fn wanted(asked: &[Pair], starred: bool, zone: Tz) -> Pairs {
    let mut wanted = vec![
        ("limit".to_owned(), PER_PAGE.to_string()),
        ("page".to_owned(), first(asked, "page").to_owned()),
        ("searchString".to_owned(), first(asked, "find").to_owned()),
        ("onlyStarred".to_owned(), starred.to_string()),
    ];
    if first(asked, "sort") == "oldest" {
        wanted.push(("sort".to_owned(), "time-asc".to_owned()));
    }
    let picked = asked.iter().filter(|(name, uid)| name == "source" && !uid.is_empty());
    wanted.extend(picked.map(|(_, uid)| ("datasourceUid".to_owned(), uid.clone())));
    for (name, after) in [("from", 0), ("to", 1)] {
        wanted.extend(day(first(asked, name), zone, after).map(|at| (name.to_owned(), at)));
    }
    wanted
}

/// The address of this page with the same filters, on another page of the list or with more said.
fn here(asked: &[Pair], more: &[(&str, &str)]) -> String {
    let kept = asked
        .iter()
        .filter(|(name, value)| !value.is_empty() && !["short", "of"].contains(&name.as_str()))
        .filter(|(name, _)| !more.iter().any(|m| m.0 == name))
        .map(|(name, value)| (name.as_str(), value.as_str()));
    let query: Vec<String> = kept
        .chain(more.iter().copied())
        .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
        .collect();
    format!("/explore/history?{}", query.join("&"))
}

struct Entry {
    uid: String,
    /// Empty when the source is gone or closed to this person.
    source: String,
    queries: Vec<String>,
    address: String,
    comment: String,
    starred: bool,
    when: String,
    /// The short link just made for it.
    short: Option<String>,
}

#[derive(Template)]
#[template(path = "query_history.html")]
struct List {
    shell: Shell,
    /// (source, picked)
    sources: Vec<(Source, bool)>,
    find: String,
    from: String,
    to: String,
    oldest: bool,
    starred: bool,
    starred_first: bool,
    /// Whether anything narrows the list.
    narrowed: bool,
    entries: Vec<Entry>,
    total: u64,
    newer: Option<String>,
    older: Option<String>,
    can_share: bool,
    error: String,
}

async fn listed(base: &Base, shell: Shell, me: &Session, pool: &PgPool, asked: &[Pair]) -> Result<List, Error> {
    let sources = sources(me, pool).await?;
    let zone = zone(pool, me, &Value::Null).await?.unwrap_or(Tz::UTC);
    let Json(chosen) = preferences::mine(me.clone(), State(pool.clone())).await?;
    let starred_first = chosen["queryHistory"]["homeTab"] == "starred";
    let starred = match first(asked, "starred") {
        "" => starred_first,
        said => said != "0",
    };
    let Json(found) = history::search(me.clone(), State(pool.clone()), Query(wanted(asked, starred, zone))).await?;
    let found = &found["result"];
    let (at, total) = (
        found["page"].as_u64().unwrap_or(1),
        found["totalCount"].as_u64().unwrap_or(0),
    );
    // Only a code, so that the address cannot put other words on the page.
    let short = Some(first(asked, "short"))
        .filter(|code| !code.is_empty() && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let entries = found["queryHistory"].as_array().into_iter().flatten().map(|entry| {
        let uid = entry["datasourceUid"].as_str().unwrap_or_default();
        let run = Asked::rerun(uid, &entry["queries"], &sources);
        let lead = run.as_ref().and_then(|run| run.lead(&sources));
        let made = zone
            .timestamp_opt(entry["createdAt"].as_i64().unwrap_or(0), 0)
            .earliest();
        Entry {
            uid: text(&entry["uid"]),
            source: lead.map(|s| s.name).unwrap_or_default(),
            queries: match &run {
                Some(run) if run.stored.is_empty() => vec![run.query.clone()],
                Some(run) => run.stored.iter().map(text_of).collect(),
                None => entry["queries"].as_array().into_iter().flatten().map(text_of).collect(),
            },
            address: run.map(|run| run.address(base)).unwrap_or_default(),
            comment: text(&entry["comment"]),
            starred: entry["starred"] == true,
            when: made.map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default(),
            short: short
                .filter(|_| entry["uid"] == first(asked, "of"))
                .map(|code| base.url(&format!("/goto/{code}"))),
        }
    });
    let entries = entries.collect();
    let turn = |to: u64| base.url(&here(asked, &[("page", &to.to_string())]));
    let field = |name: &str| first(asked, name).to_owned();
    Ok(List {
        shell,
        find: field("find"),
        from: field("from"),
        to: field("to"),
        oldest: first(asked, "sort") == "oldest",
        starred,
        starred_first,
        narrowed: ["find", "from", "to", "source"]
            .iter()
            .any(|name| !first(asked, name).is_empty()),
        entries,
        total,
        newer: (at > 1).then(|| turn(at - 1)),
        older: (at * PER_PAGE < total).then(|| turn(at + 1)),
        can_share: me.require_editor().is_ok(),
        error: String::new(),
        sources: sources
            .into_iter()
            .map(|s| {
                let picked = asked.iter().any(|(name, uid)| name == "source" && *uid == s.uid);
                (s, picked)
            })
            .collect(),
    })
}

async fn answer(base: Base, shell: Shell, me: Session, pool: PgPool, asked: Pairs, refused: Option<Error>) -> Response {
    match listed(&base, shell, &me, &pool, &asked).await {
        Ok(mut view) => {
            view.error = refused.as_ref().map(ToString::to_string).unwrap_or_default();
            page(refused.map_or(StatusCode::OK, |e| e.status()), &view)
        }
        Err(error) => problem(base, error.status()),
    }
}

async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(asked): Query<Pairs>,
) -> Response {
    match open(&base, &pool, me, "explore").await {
        Ok((shell, me)) => answer(base, shell, me, pool, asked, None).await,
        Err(status) => problem(base, status),
    }
}

/// Does what the form asks. Returns what the page says next in its address.
async fn done(pool: &PgPool, me: &Session, form: &HashMap<String, String>) -> Result<Pairs, Error> {
    let field = |name: &str| form.get(name).map_or("", |v| v.trim());
    let (uid, state) = (field("uid").to_owned(), State(pool.clone()));
    let refused = |message| Error::new(StatusCode::BAD_REQUEST, message);
    let again = async || {
        let entry = history::one(pool, me, &uid).await?;
        let sources = sources(me, pool).await?;
        let uid = entry["datasourceUid"].as_str().unwrap_or_default();
        Asked::rerun(uid, &entry["queries"], &sources).ok_or(Error::new(StatusCode::NOT_FOUND, "Data source not found"))
    };
    match field("action") {
        "star" => drop(history::star(me.clone(), state, Path(uid)).await?),
        "unstar" => drop(history::unstar(me.clone(), state, Path(uid)).await?),
        "forget" => drop(history::remove(me.clone(), state, Path(uid)).await?),
        "comment" => {
            let comment = field("comment");
            if comment.chars().count() > 2000 {
                return Err(refused("A comment is at most 2000 characters"));
            }
            let new = history::Comment {
                comment: comment.to_owned(),
            };
            drop(history::comment(me.clone(), state, Path(uid), Json(new)).await?);
        }
        "save" => {
            let run = again().await?;
            if run.stored.len() > 1 {
                return Err(refused("Run them again and save each query there"));
            }
            saved_queries::save(pool, me, &run, form).await?;
        }
        "share" => {
            let path = again().await?.path().trim_start_matches('/').to_owned();
            let Json(made) = sharing::shorten(me.clone(), state, Json(sharing::NewShortUrl { path })).await?;
            let code = made["uid"].as_str().unwrap_or_default().to_owned();
            return Ok(vec![("short".to_owned(), code), ("of".to_owned(), uid)]);
        }
        "tab" => {
            let tab = if form.contains_key("starred_first") {
                "starred"
            } else {
                "query"
            };
            let new = serde_json::from_value(json!({ "queryHistory": { "homeTab": tab } }))
                .map_err(|_| refused("The form is not complete"))?;
            drop(preferences::patch_mine(me.clone(), state, Json(new)).await?);
        }
        _ => return Err(refused("The form is not complete")),
    }
    Ok(Vec::new())
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(asked): Query<Pairs>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "explore").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match done(&pool, &me, &form).await {
        Ok(said) => {
            let said: Vec<(&str, &str)> = said.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            Redirect::to(&base.url(&here(&asked, &said))).into_response()
        }
        Err(error) => answer(base, shell, me, pool, asked, Some(error)).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_begins_and_ends_in_the_zone_of_the_reader() {
        let jakarta: Tz = "Asia/Jakarta".parse().unwrap();
        assert_eq!(day("2026-12-25", Tz::UTC, 0).as_deref(), Some("1798156800"));
        assert_eq!(day("2026-12-25", jakarta, 0).as_deref(), Some("1798131600"));
        assert_eq!(day("2026-12-25", Tz::UTC, 1).as_deref(), Some("1798243200"));
        assert_eq!(day("soon", Tz::UTC, 0), None);
    }

    #[test]
    fn the_address_keeps_the_filters_and_drops_the_last_link() {
        let asked: Pairs = [
            ("find", "a&b"),
            ("source", "x"),
            ("source", "y"),
            ("page", "2"),
            ("short", "old"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .to_vec();
        assert_eq!(
            here(&asked, &[("page", "3")]),
            "/explore/history?find=a%26b&source=x&source=y&page=3"
        );
    }
}
