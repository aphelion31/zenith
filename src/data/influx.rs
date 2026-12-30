//! InfluxDB: InfluxQL (`/query`), Flux (`/api/v2/query`) and SQL (`/api/v3/query_sql`).

use chrono::{DateTime, NaiveDateTime};
use reqwest::RequestBuilder;
use serde_json::{Value, json};

use super::{
    DataSource, Secrets, flight,
    http::{self, alias},
    query::{Outcome, Range},
    sql,
};
use crate::frame::{Field, Frame, Labels, Values};

fn language(source: &DataSource) -> &str {
    source.json_data["version"].as_str().unwrap_or("InfluxQL")
}

fn database(source: &DataSource) -> &str {
    let configured = source.json_data["dbName"].as_str().filter(|v| !v.is_empty());
    configured.unwrap_or(&source.db_name)
}

/// The token of InfluxDB 2 and 3, or the user and password of InfluxDB 1.
fn signed(source: &DataSource, secrets: &Secrets, request: RequestBuilder, scheme: &str) -> RequestBuilder {
    match secrets.get("token") {
        Some(token) => request.header("authorization", format!("{scheme} {token}")),
        None if !source.db_user.is_empty() => request.basic_auth(&source.db_user, secrets.get("password")),
        None => request,
    }
}

pub async fn health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    match language(source) {
        "Flux" => flux_text(source, secrets, "buckets() |> limit(n: 1)").await.map(drop),
        "SQL" if flies(source) => flight::query(source, secrets, database(source), "SELECT 1")
            .await
            .map(drop),
        "SQL" => sql_rows(source, secrets, "SELECT 1").await.map(drop),
        _ => influxql_results(source, secrets, "SHOW MEASUREMENTS LIMIT 1")
            .await
            .map(drop),
    }
}

pub async fn query(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let mut frames = match language(source) {
        "Flux" => flux(source, secrets, query, range).await,
        "SQL" => sql_query(source, secrets, query, range).await,
        _ => influxql(source, secrets, query, range).await,
    }?;
    cap(source, &mut frames);
    Ok(frames)
}

/// `maxSeries`: more series or tables than this are left out, and the panel says so.
fn cap(source: &DataSource, frames: &mut Vec<Frame>) {
    let most = &source.json_data["maxSeries"];
    let most = most.as_u64().or_else(|| most.as_str()?.trim().parse().ok());
    let Some(most) = most.and_then(|n| usize::try_from(n).ok()).filter(|n| *n > 0) else {
        return;
    };
    if frames.len() > most {
        frames.truncate(most);
        if let Some(last) = frames.last_mut() {
            last.notice = Some(format!("Only the first {most} series are shown"));
        }
    }
}

// InfluxQL.

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A regular expression written as `/.../` is passed as it is.
fn is_regex(text: &str) -> bool {
    text.len() > 1 && text.starts_with('/') && text.ends_with('/')
}

fn param(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

fn column(parts: &Value) -> String {
    let mut out = String::new();
    for part in parts.as_array().into_iter().flatten() {
        let params: Vec<String> = part["params"].as_array().into_iter().flatten().map(param).collect();
        let first = params.first().map_or("", String::as_str);
        match part["type"].as_str().unwrap_or_default() {
            "field" if first == "*" || is_regex(first) => out = first.to_owned(),
            "field" => out = quoted(first),
            "math" => out = format!("{out} {first}"),
            "alias" => out = format!("{out} AS {}", quoted(first)),
            "" => {}
            function => {
                let mut arguments = vec![out];
                arguments.extend(params);
                out = format!("{function}({})", arguments.join(", "));
            }
        }
    }
    out
}

/// The statement behind the dashboard query builder.
fn build(query: &Value) -> Result<String, String> {
    let list = |key: &str| query[key].as_array().cloned().unwrap_or_default();
    let measurement = query["measurement"].as_str().ok_or("Query has no measurement")?;
    // The form keeps the parts of a statement as written text, dashboards as parts.
    let written = |key: &str| query[key].as_str().map(str::trim).filter(|v| !v.is_empty());
    let columns: Vec<String> = match written("select") {
        Some(text) => vec![text.to_owned()],
        None => list("select").iter().map(column).collect(),
    };
    let columns = if columns.is_empty() {
        "\"value\"".into()
    } else {
        columns.join(", ")
    };
    let mut from = if is_regex(measurement) {
        measurement.to_owned()
    } else {
        quoted(measurement)
    };
    if let Some(policy) = query["policy"].as_str().filter(|p| !p.is_empty() && *p != "default") {
        from = format!("{}.{from}", quoted(policy));
    }
    let mut filter = String::new();
    for (i, tag) in list("tags").iter().enumerate() {
        let operator = tag["operator"].as_str().unwrap_or("=");
        if !["=", "!=", "<>", "<", ">", "<=", ">=", "=~", "!~"].contains(&operator) {
            return Err(format!("Unknown tag operator '{operator}'"));
        }
        let value = tag["value"].as_str().unwrap_or_default();
        let value = if is_regex(value) || (matches!(operator, "<" | ">") && value.parse::<f64>().is_ok()) {
            value.to_owned()
        } else {
            format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
        };
        if i > 0 {
            let condition = if tag["condition"] == "OR" { "OR" } else { "AND" };
            filter.push_str(&format!(" {condition} "));
        }
        let key = tag["key"].as_str().unwrap_or_default();
        filter.push_str(&format!("{} {operator} {value}", quoted(key)));
    }
    if let Some(text) = written("tags") {
        filter = text.to_owned();
    }
    // Ad hoc filters narrow whatever the query already selects.
    let narrowed: Vec<String> = match written("adhocFilters") {
        Some(text) => text.lines().map(str::to_owned).collect(),
        None => list("adhocFilters")
            .iter()
            .filter_map(|f| {
                let operator = f["operator"].as_str().unwrap_or("=");
                let value = f["value"].as_str()?.replace('\\', "\\\\").replace('\'', "\\'");
                ["=", "!=", "<", ">", "=~", "!~"]
                    .contains(&operator)
                    .then(|| match operator {
                        "=~" | "!~" => Some(format!(
                            "{} {operator} {}",
                            quoted(f["key"].as_str()?),
                            f["value"].as_str()?
                        )),
                        _ => Some(format!("{} {operator} '{value}'", quoted(f["key"].as_str()?))),
                    })
                    .flatten()
            })
            .collect(),
    };
    for condition in narrowed.iter().filter(|c| !c.trim().is_empty()) {
        filter = match filter.is_empty() {
            true => condition.clone(),
            false => format!("({filter}) AND {condition}"),
        };
    }
    if !filter.is_empty() {
        filter = format!("({filter}) AND ");
    }
    let mut groups = Vec::new();
    let mut fill = String::new();
    for group in list("groupBy") {
        let first = param(&group["params"][0]);
        match group["type"].as_str().unwrap_or_default() {
            "time" if first == "auto" => groups.push("time($__interval)".to_owned()),
            "time" => groups.push(format!("time({first})")),
            "tag" if first == "*" || is_regex(&first) => groups.push(first),
            "tag" => groups.push(quoted(&first)),
            "fill" => fill = format!(" fill({first})"),
            other => return Err(format!("Unknown group '{other}'")),
        }
    }
    if let Some(text) = written("groupBy") {
        groups = vec![text.to_owned()];
    }
    let mut statement = format!("SELECT {columns} FROM {from} WHERE {filter}$timeFilter");
    if !groups.is_empty() {
        statement = format!("{statement} GROUP BY {}{fill}", groups.join(", "));
    }
    if query["orderByTime"] == "DESC" {
        statement.push_str(" ORDER BY time DESC");
    }
    for (key, word) in [("limit", "LIMIT"), ("slimit", "SLIMIT")] {
        let number = query[key].as_u64().or_else(|| query[key].as_str()?.parse().ok());
        if let Some(number) = number {
            statement.push_str(&format!(" {word} {number}"));
        }
    }
    if let Some(zone) = query["tz"].as_str().filter(|z| !z.is_empty()) {
        statement.push_str(&format!(" tz('{}')", zone.replace(['\'', '\\'], "")));
    }
    Ok(statement)
}

async fn influxql_results(source: &DataSource, secrets: &Secrets, statement: &str) -> Result<Value, String> {
    let (client, base) = http::client(source).await?;
    let form = [("q", statement), ("db", database(source)), ("epoch", "ms")];
    let request = client.post(format!("{base}/query")).form(&form);
    let data = http::json(source, secrets, signed(source, secrets, request, "Token")).await?;
    match data["results"][0]["error"].as_str() {
        Some(error) => Err(error.to_owned()),
        None => Ok(data),
    }
}

async fn influxql(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let written = query["query"].as_str().filter(|q| !q.is_empty());
    let statement = match written {
        Some(written) if query["rawQuery"] != false => written.to_owned(),
        _ => build(query)?,
    };
    let interval = format!("{}ms", http::step_secs(query, range) * 1000);
    let filter = format!("time >= {}ms and time <= {}ms", range.from, range.to);
    // The `_ms` name first, it starts with the shorter one.
    let statement = statement
        .replace("$timeFilter", &filter)
        .replace("$__interval_ms", &(http::step_secs(query, range) * 1000).to_string())
        .replace("$__interval", &interval)
        .replace("$interval", &interval);
    let data = influxql_results(source, secrets, &statement).await?;
    // Log lines are rows too.
    let table = matches!(query["resultFormat"].as_str(), Some("table" | "logs"));
    let mut frames = Vec::new();
    let results = data["results"].as_array().into_iter().flatten();
    for one in results.flat_map(|r| r["series"].as_array().into_iter().flatten()) {
        let measurement = one["name"].as_str().unwrap_or_default();
        let labels: Labels = one["tags"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), param(v)))
            .collect();
        let columns: Vec<&str> = one["columns"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let rows: Vec<&Value> = one["values"].as_array().into_iter().flatten().collect();
        let cells = |i: usize| rows.iter().map(|row| row[i].clone()).collect::<Vec<_>>();
        let times = |i: usize| Values::Time(cells(i).iter().map(Value::as_i64).collect());
        if table {
            let mut fields: Vec<Field> = labels
                .iter()
                .map(|(k, v)| Field::new(k, Values::Text(vec![Some(v.clone()); rows.len()])))
                .collect();
            for (i, column) in columns.iter().enumerate() {
                let values = if *column == "time" { times(i) } else { typed(&cells(i)) };
                fields.push(Field::new(*column, values));
            }
            frames.push(Frame::new(measurement, fields));
            continue;
        }
        let time_at = columns.iter().position(|c| *c == "time");
        for (i, column) in columns.iter().enumerate() {
            if Some(i) == time_at {
                continue;
            }
            let name = alias(query["alias"].as_str(), measurement, column, &labels)
                .unwrap_or_else(|| format!("{measurement}.{column} {}", http::label_text(&labels)));
            let mut value = Field::new("Value", typed(&cells(i)));
            value.labels = labels.clone();
            let mut fields = vec![value];
            if let Some(at) = time_at {
                fields.insert(0, Field::new("Time", times(at)));
            }
            frames.push(Frame::new(name, fields));
        }
    }
    Ok(frames)
}

/// The column type that holds every one of these JSON values.
fn typed(cells: &[Value]) -> Values {
    if cells.iter().all(|c| c.is_number() || c.is_null()) {
        Values::Number(cells.iter().map(Value::as_f64).collect())
    } else if cells.iter().all(|c| c.is_boolean() || c.is_null()) {
        Values::Bool(cells.iter().map(Value::as_bool).collect())
    } else {
        Values::Text(cells.iter().map(|c| (!c.is_null()).then(|| param(c))).collect())
    }
}

// Flux.

async fn flux_text(source: &DataSource, secrets: &Secrets, script: &str) -> Result<Vec<u8>, String> {
    let (client, base) = http::client(source).await?;
    let organization = source.json_data["organization"].as_str().unwrap_or_default();
    let body =
        json!({ "query": script, "dialect": { "annotations": ["datatype", "group", "default"], "header": true } });
    let request = client
        .post(format!("{base}/api/v2/query"))
        .query(&[("org", organization)])
        .header("accept", "application/csv")
        .json(&body);
    http::fetch(source, secrets, signed(source, secrets, request, "Token")).await
}

async fn flux(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let script = query["query"].as_str().ok_or("Query has no query")?;
    let time = |ms: i64| DateTime::from_timestamp_millis(ms).map_or_else(String::new, |t| t.to_rfc3339());
    let bucket = source.json_data["defaultBucket"].as_str().unwrap_or_default();
    let script = script
        .replace("v.timeRangeStart", &time(range.from))
        .replace("v.timeRangeStop", &time(range.to))
        .replace("v.windowPeriod", &format!("{}s", http::step_secs(query, range)))
        .replace("v.defaultBucket", &format!("\"{}\"", bucket.replace(['"', '\\'], "")));
    let body = flux_text(source, secrets, &script).await?;
    annotated_csv(&body)
}

/// One frame per table of an annotated CSV answer. Every table block starts with its annotations.
fn annotated_csv(body: &[u8]) -> Outcome {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(body);
    let mut types = csv::StringRecord::new();
    let mut header: Option<csv::StringRecord> = None;
    // Rows of each table, in order of appearance, together with their header and types.
    let mut tables: Vec<(String, csv::StringRecord, csv::StringRecord, Vec<csv::StringRecord>)> = Vec::new();
    let mut block = 0;
    for record in reader.records() {
        let record = record.map_err(|error| format!("InfluxDB sent broken CSV: {error}"))?;
        match record.get(0) {
            Some("#datatype") => {
                types = record;
                header = None;
                block += 1;
            }
            Some(first) if first.starts_with('#') => {}
            _ => match &header {
                None => header = Some(record),
                Some(header) => {
                    let at = |name: &str| header.iter().position(|h| h == name).and_then(|i| record.get(i));
                    if let Some(error) = at("error") {
                        return Err(error.to_owned());
                    }
                    let key = format!("{block}/{}/{}", at("result").unwrap_or(""), at("table").unwrap_or(""));
                    match tables.iter_mut().find(|t| t.0 == key) {
                        Some(table) => table.3.push(record),
                        None => tables.push((key, header.clone(), types.clone(), vec![record])),
                    }
                }
            },
        }
    }
    Ok(tables
        .into_iter()
        .map(|(_, header, types, rows)| {
            let mut labels = Labels::new();
            let mut fields = Vec::new();
            let series = header.iter().any(|h| h == "_value") && header.iter().any(|h| h == "_time");
            for (i, name) in header.iter().enumerate() {
                if matches!(name, "" | "result" | "table" | "_start" | "_stop") {
                    continue;
                }
                let cells = rows.iter().map(|row| row.get(i).filter(|c| !c.is_empty()));
                let kind = types.get(i).unwrap_or("string");
                if series && name != "_time" && name != "_value" {
                    let first = rows[0].get(i).unwrap_or_default();
                    labels.insert(name.to_owned(), first.to_owned());
                    continue;
                }
                let values = if kind.starts_with("dateTime") {
                    Values::Time(cells.map(|c| c.and_then(timestamp)).collect())
                } else if matches!(kind, "double" | "long" | "unsignedLong") {
                    Values::Number(cells.map(|c| c.and_then(|c| c.parse().ok())).collect())
                } else if kind == "boolean" {
                    Values::Bool(cells.map(|c| c.and_then(|c| c.parse().ok())).collect())
                } else {
                    Values::Text(cells.map(|c| c.map(str::to_owned)).collect())
                };
                let name = match name {
                    "_time" => "Time",
                    "_value" => "Value",
                    other => other,
                };
                fields.push(Field::new(name, values));
            }
            let mut name = String::new();
            if series {
                name = http::label_text(&labels);
                if let Some(value) = fields.iter_mut().find(|f| f.name == "Value") {
                    value.labels = labels;
                }
            }
            Frame::new(name, fields)
        })
        .collect())
}

fn timestamp(text: &str) -> Option<i64> {
    let zoned = DateTime::parse_from_rfc3339(text).map(|t| t.timestamp_millis());
    // InfluxDB 3 leaves the zone out, its times are UTC.
    zoned
        .ok()
        .or_else(|| Some(text.parse::<NaiveDateTime>().ok()?.and_utc().timestamp_millis()))
}

// SQL.

/// InfluxDB's cloud products and clusters answer SQL over FlightSQL only.
fn flies(source: &DataSource) -> bool {
    let product = source.json_data["product"].as_str().unwrap_or_default();
    ["Serverless", "Dedicated", "Clustered"]
        .iter()
        .any(|name| product.contains(name))
}

async fn sql_rows(source: &DataSource, secrets: &Secrets, statement: &str) -> Result<Vec<Value>, String> {
    let (client, base) = http::client(source).await?;
    let body = json!({ "db": database(source), "q": statement, "format": "json" });
    let request = client.post(format!("{base}/api/v3/query_sql")).json(&body);
    match http::json(source, secrets, signed(source, secrets, request, "Bearer")).await? {
        Value::Array(rows) => Ok(rows),
        other => Err(format!("InfluxDB did not answer with rows: {other}")),
    }
}

async fn sql_query(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let statement = query["rawSql"].as_str().ok_or("Query has no rawSql")?;
    let step = http::step_secs(query, range);
    let statement = sql::expand_influx(statement, step, range)?;
    let fields = if flies(source) {
        flight::query(source, secrets, database(source), &statement).await?
    } else {
        http_fields(source, secrets, &statement).await?
    };
    let frame = Frame::new("", fields);
    if query["format"] == "time_series" {
        return Ok(sql::to_series(frame));
    }
    Ok(vec![frame])
}

async fn http_fields(source: &DataSource, secrets: &Secrets, statement: &str) -> Result<Vec<Field>, String> {
    let rows = sql_rows(source, secrets, statement).await?;
    // Rows leave out null columns, so the columns are collected from all of them.
    let mut names: Vec<&String> = Vec::new();
    for row in rows.iter().filter_map(Value::as_object) {
        for name in row.keys() {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    let fields = names
        .into_iter()
        .map(|name| {
            let cells: Vec<Value> = rows.iter().map(|row| row[name.as_str()].clone()).collect();
            let times: Vec<Option<i64>> = cells.iter().map(|c| c.as_str().and_then(timestamp)).collect();
            let all_times =
                times.iter().any(Option::is_some) && cells.iter().zip(&times).all(|(c, t)| c.is_null() || t.is_some());
            let values = if all_times { Values::Time(times) } else { typed(&cells) };
            Field::new(name, values)
        })
        .collect();
    Ok(fields)
}
