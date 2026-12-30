//! PostgreSQL and MySQL: one connection per query, a read-only session and a row limit.
//!
//! The session stops writes, not everything a privileged account can call. Give a data source a
//! database account that can only read.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use futures_util::{Stream, TryStreamExt as _};
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::{
    Column as _, ConnectOptions as _, Row, TypeInfo as _,
    mysql::{MySqlConnectOptions, MySqlRow},
    postgres::{PgConnectOptions, PgRow, PgSslMode},
};
use tokio::sync::Semaphore;

use super::{
    DataSource, Secrets, http, limits,
    query::{Outcome, Range, duration},
    socks,
};
use crate::frame::{Field, Frame, Labels, Values};

const MAX_BYTES: usize = 16 << 20;

#[derive(Clone, Copy, PartialEq)]
enum Dialect {
    Postgres,
    /// PostgreSQL with TimescaleDB, only its macros differ.
    Timescale,
    MySql,
}

fn dialect(source: &DataSource) -> Dialect {
    if source.kind == "mysql" {
        Dialect::MySql
    } else {
        Dialect::Postgres
    }
}

pub async fn health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    table(source, secrets, "SELECT 1 AS ok").await.map(drop)
}

pub async fn query(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let sql = query["rawSql"].as_str().ok_or("Query has no rawSql")?;
    let macros = match dialect(source) {
        Dialect::Postgres if source.json_data["timescaledb"] == true => Dialect::Timescale,
        other => other,
    };
    let frame = table(source, secrets, &expand(sql, macros, range)?).await?;
    if query["format"] == "time_series" {
        return Ok(to_series(frame));
    }
    Ok(vec![frame])
}

async fn table(source: &DataSource, secrets: &Secrets, sql: &str) -> Result<Frame, String> {
    // A query is only ever read as a subquery, which rules out COPY, SET, INTO OUTFILE and friends.
    let sql = sql.trim().trim_end_matches(';');
    let sql = format!("SELECT * FROM (\n{sql}\n) AS zenith_query");
    let _turn = turn(source).await?;
    tokio::time::timeout(limits().timeout, async {
        let url = http::parse_url(&source.url)?;
        let host = url.host_str().ok_or("Data source URL has no host")?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let dialect = dialect(source);
        let port = url.port().unwrap_or(match dialect {
            Dialect::Postgres | Dialect::Timescale => 5432,
            Dialect::MySql => 3306,
        });
        // Connect to the checked address, not to the name. Through the proxy, the name is resolved
        // on its side and this end only sees the tunnel.
        let via = socks::route(source)?;
        let (address, port) = match &via {
            Some(route) => {
                http::check_url(&source.url)?;
                let near = socks::tunnel(route, host, port).await?;
                (near.ip().to_string(), near.port())
            }
            None => (http::resolve(host, port).await?[0].ip().to_string(), port),
        };
        let password = secrets.get("password").map_or("", String::as_str);
        let failed = |error: sqlx::Error| error.to_string();
        match dialect {
            Dialect::Postgres | Dialect::Timescale => {
                let mode: PgSslMode = match source.json_data["sslmode"].as_str() {
                    Some(mode) => mode.parse().map_err(failed)?,
                    None => PgSslMode::Prefer,
                };
                // Verifying the certificate needs the name it was issued for.
                let verify = matches!(mode, PgSslMode::VerifyFull);
                if verify && via.is_some() {
                    return Err("sslmode verify-full cannot be used through the SOCKS proxy, use verify-ca".into());
                }
                let mut options = PgConnectOptions::new_without_pgpass()
                    .host(if verify { host } else { &address })
                    .port(port)
                    .username(&source.db_user)
                    .password(password)
                    .ssl_mode(mode);
                if !source.db_name.is_empty() {
                    options = options.database(&source.db_name);
                }
                let pem = |name: &str| {
                    secrets
                        .get(name)
                        .filter(|v| !v.is_empty())
                        .map(|v| v.as_bytes().to_vec())
                };
                if let Some(ca) = pem("tlsCACert") {
                    options = options.ssl_root_cert_from_pem(ca);
                }
                if let (Some(certificate), Some(key)) = (pem("tlsClientCert"), pem("tlsClientKey")) {
                    options = options
                        .ssl_client_cert_from_pem(certificate)
                        .ssl_client_key_from_pem(key);
                }
                let mut conn = connected(source, options.connect()).await?;
                // The SELECT makes the read-only mode final for this transaction.
                for statement in [
                    "SET statement_timeout = '30s'",
                    "BEGIN TRANSACTION READ ONLY",
                    "SELECT 1",
                ] {
                    sqlx::query(statement).execute(&mut conn).await.map_err(failed)?;
                }
                collect(sqlx::query(&sql).persistent(false).fetch(&mut conn), pg_cell).await
            }
            Dialect::MySql => {
                let mut options = MySqlConnectOptions::new()
                    .host(&address)
                    .port(port)
                    .username(&source.db_user)
                    .password(password);
                if !source.db_name.is_empty() {
                    options = options.database(&source.db_name);
                }
                let mut conn = connected(source, options.connect()).await?;
                sqlx::query("SET SESSION TRANSACTION READ ONLY")
                    .execute(&mut conn)
                    .await
                    .map_err(failed)?;
                collect(sqlx::query(&sql).persistent(false).fetch(&mut conn), mysql_cell).await
            }
        }
    })
    .await
    .map_err(|_| "The query took longer than 30 seconds".to_owned())?
}

/// A number written as such or typed into a form.
fn whole(source: &DataSource, name: &str) -> Option<u64> {
    let value = &source.json_data[name];
    let written = value.as_u64().or_else(|| value.as_str()?.trim().parse().ok());
    written.filter(|n| *n > 0)
}

/// `maxOpenConns`: no more connections to this source at once than it allows.
async fn turn(source: &DataSource) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, String> {
    static OPEN: LazyLock<Mutex<HashMap<String, Arc<Semaphore>>>> = LazyLock::new(Mutex::default);
    let Some(most) = whole(source, "maxOpenConns") else {
        return Ok(None);
    };
    let most = usize::try_from(most).unwrap_or(1000).min(1000);
    // A changed source gets a new count.
    let key = format!("{}:{}", source.owner(), source.version);
    let gate = OPEN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(key)
        .or_insert_with(|| Arc::new(Semaphore::new(most)))
        .clone();
    let waited = tokio::time::timeout(limits().timeout, gate.acquire_owned()).await;
    match waited {
        Ok(Ok(permit)) => Ok(Some(permit)),
        _ => Err("Too many queries are waiting for this data source".into()),
    }
}

/// Connects within `connectionTimeout` seconds, when the source sets it.
async fn connected<C>(source: &DataSource, connect: impl Future<Output = sqlx::Result<C>>) -> Result<C, String> {
    let found = match whole(source, "connectionTimeout") {
        Some(secs) => tokio::time::timeout(Duration::from_secs(secs), connect)
            .await
            .map_err(|_| format!("Connecting took longer than {secs} seconds"))?,
        None => connect.await,
    };
    found.map_err(|error| error.to_string())
}

enum Cell {
    Time(Option<i64>),
    Number(Option<f64>),
    Text(Option<String>),
    Bool(Option<bool>),
}

/// Reads rows into columns until the row or size limit is reached.
// ponytail: a result without rows has no columns, describe the statement if that matters.
async fn collect<R: Row>(
    mut rows: impl Stream<Item = Result<R, sqlx::Error>> + Unpin,
    cell: fn(&R, usize) -> Result<Cell, String>,
) -> Result<Frame, String> {
    let max_rows = limits().rows;
    let mut frame = Frame::default();
    let (mut count, mut bytes) = (0, 0);
    while let Some(row) = rows.try_next().await.map_err(|error| error.to_string())? {
        if count == max_rows || bytes > MAX_BYTES {
            frame.notice = Some(format!("Only the first {count} rows are shown"));
            break;
        }
        for (i, column) in row.columns().iter().enumerate() {
            let value = cell(&row, i)?;
            bytes += match &value {
                Cell::Text(Some(text)) => text.len(),
                _ => 8,
            };
            if count == 0 {
                let values = match value {
                    Cell::Time(_) => Values::Time(vec![]),
                    Cell::Number(_) => Values::Number(vec![]),
                    Cell::Text(_) => Values::Text(vec![]),
                    Cell::Bool(_) => Values::Bool(vec![]),
                };
                frame.fields.push(Field::new(column.name(), values));
            }
            match (&mut frame.fields[i].values, value) {
                (Values::Time(all), Cell::Time(v)) => all.push(v),
                (Values::Number(all), Cell::Number(v)) => all.push(v),
                (Values::Text(all), Cell::Text(v)) => all.push(v),
                (Values::Bool(all), Cell::Bool(v)) => all.push(v),
                _ => return Err(format!("Column {} changes its type", column.name())),
            }
        }
        count += 1;
    }
    Ok(frame)
}

macro_rules! get {
    ($row:ident, $i:ident, $type:ty) => {
        $row.try_get_unchecked::<Option<$type>, _>($i)
            .map_err(|error| error.to_string())?
    };
}

fn decimal(value: Option<Decimal>) -> Option<f64> {
    value.and_then(|d| d.to_string().parse().ok())
}

fn day_millis(value: Option<NaiveDate>) -> Option<i64> {
    value
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc().timestamp_millis())
}

fn pg_cell(row: &PgRow, i: usize) -> Result<Cell, String> {
    let column = &row.columns()[i];
    Ok(match column.type_info().name() {
        "BOOL" => Cell::Bool(get!(row, i, bool)),
        "INT2" => Cell::Number(get!(row, i, i16).map(f64::from)),
        "INT4" => Cell::Number(get!(row, i, i32).map(f64::from)),
        "INT8" => Cell::Number(get!(row, i, i64).map(|v| v as f64)),
        "FLOAT4" => Cell::Number(get!(row, i, f32).map(f64::from)),
        "FLOAT8" => Cell::Number(get!(row, i, f64)),
        "NUMERIC" => Cell::Number(decimal(get!(row, i, Decimal))),
        "TEXT" | "VARCHAR" | "CHAR" | "NAME" => Cell::Text(get!(row, i, String)),
        "TIMESTAMPTZ" => Cell::Time(get!(row, i, DateTime<Utc>).map(|t| t.timestamp_millis())),
        "TIMESTAMP" => Cell::Time(get!(row, i, NaiveDateTime).map(|t| t.and_utc().timestamp_millis())),
        "DATE" => Cell::Time(day_millis(get!(row, i, NaiveDate))),
        "JSON" | "JSONB" => Cell::Text(get!(row, i, Value).map(|v| v.to_string())),
        other => return Err(format!("Column {} has type {other}, cast it to text", column.name())),
    })
}

fn mysql_cell(row: &MySqlRow, i: usize) -> Result<Cell, String> {
    let column = &row.columns()[i];
    let kind = column.type_info().name();
    Ok(match kind {
        "BOOLEAN" | "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => {
            Cell::Number(get!(row, i, i64).map(|v| v as f64))
        }
        "FLOAT" => Cell::Number(get!(row, i, f32).map(f64::from)),
        "DOUBLE" => Cell::Number(get!(row, i, f64)),
        "DECIMAL" => Cell::Number(decimal(get!(row, i, Decimal))),
        "DATETIME" => Cell::Time(get!(row, i, NaiveDateTime).map(|t| t.and_utc().timestamp_millis())),
        "TIMESTAMP" => Cell::Time(get!(row, i, DateTime<Utc>).map(|t| t.timestamp_millis())),
        "DATE" => Cell::Time(day_millis(get!(row, i, NaiveDate))),
        "JSON" => Cell::Text(get!(row, i, Value).map(|v| v.to_string())),
        "NULL" => Cell::Text(None),
        _ if kind.ends_with("UNSIGNED") => Cell::Number(get!(row, i, u64).map(|v| v as f64)),
        _ if kind.ends_with("CHAR") || kind.ends_with("TEXT") || kind.ends_with("BINARY") || kind.ends_with("BLOB") => {
            Cell::Text(get!(row, i, Vec<u8>).map(|v| String::from_utf8_lossy(&v).into_owned()))
        }
        "ENUM" => Cell::Text(get!(row, i, String)),
        other => return Err(format!("Column {} has type {other}, cast it to char", column.name())),
    })
}

/// Splits the arguments of a macro at top-level commas and returns what follows the closing bracket.
fn arguments(text: &str) -> Option<(Vec<&str>, &str)> {
    let mut depth = 0;
    let mut start = 1;
    let mut args = Vec::new();
    if !text.starts_with('(') {
        return None;
    }
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 1 => {
                args.push(text[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        if depth == 0 {
            args.push(text[start..i].trim());
            return Some((args, &text[i + 1..]));
        }
    }
    None
}

/// The macros of InfluxDB SQL, whose functions are close to PostgreSQL's.
pub fn expand_influx(sql: &str, step: i64, range: Range) -> Result<String, String> {
    // The `_ms` name first, it starts with the shorter one.
    let mut sql = sql
        .replace("$__interval_ms", &(step * 1000).to_string())
        .replace("$__interval", &format!("interval '{step} seconds'"));
    while let Some((before, after)) = sql.split_once("$__dateBin") {
        let alias = after.strip_prefix("Alias");
        let (args, tail) = arguments(alias.unwrap_or(after)).ok_or("$__dateBin needs brackets")?;
        let column = args.first().copied().unwrap_or_default();
        let name = if alias.is_some() {
            format!(" AS {column}_binned")
        } else {
            String::new()
        };
        sql = format!(
            "{before}date_bin(interval '{step} seconds', {column}, timestamp '1970-01-01T00:00:00Z'){name}{tail}"
        );
    }
    expand(&sql, Dialect::Postgres, range)
}

/// The documented time macros of SQL queries.
fn expand(sql: &str, dialect: Dialect, range: Range) -> Result<String, String> {
    let (from, to) = (range.from / 1000, range.to / 1000);
    let time = |secs: &str| match dialect {
        Dialect::Postgres | Dialect::Timescale => format!("to_timestamp({secs})"),
        Dialect::MySql => format!("FROM_UNIXTIME({secs})"),
    };
    let mut out = String::new();
    let mut rest = sql;
    while let Some((before, after)) = rest.split_once("$__") {
        out.push_str(before);
        let name_len = after.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(after.len());
        let (name, tail) = after.split_at(name_len);
        let (args, tail) = arguments(tail).ok_or_else(|| format!("$__{name} needs brackets"))?;
        let first = args.first().copied().unwrap_or_default();
        let replacement = match name {
            "timeFilter" => format!(
                "{first} BETWEEN {} AND {}",
                time(&from.to_string()),
                time(&to.to_string())
            ),
            "timeFrom" => time(&from.to_string()),
            "timeTo" => time(&to.to_string()),
            "unixEpochFilter" => format!("{first} >= {from} AND {first} <= {to}"),
            "timeGroup" | "timeGroupAlias" => {
                let secs = args
                    .get(1)
                    .and_then(|a| duration(a.trim_matches('\'')))
                    .map(|d| d.as_secs())
                    .filter(|secs| *secs > 0)
                    .ok_or_else(|| format!("$__{name} needs a column and an interval"))?;
                let group = match dialect {
                    Dialect::Postgres => time(&format!("floor(extract(epoch from {first}) / {secs}) * {secs}")),
                    Dialect::Timescale => format!("time_bucket('{secs}s', {first})"),
                    Dialect::MySql => time(&format!("UNIX_TIMESTAMP({first}) DIV {secs} * {secs}")),
                };
                if name == "timeGroup" {
                    group
                } else {
                    format!("{group} AS time")
                }
            }
            _ => return Err(format!("Unknown macro $__{name}")),
        };
        out.push_str(&replacement);
        rest = tail;
    }
    Ok(out + rest)
}

/// Splits a long table into one series per value column and set of text labels.
pub fn to_series(table: Frame) -> Vec<Frame> {
    let is_time = |field: &Field| {
        matches!(field.values, Values::Time(_)) || (field.name == "time" && matches!(field.values, Values::Number(_)))
    };
    let Some(time_at) = table.fields.iter().position(is_time) else {
        return vec![table];
    };
    let times: Vec<Option<i64>> = match &table.fields[time_at].values {
        Values::Time(times) => times.clone(),
        // A numeric time column holds Unix seconds.
        Values::Number(secs) => secs.iter().map(|s| s.map(|s| (s * 1000.0) as i64)).collect(),
        _ => return vec![table],
    };
    // Keyed by labels in order of first appearance, then by column.
    let mut order: Vec<Labels> = Vec::new();
    let mut groups: BTreeMap<Labels, Vec<usize>> = BTreeMap::new();
    for row in 0..times.len() {
        let labels: Labels = table
            .fields
            .iter()
            .filter_map(|field| match &field.values {
                Values::Text(all) => Some((field.name.clone(), all[row].clone().unwrap_or_default())),
                Values::Bool(all) => Some((field.name.clone(), all[row].unwrap_or_default().to_string())),
                _ => None,
            })
            .collect();
        let rows = groups.entry(labels.clone()).or_default();
        if rows.is_empty() {
            order.push(labels);
        }
        rows.push(row);
    }
    let mut frames = Vec::new();
    for labels in order {
        let mut rows = groups.remove(&labels).unwrap_or_default();
        rows.sort_by_key(|row| times[*row]);
        for (i, field) in table.fields.iter().enumerate() {
            let Values::Number(all) = &field.values else { continue };
            if i == time_at {
                continue;
            }
            let mut value = Field::new(&field.name, Values::Number(rows.iter().map(|r| all[*r]).collect()));
            value.labels = labels.clone();
            let time = Field::new("time", Values::Time(rows.iter().map(|r| times[*r]).collect()));
            let mut frame = Frame::new(&field.name, vec![time, value]);
            frame.notice = table.notice.clone();
            frames.push(frame);
        }
    }
    frames
}

#[cfg(test)]
mod setting_tests {
    use super::*;

    #[test]
    fn timescale_groups_time_with_buckets() {
        let range = Range { from: 0, to: 1000 };
        let sql = expand("$__timeGroup(at, '1m')", Dialect::Timescale, range).unwrap();
        assert_eq!(sql, "time_bucket('60s', at)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_macros_expand_to_the_query_range() {
        let range = Range {
            from: 60_000,
            to: 120_000,
        };
        let expanded = |sql| expand(sql, Dialect::Postgres, range).unwrap();
        assert_eq!(
            expanded("WHERE $__timeFilter(coalesce(a, b))"),
            "WHERE coalesce(a, b) BETWEEN to_timestamp(60) AND to_timestamp(120)"
        );
        assert_eq!(
            expanded("$__timeGroupAlias(ts,'1m')"),
            "to_timestamp(floor(extract(epoch from ts) / 60) * 60) AS time"
        );
        assert_eq!(
            expand("$__unixEpochFilter(t)", Dialect::MySql, range).unwrap(),
            "t >= 60 AND t <= 120"
        );
        assert!(expand("$__nope()", Dialect::MySql, range).is_err());
        assert_eq!(
            expand_influx("$__interval_ms $__interval", 10, range).unwrap(),
            "10000 interval '10 seconds'"
        );
        assert!(expand("$__timeFilter", Dialect::MySql, range).is_err());
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    #[tokio::test]
    async fn connections_are_limited_and_timed_as_the_source_says() {
        let settings = serde_json::json!({ "maxOpenConns": 1, "connectionTimeout": "1" });
        let source = DataSource::with_settings("postgres", settings);
        let first = turn(&source).await.unwrap();
        assert!(first.is_some());
        let second = tokio::time::timeout(Duration::from_millis(50), turn(&source)).await;
        assert!(second.is_err(), "the second waits for the first");
        drop(first);
        assert!(turn(&source).await.is_ok());
        let never = std::future::pending::<sqlx::Result<()>>();
        let failed = connected(&source, never).await;
        assert_eq!(failed, Err("Connecting took longer than 1 seconds".into()));
    }
}
