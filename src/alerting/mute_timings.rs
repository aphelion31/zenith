//! Mute timings: recurring periods in which the policies that name them send nothing.

use std::collections::HashSet;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use chrono::{DateTime, Datelike, Days, Months, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::policies;
use crate::{AppState, error::Error, session::Session};

const NOT_FOUND: Error = Error::new(StatusCode::NOT_FOUND, "Mute timing not found");
const WEEKDAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];
const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/provisioning/mute-timings", get(list).post(create))
        .route(
            "/api/v1/provisioning/mute-timings/{name}",
            get(read).put(update).delete(remove),
        )
}

#[derive(Debug, Deserialize, Serialize)]
pub struct MuteTiming {
    #[serde(default)]
    name: String,
    time_intervals: Vec<Interval>,
}

/// Every part that is filled in must match. An empty part matches always.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Interval {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    times: Vec<Clock>,
    /// `monday` or `monday:friday`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    weekdays: Vec<String>,
    /// `1:7`, or `-3:-1` for the last three days of the month.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    days_of_month: Vec<String>,
    /// `may:august` or `5:8`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    months: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    years: Vec<String>,
    /// IANA name such as `Asia/Jakarta`. Without one, times are UTC.
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<String>,
}

/// `HH:MM` to `HH:MM`, the end not included. `24:00` is the end of the day.
#[derive(Debug, Deserialize, Serialize)]
struct Clock {
    start_time: String,
    end_time: String,
}

type Span = (i32, i32);

/// The checked form of an interval.
pub struct Window {
    minutes: Vec<Span>,
    weekdays: Vec<Span>,
    days: Vec<Span>,
    months: Vec<Span>,
    years: Vec<Span>,
    zone: Tz,
}

fn minute(text: &str) -> Option<i32> {
    let (hours, minutes) = text.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let total = i32::from(hours.parse::<u8>().ok()?) * 60 + i32::from(minutes.parse::<u8>().ok()?);
    (minutes < "60" && total <= 24 * 60).then_some(total)
}

fn between(text: &str, low: i32, high: i32) -> Option<i32> {
    text.parse().ok().filter(|value| (low..=high).contains(value))
}

fn named(names: &[&str], text: &str) -> Option<i32> {
    let index = names.iter().position(|name| name.eq_ignore_ascii_case(text))?;
    i32::try_from(index).ok()
}

/// `a` or `a:b`, both ends included.
fn spans(list: &[String], value: impl Fn(&str) -> Option<i32>) -> Option<Vec<Span>> {
    let one = |text: &String| {
        let (from, to) = text.split_once(':').unwrap_or((text, text));
        Some((value(from.trim())?, value(to.trim())?))
    };
    list.iter().map(one).collect()
}

fn ordered(spans: &[Span]) -> bool {
    spans.iter().all(|(from, to)| from <= to)
}

fn hits(spans: &[Span], value: i32) -> bool {
    spans.is_empty() || spans.iter().any(|(from, to)| (*from..=*to).contains(&value))
}

impl Interval {
    pub fn compile(&self) -> Result<Window, &'static str> {
        let clock = |clock: &Clock| {
            let (from, to) = (minute(&clock.start_time)?, minute(&clock.end_time)?);
            (from < to).then_some((from, to - 1))
        };
        let minutes: Option<Vec<Span>> = self.times.iter().map(clock).collect();
        let month = |text: &str| {
            named(&MONTHS, text)
                .map(|index| index + 1)
                .or_else(|| between(text, 1, 12))
        };
        let day = |text: &str| between(text, -31, 31).filter(|day| *day != 0);
        let days = spans(&self.days_of_month, day)
            // `5:-1` depends on the length of the month, the rest can be checked now.
            .filter(|days| {
                days.iter().all(|(from, to)| {
                    if (*from > 0) == (*to > 0) {
                        from <= to
                    } else {
                        *from > 0
                    }
                })
            });
        Ok(Window {
            minutes: minutes.ok_or("Times look like 09:00 to 17:30, and end after they start")?,
            weekdays: spans(&self.weekdays, |text| named(&WEEKDAYS, text))
                .filter(|spans| ordered(spans))
                .ok_or("Weekdays look like monday:friday, and the week starts on sunday")?,
            days: days.ok_or("Days of the month look like 1:7 or -3:-1")?,
            months: spans(&self.months, month)
                .filter(|spans| ordered(spans))
                .ok_or("Months look like may:august or 5:8")?,
            years: spans(&self.years, |text| between(text, 1970, 9999))
                .filter(|spans| ordered(spans))
                .ok_or("Years look like 2026 or 2026:2028")?,
            zone: match self.location.as_deref() {
                None | Some("") => Tz::UTC,
                Some(name) => name
                    .parse()
                    .map_err(|_| "The location is not a known time zone, for example Asia/Jakarta")?,
            },
        })
    }
}

impl Window {
    pub fn covers(&self, at: DateTime<Utc>) -> bool {
        let local = at.with_timezone(&self.zone);
        let number = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
        let length = local
            .date_naive()
            .with_day(1)
            .and_then(|first| first.checked_add_months(Months::new(1)))
            .and_then(|next| next.checked_sub_days(Days::new(1)))
            .map_or(31, |last| number(last.day()));
        let from_start = |day: i32| if day < 0 { length + 1 + day } else { day };
        let today = number(local.day());
        let day = |(from, to): &Span| (from_start(*from)..=from_start(*to)).contains(&today);

        hits(&self.minutes, number(local.hour() * 60 + local.minute()))
            && hits(&self.weekdays, number(local.weekday().num_days_from_sunday()))
            && (self.days.is_empty() || self.days.iter().any(day))
            && hits(&self.months, number(local.month()))
            && hits(&self.years, local.year())
    }
}

impl MuteTiming {
    fn check(&self) -> Result<(), Error> {
        let refuse = |problem| Error::new(StatusCode::BAD_REQUEST, problem);
        if self.name.trim().is_empty() {
            return Err(refuse("A mute timing needs a name"));
        }
        if self.time_intervals.is_empty() {
            return Err(refuse("A mute timing needs at least one interval"));
        }
        for interval in &self.time_intervals {
            interval.compile().map_err(refuse)?;
        }
        Ok(())
    }
}

type Row = (String, sqlx::types::Json<Vec<Interval>>);

fn from_row((name, intervals): Row) -> MuteTiming {
    MuteTiming {
        name,
        time_intervals: intervals.0,
    }
}

pub async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Vec<MuteTiming>>, Error> {
    let rows: Vec<Row> = sqlx::query_as("SELECT name, intervals FROM mute_timing WHERE org_id = $1 ORDER BY name")
        .bind(me.org_id)
        .fetch_all(&pool)
        .await?;
    Ok(Json(rows.into_iter().map(from_row).collect()))
}

pub(super) async fn read(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Json<MuteTiming>, Error> {
    let row: Option<Row> = sqlx::query_as("SELECT name, intervals FROM mute_timing WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(name)
        .fetch_optional(&pool)
        .await?;
    Ok(Json(from_row(row.ok_or(NOT_FOUND)?)))
}

/// Creates or replaces the mute timing `name` from a provisioning file.
pub async fn provision(
    me: Session,
    pool: PgPool,
    name: &str,
    exists: bool,
    timing: serde_json::Value,
) -> anyhow::Result<()> {
    let timing = Json(serde_json::from_value(timing)?);
    if exists {
        let _ = update(me, State(pool), Path(name.to_owned()), timing).await?;
    } else {
        let _ = create(me, State(pool), timing).await?;
    }
    Ok(())
}

pub async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(timing): Json<MuteTiming>,
) -> Result<(StatusCode, Json<MuteTiming>), Error> {
    crate::access::editor_or(&me, &pool, "alert.notifications:write").await?;
    timing.check()?;
    let done =
        sqlx::query("INSERT INTO mute_timing (org_id, name, intervals) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(me.org_id)
            .bind(&timing.name)
            .bind(sqlx::types::Json(&timing.time_intervals))
            .execute(&pool)
            .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "A mute timing with this name already exists",
        ));
    }
    Ok((StatusCode::CREATED, Json(timing)))
}

/// The name in the path wins, because policies refer to it.
pub async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Json(timing): Json<MuteTiming>,
) -> Result<(StatusCode, Json<MuteTiming>), Error> {
    crate::access::editor_or(&me, &pool, "alert.notifications:write").await?;
    let timing = MuteTiming { name, ..timing };
    timing.check()?;
    let done = sqlx::query("UPDATE mute_timing SET intervals = $3, updated_at = now() WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(&timing.name)
        .bind(sqlx::types::Json(&timing.time_intervals))
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(NOT_FOUND);
    }
    Ok((StatusCode::ACCEPTED, Json(timing)))
}

/// Gives a timing another name, in the policy trees too.
pub async fn rename(pool: &PgPool, org_id: i64, from: &str, to: &str) -> Result<(), Error> {
    let in_a_rule: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_rule WHERE org_id = $1
             AND (spec -> 'notification_settings' -> 'mute_time_intervals' ? $2
                 OR spec -> 'notification_settings' -> 'active_time_intervals' ? $2))",
    )
    .bind(org_id)
    .bind(from)
    .fetch_one(pool)
    .await?;
    if in_a_rule || exist(pool, org_id, &[to]).await? {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "Alert rules use this name, or the new one is taken",
        ));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE mute_timing SET name = $3 WHERE org_id = $1 AND name = $2")
        .bind(org_id)
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await?;
    policies::rewrite(&mut tx, org_id, |policy| {
        let names = policy.mute_time_intervals.iter_mut();
        for name in names.chain(&mut policy.active_time_intervals) {
            if name == from {
                *name = to.to_owned();
            }
        }
    })
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Whether the org has all of these mute timings.
pub async fn exist(pool: &PgPool, org_id: i64, names: &[&str]) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM unnest($2::text[]) wanted
             WHERE NOT EXISTS (SELECT 1 FROM mute_timing WHERE org_id = $1 AND name = wanted))",
    )
    .bind(org_id)
    .bind(names)
    .fetch_one(pool)
    .await
}

/// The mute timings of an org that cover this moment.
pub async fn covering(pool: &PgPool, org_id: i64, at: DateTime<Utc>) -> Result<HashSet<String>, sqlx::Error> {
    let rows: Vec<Row> = sqlx::query_as("SELECT name, intervals FROM mute_timing WHERE org_id = $1")
        .bind(org_id)
        .fetch_all(pool)
        .await?;
    let covers = |interval: &Interval| interval.compile().is_ok_and(|window| window.covers(at));
    let now = rows.into_iter().filter(|(_, intervals)| intervals.iter().any(covers));
    Ok(now.map(|(name, _)| name).collect())
}

/// Refuses to take away a mute timing that an alert rule, a named tree or `tree`, the default one,
/// still uses.
pub(super) async fn keep_used(pool: &PgPool, org_id: i64, name: &str, tree: &policies::Policy) -> Result<(), Error> {
    let in_a_rule: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_rule WHERE org_id = $1
             AND (spec -> 'notification_settings' -> 'mute_time_intervals' ? $2
                 OR spec -> 'notification_settings' -> 'active_time_intervals' ? $2))",
    )
    .bind(org_id)
    .bind(name)
    .fetch_one(pool)
    .await?;
    let in_a_tree = policies::named(pool, org_id)
        .await?
        .iter()
        .any(|(_, tree)| tree.timings().contains(&name));
    if in_a_rule || in_a_tree || tree.timings().contains(&name) {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "A notification policy or alert rule still uses this mute timing",
        ));
    }
    Ok(())
}

pub async fn remove(me: Session, State(pool): State<PgPool>, Path(name): Path<String>) -> Result<StatusCode, Error> {
    crate::access::editor_or(&me, &pool, "alert.notifications:write").await?;
    let tree = policies::load(&pool, me.org_id).await?;
    keep_used(&pool, me.org_id, &name, &tree).await?;
    let done = sqlx::query("DELETE FROM mute_timing WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(&name)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;
    use serde_json::{Value, json};

    const TIMINGS: &str = "/api/v1/provisioning/mute-timings";
    const POLICIES: &str = "/api/v1/provisioning/policies";
    const ADMIN: Option<&str> = Some("superadmin");

    fn window(interval: Value) -> Result<Window, &'static str> {
        serde_json::from_value::<Interval>(interval).unwrap().compile()
    }

    fn covers(interval: Value, at: &str) -> bool {
        window(interval).unwrap().covers(at.parse().unwrap())
    }

    #[test]
    fn office_hours_follow_the_time_zone() {
        // 2026-12-24 is a Thursday, and Jakarta is seven hours ahead of UTC.
        let office = json!({
            "times": [{ "start_time": "09:00", "end_time": "17:00" }],
            "weekdays": ["monday:friday"],
            "location": "Asia/Jakarta"
        });
        assert!(covers(office.clone(), "2026-12-24T02:00:00Z"));
        assert!(covers(office.clone(), "2026-12-24T09:59:59Z"));
        assert!(!covers(office.clone(), "2026-12-24T10:00:00Z"));
        assert!(!covers(office.clone(), "2026-12-24T01:59:59Z"));
        assert!(!covers(office, "2026-12-26T03:00:00Z"));
    }

    #[test]
    fn negative_days_count_from_the_end_of_the_month() {
        let last_two = json!({ "days_of_month": ["-2:-1"] });
        assert!(covers(last_two.clone(), "2026-02-27T12:00:00Z"));
        assert!(!covers(last_two.clone(), "2026-02-26T12:00:00Z"));
        assert!(covers(last_two.clone(), "2028-02-29T12:00:00Z"));
        assert!(!covers(last_two, "2028-02-27T12:00:00Z"));
        assert!(covers(json!({ "days_of_month": ["30:-1"] }), "2026-12-31T12:00:00Z"));
        assert!(!covers(json!({ "days_of_month": ["30:-1"] }), "2026-02-28T12:00:00Z"));
    }

    #[test]
    fn months_and_years_narrow_the_period_and_nothing_means_always() {
        let december = json!({ "months": ["november:12"], "years": ["2026"] });
        assert!(covers(december.clone(), "2026-12-24T00:00:00Z"));
        assert!(!covers(december.clone(), "2027-12-24T00:00:00Z"));
        assert!(!covers(december, "2026-10-24T00:00:00Z"));
        assert!(covers(json!({}), "2026-12-24T00:00:00Z"));
        let evening = json!({ "times": [{ "start_time": "22:00", "end_time": "24:00" }] });
        assert!(covers(evening, "2026-12-24T23:59:59Z"));
    }

    #[test]
    fn broken_intervals_are_refused() {
        for bad in [
            json!({ "times": [{ "start_time": "17:00", "end_time": "09:00" }] }),
            json!({ "times": [{ "start_time": "9:00", "end_time": "17:00" }] }),
            json!({ "times": [{ "start_time": "09:60", "end_time": "17:00" }] }),
            json!({ "times": [{ "start_time": "09:00", "end_time": "24:01" }] }),
            json!({ "weekdays": ["funday"] }),
            json!({ "weekdays": ["friday:monday"] }),
            json!({ "days_of_month": ["0"] }),
            json!({ "days_of_month": ["32"] }),
            json!({ "days_of_month": ["-1:5"] }),
            json!({ "months": ["13"] }),
            json!({ "years": ["soon"] }),
            json!({ "location": "Mars/Base" }),
        ] {
            assert!(window(bad.clone()).is_err(), "{bad}");
        }
    }

    #[sqlx::test]
    async fn a_timing_can_be_created_changed_and_deleted(pool: PgPool) {
        let night = json!({ "name": "night", "time_intervals": [{ "weekdays": ["monday"] }] });
        assert_eq!(call(&pool, "POST", TIMINGS, ADMIN, Some(night.clone())).await.0, 201);
        assert_eq!(call(&pool, "POST", TIMINGS, ADMIN, Some(night.clone())).await.0, 409);
        let empty = json!({ "name": "empty", "time_intervals": [] });
        assert_eq!(call(&pool, "POST", TIMINGS, ADMIN, Some(empty)).await.0, 400);
        let path = format!("{TIMINGS}/night");
        let found = call(&pool, "GET", &path, ADMIN, None).await.1;
        assert_eq!(found["time_intervals"], night["time_intervals"]);
        assert_eq!((&found["name"], &found["provenance"]), (&night["name"], &json!("api")));

        let changed = json!({ "name": "ignored", "time_intervals": [{ "months": ["may"] }] });
        assert_eq!(call(&pool, "PUT", &path, ADMIN, Some(changed.clone())).await.0, 202);
        let listed = call(&pool, "GET", TIMINGS, ADMIN, None).await.1;
        assert_eq!(listed.as_array().map(Vec::len), Some(1));
        assert_eq!(listed[0]["name"], "night");
        assert_eq!(listed[0]["time_intervals"], json!([{ "months": ["may"] }]));
        let missing = format!("{TIMINGS}/missing");
        assert_eq!(call(&pool, "PUT", &missing, ADMIN, Some(changed)).await.0, 404);

        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 204);
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 404);
        assert_eq!(call(&pool, "GET", &path, ADMIN, None).await.0, 404);
    }

    #[sqlx::test]
    async fn a_policy_only_names_timings_that_exist_and_keeps_them(pool: PgPool) {
        crate::alerting::contact_points::webhook(&pool, "ops", "ops").await;
        let tree = json!({
            "receiver": "ops",
            "routes": [{ "routes": [{ "active_time_intervals": ["night"] }] }]
        });
        assert_eq!(call(&pool, "PUT", POLICIES, ADMIN, Some(tree.clone())).await.0, 400);
        let night = json!({ "name": "night", "time_intervals": [{}] });
        assert_eq!(call(&pool, "POST", TIMINGS, ADMIN, Some(night)).await.0, 201);
        assert_eq!(call(&pool, "PUT", POLICIES, ADMIN, Some(tree)).await.0, 202);
        let path = format!("{TIMINGS}/night");
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 409);
        assert_eq!(call(&pool, "DELETE", POLICIES, ADMIN, None).await.0, 202);
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 204);
    }

    #[sqlx::test]
    async fn viewers_read_only_and_orgs_do_not_share_timings(pool: PgPool) {
        let night = json!({ "name": "night", "time_intervals": [{}] });
        let path = format!("{TIMINGS}/night");
        assert_eq!(call(&pool, "POST", TIMINGS, ADMIN, Some(night.clone())).await.0, 201);
        assert_eq!(call(&pool, "GET", &path, Some("user"), None).await.0, 200);
        for (method, target) in [("POST", TIMINGS), ("PUT", &path), ("DELETE", &path)] {
            let body = (method != "DELETE").then(|| night.clone());
            assert_eq!(call(&pool, method, target, Some("user"), body).await.0, 403, "{method}");
        }
        let org = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
            .await
            .1;
        let switch = format!("/api/user/using/{}", org["orgId"]);
        assert_eq!(call(&pool, "POST", &switch, ADMIN, None).await.0, 200);
        assert_eq!(call(&pool, "GET", TIMINGS, ADMIN, None).await.1, json!([]));
        assert_eq!(call(&pool, "DELETE", &path, ADMIN, None).await.0, 404);
    }
}
