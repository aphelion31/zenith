//! A Tempo search that shows what it has found while it still runs: the range is searched in
//! slices, the newest first, and each answer asks for the next one.
//! Dependencies: data::query (running a slice). Main functions: handle. Side effects: None.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension,
    extract::{Query, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;
use sqlx::PgPool;

use super::{Asked, encode};
use crate::{
    access,
    data::query::{Range, run_queries},
    error::Error,
    frame::{Frame, Values},
    session::Session,
    ui::{Base, page, problem},
};

const SLICES: i64 = 10;
const LIMIT: usize = 20;

#[derive(Template)]
#[template(path = "explore_stream.html")]
struct Part {
    /// (address of the trace, its id, the other columns)
    rows: Vec<(String, String, Vec<String>)>,
    closing: Option<String>,
    next: Option<String>,
}

/// The address of one slice. `left` is how many traces may still be shown.
pub(super) fn address(base: &Base, asked: &Asked, range: Range, part: i64, left: usize) -> String {
    base.url(&format!(
        "/explore/stream?source={}&q={}&from={}&to={}&part={part}&left={left}",
        encode(&asked.source),
        encode(&asked.query),
        range.from,
        range.to
    ))
}

/// The window of one slice, the newest first.
fn slice(range: Range, part: i64) -> Range {
    let width = ((range.to - range.from) / SLICES).max(1);
    let to = range.to.saturating_sub(width.saturating_mul(part));
    let from = if part + 1 >= SLICES { range.from } else { to - width };
    Range {
        from: from.max(range.from),
        to: to.max(range.from),
    }
}

fn cell(values: &Values, row: usize) -> String {
    match values {
        Values::Time(v) => v
            .get(row)
            .copied()
            .flatten()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|time| time.format("%Y-%m-%d %H:%M:%S").to_string()),
        Values::Number(v) => v.get(row).copied().flatten().map(|n| format!("{n}")),
        Values::Text(v) => v.get(row).cloned().flatten(),
        Values::Bool(v) => v.get(row).copied().flatten().map(|b| b.to_string()),
        Values::Json(v) => v.get(row).map(ToString::to_string),
        Values::Nested(_) => None,
    }
    .unwrap_or_default()
}

async fn search(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    text: &str,
    range: Range,
    left: usize,
) -> Result<Vec<Frame>, String> {
    let queries = vec![
        json!({ "refId": "A", "datasource": { "uid": uid }, "queryType": "traceql",
                               "query": text, "limit": left }),
    ];
    access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &queries)
        .await
        .map_err(|error| error.to_string())?;
    let mut results = run_queries(pool, me.org_id, queries, range)
        .await
        .map_err(|error| error.to_string())?;
    results.remove("A").unwrap_or_else(|| Ok(Vec::new()))
}

pub(super) async fn handle(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let me = match me {
        Ok(me) => me,
        Err(error) => return problem(base, error.status()),
    };
    let text = |name: &str| params.get(name).cloned().unwrap_or_default();
    let number = |name: &str| text(name).parse::<i64>().ok().filter(|n| *n >= 0);
    let (Some(from), Some(to), Some(part)) = (number("from"), number("to"), number("part")) else {
        return problem(base, StatusCode::BAD_REQUEST);
    };
    let left = number("left").map_or(LIMIT, |n| (n as usize).min(LIMIT));
    let range = Range { from, to };
    let asked = Asked {
        source: text("source"),
        query: text("q"),
        ..Asked::default()
    };
    let found = search(&pool, &me, &asked.source, &asked.query, slice(range, part), left).await;
    let mut rows = Vec::new();
    let failed = found.as_ref().err().cloned();
    for frame in found.iter().flatten() {
        let Some((first, others)) = frame.fields.split_first() else {
            continue;
        };
        let height = match &first.values {
            Values::Text(v) => v.len(),
            _ => 0,
        };
        for row in 0..height.min(left - rows.len()) {
            let id = cell(&first.values, row);
            let address = base.url(&format!(
                "/explore?source={}&q={}&view=trace",
                encode(&asked.source),
                encode(&id)
            ));
            rows.push((address, id, others.iter().map(|f| cell(&f.values, row)).collect()));
        }
    }
    let left = left - rows.len();
    let more = failed.is_none() && left > 0 && part + 1 < SLICES;
    let next = more.then(|| address(&base, &asked, range, part + 1, left));
    let closing = failed.or_else(|| (!more).then(|| "Search finished".to_owned()));
    page(StatusCode::OK, &Part { rows, closing, next })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_cover_the_range_newest_first() {
        let range = Range { from: 1000, to: 2005 };
        assert_eq!((slice(range, 0).from, slice(range, 0).to), (1905, 2005));
        assert_eq!(slice(range, SLICES - 1).from, 1000);
        assert_eq!(slice(range, 1).to, slice(range, 0).from);
    }
}
