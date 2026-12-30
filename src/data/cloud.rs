//! Amazon CloudWatch, Azure Monitor and Google Cloud Monitoring.
//!
//! Each talks to the vendor's public endpoints. A data source URL replaces all of them, for a private
//! endpoint or an emulator. It is the only setting that can move where credentials are sent, and
//! changing it requires sending them again.

use super::egress::Outgoing as _;
use std::{collections::HashMap, time::Duration};

use base64::{Engine, engine::general_purpose};
use chrono::{DateTime, SecondsFormat, Utc};
use hmac::{Hmac, Mac};
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    DataSource, Secrets,
    aws_auth::{self, Keys},
    http::{self, alias},
    limits, lookup,
    query::{Outcome, Range, duration},
    sql,
    traces::{Span, trace_frame},
};
use crate::frame::{Field, Frame, Labels, Values};

/// The client for one host of a vendor, or for the data source URL when there is one.
pub(super) async fn endpoint(source: &DataSource, vendor: &str) -> Result<(Client, String), String> {
    let base = match source.url.trim_end_matches('/') {
        "" => universe(source, vendor),
        own => own.to_owned(),
    };
    Ok((http::source_client(source, &base).await?, base))
}

/// Google's addresses under the `universeDomain` of a sovereign cloud.
fn universe(source: &DataSource, address: &str) -> String {
    let domain = source.json_data["universeDomain"].as_str().unwrap_or_default().trim();
    // A domain only: it must not smuggle in another host, port or path.
    // The machine's own token only ever goes to Google itself.
    let machine = source.json_data["authenticationType"] == "gce";
    let plain = domain
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
    match domain.is_empty() || !plain || machine {
        true => address.to_owned(),
        false => address.replace("googleapis.com", domain),
    }
}

fn setting<'a>(source: &'a DataSource, name: &str) -> Result<&'a str, String> {
    source.json_data[name]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("The data source has no {name}"))
}

fn secret<'a>(secrets: &'a Secrets, name: &str) -> Result<&'a str, String> {
    secrets
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| format!("The data source has no {name}"))
}

/// A name that becomes part of a host or a path must not be able to change it.
pub(super) fn plain(text: &str) -> Result<&str, String> {
    let ok = !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c));
    (ok && !text.contains(".."))
        .then_some(text)
        .ok_or_else(|| format!("'{text}' is not a valid name"))
}

pub(super) fn rfc3339(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn millis(text: &Value) -> Option<i64> {
    Some(DateTime::parse_from_rfc3339(text.as_str()?).ok()?.timestamp_millis())
}

fn series(name: String, labels: Labels, times: Vec<Option<i64>>, values: Vec<Option<f64>>) -> Frame {
    let mut value = Field::new("Value", Values::Number(values));
    value.labels = labels;
    Frame::new(name, vec![Field::new("Time", Values::Time(times)), value])
}

/// A result table with a type per column: `time`, `number`, anything else is text.
pub(super) fn table<'a>(columns: &[(String, &str)], rows: impl Iterator<Item = Vec<&'a Value>> + Clone) -> Frame {
    let fields = columns
        .iter()
        .enumerate()
        .map(|(i, (name, kind))| {
            let cells = rows.clone().map(|row| row.get(i).copied().unwrap_or(&Value::Null));
            let values = match *kind {
                "time" => Values::Time(cells.map(millis).collect()),
                "number" => Values::Number(cells.map(Value::as_f64).collect()),
                _ => Values::Text(
                    cells
                        .map(|cell| match cell {
                            Value::Null => None,
                            Value::String(text) => Some(text.clone()),
                            other => Some(other.to_string()),
                        })
                        .collect(),
                ),
            };
            Field::new(name.as_str(), values)
        })
        .collect();
    Frame::new("Table", fields)
}

// Amazon Web Services

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// The `Authorization` header of AWS Signature Version 4. `headers` are lower case and sorted,
/// `path` and `query` already encoded.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sigv4(
    (key_id, secret): (&str, &str),
    (region, service): (&str, &str),
    stamp: &str,
    (method, path, query): (&str, &str, &str),
    headers: &[(&str, &str)],
    body: &[u8],
) -> String {
    let names: Vec<&str> = headers.iter().map(|h| h.0).collect();
    let names = names.join(";");
    let lines: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let canonical = format!(
        "{method}\n{path}\n{query}\n{lines}\n{names}\n{}",
        hex::encode(Sha256::digest(body))
    );
    let date = &stamp[..8];
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let text = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical))
    );
    let signing = [region, service, "aws4_request"]
        .iter()
        .fold(hmac(format!("AWS4{secret}").as_bytes(), date), |key, part| {
            hmac(&key, part)
        });
    let signature = hex::encode(hmac(&signing, &text));
    format!("AWS4-HMAC-SHA256 Credential={key_id}/{scope}, SignedHeaders={names}, Signature={signature}")
}

/// A signed POST to an AWS service. The data source URL, when set, replaces the public host.
pub(super) async fn signed_post(
    source: &DataSource,
    keys: &Keys,
    (region, service): (&str, &str),
    (content, accept): (&str, &str),
    target: Option<&str>,
    body: String,
) -> Result<Value, String> {
    let (bare, request) = signed_request(source, keys, (region, service), (content, accept), target, body).await?;
    http::presigned_json(&bare, &Secrets::new(), request).await
}

/// The signed request, and the source as far as its answer needs it.
async fn signed_request(
    source: &DataSource,
    keys: &Keys,
    (region, service): (&str, &str),
    (content, accept): (&str, &str),
    target: Option<&str>,
    body: String,
) -> Result<(DataSource, reqwest::RequestBuilder), String> {
    let suffix = if region.starts_with("cn-") { ".cn" } else { "" };
    let (client, base) = endpoint(source, &format!("https://{service}.{region}.amazonaws.com{suffix}")).await?;
    let url = reqwest::Url::parse(&base).map_err(|_| "Data source URL is not valid")?;
    let host = match (url.host_str().unwrap_or_default(), url.port()) {
        (host, Some(port)) => format!("{host}:{port}"),
        (host, None) => host.to_owned(),
    };
    let path = format!("{}/", url.path().trim_end_matches('/'));
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut headers = vec![("content-type", content), ("host", &host), ("x-amz-date", &stamp)];
    if let Some(token) = &keys.token {
        headers.push(("x-amz-security-token", token));
    }
    if let Some(target) = target {
        headers.push(("x-amz-target", target));
    }
    let signed = sigv4(
        (&keys.id, &keys.secret),
        (region, service),
        &stamp,
        ("POST", &path, ""),
        &headers,
        body.as_bytes(),
    );
    let mut request = client
        .post(format!("{base}/"))
        .header("accept", accept)
        .header("authorization", signed);
    for (name, value) in headers.into_iter().filter(|h| h.0 != "host") {
        request = request.header(name, value);
    }
    // The data source's own headers and basic authentication are not for AWS.
    let bare = DataSource {
        basic_auth: false,
        json_data: Value::Null,
        ..source.clone()
    };
    Ok((bare, request.body(body)))
}

/// One call of the AWS JSON protocol. `service` is the signing name and the host prefix.
async fn aws(
    source: &DataSource,
    secrets: &Secrets,
    region: &str,
    (service, target, version): (&str, &str, &str),
    body: &Value,
) -> Result<Value, String> {
    let region = match region {
        "" | "default" => setting(source, "defaultRegion")?,
        region => region,
    };
    let region = plain(region)?;
    let keys = aws_auth::keys(source, secrets, region).await?;
    let content = format!("application/x-amz-json-{version}");
    let kind = (content.as_str(), "application/json");
    signed_post(source, &keys, (region, service), kind, Some(target), body.to_string()).await
}

const MAX_ALARMS: usize = 100;
const MAX_HISTORY_PAGES: usize = 10;
const METRICS: &str = "GraniteServiceVersion20100801";
const LOGS: &str = "Logs_20140328";

/// The chosen values of each dimension.
fn dimensions(query: &Value) -> Vec<(String, Vec<String>)> {
    let all = query["dimensions"].as_object().into_iter().flatten();
    all.map(|(name, value)| {
        let values: Vec<String> = match value {
            Value::Array(values) => values.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            other => other.as_str().map(str::to_owned).into_iter().collect(),
        };
        (name.clone(), values)
    })
    .filter(|(_, values)| !values.is_empty())
    .collect()
}

/// One `MetricDataQueries` entry from the fields of the query editor.
fn metric_query(query: &Value, range: Range) -> Result<Value, String> {
    let text = |key: &str| query[key].as_str().filter(|v| !v.is_empty());
    // Without a period: about one point per pixel, in whole minutes as CloudWatch stores them.
    let period = text("period")
        .and_then(|p| p.parse().ok().or_else(|| Some(duration(p)?.as_secs())))
        .unwrap_or_else(|| {
            let points = query["maxDataPoints"].as_u64().unwrap_or(1000).max(1);
            ((range.to - range.from) as u64 / 1000 / points)
                .next_multiple_of(60)
                .max(60)
        });
    let id = text("id").unwrap_or("q");
    let mut out = json!({ "Id": id, "ReturnData": true });
    if let Some(label) = text("label").or_else(|| text("alias")) {
        out["Label"] = json!(label);
    }
    let account = text("accountId").filter(|a| *a != "all");
    if let Some(account) = account {
        out["AccountId"] = json!(account);
    }
    // A code query is Metrics Insights SQL or a metric math expression.
    let code = match query["metricQueryType"].as_i64() {
        Some(1) => text("sqlExpression"),
        _ if query["metricEditorMode"] == 1 => text("expression"),
        _ => None,
    };
    if let Some(code) = code {
        out["Expression"] = json!(code);
        out["Period"] = json!(period);
        return Ok(out);
    }
    let namespace = text("namespace").ok_or("Query has no namespace")?;
    let metric = text("metricName").ok_or("Query has no metricName")?;
    // Dashboards from before `statistic` kept a list.
    let statistic = text("statistic").or_else(|| query["statistics"][0].as_str());
    let statistic = statistic.unwrap_or("Average");
    let dimensions = dimensions(query);
    let exact = query["matchExact"] != false;
    if exact
        && dimensions
            .iter()
            .all(|(_, values)| values.len() == 1 && values[0] != "*")
    {
        let dimensions: Vec<Value> = dimensions
            .iter()
            .map(|(name, values)| json!({ "Name": name, "Value": values[0] }))
            .collect();
        out["MetricStat"] = json!({
            "Metric": { "Namespace": namespace, "MetricName": metric, "Dimensions": dimensions },
            "Period": period,
            "Stat": statistic,
        });
        return Ok(out);
    }
    // Several series at once: a metric search, one series per match.
    let quoted = |value: &str| {
        if value.contains(['"', '\'', '\\']) {
            return Err(format!("'{value}' cannot be searched for"));
        }
        Ok(format!("\"{value}\""))
    };
    let mut search = if exact {
        let mut schema = vec![quoted(namespace)?];
        for (name, _) in &dimensions {
            schema.push(quoted(name)?);
        }
        format!("{{{}}} MetricName={}", schema.join(","), quoted(metric)?)
    } else {
        format!("Namespace={} MetricName={}", quoted(namespace)?, quoted(metric)?)
    };
    for (name, values) in &dimensions {
        if values.iter().any(|v| v == "*") {
            continue;
        }
        let values = values.iter().map(|v| quoted(v)).collect::<Result<Vec<_>, _>>()?;
        search.push_str(&format!(" {}=({})", quoted(name)?, values.join(" OR ")));
    }
    if let Some(account) = account {
        search.push_str(&format!(" :aws.AccountId={}", quoted(account)?));
    }
    // The account is part of the search itself.
    out.as_object_mut().map(|o| o.remove("AccountId"));
    out["Expression"] = json!(format!(
        "REMOVE_EMPTY(SEARCH('{search}', '{}', {period}))",
        plain(statistic)?
    ));
    Ok(out)
}

/// Label, times and values of one series while its pages arrive.
type Partial = (String, Vec<Option<i64>>, Vec<Option<f64>>);

pub(super) async fn metrics_call(
    source: &DataSource,
    secrets: &Secrets,
    region: &str,
    method: &str,
    body: &Value,
) -> Result<Value, String> {
    let target = format!("{METRICS}.{method}");
    aws(source, secrets, region, ("monitoring", &target, "1.0"), body).await
}

/// The resource manager of the configured cloud, with a token for it.
pub(super) async fn azure_management(
    source: &DataSource,
    secrets: &Secrets,
) -> Result<(Client, String, String), String> {
    let management = azure_hosts(source)?.management;
    let bearer = azure_token(source, secrets, &management).await?;
    let (client, base) = endpoint(source, &management).await?;
    Ok((client, base, bearer))
}

pub async fn cloudwatch(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let region = query["region"].as_str().unwrap_or_default();
    match query["queryMode"].as_str() {
        None | Some("Metrics") if query["metricQueryType"] == 2 => {
            cloudwatch_promql(source, secrets, region, query, range).await
        }
        Some("Logs") if query["logsMode"] == "Anomalies" => anomalies(source, secrets, region, query).await,
        Some("Logs") => cloudwatch_logs(source, secrets, region, query, range).await,
        Some("Annotations") => annotations(source, secrets, region, query, range).await,
        Some("Variable") => lookup::cloudwatch(source, secrets, query).await,
        _ => Err("Metric queries are sent in batches".into()),
    }
}

/// `None` unless the query reads metrics. `true` when it cannot share a call: AWS takes one
/// Metrics Insights query per request.
pub(super) fn metrics_query(query: &Value) -> Option<bool> {
    match query["queryMode"].as_str() {
        Some("Logs" | "Annotations" | "Variable") => None,
        _ if query["metricQueryType"] == 2 => None,
        _ => Some(query["metricQueryType"] == 1),
    }
}

/// PromQL over CloudWatch: its Prometheus API, signed for the region with the source's keys.
async fn cloudwatch_promql(
    source: &DataSource,
    secrets: &Secrets,
    region: &str,
    query: &Value,
    range: Range,
) -> Outcome {
    let region = plain(match region {
        "" | "default" => setting(source, "defaultRegion")?,
        region => region,
    })?;
    let suffix = if region.starts_with("cn-") { ".cn" } else { "" };
    let (_, base) = endpoint(source, &format!("https://monitoring.{region}.amazonaws.com{suffix}")).await?;
    let mut prometheus = source.clone();
    prometheus.url = base;
    prometheus.basic_auth = false;
    let own = &source.json_data;
    prometheus.json_data = json!({
        "sigV4Auth": true,
        "sigV4Region": region,
        "sigV4Service": "monitoring",
        "sigV4AuthType": own["authType"].as_str().filter(|v| !v.is_empty() && *v != "keys"),
        "sigV4Profile": own["profile"],
        "sigV4AssumeRoleArn": own["assumeRoleArn"],
        "sigV4ExternalId": own["externalId"],
    });
    let stored: Secrets = [
        ("sigV4AccessKey", "accessKey"),
        ("sigV4SecretKey", "secretKey"),
        ("sessionToken", "sessionToken"),
    ]
    .into_iter()
    .filter_map(|(as_name, name)| Some((as_name.to_owned(), secrets.get(name)?.clone())))
    .collect();
    let step = query["interval"]
        .as_str()
        .and_then(duration)
        .map(|d| d.as_millis() as u64);
    let inner = json!({
        "expr": query["promqlExpression"],
        "legendFormat": query["legendFormat"],
        "instant": query["instant"],
        "range": query["range"],
        "intervalMs": step.map_or_else(|| query["intervalMs"].clone(), |ms| json!(ms)),
        "maxDataPoints": query["maxDataPoints"],
    });
    http::prometheus(&prometheus, &stored, &inner, range).await
}

/// Several metric queries in one `GetMetricData` call, so that an expression may use the others by
/// their id.
pub(super) async fn cloudwatch_metrics(
    source: &DataSource,
    secrets: &Secrets,
    region: &str,
    queries: Vec<(String, Value)>,
    range: Range,
) -> Vec<(String, Outcome)> {
    let mut done = Vec::new();
    // The ref id and the call's id of each query, and what is sent for it.
    let mut sent: Vec<(String, String)> = Vec::new();
    let mut entries = Vec::new();
    let taken: Vec<&str> = queries.iter().filter_map(|(_, q)| q["id"].as_str()).collect();
    let mut spare = (0..).map(|n| format!("q{n}"));
    for (ref_id, query) in &queries {
        match metric_query(query, range) {
            Ok(mut entry) => {
                let own = query["id"].as_str().filter(|id| !id.is_empty());
                let id = own
                    .filter(|id| sent.iter().all(|(_, used)| used != id))
                    .map(str::to_owned)
                    .or_else(|| spare.find(|id| !taken.contains(&id.as_str())))
                    .unwrap_or_default();
                entry["Id"] = json!(id);
                entries.push(entry);
                sent.push((ref_id.clone(), id));
            }
            Err(error) => done.push((ref_id.clone(), Err(error))),
        }
    }
    if entries.is_empty() {
        return done;
    }
    match metric_data(source, secrets, region, entries, &sent, range).await {
        Ok(frames) => done.extend(sent.into_iter().zip(frames).map(|((ref_id, _), f)| (ref_id, Ok(f)))),
        Err(error) => done.extend(sent.into_iter().map(|(ref_id, _)| (ref_id, Err(error.clone())))),
    }
    done
}

/// The frames of each entry of `sent`, in its order.
async fn metric_data(
    source: &DataSource,
    secrets: &Secrets,
    region: &str,
    entries: Vec<Value>,
    sent: &[(String, String)],
    range: Range,
) -> Result<Vec<Vec<Frame>>, String> {
    let target = format!("{METRICS}.GetMetricData");
    let mut body = json!({
        "StartTime": range.from / 1000,
        // Up to the next minute, so that the latest data point is not left out.
        "EndTime": (range.to / 1000 + 59) / 60 * 60,
        "ScanBy": "TimestampAscending",
        "MetricDataQueries": entries,
    });
    // Long answers come in pages, each with the next part of the same series.
    let mut found: Vec<Vec<Partial>> = sent.iter().map(|_| Vec::new()).collect();
    // Each query may add a page.
    for _ in 0..9 + sent.len() {
        let data = aws(source, secrets, region, ("monitoring", &target, "1.0"), &body).await?;
        for result in data["MetricDataResults"].as_array().into_iter().flatten() {
            let asked = sent.iter().position(|(_, id)| result["Id"] == id.as_str());
            let Some(asked) = asked.or((sent.len() == 1).then_some(0)) else {
                continue;
            };
            let found = &mut found[asked];
            let label = result["Label"].as_str().unwrap_or_default();
            let at = found.iter().position(|f| f.0 == label).unwrap_or_else(|| {
                found.push((label.to_owned(), vec![], vec![]));
                found.len() - 1
            });
            let times = result["Timestamps"].as_array().into_iter().flatten();
            found[at]
                .1
                .extend(times.map(|t| t.as_f64().map(|secs| (secs * 1000.0) as i64)));
            let values = result["Values"].as_array().into_iter().flatten();
            found[at].2.extend(values.map(Value::as_f64));
        }
        if data["NextToken"].is_null() {
            break;
        }
        body["NextToken"] = data["NextToken"].clone();
    }
    let frames = |list: Vec<Partial>| {
        let one = |(label, times, values)| series(label, Labels::new(), times, values);
        list.into_iter().map(one).collect()
    };
    Ok(found.into_iter().map(frames).collect())
}

/// Names written alone or as objects, the way dashboards and the form each store them.
fn named<'a>(list: &'a Value, key: &str) -> Vec<&'a str> {
    let all = list.as_array().into_iter().flatten();
    all.filter_map(|one| one.as_str().or_else(|| one[key].as_str()))
        .filter(|name| !name.is_empty())
        .collect()
}

/// `['a', 'b']`, refusing what would end the quoting.
fn quoted_list(names: &[&str], quote: char) -> Result<String, String> {
    if names.iter().any(|name| name.contains(['\'', '"', '`', '\\'])) {
        return Err("A log group, prefix or account has a quote in its name".into());
    }
    let all: Vec<String> = names.iter().map(|name| format!("{quote}{name}{quote}")).collect();
    Ok(format!("[{}]", all.join(", ")))
}

/// The body of `StartQuery`, in the chosen language and over the chosen log groups.
fn log_query(query: &Value, range: Range) -> Result<Value, String> {
    let mut text = query["expression"]
        .as_str()
        .ok_or("Query has no expression")?
        .to_owned();
    let language = query["queryLanguage"].as_str().unwrap_or("CWLI");
    // Groups of another account can only be named by their ARN.
    let groups = query["logGroups"].as_array().cloned().unwrap_or_default();
    let (mut arns, mut names) = (Vec::new(), Vec::new());
    for group in &groups {
        let written = group.as_str();
        match group["arn"]
            .as_str()
            .or_else(|| written.filter(|w| w.starts_with("arn:")))
        {
            Some(arn) => arns.push(arn.trim_end_matches(":*")),
            None => names.extend(written.or_else(|| group["name"].as_str())),
        }
    }
    if groups.is_empty() {
        let typed = named(&query["logGroupNames"], "name");
        let (full, short): (Vec<_>, Vec<_>) = typed.into_iter().partition(|name| name.starts_with("arn:"));
        arns.extend(full.into_iter().map(|arn| arn.trim_end_matches(":*")));
        names = short;
    }
    let mut start = json!({ "startTime": range.from / 1000, "endTime": range.to / 1000 });
    let scope = query["logsQueryScope"].as_str().unwrap_or_default();
    let mut sources = Vec::new();
    let data: Vec<String> = query["logDataSources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|one| match one.as_str() {
            Some(written) => Some(written.to_owned()),
            None => Some(format!("{}.{}", one["name"].as_str()?, one["type"].as_str()?)),
        })
        .collect();
    if !data.is_empty() {
        let data: Vec<&str> = data.iter().map(String::as_str).collect();
        sources.push(format!("dataSource({})", quoted_list(&data, '\'')?));
    }
    let scoped = matches!(scope, "namePrefix" | "allLogGroups");
    if scoped {
        let mut parts = Vec::new();
        for (word, key, on) in [
            ("namePrefix", "logGroupPrefixes", scope == "namePrefix"),
            ("class", "logGroupClass", true),
            ("accountIdentifier", "selectedAccountIds", true),
        ] {
            let values = match query[key].as_str() {
                Some(one) if !one.is_empty() => vec![one],
                _ => named(&query[key], "id"),
            };
            if on && !values.is_empty() {
                parts.push(format!("{word}: {}", quoted_list(&values, '\'')?));
            }
        }
        sources.push(format!("logGroups({})", parts.join(", ")));
    }
    if language == "SQL" {
        // OpenSearch SQL names its groups in FROM.
        let all: Vec<&str> = arns.iter().chain(&names).copied().collect();
        if text.contains("$__source") {
            let from = format!("`logGroups(logGroupIdentifier: {})`", quoted_list(&all, '\'')?);
            text = text.replace("$__source", &from);
        }
    } else if !sources.is_empty() {
        text = format!("SOURCE {} | {text}", sources.join(" "));
    } else if !arns.is_empty() {
        start["logGroupIdentifiers"] = json!(arns);
    } else {
        start["logGroupNames"] = json!(names);
    }
    if matches!(language, "PPL" | "SQL") {
        start["queryLanguage"] = json!(language);
    }
    start["queryString"] = json!(text);
    Ok(start)
}

/// The labels of one series, its times and its values.
type Series = (Labels, Vec<Option<i64>>, Vec<Option<f64>>);

/// A `stats ... by` result as one series per value of the named groups, so that it can be charted.
fn by_groups(table: Frame, groups: &Value) -> Vec<Frame> {
    let groups = named(groups, "name");
    let grouped = |field: &Field| groups.contains(&field.name.as_str());
    let time = table.fields.iter().find(|f| matches!(f.values, Values::Time(_)));
    let (Some(Values::Time(times)), false) = (time.map(|f| &f.values), groups.is_empty()) else {
        return vec![table];
    };
    let mut frames = Vec::new();
    for field in table.fields.iter().filter(|f| !grouped(f)) {
        let Values::Number(values) = &field.values else {
            continue;
        };
        let mut series_of: Vec<Series> = Vec::new();
        for (row, (at, value)) in times.iter().zip(values).enumerate() {
            let labels: Labels = table
                .fields
                .iter()
                .filter(|f| grouped(f))
                .filter_map(|f| {
                    let cell = match &f.values {
                        Values::Text(v) => v.get(row)?.clone()?,
                        Values::Number(v) => v.get(row)?.as_ref()?.to_string(),
                        _ => return None,
                    };
                    Some((f.name.clone(), cell))
                })
                .collect();
            let found = series_of.iter().position(|s| s.0 == labels).unwrap_or_else(|| {
                series_of.push((labels, Vec::new(), Vec::new()));
                series_of.len() - 1
            });
            series_of[found].1.push(*at);
            series_of[found].2.push(*value);
        }
        for (labels, times, values) in series_of {
            let name = format!("{} {}", field.name, http::label_text(&labels));
            frames.push(series(name, labels, times, values));
        }
    }
    if frames.is_empty() { vec![table] } else { frames }
}

/// A Logs Insights query: start it, then ask until it is complete.
async fn cloudwatch_logs(source: &DataSource, secrets: &Secrets, region: &str, query: &Value, range: Range) -> Outcome {
    let start = log_query(query, range)?;
    let target = format!("{LOGS}.StartQuery");
    let started = aws(source, secrets, region, ("logs", &target, "1.1"), &start).await?;
    let id = json!({ "queryId": started["queryId"] });
    let target = format!("{LOGS}.GetQueryResults");
    for _ in 0..50 {
        let data = aws(source, secrets, region, ("logs", &target, "1.1"), &id).await?;
        match data["status"].as_str() {
            Some("Scheduled" | "Running") => tokio::time::sleep(Duration::from_millis(500)).await,
            Some("Complete") => return Ok(by_groups(log_rows(&data["results"]), &query["statsGroups"])),
            other => return Err(format!("The log query ended as {}", other.unwrap_or("unknown"))),
        }
    }
    Err("The log query took too long, narrow it".into())
}

/// Rows of `{field, value}` pairs. `@ptr` is an internal cursor.
fn log_rows(results: &Value) -> Frame {
    let rows: Vec<HashMap<&str, &str>> = results
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            let cells = row.as_array().into_iter().flatten();
            cells
                .filter_map(|cell| Some((cell["field"].as_str()?, cell["value"].as_str()?)))
                .collect()
        })
        .collect();
    let mut names: Vec<&str> = Vec::new();
    for row in results.as_array().into_iter().flatten() {
        for name in row.as_array().into_iter().flatten().filter_map(|c| c["field"].as_str()) {
            if name != "@ptr" && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    let fields = names
        .into_iter()
        .map(|name| {
            let cells = rows.iter().map(|row| row.get(name).copied());
            let time = |text: &str| {
                let at = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").ok()?;
                Some(at.and_utc().timestamp_millis())
            };
            let values = if matches!(name, "@timestamp" | "@ingestionTime") || name.starts_with("bin(") {
                Values::Time(cells.map(|c| c.and_then(time)).collect())
            } else if cells.clone().flatten().all(|c| c.parse::<f64>().is_ok()) {
                Values::Number(cells.map(|c| c.and_then(|c| c.parse().ok())).collect())
            } else {
                Values::Text(cells.map(|c| c.map(str::to_owned)).collect())
            };
            Field::new(name, values)
        })
        .collect();
    Frame::new("Logs", fields)
}

/// What the log anomaly detectors found.
async fn anomalies(source: &DataSource, secrets: &Secrets, region: &str, query: &Value) -> Outcome {
    let mut body = json!({});
    for (from, to) in [
        ("anomalyDetectionARN", "anomalyDetectorArn"),
        ("suppressionState", "suppressionState"),
    ] {
        if let Some(value) = query[from].as_str().filter(|v| !v.is_empty()) {
            body[to] = json!(value);
        }
    }
    let target = format!("{LOGS}.ListAnomalies");
    let mut found = Vec::new();
    let mut cut = false;
    for page in 1.. {
        let data = aws(source, secrets, region, ("logs", &target, "1.1"), &body).await?;
        found.extend(data["anomalies"].as_array().cloned().unwrap_or_default());
        if data["nextToken"].is_null() {
            break;
        }
        if page == MAX_HISTORY_PAGES {
            cut = true;
            break;
        }
        body["nextToken"] = data["nextToken"].clone();
    }
    let all: Vec<&Value> = found.iter().collect();
    let column = |key: &str| {
        let cells = all.iter().map(|one| match &one[key] {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            other => Some(other.to_string()),
        });
        Field::new(key, Values::Text(cells.collect()))
    };
    let time = |key: &str| Field::new(key, Values::Time(all.iter().map(|one| one[key].as_i64()).collect()));
    let fields = vec![
        time("firstSeen"),
        time("lastSeen"),
        column("patternString"),
        column("description"),
        column("priority"),
        column("state"),
        column("logGroupArnList"),
    ];
    let mut frame = Frame::new("Anomalies", fields);
    if cut {
        frame.notice = Some("There are more anomalies than shown".into());
    }
    Ok(vec![frame])
}

/// The state changes of the alarms on a metric, or of those with a name prefix.
async fn annotations(source: &DataSource, secrets: &Secrets, region: &str, query: &Value, range: Range) -> Outcome {
    let call = async |method: &str, body: Value| {
        let target = format!("{METRICS}.{method}");
        aws(source, secrets, region, ("monitoring", &target, "1.0"), &body).await
    };
    let mut names: Vec<String> = Vec::new();
    let mut cut = false;
    let mut add = |found: &Value| {
        let alarms = found["MetricAlarms"].as_array().into_iter().flatten();
        names.extend(alarms.filter_map(|a| a["AlarmName"].as_str()).map(str::to_owned));
    };
    if query["prefixMatching"] == true {
        let mut body = json!({});
        for (from, to) in [("alarmNamePrefix", "AlarmNamePrefix"), ("actionPrefix", "ActionPrefix")] {
            if let Some(value) = query[from].as_str().filter(|v| !v.is_empty()) {
                body[to] = json!(value);
            }
        }
        for page in 1.. {
            let found = call("DescribeAlarms", body.clone()).await?;
            add(&found);
            if found["NextToken"].is_null() {
                break;
            }
            if page == MAX_HISTORY_PAGES {
                cut = true;
                break;
            }
            body["NextToken"] = found["NextToken"].clone();
        }
    } else {
        let dimensions: Vec<Value> = dimensions(query)
            .into_iter()
            .map(|(name, values)| json!({ "Name": name, "Value": values[0] }))
            .collect();
        let mut body = json!({
            "Namespace": query["namespace"],
            "MetricName": query["metricName"],
            "Dimensions": dimensions,
        });
        if let Some(statistic) = query["statistic"].as_str().filter(|v| !v.is_empty()) {
            body["Statistic"] = json!(statistic);
        }
        if let Some(period) = query["period"].as_str().and_then(|p| p.parse::<u64>().ok()) {
            body["Period"] = json!(period);
        }
        add(&call("DescribeAlarmsForMetric", body).await?);
    }
    // Each alarm costs at least one request.
    cut |= names.len() > MAX_ALARMS;
    names.truncate(MAX_ALARMS);
    let (mut times, mut titles, mut texts) = (Vec::new(), Vec::new(), Vec::new());
    for name in &names {
        let mut body = json!({
            "AlarmName": name,
            "HistoryItemType": "StateUpdate",
            "StartDate": range.from / 1000,
            "EndDate": range.to / 1000,
        });
        for page in 1.. {
            let history = call("DescribeAlarmHistory", body.clone()).await?;
            for item in history["AlarmHistoryItems"].as_array().into_iter().flatten() {
                times.push(item["Timestamp"].as_f64().map(|secs| (secs * 1000.0) as i64));
                titles.push(Some(name.clone()));
                texts.push(item["HistorySummary"].as_str().map(str::to_owned));
            }
            if history["NextToken"].is_null() {
                break;
            }
            if page == MAX_HISTORY_PAGES {
                cut = true;
                break;
            }
            body["NextToken"] = history["NextToken"].clone();
        }
    }
    let fields = vec![
        Field::new("time", Values::Time(times)),
        Field::new("title", Values::Text(titles)),
        Field::new("text", Values::Text(texts)),
    ];
    let mut frame = Frame::new("Annotations", fields);
    if cut {
        frame.notice = Some("There are more alarms or state changes than shown".into());
    }
    Ok(vec![frame])
}

/// EC2 instances behind the variables: one attribute of each, or the volumes of some.
/// EC2 only speaks its form encoded query API and answers in XML.
pub(super) async fn cloudwatch_ec2(
    source: &DataSource,
    secrets: &Secrets,
    query: &Value,
    lookup: &str,
) -> Result<Vec<String>, String> {
    let region = plain(match query["region"].as_str().unwrap_or_default() {
        "" | "default" => setting(source, "defaultRegion")?,
        region => region,
    })?;
    let mut form = vec![
        ("Action".to_owned(), "DescribeInstances".to_owned()),
        ("Version".to_owned(), "2016-11-15".to_owned()),
    ];
    let volumes = lookup == "ebsVolumeIDs";
    let attribute = query["attributeName"].as_str().unwrap_or_default();
    if volumes {
        let ids = query["instanceID"].as_str().filter(|v| !v.is_empty());
        let ids = ids.ok_or("Query has no instanceID")?.split([',', '{', '}']);
        for (at, id) in ids.map(str::trim).filter(|id| !id.is_empty()).enumerate() {
            form.push((format!("InstanceId.{}", at + 1), id.to_owned()));
        }
    } else if attribute.is_empty() {
        return Err("Query has no attributeName".into());
    }
    for (at, (name, values)) in named_values(&query["ec2Filters"]).into_iter().enumerate() {
        form.push((format!("Filter.{}.Name", at + 1), name));
        for (nth, value) in values.into_iter().enumerate() {
            form.push((format!("Filter.{}.Value.{}", at + 1, nth + 1), value));
        }
    }
    let keys = aws_auth::keys(source, secrets, region).await?;
    let mut found = Vec::new();
    for _ in 0..MAX_HISTORY_PAGES {
        let encoded = reqwest::Url::parse_with_params("http://form.invalid", &form);
        let body = encoded.ok().and_then(|url| url.query().map(str::to_owned));
        let body = body.ok_or("The filters are not valid")?;
        let form_type = ("application/x-www-form-urlencoded", "text/xml");
        let (bare, request) = signed_request(source, &keys, (region, "ec2"), form_type, None, body).await?;
        let text = http::presigned_text(&bare, request).await?;
        let xml = roxmltree::Document::parse(&text).map_err(|_| "EC2 did not answer with XML")?;
        let elements = xml.descendants().filter(|n| n.is_element());
        let mut next = None;
        for node in elements {
            let name = node.tag_name().name();
            let child = |wanted: &str| {
                let found = node.children().find(|c| c.tag_name().name() == wanted);
                found.and_then(|c| c.text())
            };
            if name == "nextToken" {
                next = node.text().map(str::to_owned);
            } else if volumes {
                if name == "volumeId" {
                    found.extend(node.text().map(str::to_owned));
                }
            } else if let Some(tag) = attribute.strip_prefix("Tags.") {
                if name == "item" && child("key") == Some(tag) {
                    found.extend(child("value").map(str::to_owned));
                }
            } else if node.parent().is_some_and(|p| p.parent().is_some_and(|g| g.tag_name().name() == "instancesSet"))
                // `PrivateIpAddress` is written `privateIpAddress` in the answer.
                && name.eq_ignore_ascii_case(attribute)
            {
                found.extend(node.text().map(str::to_owned));
            }
        }
        let Some(next) = next else { break };
        form.retain(|(name, _)| name != "NextToken");
        form.push(("NextToken".to_owned(), next));
    }
    Ok(found)
}

/// `{ "name": ["value"] }`, or one value written alone.
fn named_values(filters: &Value) -> Vec<(String, Vec<String>)> {
    let all = filters.as_object().into_iter().flatten();
    all.map(|(name, value)| {
        let values: Vec<String> = match value {
            Value::Array(values) => values.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            other => other.as_str().map(str::to_owned).into_iter().collect(),
        };
        (name.clone(), values)
    })
    .collect()
}

/// The ARNs of the resources of one type that carry the tags.
pub(super) async fn cloudwatch_resources(
    source: &DataSource,
    secrets: &Secrets,
    query: &Value,
) -> Result<Vec<String>, String> {
    let region = query["region"].as_str().unwrap_or_default();
    let kind = query["resourceType"].as_str().filter(|v| !v.is_empty());
    let tags: Vec<Value> = named_values(&query["tags"])
        .into_iter()
        .map(|(key, values)| json!({ "Key": key, "Values": values }))
        .collect();
    let mut body = json!({ "ResourceTypeFilters": [kind.ok_or("Query has no resourceType")?], "TagFilters": tags });
    let target = "ResourceGroupsTaggingAPI_20170126.GetResources";
    let mut found = Vec::new();
    for _ in 0..MAX_HISTORY_PAGES {
        let data = aws(source, secrets, region, ("tagging", target, "1.1"), &body).await?;
        let all = data["ResourceTagMappingList"].as_array().into_iter().flatten();
        found.extend(all.filter_map(|one| one["ResourceARN"].as_str()).map(str::to_owned));
        match data["PaginationToken"].as_str().filter(|v| !v.is_empty()) {
            Some(next) => body["PaginationToken"] = json!(next),
            None => break,
        }
    }
    Ok(found)
}

/// The log groups of a region, or the accounts a monitoring account sees.
pub(super) async fn cloudwatch_listed(
    source: &DataSource,
    secrets: &Secrets,
    query: &Value,
    lookup: &str,
) -> Result<(Vec<(String, String)>, bool), String> {
    let region = query["region"].as_str().unwrap_or_default();
    let accounts = lookup == "accounts";
    let mut body = json!({});
    let (service, version, target, list, next) = if accounts {
        // A monitoring account lists its linked accounts beside their metrics.
        body["IncludeLinkedAccounts"] = json!(true);
        let target = format!("{METRICS}.ListMetrics");
        ("monitoring", "1.0", target, "OwningAccounts", "NextToken")
    } else {
        if let Some(prefix) = query["logGroupPrefix"].as_str().filter(|v| !v.is_empty()) {
            body["logGroupNamePrefix"] = json!(prefix);
        }
        (
            "logs",
            "1.1",
            format!("{LOGS}.DescribeLogGroups"),
            "logGroups",
            "nextToken",
        )
    };
    let mut found = Vec::new();
    for _ in 0..MAX_HISTORY_PAGES {
        let data = aws(source, secrets, region, (service, &target, version), &body).await?;
        for one in data[list].as_array().into_iter().flatten() {
            let name = if accounts {
                one.as_str()
            } else {
                one["logGroupName"].as_str()
            };
            found.extend(name.map(|name| (name.to_owned(), name.to_owned())));
        }
        if data[next].is_null() {
            return Ok((found, false));
        }
        body[next] = data[next].clone();
    }
    Ok((found, true))
}

pub async fn cloudwatch_health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    let target = format!("{METRICS}.ListMetrics");
    let body = json!({ "Namespace": "AWS/EC2" });
    aws(source, secrets, "", ("monitoring", &target, "1.0"), &body)
        .await
        .map(drop)
}

// Azure

/// The token of a data source that signs in to Azure with a client secret, for requests to its own
/// URL. Sent by itself, as the usual way to send would sign in again for this very request.
pub(super) async fn source_bearer(source: &DataSource, secrets: &Secrets) -> Result<String, String> {
    // Another audience than the public cloud's, for a private or sovereign endpoint.
    let audience = source.json_data["azureEndpointResourceId"]
        .as_str()
        .filter(|audience| !audience.is_empty())
        .unwrap_or("https://prometheus.monitor.azure.com");
    let scope = format!("{}/.default", audience.trim_end_matches('/'));
    let app = azure_app(source, secrets)?;
    let login = azure_cloud(app.cloud)?.login;
    let tenant = plain(app.tenant)?;
    let form = [
        ("grant_type", "client_credentials"),
        ("client_id", app.client),
        ("scope", &scope),
        ("client_secret", app.secret),
    ];
    let response = http::source_client(source, &login)
        .await?
        .post(format!("{login}/{tenant}/oauth2/v2.0/token"))
        .form(&form)
        .send_cleaned()
        .await
        .map_err(|_| "The token endpoint did not answer")?;
    let data: Value = response.json().await.map_err(|_| "The token endpoint gave no token")?;
    Ok(data["access_token"]
        .as_str()
        .ok_or("The token endpoint gave no token")?
        .to_owned())
}

/// The application a data source signs in as.
struct App<'a> {
    cloud: Option<&'a str>,
    tenant: &'a str,
    client: &'a str,
    secret: &'a str,
}

/// From `azureCredentials` and `azureClientSecret`, or else the single settings of the form.
fn azure_app<'a>(source: &'a DataSource, secrets: &'a Secrets) -> Result<App<'a>, String> {
    let given = &source.json_data["azureCredentials"];
    let part = |own: &str, name: &'a str| match given[own].as_str().filter(|v| !v.is_empty()) {
        Some(value) => Ok(value),
        None => setting(source, name),
    };
    let written = secrets.get("clientSecret").map(String::as_str);
    Ok(App {
        cloud: given["azureCloud"]
            .as_str()
            .or_else(|| source.json_data["cloudName"].as_str()),
        tenant: part("tenantId", "tenantId")?,
        client: part("clientId", "clientId")?,
        secret: match written.filter(|v| !v.is_empty()) {
            Some(value) => value,
            None => secret(secrets, "azureClientSecret")?,
        },
    })
}

/// The `client_assertion` of an application that signs in with a certificate (RFC 7523).
fn certificate_assertion(source: &DataSource, secrets: &Secrets, audience: &str) -> Result<String, String> {
    let written = secret(secrets, "clientCertificate")?;
    let (certificate, key) = if source.json_data["certificateFormat"] == "pfx" {
        let password = secrets.get("certificatePassword").map_or("", String::as_str);
        pfx(written, password)?
    } else {
        let key = der(secret(secrets, "privateKey")?);
        (
            der(written).ok_or("The certificate is not PEM")?,
            key.ok_or("The private key is not PEM")?,
        )
    };
    let key = ring::signature::RsaKeyPair::from_pkcs8(&key)
        .map_err(|_| "The private key is not an RSA key in PKCS#8 form")?;
    let thumbprint = general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(&certificate));
    let client = setting(source, "clientId")?;
    let now = Utc::now().timestamp();
    let claims = json!({ "iss": client, "sub": client, "aud": audience, "jti": once()?,
        "nbf": now, "exp": now + 600 });
    let header = json!({ "alg": "PS256", "typ": "JWT", "x5t#S256": thumbprint });
    signed(&key, &ring::signature::RSA_PSS_SHA256, &header, &claims)
}

/// The certificate and the private key of a PFX (PKCS#12) file given as base64, both as DER.
fn pfx(written: &str, password: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
    let text: String = written.split_whitespace().collect();
    let file = general_purpose::STANDARD
        .decode(text)
        .map_err(|_| "The certificate is not a PFX file in base64")?;
    let store = p12_keystore::KeyStore::from_pkcs12(&file, password)
        .map_err(|_| "The PFX file cannot be opened, check its password")?;
    let (_, chain) = store.private_key_chain().ok_or("The PFX file holds no private key")?;
    let own = chain.chain().first().ok_or("The PFX file holds no certificate")?;
    Ok((own.as_der().to_vec(), chain.key().to_vec()))
}

/// A value used once, so that an assertion cannot be replayed.
fn once() -> Result<String, String> {
    let mut bytes = [0; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).map_err(|_| "Signing failed")?;
    Ok(hex::encode(bytes))
}

fn signed(
    key: &ring::signature::RsaKeyPair,
    padding: &'static dyn ring::signature::RsaEncoding,
    header: &Value,
    claims: &Value,
) -> Result<String, String> {
    let part = |text: String| general_purpose::URL_SAFE_NO_PAD.encode(text);
    let message = format!("{}.{}", part(header.to_string()), part(claims.to_string()));
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        padding,
        &ring::rand::SystemRandom::new(),
        message.as_bytes(),
        &mut signature,
    )
    .map_err(|_| "Signing failed")?;
    Ok(format!(
        "{message}.{}",
        general_purpose::URL_SAFE_NO_PAD.encode(signature)
    ))
}

/// A token for `scope`, signed in the way the data source says.
// ponytail: one token request per query, cache them if Entra ID ever throttles.
async fn azure_token(source: &DataSource, secrets: &Secrets, scope: &str) -> Result<String, String> {
    let limits = limits();
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let kind = source.json_data["azureAuthType"].as_str().unwrap_or("clientsecret");
    let allowed = match kind {
        "clientsecret" | "clientcertificate" => true,
        "msi" => limits.azure_managed_identity,
        "workloadidentity" => limits.azure_workload_identity,
        _ => return Err(format!("Signing in with '{kind}' is not supported")),
    };
    if !allowed {
        return Err(format!("Signing in with '{kind}' is not allowed on this server"));
    }
    // The server's own token must only go to the cloud it is for.
    if matches!(kind, "msi" | "workloadidentity") && !source.url.is_empty() {
        return Err("A data source that signs in as this server cannot have its own URL".into());
    }
    if kind == "msi" {
        return managed_identity(&env, scope, &limits.azure_managed_identity_client).await;
    }
    let own = |limit: &str, variable: &str| {
        Some(limit.to_owned())
            .filter(|v| !v.is_empty())
            .or_else(|| env(variable))
            .ok_or_else(|| format!("{variable} is not set"))
    };
    let (tenant, client_id) = match kind {
        "clientsecret" | "clientcertificate" => (
            setting(source, "tenantId")?.to_owned(),
            setting(source, "clientId")?.to_owned(),
        ),
        _ => (
            own(&limits.azure_workload_tenant, "AZURE_TENANT_ID")?,
            own(&limits.azure_workload_client, "AZURE_CLIENT_ID")?,
        ),
    };
    let mut form = vec![
        ("grant_type", "client_credentials".to_owned()),
        ("client_id", client_id),
        ("scope", format!("{scope}/.default")),
    ];
    if kind == "clientsecret" {
        form.push(("client_secret", secret(secrets, "clientSecret")?.to_owned()));
    } else if kind == "clientcertificate" {
        let audience = format!("{}/{}/oauth2/v2.0/token", azure_hosts(source)?.login, plain(&tenant)?);
        let jwt = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
        form.push(("client_assertion_type", jwt.to_owned()));
        form.push(("client_assertion", certificate_assertion(source, secrets, &audience)?));
    } else {
        let file = own(&limits.azure_workload_token_file, "AZURE_FEDERATED_TOKEN_FILE")?;
        let assertion = std::fs::read_to_string(file).map_err(|_| "The federated token cannot be read")?;
        let kind = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
        form.push(("client_assertion_type", kind.to_owned()));
        form.push(("client_assertion", assertion.trim().to_owned()));
    }
    let (client, base) = endpoint(source, &azure_hosts(source)?.login).await?;
    let request = client
        .post(format!("{base}/{}/oauth2/v2.0/token", plain(&tenant)?))
        .form(&form);
    token(source, secrets, request).await
}

/// The identity Azure gives this machine or app. The environment names the endpoint on App Service.
async fn managed_identity(
    env: &impl Fn(&str) -> Option<String>,
    scope: &str,
    client_id: &str,
) -> Result<String, String> {
    let client = aws_auth::local()?;
    let mut request = match (env("IDENTITY_ENDPOINT"), env("IDENTITY_HEADER")) {
        (Some(url), Some(header)) => client
            .get(url)
            .query(&[("api-version", "2019-08-01")])
            .header("x-identity-header", header),
        _ => client
            .get("http://169.254.169.254/metadata/identity/oauth2/token")
            .query(&[("api-version", "2018-02-01")])
            .header("metadata", "true"),
    }
    .query(&[("resource", scope)]);
    if !client_id.is_empty() {
        request = request.query(&[("client_id", client_id)]);
    }
    let data = aws_auth::answer(request)
        .await
        .map_err(|_| "This machine has no Azure identity")?;
    Ok(data["access_token"]
        .as_str()
        .ok_or("This machine has no Azure identity")?
        .to_owned())
}

async fn token(source: &DataSource, secrets: &Secrets, request: RequestBuilder) -> Result<String, String> {
    let data = http::json(source, secrets, request).await?;
    Ok(data["access_token"]
        .as_str()
        .ok_or("The token endpoint gave no token")?
        .to_owned())
}

/// Sign in, resource manager and log analytics of one cloud.
struct Hosts {
    login: String,
    management: String,
    analytics: String,
}

/// The cloud of the data source, or else of the server. Operators may describe further clouds.
fn azure_hosts(source: &DataSource) -> Result<Hosts, String> {
    azure_cloud(source.json_data["cloudName"].as_str())
}

/// The hosts of the named cloud, the server's when none is named.
fn azure_cloud(name: Option<&str>) -> Result<Hosts, String> {
    let limits = limits();
    let name = name.unwrap_or(&limits.azure_cloud);
    let hosts = |login: &str, management: &str, analytics: &str| {
        Ok(Hosts {
            login: login.trim_end_matches('/').to_owned(),
            management: management.trim_end_matches('/').to_owned(),
            analytics: analytics.trim_end_matches('/').to_owned(),
        })
    };
    match name {
        "" | "azuremonitor" | "AzureCloud" => hosts(
            "https://login.microsoftonline.com",
            "https://management.azure.com",
            "https://api.loganalytics.io",
        ),
        "chinaazuremonitor" | "AzureChinaCloud" => hosts(
            "https://login.chinacloudapi.cn",
            "https://management.chinacloudapi.cn",
            "https://api.loganalytics.azure.cn",
        ),
        "govazuremonitor" | "AzureUSGovernment" => hosts(
            "https://login.microsoftonline.us",
            "https://management.usgovcloudapi.net",
            "https://api.loganalytics.us",
        ),
        custom => {
            let clouds: Value = serde_json::from_str(&limits.azure_clouds).unwrap_or_default();
            let found = clouds.as_array().into_iter().flatten().find(|c| c["name"] == custom);
            let cloud = found.ok_or_else(|| format!("The server knows no Azure cloud named '{custom}'"))?;
            let text = |value: &Value| value.as_str().map(str::to_owned).ok_or("A cloud lacks an address");
            hosts(
                &text(&cloud["aadAuthority"])?,
                &text(&cloud["properties"]["resourceManager"])?,
                &text(&cloud["properties"]["logAnalytics"])?,
            )
        }
    }
}

/// The resource ids a query names, each starting with `/subscriptions/`.
fn resources(source: &DataSource, query: &Value) -> Result<Vec<String>, String> {
    let subscription = query["subscription"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| source.json_data["subscriptionId"].as_str());
    let metrics = &query["azureMonitor"];
    let mut ids = Vec::new();
    for resource in metrics["resources"].as_array().into_iter().flatten() {
        let part = |key: &str| {
            resource[key]
                .as_str()
                .or_else(|| metrics[key].as_str())
                .ok_or_else(|| format!("A resource has no {key}"))
        };
        let subscription = resource["subscription"].as_str().or(subscription);
        // Child resources are written `server/database` under `Microsoft.Sql/servers/databases`.
        let mut kinds = part("metricNamespace")?.split('/');
        let provider = kinds.next().unwrap_or_default();
        let mut id = format!(
            "/subscriptions/{}/resourceGroups/{}/providers/{}",
            plain(subscription.ok_or("Query has no subscription")?)?,
            part("resourceGroup")?,
            plain(provider)?,
        );
        for (kind, name) in kinds.zip(part("resourceName")?.split('/')) {
            id.push_str(&format!("/{kind}/{name}"));
        }
        ids.push(id);
    }
    if let Some(id) = metrics["resourceUri"].as_str() {
        ids.push(id.to_owned());
    }
    let valid =
        |id: &String| id.starts_with("/subscriptions/") && !id.contains(['?', '#', '%', '\\']) && !id.contains("..");
    match ids.iter().all(valid) {
        true => Ok(ids),
        false => Err("A resource id is not valid".into()),
    }
}

async fn azure_metrics(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let metrics = &query["azureMonitor"];
    let text = |key: &str| metrics[key].as_str().filter(|v| !v.is_empty() && *v != "auto");
    let aggregation = text("aggregation").unwrap_or("Average");
    let mut parameters = vec![
        ("api-version", "2018-01-01".to_owned()),
        ("timespan", format!("{}/{}", rfc3339(range.from), rfc3339(range.to))),
        (
            "metricnames",
            text("metricName").ok_or("Query has no metricName")?.to_owned(),
        ),
        ("aggregation", aggregation.to_owned()),
    ];
    if let Some(namespace) = text("customNamespace").or_else(|| text("metricNamespace")) {
        parameters.push(("metricnamespace", namespace.to_owned()));
    }
    if let Some(grain) = text("timeGrain") {
        parameters.push(("interval", grain.to_owned()));
    }
    // The form keeps a filter a line: `dimension eq value,value`.
    let typed = metrics["dimensionFilters"].as_str().unwrap_or_default();
    let typed: Vec<Value> = typed
        .lines()
        .filter_map(|line| {
            let mut words = line.trim().splitn(3, ' ');
            let (dimension, operator) = (words.next()?, words.next().unwrap_or("eq"));
            let values: Vec<&str> = words
                .next()
                .unwrap_or_default()
                .split(',')
                .filter(|v| !v.is_empty())
                .collect();
            Some(json!({ "dimension": dimension, "operator": operator, "filters": values }))
        })
        .collect();
    let filters: Vec<String> = metrics["dimensionFilters"]
        .as_array()
        .unwrap_or(&typed)
        .iter()
        .filter_map(|filter| {
            let dimension = filter["dimension"].as_str().filter(|d| !d.is_empty() && *d != "None")?;
            let operator = filter["operator"].as_str().unwrap_or("eq");
            let values = filter["filters"].as_array().into_iter().flatten();
            let values: Vec<String> = values
                .filter_map(Value::as_str)
                .map(|value| format!("{dimension} {operator} '{}'", value.replace('\'', "''")))
                .collect();
            let joined = values.join(if operator == "ne" { " and " } else { " or " });
            Some(match values.len() {
                0 => format!("{dimension} eq '*'"),
                _ => joined,
            })
        })
        .collect();
    if !filters.is_empty() {
        parameters.push(("$filter", filters.join(" and ")));
        parameters.push(("top", text("top").unwrap_or("10").to_owned()));
    }
    let ids = resources(source, query)?;
    if ids.is_empty() {
        return Err("Query has no resource".into());
    }
    let management = azure_hosts(source)?.management;
    let bearer = azure_token(source, secrets, &management).await?;
    let (client, base) = endpoint(source, &management).await?;
    let field = aggregation.to_lowercase();
    let mut frames = Vec::new();
    if ids.len() > 50 {
        return Err("One Azure metric query takes at most 50 resources".into());
    }
    for id in &ids {
        let url = format!("{base}{id}/providers/microsoft.insights/metrics");
        let request = client.get(url).query(&parameters).bearer_auth(&bearer);
        let data = http::json(source, secrets, request).await?;
        let resource = id.rsplit('/').next().unwrap_or_default();
        for metric in data["value"].as_array().into_iter().flatten() {
            let name = metric["name"]["value"].as_str().unwrap_or_default();
            for one in metric["timeseries"].as_array().into_iter().flatten() {
                let mut labels = Labels::from([("resourceName".to_owned(), resource.to_owned())]);
                for dimension in one["metadatavalues"].as_array().into_iter().flatten() {
                    if let (Some(key), Some(value)) = (dimension["name"]["value"].as_str(), dimension["value"].as_str())
                    {
                        labels.insert(key.to_owned(), value.to_owned());
                    }
                }
                let points = one["data"].as_array().into_iter().flatten();
                let (times, values) = points.map(|p| (millis(&p["timeStamp"]), p[&field].as_f64())).unzip();
                let written = query["alias"].as_str().filter(|a| !a.is_empty());
                let title = alias(written.or_else(|| metrics["alias"].as_str()), resource, name, &labels)
                    .unwrap_or_else(|| format!("{resource} {name}"));
                frames.push(series(title, labels, times, values));
            }
        }
    }
    Ok(frames)
}

/// A resource id or workspace as the path of a logs query.
fn logs_path(scope: Option<&str>, workspace: Option<&str>) -> Result<String, String> {
    match (scope, workspace) {
        (Some(id), _) if id.starts_with('/') && !id.contains(['?', '#', '%', '\\']) && !id.contains("..") => {
            Ok(format!("/v1{id}"))
        }
        (None, Some(workspace)) => Ok(format!("/v1/workspaces/{}", plain(workspace)?)),
        _ => Err("Query has no workspace or resource".into()),
    }
}

async fn log_analytics(
    source: &DataSource,
    secrets: &Secrets,
    path: &str,
    text: &str,
    range: Range,
) -> Result<Value, String> {
    let analytics = azure_hosts(source)?.analytics;
    let bearer = azure_token(source, secrets, &analytics).await?;
    let (client, base) = endpoint(source, &analytics).await?;
    let body = json!({ "query": text, "timespan": format!("{}/{}", rfc3339(range.from), rfc3339(range.to)) });
    // Basic logs tables are only reached by search.
    let way = if path.ends_with("#basic") { "search" } else { "query" };
    let path = path.trim_end_matches("#basic");
    let request = client
        .post(format!("{base}{path}/{way}"))
        .json(&body)
        .bearer_auth(bearer);
    http::json(source, secrets, request).await
}

/// The `columns` and `rows` shape of log analytics and resource graph.
fn azure_table(one: &Value) -> Frame {
    let columns: Vec<(String, &str)> = one["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|column| {
            let kind = match column["type"].as_str() {
                Some("datetime") => "time",
                Some("int" | "long" | "real" | "decimal" | "integer" | "number") => "number",
                _ => "text",
            };
            (column["name"].as_str().unwrap_or_default().to_owned(), kind)
        })
        .collect();
    let rows = one["rows"].as_array().into_iter().flatten();
    table(&columns, rows.map(|row| row.as_array().into_iter().flatten().collect()))
}

async fn azure_logs(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let logs = &query["azureLogAnalytics"];
    let text = logs["query"].as_str().ok_or("Query has no query text")?;
    let scope = logs["resources"][0].as_str().or_else(|| logs["resource"].as_str());
    // A workspace resource or any resource id, as the logs API takes both.
    let path = logs_path(scope, logs["workspace"].as_str())?;
    // The dashboard's range applies to the chosen time column.
    let text = match logs["dashboardTime"] == true {
        true => {
            let column = logs["timeColumn"].as_str().filter(|v| !v.is_empty());
            let column = plain(column.unwrap_or("TimeGenerated"))?;
            format!("set query_datetimescope_column=\"{column}\";\n{text}")
        }
        false => text.to_owned(),
    };
    let basic = if logs["basicLogsQuery"] == true { "#basic" } else { "" };
    let data = log_analytics(source, secrets, &format!("{path}{basic}"), &text, range).await?;
    let tables = data["tables"].as_array().into_iter().flatten().map(azure_table);
    if logs["resultFormat"] == "time_series" {
        return Ok(tables.flat_map(sql::to_series).collect());
    }
    Ok(tables.collect())
}

/// Application Insights: the spans of one operation, or the latest operations.
async fn azure_traces(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let traces = &query["azureTraces"];
    let path = logs_path(traces["resources"][0].as_str(), None)?;
    // A query written by hand replaces the one made from the choices.
    if let Some(text) = traces["query"].as_str().filter(|v| !v.trim().is_empty()) {
        let data = log_analytics(source, secrets, &path, text, range).await?;
        return Ok(vec![azure_table(&data["tables"][0])]);
    }
    let mut wanted = Vec::new();
    for kind in named(&traces["traceTypes"], "name") {
        wanted.push(plain(kind)?);
    }
    if wanted.is_empty() {
        wanted = vec!["requests", "dependencies"];
    }
    let mut tables = format!("union isfuzzy=true {}", wanted.join(", "));
    // `property eq value,value`, a line each from the form.
    let typed = traces["filters"].as_str().unwrap_or_default();
    let typed = typed.lines().filter_map(|line| {
        let mut words = line.trim().splitn(3, ' ');
        let (property, operation) = (words.next()?, words.next()?);
        let values: Vec<&str> = words.next()?.split(',').collect();
        Some(json!({ "property": property, "operation": operation, "filters": values }))
    });
    let listed = traces["filters"].as_array().into_iter().flatten().cloned();
    for filter in listed.chain(typed) {
        let property = plain(filter["property"].as_str().unwrap_or_default())?;
        let not = if filter["operation"] == "ne" { "!" } else { "" };
        let mut values = Vec::new();
        for value in named(&filter["filters"], "name") {
            values.push(format!("\"{}\"", plain(value)?));
        }
        if !values.is_empty() {
            tables.push_str(&format!(" | where {property} {not}in ({})", values.join(", ")));
        }
    }
    let Some(operation) = traces["operationId"].as_str().filter(|v| !v.is_empty()) else {
        let text = format!(
            "{tables} | summarize startTime=min(timestamp), duration=max(duration), spans=count(), \
             operationName=take_any(name) by traceID=operation_Id | order by startTime desc | take 100"
        );
        let data = log_analytics(source, secrets, &path, &text, range).await?;
        return Ok(vec![azure_table(&data["tables"][0])]);
    };
    // The id goes into the query text.
    let text = format!(
        "{tables} | where operation_Id == \"{}\" | project operation_Id, id, operation_ParentId, name, \
         cloud_RoleName, timestamp, duration, success | order by timestamp asc",
        plain(operation)?
    );
    let data = log_analytics(source, secrets, &path, &text, range).await?;
    let rows = data["tables"][0]["rows"].as_array().into_iter().flatten();
    let spans: Vec<Span> = rows
        .map(|row| {
            let text = |i: usize| row[i].as_str().unwrap_or_default().to_owned();
            let trace_id = text(0);
            Span {
                span_id: text(1),
                parent_id: Some(text(2)).filter(|parent| *parent != trace_id).unwrap_or_default(),
                trace_id,
                name: text(3),
                service: text(4),
                start_ms: millis(&row[5]).unwrap_or_default() as f64,
                duration_ms: row[6].as_f64().unwrap_or_default(),
                tags: vec![json!({ "key": "success", "value": row[7] })],
                ..Span::default()
            }
        })
        .collect();
    Ok(vec![trace_frame(&spans)])
}

async fn resource_graph(source: &DataSource, secrets: &Secrets, query: &Value) -> Outcome {
    let text = query["azureResourceGraph"]["query"]
        .as_str()
        .ok_or("Query has no query text")?;
    let mut subscriptions: Vec<&str> = query["subscriptions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if subscriptions.is_empty() {
        subscriptions.push(setting(source, "subscriptionId")?);
    }
    let management = azure_hosts(source)?.management;
    let bearer = azure_token(source, secrets, &management).await?;
    let (client, base) = endpoint(source, &management).await?;
    let body = json!({ "query": text, "subscriptions": subscriptions, "options": { "resultFormat": "table" } });
    let request = client
        .post(format!("{base}/providers/Microsoft.ResourceGraph/resources"))
        .query(&[("api-version", "2021-03-01")])
        .json(&body)
        .bearer_auth(bearer);
    let data = http::json(source, secrets, request).await?;
    Ok(vec![azure_table(&data["data"])])
}

pub async fn azure(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    match query["queryType"].as_str() {
        None | Some("Azure Monitor") => azure_metrics(source, secrets, query, range).await,
        Some("Azure Log Analytics") => azure_logs(source, secrets, query, range).await,
        Some("Azure Resource Graph") => resource_graph(source, secrets, query).await,
        Some("Azure Traces") => azure_traces(source, secrets, query, range).await,
        Some("Variable") => lookup::azure(source, secrets, query).await,
        Some(other) => Err(format!("{other} queries are not supported yet")),
    }
}

pub async fn azure_health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    let subscription = plain(setting(source, "subscriptionId")?)?;
    let management = azure_hosts(source)?.management;
    let bearer = azure_token(source, secrets, &management).await?;
    let (client, base) = endpoint(source, &management).await?;
    let request = client
        .get(format!("{base}/subscriptions/{subscription}"))
        .query(&[("api-version", "2022-12-01")])
        .bearer_auth(bearer);
    http::json(source, secrets, request).await.map(drop)
}

// Google Cloud

/// The DER bytes inside a PEM private key.
fn der(pem: &str) -> Option<Vec<u8>> {
    // Keys pasted out of the JSON key file keep its `\n` escapes.
    let pem = pem.replace("\\n", "\n");
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .flat_map(|line| line.trim().chars())
        .collect();
    general_purpose::STANDARD.decode(body).ok()
}

/// The token of the account the machine runs as, from the metadata server.
pub(super) async fn machine_token(env: &impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let host = env("GCE_METADATA_HOST").unwrap_or_else(|| "metadata.google.internal".into());
    let url = format!("http://{host}/computeMetadata/v1/instance/service-accounts/default/token");
    let request = aws_auth::local()?.get(url).header("metadata-flavor", "Google");
    let data = aws_auth::answer(request)
        .await
        .map_err(|_| "This machine has no Google account")?;
    Ok(data["access_token"]
        .as_str()
        .ok_or("This machine has no Google account")?
        .to_owned())
}

/// Signs in as the service account with a JWT assertion (RFC 7523), or as the machine.
pub(super) async fn google_token(source: &DataSource, secrets: &Secrets) -> Result<String, String> {
    if source.json_data["authenticationType"] == "gce" {
        if !limits().google_machine_identity {
            return Err("Signing in as this machine is not allowed on this server".into());
        }
        if !source.url.is_empty() {
            return Err("A data source that signs in as this server cannot have its own URL".into());
        }
        return machine_token(&|name| std::env::var(name).ok().filter(|v| !v.is_empty())).await;
    }
    let own = source.json_data["tokenUri"].as_str().filter(|uri| !uri.is_empty());
    let audience = own.map_or_else(
        || universe(source, "https://oauth2.googleapis.com/token"),
        str::to_owned,
    );
    let key = der(secret(secrets, "privateKey")?)
        .and_then(|der| ring::signature::RsaKeyPair::from_pkcs8(&der).ok())
        .ok_or("The private key is not an RSA key in PKCS#8 PEM form")?;
    let now = Utc::now().timestamp();
    let claims = json!({
        "iss": setting(source, "clientEmail")?,
        "scope": "https://www.googleapis.com/auth/monitoring.read",
        "aud": audience,
        "iat": now,
        "exp": now + 3600,
    });
    let header = json!({ "alg": "RS256", "typ": "JWT" });
    let assertion = signed(&key, &ring::signature::RSA_PKCS1_SHA256, &header, &claims)?;
    // A written token address is used as it is, else the one of the cloud or of the emulator.
    let (client, address) = match own {
        Some(uri) => (http::source_client(source, uri).await?, uri.to_owned()),
        None => {
            let (client, base) = endpoint(source, "https://oauth2.googleapis.com").await?;
            (client, format!("{base}/token"))
        }
    };
    let form = [
        ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
        ("assertion", &assertion),
    ];
    token(source, secrets, client.post(address).form(&form)).await
}

pub(super) const MONITORING: &str = "https://monitoring.googleapis.com";

pub(super) fn project<'a>(source: &'a DataSource, own: &'a Value) -> Result<&'a str, String> {
    let name = own["projectName"].as_str().filter(|p| !p.is_empty());
    plain(match name {
        Some(name) => name,
        None => setting(source, "defaultProject")?,
    })
}

/// `["metric.type", "=", "x", "AND", "resource.label.zone", "=", "y"]` as a filter expression.
fn filter_text(parts: &Value) -> Result<String, String> {
    let words: Vec<&str> = parts
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let terms = words
        .split(|word| *word == "AND")
        .map(|term| match term {
            [key, operator, value] => {
                let value = value.replace('\\', "\\\\").replace('"', "\\\"");
                match *operator {
                    "=~" => Ok(format!("{key}=monitoring.regex.full_match(\"{value}\")")),
                    "!=~" => Ok(format!("NOT {key}=monitoring.regex.full_match(\"{value}\")")),
                    "=" | "!=" => Ok(format!("{key}{operator}\"{value}\"")),
                    other => Err(format!("Unknown filter operator {other}")),
                }
            }
            _ => Err("A filter is incomplete".to_owned()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(terms.join(" AND "))
}

/// The parameters of `timeSeries.list` that the builder and the SLO editor share.
fn aggregation(list: &Value, query: &Value, range: Range, aligner: &str) -> Vec<(&'static str, String)> {
    let text = |key: &str| list[key].as_str().filter(|v| !v.is_empty());
    vec![
        ("interval.startTime", rfc3339(range.from)),
        ("interval.endTime", rfc3339(range.to)),
        (
            "aggregation.alignmentPeriod",
            period(text("alignmentPeriod"), query, range),
        ),
        (
            "aggregation.perSeriesAligner",
            text("perSeriesAligner").unwrap_or(aligner).to_owned(),
        ),
    ]
}

/// A written alignment period, or one that suits the width of the panel.
fn period(written: Option<&str>, query: &Value, range: Range) -> String {
    match written.filter(|p| !p.ends_with("-auto") && *p != "auto") {
        Some(period) => period.trim_start_matches('+').to_owned(),
        None => format!("{}s", http::step_secs(query, range).max(60)),
    }
}

/// The parameters of the metric builder. A preprocessor takes the first stage for itself, so that
/// the chosen aligner and reducer work on its result in the second one.
fn list_parameters(list: &Value, query: &Value, range: Range) -> Result<Vec<(&'static str, String)>, String> {
    let text = |key: &str| list[key].as_str().filter(|v| !v.is_empty());
    let groups = |key: &str| {
        let all = list[key].as_array().into_iter().flatten();
        all.filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()
    };
    let first = match list["preprocessor"].as_str() {
        Some("delta") => Some("ALIGN_DELTA"),
        Some("rate") => Some("ALIGN_RATE"),
        _ => None,
    };
    let mut parameters = aggregation(list, query, range, "ALIGN_MEAN");
    parameters.push(("filter", filter_text(&list["filters"])?));
    if let Some(view) = text("view") {
        parameters.push(("view", view.to_owned()));
    }
    let reducer = text("crossSeriesReducer");
    if let Some(first) = first {
        parameters.retain(|p| p.0 != "aggregation.perSeriesAligner");
        parameters.push(("aggregation.perSeriesAligner", first.to_owned()));
        let second = text("alignmentPeriod");
        parameters.push(("secondaryAggregation.alignmentPeriod", period(second, query, range)));
        let aligner = text("perSeriesAligner").unwrap_or("ALIGN_MEAN");
        parameters.push(("secondaryAggregation.perSeriesAligner", aligner.to_owned()));
        if let Some(reducer) = reducer {
            parameters.push(("secondaryAggregation.crossSeriesReducer", reducer.to_owned()));
        }
        for group in groups("groupBys") {
            parameters.push(("secondaryAggregation.groupByFields", group));
        }
        return Ok(parameters);
    }
    if let Some(reducer) = reducer {
        parameters.push(("aggregation.crossSeriesReducer", reducer.to_owned()));
    }
    for group in groups("groupBys") {
        parameters.push(("aggregation.groupByFields", group));
    }
    let aligner = text("secondaryPerSeriesAligner");
    let reducer = text("secondaryCrossSeriesReducer").filter(|r| *r != "REDUCE_NONE");
    let grouped = groups("secondaryGroupBys");
    let written = text("secondaryAlignmentPeriod");
    if aligner.is_some() || reducer.is_some() || written.is_some() || !grouped.is_empty() {
        parameters.push(("secondaryAggregation.alignmentPeriod", period(written, query, range)));
        let aligner = aligner.unwrap_or("ALIGN_MEAN");
        parameters.push(("secondaryAggregation.perSeriesAligner", aligner.to_owned()));
        if let Some(reducer) = reducer {
            parameters.push(("secondaryAggregation.crossSeriesReducer", reducer.to_owned()));
        }
        for group in grouped {
            parameters.push(("secondaryAggregation.groupByFields", group));
        }
    }
    Ok(parameters)
}

/// Names series by `aliasBy`, such as `{{resource.label.zone}}`.
fn renamed(frames: &mut [Frame], pattern: &Value, known: &[(&str, &str)]) {
    let Some(pattern) = pattern.as_str().filter(|p| !p.is_empty()) else {
        return;
    };
    for frame in frames {
        let mut all = frame.fields.last().map(|f| f.labels.clone()).unwrap_or_default();
        if let Some((kind, _)) = frame.name.split_once(" {") {
            // `compute.googleapis.com/instance/cpu` is the metric `instance/cpu` of `compute`.
            let (domain, name) = kind.split_once('/').unwrap_or(("", kind));
            let service = domain.split('.').next().unwrap_or_default();
            all.insert("metric.type".into(), kind.to_owned());
            all.insert("metric.name".into(), name.to_owned());
            all.insert("metric.service".into(), service.to_owned());
        }
        all.extend(known.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
        frame.name = http::series_name(pattern, &all);
    }
}

/// The points of a metric as annotations, for a `title` and `text` written like an alias.
fn annotated(frames: Vec<Frame>, list: &Value) -> Vec<Frame> {
    let (mut times, mut titles, mut texts) = (Vec::new(), Vec::new(), Vec::new());
    for frame in frames {
        let [time, value] = &frame.fields[..] else {
            continue;
        };
        let (Values::Time(at), Values::Number(values)) = (&time.values, &value.values) else {
            continue;
        };
        for (at, number) in at.iter().zip(values) {
            let mut known = value.labels.clone();
            known.insert("metric.value".into(), number.map(|n| n.to_string()).unwrap_or_default());
            let filled = |key: &str| {
                let pattern = list[key].as_str().filter(|p| !p.is_empty());
                Some(pattern.map_or_else(|| frame.name.clone(), |p| http::series_name(p, &known)))
            };
            times.push(*at);
            titles.push(filled("title"));
            texts.push(filled("text"));
        }
    }
    let fields = vec![
        Field::new("time", Values::Time(times)),
        Field::new("title", Values::Text(titles)),
        Field::new("text", Values::Text(texts)),
    ];
    vec![Frame::new("Annotations", fields)]
}

async fn time_series(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let list = &query["timeSeriesList"];
    let parameters = list_parameters(list, query, range)?;
    let mut frames = list_series(source, secrets, project(source, list)?, parameters).await?;
    renamed(&mut frames, &query["aliasBy"], &[]);
    let written = |key: &str| list[key].as_str().is_some_and(|v| !v.is_empty());
    if written("title") || written("text") {
        return Ok(annotated(frames, list));
    }
    Ok(frames)
}

/// A service level objective, through the time series selector the editor names.
async fn slo(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let slo = &query["sloQuery"];
    let part = |key: &str| plain(slo[key].as_str().ok_or_else(|| format!("Query has no {key}"))?);
    let project = project(source, slo)?;
    let name = format!(
        "projects/{project}/services/{}/serviceLevelObjectives/{}",
        part("serviceId")?,
        part("sloId")?
    );
    let selector = part("selectorName")?;
    let filter = match selector {
        "select_slo_burn_rate" => format!("{selector}(\"{name}\", \"{}\")", part("lookbackPeriod")?),
        _ => format!("{selector}(\"{name}\")"),
    };
    let aligner = match selector {
        "select_slo_counts" => "ALIGN_SUM",
        _ => "ALIGN_MEAN",
    };
    let mut parameters = aggregation(slo, query, range, aligner);
    parameters.push(("filter", filter));
    let mut frames = list_series(source, secrets, project, parameters).await?;
    let said = |key: &str, id: &str| {
        slo[key]
            .as_str()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| slo[id].as_str().unwrap_or_default())
    };
    let goal = slo["goal"].as_f64().map(|g| g.to_string()).unwrap_or_default();
    let known = [
        ("project", project),
        ("selector", selector),
        ("service", said("serviceName", "serviceId")),
        ("slo", said("sloName", "sloId")),
        ("goal", goal.as_str()),
    ];
    renamed(&mut frames, &query["aliasBy"], &known);
    Ok(frames)
}

/// A Monitoring Query Language query.
async fn mql(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let own = &query["timeSeriesQuery"];
    let mut text = own["query"].as_str().ok_or("Query has no query text")?.to_owned();
    // How far apart the points are, when the panel should not decide.
    if let Some(every) = own["graphPeriod"]
        .as_str()
        .filter(|p| !p.is_empty() && *p != "disabled")
    {
        text = format!("{text} | graph_period {}", plain(every)?);
    }
    if !text.contains("within") {
        let date = |ms: i64| {
            let at = DateTime::from_timestamp_millis(ms).unwrap_or_default();
            at.format("d'%Y/%m/%d %H:%M:%S'").to_string()
        };
        text = format!("{text} | within {}, {}", date(range.from), date(range.to));
    }
    let url = format!("/v3/projects/{}/timeSeries:query", project(source, own)?);
    let bearer = google_token(source, secrets).await?;
    let (client, base) = endpoint(source, MONITORING).await?;
    let request = client
        .post(format!("{base}{url}"))
        .json(&json!({ "query": text }))
        .bearer_auth(bearer);
    let data = http::json(source, secrets, request).await?;
    let keys = |list: &str| -> Vec<String> {
        let all = data["timeSeriesDescriptor"][list].as_array().into_iter().flatten();
        all.map(|d| d["key"].as_str().unwrap_or_default().to_owned()).collect()
    };
    let (label_keys, value_keys) = (keys("labelDescriptors"), keys("pointDescriptors"));
    let mut frames = Vec::new();
    for one in data["timeSeriesData"].as_array().into_iter().flatten() {
        let values = one["labelValues"].as_array().into_iter().flatten();
        let labels: Labels = label_keys
            .iter()
            .zip(values)
            .map(|(key, v)| (key.clone(), v["stringValue"].as_str().unwrap_or_default().to_owned()))
            .collect();
        // The newest point comes first, each with one value per column.
        for (i, column) in value_keys.iter().enumerate() {
            let points = one["pointData"].as_array().into_iter().flatten().rev();
            let (times, values) = points
                .map(|p| (millis(&p["timeInterval"]["endTime"]), number(&p["values"][i])))
                .unzip();
            let name = format!("{column} {}", http::label_text(&labels));
            frames.push(series(name, labels.clone(), times, values));
        }
    }
    renamed(&mut frames, &query["aliasBy"], &[]);
    Ok(frames)
}

/// A typed value of the monitoring API.
fn number(value: &Value) -> Option<f64> {
    value["doubleValue"]
        .as_f64()
        .or_else(|| value["int64Value"].as_str()?.parse().ok())
        .or_else(|| value["boolValue"].as_bool().map(f64::from))
        .or_else(|| value["distributionValue"]["mean"].as_f64())
}

async fn list_series(
    source: &DataSource,
    secrets: &Secrets,
    project: &str,
    parameters: Vec<(&'static str, String)>,
) -> Outcome {
    let url = format!("/v3/projects/{project}/timeSeries");
    let bearer = google_token(source, secrets).await?;
    let (client, base) = endpoint(source, MONITORING).await?;
    let mut frames = Vec::new();
    let mut page = String::new();
    for _ in 0..10 {
        let mut request = client
            .get(format!("{base}{url}"))
            .query(&parameters)
            .bearer_auth(&bearer);
        if !page.is_empty() {
            request = request.query(&[("pageToken", &page)]);
        }
        let data = http::json(source, secrets, request).await?;
        for one in data["timeSeries"].as_array().into_iter().flatten() {
            let kind = one["metric"]["type"].as_str().unwrap_or_default();
            let mut labels = Labels::new();
            for (prefix, group) in [("metric.label.", "metric"), ("resource.label.", "resource")] {
                for (name, value) in one[group]["labels"].as_object().into_iter().flatten() {
                    let value = value.as_str().unwrap_or_default().to_owned();
                    labels.insert(format!("{prefix}{name}"), value);
                }
            }
            // The newest point comes first.
            let points = one["points"].as_array().into_iter().flatten().rev();
            let (times, values) = points
                .map(|point| (millis(&point["interval"]["endTime"]), number(&point["value"])))
                .unzip();
            let name = format!("{kind} {}", http::label_text(&labels));
            frames.push(series(name, labels, times, values));
        }
        match data["nextPageToken"].as_str() {
            Some(next) if !next.is_empty() => page = next.to_owned(),
            _ => break,
        }
    }
    Ok(frames)
}

/// Dashboards from before `timeSeriesList` keep one `metricQuery`, with its own editor mode.
fn modern(query: &Value) -> Option<Value> {
    let old = query["metricQuery"].as_object()?;
    if !query["timeSeriesList"].is_null() || !query["timeSeriesQuery"].is_null() {
        return None;
    }
    let mut out = query.clone();
    out["aliasBy"] = old.get("aliasBy").cloned().unwrap_or_default();
    let written = old.get("editorMode").is_some_and(|mode| mode == "mql");
    if written {
        out["queryType"] = json!("timeSeriesQuery");
        out["timeSeriesQuery"] = json!(old);
    } else {
        let mut list = old.clone();
        let mut filters = vec![json!("metric.type"), json!("="), json!(old.get("metricType"))];
        if let Some(more) = old.get("filters").and_then(Value::as_array).filter(|f| !f.is_empty()) {
            filters.push(json!("AND"));
            filters.extend(more.iter().cloned());
        }
        list.insert("filters".into(), Value::Array(filters));
        out["queryType"] = json!("timeSeriesList");
        out["timeSeriesList"] = Value::Object(list);
    }
    Some(out)
}

pub async fn google(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let converted = modern(query);
    let query = converted.as_ref().unwrap_or(query);
    match query["queryType"].as_str() {
        None | Some("timeSeriesList" | "annotation") => time_series(source, secrets, query, range).await,
        Some("slo") => slo(source, secrets, query, range).await,
        Some("Variable") => lookup::google(source, secrets, query, range).await,
        Some("timeSeriesQuery") => mql(source, secrets, query, range).await,
        // The PromQL API of a project speaks the Prometheus protocol.
        Some("promQL") => {
            let own = &query["promQLQuery"];
            let bearer = google_token(source, secrets).await?;
            let (_, base) = endpoint(source, MONITORING).await?;
            let mut prometheus = source.clone();
            prometheus.url = format!(
                "{base}/v1/projects/{}/location/global/prometheus",
                project(source, own)?
            );
            prometheus.basic_auth = false;
            prometheus.json_data = json!({ "httpHeaderName1": "Authorization" });
            let secrets = Secrets::from([("httpHeaderValue1".to_owned(), format!("Bearer {bearer}"))]);
            // The query's own step, such as 30s, over the one of the panel.
            let step = own["step"].as_str().and_then(duration).map(|d| d.as_millis() as u64);
            let inner = json!({
                "expr": own["expr"],
                "intervalMs": step.map_or_else(|| query["intervalMs"].clone(), |ms| json!(ms)),
                "maxDataPoints": query["maxDataPoints"],
            });
            http::prometheus(&prometheus, &secrets, &inner, range).await
        }
        Some(other) => Err(format!("{other} queries are not supported yet")),
    }
}

pub async fn google_health(source: &DataSource, secrets: &Secrets) -> Result<(), String> {
    let project = project(source, &Value::Null)?;
    let bearer = google_token(source, secrets).await?;
    let (client, base) = endpoint(source, MONITORING).await?;
    let request = client
        .get(format!("{base}/v3/projects/{project}/metricDescriptors"))
        .query(&[("pageSize", "1")])
        .bearer_auth(bearer);
    http::json(source, secrets, request).await.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example of the AWS Signature Version 4 documentation.
    #[test]
    fn signature_matches_the_published_example() {
        let header = sigv4(
            ("AKIDEXAMPLE", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"),
            ("us-east-1", "iam"),
            "20150830T123600Z",
            ("GET", "/", "Action=ListUsers&Version=2010-05-08"),
            &[
                ("content-type", "application/x-www-form-urlencoded; charset=utf-8"),
                ("host", "iam.amazonaws.com"),
                ("x-amz-date", "20150830T123600Z"),
            ],
            b"",
        );
        assert!(
            header.ends_with("Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"),
            "{header}"
        );
    }

    #[tokio::test]
    async fn managed_identity_asks_the_endpoint_of_the_environment() {
        let app = axum::Router::new().fallback(|uri: axum::http::Uri, headers: axum::http::HeaderMap| async move {
            let token = format!(
                "{} {:?}",
                uri.query().unwrap_or_default(),
                headers.get("x-identity-header")
            );
            axum::Json(json!({ "access_token": token }))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let env = |name: &str| match name {
            "IDENTITY_ENDPOINT" => Some(url.clone()),
            "IDENTITY_HEADER" => Some("h".to_owned()),
            _ => None,
        };
        let token = managed_identity(&env, "https://management.azure.com", "c1")
            .await
            .unwrap();
        assert!(
            token.contains("client_id=c1") && token.contains("resource=https"),
            "{token}"
        );
        assert!(token.ends_with("Some(\"h\")"), "{token}");
    }

    #[tokio::test]
    async fn the_machine_token_comes_from_the_metadata_server() {
        let app = axum::Router::new().fallback(|headers: axum::http::HeaderMap| async move {
            let flavor = headers.get("metadata-flavor").and_then(|v| v.to_str().ok());
            axum::Json(json!({ "access_token": flavor }))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let token = machine_token(&|_| Some(host.clone())).await;
        assert_eq!(token, Ok("Google".to_owned()));
    }

    #[test]
    fn names_cannot_change_a_host_or_path() {
        for bad in ["", "eu-west-1.evil.test/", "a/b", "..", "x?y"] {
            assert!(plain(bad).is_err(), "{bad}");
        }
        assert_eq!(plain("eu-west-1"), Ok("eu-west-1"));
    }
}

#[cfg(test)]
mod setting_tests {
    use super::*;

    #[test]
    fn a_universe_domain_renames_google_hosts_and_nothing_else() {
        let own = |domain: &str| DataSource::with_settings("stackdriver", json!({ "universeDomain": domain }));
        assert_eq!(
            universe(&own("example.cloud"), MONITORING),
            "https://monitoring.example.cloud"
        );
        assert_eq!(universe(&own("evil.test/x"), MONITORING), MONITORING);
    }

    #[test]
    fn provisioned_azure_credentials_win_over_the_single_settings() {
        let source = DataSource::with_settings(
            "prometheus",
            json!({ "azureCredentials": { "azureCloud": "AzureChinaCloud", "tenantId": "t", "clientId": "c" } }),
        );
        let secrets = Secrets::from([("azureClientSecret".to_owned(), "s".to_owned())]);
        let app = azure_app(&source, &secrets).unwrap();
        assert_eq!(
            (app.cloud, app.tenant, app.client, app.secret),
            (Some("AzureChinaCloud"), "t", "c", "s")
        );
    }
}
