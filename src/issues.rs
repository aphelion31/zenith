//! Errors of browser apps, grouped into issues, and the session replay beside them. Alloy's
//! `faro.receiver` writes both to Loki in logfmt. Everything read there came from a browser and is
//! treated as hostile: bound into SQL, cut to a length and shown as text.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{PgPool, Row as _};

use crate::{AppState, access::resources::require_sources, data, error::Error, session::Session};

#[cfg(test)]
mod tests;

const PAGE: usize = 1000;
/// A line can reach Loki after newer ones were read, so each read starts this long before the last
/// one ended.
const OVERLAP: TimeDelta = TimeDelta::minutes(15);
/// After a long stop the backlog is read in steps of this size.
const STEP: TimeDelta = TimeDelta::hours(6);
const EVERY: Duration = Duration::from_secs(30);
const SELECTOR: &str = "{source=\"faro\"}";
/// Anyone who can open an app's page can send it errors, so both tables are bounded. Beyond this
/// many new issues of an org in a day, the rest count into one issue.
const NEW_PER_DAY: i64 = 500;
/// Only this many occurrences of an issue keep their stack trace and page.
const DETAILED: i64 = 100;
const REPLAY_EVENT: &str = "faro.session_recording.event";
/// The most of one replay that is sent to a browser.
const REPLAY_BYTES: usize = 48 << 20;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/issues", get(list))
        .route("/api/issues/settings", get(settings).put(set_settings))
        .route("/api/issues/replay", get(replay))
        .route("/api/issues/{id}", get(read).patch(change))
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn missing() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Issue not found")
}

/// The pairs of a logfmt line as `go-logfmt` writes it. A value that was cut off keeps what is
/// left of it. The first of two equal keys counts.
fn logfmt(line: &str) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let mut rest = line;
    loop {
        rest = rest.trim_start();
        let end = rest.find(['=', ' ']).unwrap_or(rest.len());
        let (key, after) = rest.split_at(end);
        if key.is_empty() && after.is_empty() {
            return found;
        }
        let Some(after) = after.strip_prefix('=') else {
            rest = after;
            continue;
        };
        let (value, after) = match after.strip_prefix('"') {
            Some(quoted) => {
                let mut escaped = false;
                let close = quoted.find(|c| {
                    let closes = c == '"' && !escaped;
                    escaped = c == '\\' && !escaped;
                    closes
                });
                let (inside, after) = match close {
                    Some(close) => (&quoted[..close], &quoted[close + 1..]),
                    None => (quoted, ""),
                };
                // The escapes of go-logfmt are those of a JSON string.
                let value = serde_json::from_str(&format!("\"{inside}\"")).unwrap_or_else(|_| inside.to_owned());
                (value, after)
            }
            None => {
                let end = after.find(' ').unwrap_or(after.len());
                (after[..end].to_owned(), &after[end..])
            }
        };
        found.entry(key.to_owned()).or_insert(value);
        rest = after;
    }
}

/// Ids and counters differ between two occurrences of one error, so each word with a digit in it
/// counts as the same word.
fn normalised(text: &str) -> String {
    let mut out = String::new();
    // A dash joins the parts of a UUID.
    for part in text.split_inclusive(|c: char| !c.is_alphanumeric() && c != '-') {
        let word = part.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '-');
        if word.chars().any(|c| c.is_ascii_digit()) {
            out.push('#');
        } else {
            out.push_str(word);
        }
        out.push_str(&part[word.len()..]);
    }
    out
}

/// The function and file of a frame of the app itself, without what a new build changes: the line,
/// the query and the hash in the file name.
fn own_frame(line: &str) -> Option<String> {
    let (function, place) = line.strip_prefix("  at ")?.split_once(" (")?;
    // An address cut at `?` may have lost the parenthesis too.
    let place = place.strip_suffix(')').unwrap_or(place);
    let foreign = [
        "node_modules",
        "/vendor",
        "-extension://",
        "webpack/runtime",
        "<anonymous>",
        "native",
    ];
    if place.is_empty() || foreign.iter().any(|mark| place.contains(mark)) {
        return None;
    }
    // `file:line:column`, behind `module|` if there is one. Line and column may be missing.
    let mut file = place.split(['?', '#']).next()?;
    for _ in 0..2 {
        if let Some((rest, number)) = file.rsplit_once(':')
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
        {
            file = rest;
        }
    }
    let name = file.rsplit('/').next()?;
    let hash = |part: &str| {
        part.len() >= 6 && part.chars().all(char::is_alphanumeric) && part.chars().any(|c| c.is_ascii_digit())
    };
    let name: Vec<&str> = name.split(['.', '-']).filter(|part| !hash(part)).collect();
    Some(format!("{function}@{}", name.join(".")))
}

fn fingerprint(kind: &str, value: &str, stack: &str) -> Vec<u8> {
    let frames: Vec<String> = stack.lines().filter_map(own_frame).take(5).collect();
    let all = format!("{kind}\n{}\n{}", normalised(value), frames.join("\n"));
    Sha256::digest(all).to_vec()
}

/// A value from a browser, as PostgreSQL takes it: no NUL, and not longer than `most` characters.
fn cut(line: &HashMap<String, String>, key: &str, most: usize) -> String {
    let value = line.get(key).map(String::as_str).unwrap_or_default();
    value.chars().filter(|c| *c != '\0').take(most).collect()
}

/// `query_range` of Loki, forward: each line with its time in nanoseconds.
async fn lines(
    pool: &PgPool,
    org_id: i64,
    uid: &str,
    query: &str,
    (from, to): (i64, i64),
    limit: usize,
) -> Result<Vec<(i64, String)>, String> {
    let mut url = reqwest::Url::parse("http://loki/loki/api/v1/query_range").map_err(|error| error.to_string())?;
    url.query_pairs_mut()
        .append_pair("query", query)
        .append_pair("start", &from.to_string())
        .append_pair("end", &to.to_string())
        .append_pair("limit", &limit.to_string())
        .append_pair("direction", "forward");
    let path = format!("{}?{}", &url.path()[1..], url.query().unwrap_or_default());
    let answer = data::lookup(pool, org_id, uid, &path).await?;
    let mut found: Vec<(i64, String)> = answer["data"]["result"]
        .as_array()
        .ok_or("Loki did not answer with streams")?
        .iter()
        .flat_map(|stream| stream["values"].as_array().into_iter().flatten())
        .filter_map(|entry| Some((entry[0].as_str()?.parse().ok()?, entry[1].as_str()?.to_owned())))
        .collect();
    // Loki answers stream by stream.
    found.sort();
    Ok(found)
}

/// The time the browser gave, as Go prints it: `2006-01-02 15:04:05.999 +0000 UTC`.
fn browser_time(text: &str) -> Option<DateTime<Utc>> {
    let parts: Vec<&str> = text.split(' ').take(3).collect();
    let at = DateTime::parse_from_str(&parts.join(" "), "%Y-%m-%d %H:%M:%S%.f %z").ok()?;
    Some(at.to_utc())
}

/// Counts one line. `false` when it was counted before.
async fn count_one(pool: &PgPool, org_id: i64, seen: DateTime<Utc>, text: &str) -> Result<bool, sqlx::Error> {
    let line = logfmt(text);
    let digest = Sha256::digest(text).to_vec();
    let (kind, value) = (cut(&line, "type", 200), cut(&line, "value", 4000));
    let stack = cut(&line, "stacktrace", 32_000);
    let mut app = match cut(&line, "app_name", 100) {
        name if name.is_empty() => "unknown".to_owned(),
        name => name,
    };
    let mut title: String = format!("{kind}: {value}").chars().take(200).collect();
    let mut print = fingerprint(&kind, &value, &stack);
    let mut tx = pool.begin().await?;
    let full: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM issue WHERE org_id = $1 AND app = $2 AND fingerprint = $3)
         AND (SELECT count(*) FROM issue WHERE org_id = $1 AND created_at > now() - interval '1 day') >= $4",
    )
    .bind(org_id)
    .bind(&app)
    .bind(&print)
    .bind(NEW_PER_DAY)
    .fetch_one(&mut *tx)
    .await?;
    if full {
        (app, print) = (String::new(), Vec::new());
        title = "More new errors than are kept apart".to_owned();
    }
    // The update of nothing locks the row, so two readers do not count past each other.
    let issue: i64 = sqlx::query_scalar(
        "INSERT INTO issue (org_id, app, fingerprint, title, first_seen, last_seen)
         VALUES ($1, $2, $3, $4, $5, $5)
         ON CONFLICT (org_id, app, fingerprint) DO UPDATE SET app = excluded.app RETURNING id",
    )
    .bind(org_id)
    .bind(&app)
    .bind(&print)
    .bind(&title)
    .bind(seen)
    .fetch_one(&mut *tx)
    .await?;
    let new = sqlx::query(
        "INSERT INTO issue_occurrence (org_id, digest, issue_id, seen_at, session_id, page_url, browser,
             environment, release, stacktrace, happened_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) ON CONFLICT (org_id, digest) DO NOTHING",
    )
    .bind(org_id)
    .bind(digest)
    .bind(issue)
    .bind(seen)
    .bind(cut(&line, "session_id", 64))
    .bind(cut(&line, "page_url", 2000))
    .bind(cut(&line, "browser_name", 100))
    .bind(cut(&line, "app_environment", 100))
    .bind(match cut(&line, "app_release", 100) {
        release if release.is_empty() => cut(&line, "app_version", 100),
        release => release,
    })
    .bind(&stack)
    .bind(browser_time(&cut(&line, "timestamp", 64)).unwrap_or(seen))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if new == 0 {
        // Also takes back an issue that only this line would have made.
        tx.rollback().await?;
        return Ok(false);
    }
    sqlx::query(
        "UPDATE issue SET count = count + 1, first_seen = least(first_seen, $2), last_seen = greatest(last_seen, $2),
             regression = regression OR (status = 'resolved' AND $2 > resolved_at),
             status = CASE WHEN status = 'resolved' AND $2 > resolved_at THEN 'open' ELSE status END
         WHERE id = $1",
    )
    .bind(issue)
    .bind(seen)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Reads the exceptions an org has not counted yet. Returns how many were new.
pub async fn poll(pool: &PgPool, org_id: i64, now: DateTime<Utc>) -> Result<u64, String> {
    let text = |error: sqlx::Error| error.to_string();
    let source: Option<(String, String, Option<DateTime<Utc>>)> =
        sqlx::query_as("SELECT datasource_uid, selector, read_until FROM issue_source WHERE org_id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(text)?;
    let Some((uid, selector, read_until)) = source else {
        return Ok(0);
    };
    let read_until = read_until.unwrap_or(now - TimeDelta::hours(1));
    let to = now.min(read_until + STEP);
    let nanos = |at: DateTime<Utc>| at.timestamp_nanos_opt().unwrap_or_default();
    let (mut from, to_ns) = (nanos(read_until - OVERLAP), nanos(to));
    let query = format!("{selector} |= \"kind=exception\"");
    let mut counted = 0;
    loop {
        let found = lines(pool, org_id, &uid, &query, (from, to_ns), PAGE).await?;
        let digests: Vec<Vec<u8>> = found.iter().map(|(_, line)| Sha256::digest(line).to_vec()).collect();
        // Most of the overlap was counted before, so it is asked for in one go.
        let known: HashSet<Vec<u8>> =
            sqlx::query_scalar("SELECT digest FROM issue_occurrence WHERE org_id = $1 AND digest = ANY($2)")
                .bind(org_id)
                .bind(&digests)
                .fetch_all(pool)
                .await
                .map_err(text)?
                .into_iter()
                .collect();
        for ((at, line), digest) in found.iter().zip(&digests) {
            if !known.contains(digest) && logfmt(line).get("kind").is_some_and(|kind| kind == "exception") {
                let seen = DateTime::from_timestamp_nanos(*at);
                counted += u64::from(count_one(pool, org_id, seen, line).await.map_err(text)?);
            }
        }
        if found.len() < PAGE {
            break;
        }
        let last = found.last().map_or(to_ns, |(at, _)| *at);
        // The next page starts at the last time again, unless the whole page has that time.
        from = if last > from { last } else { last + 1 };
    }
    sqlx::query("UPDATE issue_source SET read_until = $2 WHERE org_id = $1 AND datasource_uid = $3")
        .bind(org_id)
        .bind(to)
        .bind(&uid)
        .execute(pool)
        .await
        .map_err(text)?;
    Ok(counted)
}

/// The job that reads new exceptions. Several servers may run it: a line counts once.
pub async fn run(pool: PgPool) {
    let mut clock = tokio::time::interval(EVERY);
    loop {
        clock.tick().await;
        if let Err(error) = tick(&pool).await {
            tracing::warn!(%error, "errors of apps were not read");
        }
    }
}

async fn tick(pool: &PgPool) -> Result<(), sqlx::Error> {
    let orgs: Vec<i64> = sqlx::query_scalar("SELECT org_id FROM issue_source")
        .fetch_all(pool)
        .await?;
    for org_id in orgs {
        // Nobody asks, so the source is read in full. Who may see the result is checked on reading.
        let failed = data::unattended(poll(pool, org_id, Utc::now())).await.err();
        sqlx::query("UPDATE issue_source SET last_error = $2 WHERE org_id = $1")
            .bind(org_id)
            .bind(failed)
            .execute(pool)
            .await?;
    }
    prune(pool).await?;
    sqlx::query("DELETE FROM issue_occurrence WHERE seen_at < now() - interval '30 days'")
        .execute(pool)
        .await?;
    Ok(())
}

/// Bounds what a flood of one error leaves. The count is kept on the issue. A row has to stay
/// while its line can still be read again, so it only loses its detail until then.
async fn prune(pool: &PgPool) -> Result<(), sqlx::Error> {
    const OLDER: &str = "WITH ranked AS (SELECT org_id, digest,
             row_number() OVER (PARTITION BY issue_id ORDER BY seen_at DESC, digest) AS n
         FROM issue_occurrence
         WHERE issue_id IN (SELECT id FROM issue WHERE last_seen > now() - interval '3 hours'))";
    sqlx::query(&format!(
        "{OLDER} DELETE FROM issue_occurrence o USING ranked r, issue_source s
         WHERE r.n > $1 AND o.org_id = r.org_id AND o.digest = r.digest AND s.org_id = o.org_id
         AND o.seen_at < s.read_until - interval '1 hour'"
    ))
    .bind(DETAILED)
    .execute(pool)
    .await?;
    sqlx::query(&format!(
        "{OLDER} UPDATE issue_occurrence o SET stacktrace = '', page_url = '' FROM ranked r
         WHERE r.n > $1 AND o.org_id = r.org_id AND o.digest = r.digest AND o.stacktrace <> ''"
    ))
    .bind(DETAILED)
    .execute(pool)
    .await?;
    Ok(())
}

async fn source_of(pool: &PgPool, org_id: i64) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT datasource_uid, selector FROM issue_source WHERE org_id = $1")
        .bind(org_id)
        .fetch_optional(pool)
        .await
}

async fn require_source(pool: &PgPool, me: &Session, uid: &str) -> Result<(), Error> {
    let query = [json!({ "datasource": { "uid": uid } })];
    require_sources(pool, me.org_id, me.account_id, &me.org_role, &query).await
}

/// Issues are copies of log lines, so they are for those who may read all of the source.
async fn readable(pool: &PgPool, me: &Session) -> Result<Option<(String, String)>, Error> {
    let source = source_of(pool, me.org_id).await?;
    if let Some((uid, _)) = &source {
        require_source(pool, me, uid).await?;
        data::lbac::require_unlimited(pool, me, &[uid]).await?;
    }
    Ok(source)
}

/// Data source, selector, how far it was read and why the last read failed.
type SourceRow = (String, String, Option<DateTime<Utc>>, Option<String>);

async fn settings(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    let found: Option<SourceRow> =
        sqlx::query_as("SELECT datasource_uid, selector, read_until, last_error FROM issue_source WHERE org_id = $1")
            .bind(me.org_id)
            .fetch_optional(&pool)
            .await?;
    let (uid, selector, read_until, last_error) = found.unwrap_or((String::new(), SELECTOR.into(), None, None));
    Ok(Json(json!({
        "datasourceUid": uid, "selector": selector, "readUntil": read_until,
        // The error may quote what the data source answered.
        "lastError": last_error.filter(|_| me.require_org_admin().is_ok()),
    })))
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
struct NewSource {
    datasource_uid: String,
    selector: String,
}

async fn set_settings(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<NewSource>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM data_source WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(&new.datasource_uid)
        .fetch_optional(&pool)
        .await?;
    if kind.as_deref() != Some("loki") {
        return Err(bad("Choose a Loki data source"));
    }
    require_source(&pool, &me, &new.datasource_uid).await?;
    let selector = match new.selector.trim() {
        "" => SELECTOR,
        given => given,
    };
    // A stream selector alone, line filters are added to it.
    let inside = selector.strip_prefix('{').and_then(|s| s.strip_suffix('}'));
    if selector.len() > 300 || !inside.is_some_and(|s| !s.contains(['{', '}', '\n'])) {
        return Err(bad("The selector must look like {source=\"faro\"}"));
    }
    sqlx::query(
        "INSERT INTO issue_source (org_id, datasource_uid, selector) VALUES ($1, $2, $3)
         ON CONFLICT (org_id) DO UPDATE SET datasource_uid = $2, selector = $3, last_error = NULL",
    )
    .bind(me.org_id)
    .bind(&new.datasource_uid)
    .bind(selector)
    .execute(&pool)
    .await?;
    Ok(Json(json!({ "message": "Settings saved" })))
}

const ISSUE: &str = "SELECT json_build_object('id', i.id, 'app', i.app, 'title', i.title, 'status', i.status,
    'regression', i.regression, 'assigneeId', i.assignee_id, 'assignee', a.name, 'firstSeen', i.first_seen,
    'lastSeen', i.last_seen, 'count', i.count) FROM issue i LEFT JOIN account a ON a.id = i.assignee_id";

#[derive(Default, Deserialize)]
#[serde(default)]
struct Filter {
    status: String,
    app: String,
    q: String,
    assignee: Option<i64>,
    page: i64,
}

async fn list(me: Session, State(pool): State<PgPool>, Query(filter): Query<Filter>) -> Result<Json<Value>, Error> {
    let source = readable(&pool, &me).await?;
    let sql = format!(
        "{ISSUE} WHERE i.org_id = $1 AND ($2 = '' OR i.status = $2) AND ($3 = '' OR i.app = $3)
         AND ($4 = '' OR strpos(lower(i.title), lower($4)) > 0) AND ($5::bigint IS NULL OR i.assignee_id = $5)
         ORDER BY i.last_seen DESC, i.id DESC LIMIT 51 OFFSET $6"
    );
    let mut issues: Vec<Value> = sqlx::query_scalar(&sql)
        .bind(me.org_id)
        .bind(&filter.status)
        .bind(&filter.app)
        .bind(&filter.q)
        .bind(filter.assignee)
        .bind(filter.page.clamp(0, 10_000) * 50)
        .fetch_all(&pool)
        .await?;
    let more = issues.len() > 50;
    issues.truncate(50);
    let apps: Vec<String> = sqlx::query_scalar("SELECT DISTINCT app FROM issue WHERE org_id = $1 ORDER BY app")
        .bind(me.org_id)
        .fetch_all(&pool)
        .await?;
    Ok(Json(
        json!({ "issues": issues, "more": more, "apps": apps, "configured": source.is_some() }),
    ))
}

async fn one(pool: &PgPool, org_id: i64, id: i64) -> Result<Value, Error> {
    sqlx::query_scalar(&format!("{ISSUE} WHERE i.org_id = $1 AND i.id = $2"))
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(missing)
}

async fn read(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    let source = readable(&pool, &me).await?;
    let mut issue = one(&pool, me.org_id, id).await?;
    let rows = sqlx::query(
        "SELECT seen_at, happened_at, session_id, page_url, browser, environment, release, stacktrace FROM issue_occurrence
         WHERE org_id = $1 AND issue_id = $2 ORDER BY seen_at DESC LIMIT 50",
    )
    .bind(me.org_id)
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let occurrences: Vec<Value> = rows
        .iter()
        .map(|row| {
            let text = |name: &str| row.get::<String, _>(name);
            json!({ "seenAt": row.get::<DateTime<Utc>, _>("seen_at"), "happenedAt": row.get::<DateTime<Utc>, _>("happened_at"), "sessionId": text("session_id"),
                "pageUrl": text("page_url"), "browser": text("browser"), "environment": text("environment"),
                "release": text("release"), "stacktrace": text("stacktrace") })
        })
        .collect();
    // Only who may assign gets the names to choose from.
    let members: Vec<Value> = match me.require_editor() {
        Ok(()) => {
            sqlx::query_scalar(
                "SELECT json_build_object('id', a.id, 'name', a.name) FROM org_member m
             JOIN account a ON a.id = m.account_id WHERE m.org_id = $1 AND NOT a.is_service AND NOT a.is_disabled
             ORDER BY a.name, a.id",
            )
            .bind(me.org_id)
            .fetch_all(&pool)
            .await?
        }
        Err(_) => Vec::new(),
    };
    issue["occurrences"] = occurrences.into();
    issue["members"] = members.into();
    if let Some((uid, selector)) = source {
        issue["datasourceUid"] = uid.into();
        issue["selector"] = selector.into();
    }
    Ok(Json(issue))
}

/// `null` takes the assignee away, a field left out keeps it.
fn given<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<Option<i64>>, D::Error> {
    Option::deserialize(value).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Change {
    status: Option<String>,
    #[serde(deserialize_with = "given")]
    assignee_id: Option<Option<i64>>,
}

async fn change(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(change): Json<Change>,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    readable(&pool, &me).await?;
    one(&pool, me.org_id, id).await?;
    if let Some(status) = &change.status
        && !matches!(status.as_str(), "open" | "resolved" | "ignored")
    {
        return Err(bad("The status is open, resolved or ignored"));
    }
    if let Some(Some(assignee)) = change.assignee_id {
        let member: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM org_member WHERE org_id = $1 AND account_id = $2)")
                .bind(me.org_id)
                .bind(assignee)
                .fetch_one(&pool)
                .await?;
        if !member {
            return Err(bad("The assignee is not in this org"));
        }
    }
    sqlx::query(
        "UPDATE issue SET
             resolved_at = CASE WHEN $3 = 'resolved' AND status <> 'resolved' THEN now() ELSE resolved_at END,
             regression = regression AND ($3 IS NULL OR $3 = status),
             status = coalesce($3, status),
             assignee_id = CASE WHEN $4 THEN $5 ELSE assignee_id END
         WHERE org_id = $1 AND id = $2",
    )
    .bind(me.org_id)
    .bind(id)
    .bind(&change.status)
    .bind(change.assignee_id.is_some())
    .bind(change.assignee_id.flatten())
    .execute(&pool)
    .await?;
    Ok(Json(one(&pool, me.org_id, id).await?))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Wanted {
    session: String,
    /// When the error happened, in milliseconds.
    at: i64,
}

/// The rrweb events of a session around one moment, as the SDK serialised them. The recorder takes
/// a full snapshot every five minutes, so half an hour before the error always holds one.
async fn replay(me: Session, State(pool): State<PgPool>, Query(wanted): Query<Wanted>) -> Result<Json<Value>, Error> {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if wanted.session.is_empty() || wanted.session.len() > 64 || !wanted.session.chars().all(plain) {
        return Err(bad("The session is not valid"));
    }
    let at = DateTime::from_timestamp_millis(wanted.at).ok_or(bad("The time is not valid"))?;
    let nanos = |at: Option<DateTime<Utc>>| {
        at.and_then(|at| at.timestamp_nanos_opt())
            .ok_or(bad("The time is not valid"))
    };
    let mut from = nanos(at.checked_sub_signed(TimeDelta::minutes(30)))?;
    let to = nanos(at.checked_add_signed(TimeDelta::minutes(10)))?;
    // Read as the person who asks, so permissions and label rules of the source apply.
    let Some((uid, selector)) = source_of(&pool, me.org_id).await? else {
        return Err(bad("No data source is configured"));
    };
    require_source(&pool, &me, &uid).await?;
    let session = &wanted.session;
    let query = format!("{selector} |= \"{session}\" |= \"{REPLAY_EVENT}\"");

    let mut recordings: BTreeMap<String, BTreeMap<u64, String>> = BTreeMap::new();
    let (mut corrupt, mut bytes, mut limit) = (0, 0, 100);
    let mut seen = HashSet::new();
    let truncated = loop {
        let found = match lines(&pool, me.org_id, &uid, &query, (from, to), limit).await {
            Ok(found) => found,
            // Snapshots are large, so ask for fewer at once.
            Err(error) if error.contains("too large") && limit > 1 => {
                limit /= 4;
                limit = limit.max(1);
                continue;
            }
            Err(error) => return Err(Error::owned(StatusCode::BAD_GATEWAY, error)),
        };
        let (full, last) = (found.len() >= limit, found.last().map_or(to, |(at, _)| *at));
        for (_, text) in found {
            if !seen.insert(Sha256::digest(&text).to_vec()) {
                continue;
            }
            let mut line = logfmt(&text);
            if line.get("session_id").is_none_or(|found| found != session)
                || line.get("event_name").is_none_or(|name| name != REPLAY_EVENT)
            {
                continue;
            }
            // Only whole events: a cut one would break the picture the player builds.
            #[derive(Deserialize)]
            struct Event {
                #[serde(rename = "type")]
                _kind: u8,
                #[serde(rename = "timestamp")]
                _at: f64,
            }
            let event = line.remove("event_data_event").unwrap_or_default();
            let seq = line.get("event_data_seq").and_then(|seq| seq.parse::<u64>().ok());
            match seq {
                Some(seq) if serde_json::from_str::<Event>(&event).is_ok() => {
                    bytes += event.len();
                    recordings
                        .entry(cut(&line, "event_data_recording_id", 64))
                        .or_default()
                        .insert(seq, event);
                }
                _ => corrupt += 1,
            }
        }
        if !full || bytes > REPLAY_BYTES {
            break bytes > REPLAY_BYTES;
        }
        from = if last > from { last } else { last + 1 };
    };
    let gaps = |events: &BTreeMap<u64, String>| match (events.first_key_value(), events.last_key_value()) {
        (Some((first, _)), Some((last, _))) => (last - first).saturating_add(1).saturating_sub(events.len() as u64),
        _ => 0,
    };
    let lost: u64 = recordings.values().map(gaps).fold(0, u64::saturating_add);
    let recordings: Vec<Value> = recordings
        .into_iter()
        .map(|(id, events)| json!({ "id": id, "events": events.into_values().collect::<Vec<_>>() }))
        .collect();
    Ok(Json(
        json!({ "recordings": recordings, "corrupt": corrupt, "missing": lost, "truncated": truncated }),
    ))
}
