//! The lists that template variables of the cloud sources are filled from.
//!
//! A variable query is the JSON of an ordinary query: `queryMode` or `queryType` `Variable` and a
//! `lookup`. The answer is one frame with `__text` and `__value`.

use serde_json::{Value, json};

use super::{
    DataSource, Secrets, cloud, http, limits,
    query::{Outcome, Range},
};
use crate::frame::{Field, Frame, Values};

/// Pages read of one Azure or Google list.
const MAX_PAGES: usize = 20;

const AWS_REGIONS: &[&str] = &[
    "af-south-1",
    "ap-east-1",
    "ap-northeast-1",
    "ap-northeast-2",
    "ap-northeast-3",
    "ap-south-1",
    "ap-south-2",
    "ap-southeast-1",
    "ap-southeast-2",
    "ap-southeast-3",
    "ap-southeast-4",
    "ca-central-1",
    "ca-west-1",
    "eu-central-1",
    "eu-central-2",
    "eu-north-1",
    "eu-south-1",
    "eu-south-2",
    "eu-west-1",
    "eu-west-2",
    "eu-west-3",
    "il-central-1",
    "me-central-1",
    "me-south-1",
    "sa-east-1",
    "us-east-1",
    "us-east-2",
    "us-west-1",
    "us-west-2",
];

/// Text and value of each entry, without repeats and in order.
fn frame(mut found: Vec<(String, String)>, cut: bool) -> Vec<Frame> {
    found.sort();
    found.dedup();
    let (texts, values): (Vec<_>, Vec<_>) = found.into_iter().map(|(t, v)| (Some(t), Some(v))).unzip();
    let mut frame = Frame::new(
        "Variable",
        vec![
            Field::new("__text", Values::Text(texts)),
            Field::new("__value", Values::Text(values)),
        ],
    );
    if cut {
        frame.notice = Some("The list is cut short, narrow the lookup".into());
    }
    vec![frame]
}

fn same(value: &str) -> (String, String) {
    (value.to_owned(), value.to_owned())
}

fn text<'a>(query: &'a Value, key: &str) -> Result<&'a str, String> {
    query[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("Query has no {key}"))
}

pub async fn cloudwatch(source: &DataSource, secrets: &Secrets, query: &Value) -> Outcome {
    let lookup = text(query, "lookup")?;
    if lookup == "regions" {
        return Ok(frame(AWS_REGIONS.iter().copied().map(same).collect(), false));
    }
    if lookup == "statistics" {
        let all = [
            "Average",
            "Maximum",
            "Minimum",
            "Sum",
            "SampleCount",
            "p90",
            "p95",
            "p99",
        ];
        return Ok(frame(all.into_iter().map(same).collect(), false));
    }
    if lookup == "logGroups" || lookup == "accounts" {
        return cloud::cloudwatch_listed(source, secrets, query, lookup)
            .await
            .map(|(found, cut)| frame(found, cut));
    }
    if matches!(lookup, "ec2InstanceAttribute" | "ebsVolumeIDs" | "resourceARNs") {
        let found = match lookup {
            "resourceARNs" => cloud::cloudwatch_resources(source, secrets, query).await?,
            _ => cloud::cloudwatch_ec2(source, secrets, query, lookup).await?,
        };
        return Ok(frame(found.iter().map(|v| same(v)).collect(), false));
    }
    // Everything else is read off the list of metrics.
    let mut body = json!({});
    if lookup != "namespaces" {
        body["Namespace"] = json!(text(query, "namespace")?);
    }
    if let Some(metric) = query["metricName"].as_str().filter(|v| !v.is_empty()) {
        body["MetricName"] = json!(metric);
    }
    let filters: Vec<Value> = query["dimensions"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| match value.as_str() {
            Some(value) if value != "*" => json!({ "Name": name, "Value": value }),
            _ => json!({ "Name": name }),
        })
        .collect();
    if !filters.is_empty() {
        body["Dimensions"] = json!(filters);
    }
    let key = match lookup {
        "dimensionValues" => text(query, "dimensionKey")?,
        "namespaces" | "metrics" | "dimensionKeys" => "",
        other => return Err(format!("Unknown lookup '{other}'")),
    };
    let region = query["region"].as_str().unwrap_or_default();
    let mut found = Vec::new();
    // Namespaces of the source's own metrics, listed before any metric has arrived.
    if lookup == "namespaces" {
        let own = source.json_data["customMetricsNamespaces"].as_str().unwrap_or_default();
        found.extend(own.split(',').map(str::trim).filter(|name| !name.is_empty()).map(same));
    }
    let mut pages = limits().aws_list_metrics_pages;
    loop {
        let data = cloud::metrics_call(source, secrets, region, "ListMetrics", &body).await?;
        for metric in data["Metrics"].as_array().into_iter().flatten() {
            let dimensions = metric["Dimensions"].as_array().into_iter().flatten();
            match lookup {
                "namespaces" => found.extend(metric["Namespace"].as_str().map(same)),
                "metrics" => found.extend(metric["MetricName"].as_str().map(same)),
                "dimensionKeys" => found.extend(dimensions.filter_map(|d| d["Name"].as_str()).map(same)),
                _ => found.extend(
                    dimensions
                        .filter(|d| d["Name"] == key)
                        .filter_map(|d| d["Value"].as_str())
                        .map(same),
                ),
            }
        }
        pages -= 1;
        if data["NextToken"].is_null() || pages == 0 {
            return Ok(frame(found, !data["NextToken"].is_null()));
        }
        body["NextToken"] = data["NextToken"].clone();
    }
}

pub async fn azure(source: &DataSource, secrets: &Secrets, query: &Value) -> Outcome {
    let lookup = text(query, "lookup")?;
    let subscription = || {
        let own = query["subscription"].as_str().filter(|v| !v.is_empty());
        let name = own.or_else(|| source.json_data["subscriptionId"].as_str());
        cloud::plain(name.ok_or("Query has no subscription")?)
    };
    let resource = || {
        let id = text(query, "resourceUri")?;
        let valid = id.starts_with("/subscriptions/") && !id.contains(['?', '#', '%', '\\']) && !id.contains("..");
        valid
            .then_some(id)
            .ok_or_else(|| "A resource id is not valid".to_owned())
    };
    let (path, version) = match lookup {
        "subscriptions" => ("/subscriptions".to_owned(), "2022-12-01"),
        "resourceGroups" => (
            format!("/subscriptions/{}/resourcegroups", subscription()?),
            "2021-04-01",
        ),
        "namespaces" | "resources" => {
            let group = match query["resourceGroup"].as_str().filter(|v| !v.is_empty()) {
                Some(group) => format!("/resourceGroups/{}", cloud::plain(group)?),
                None => String::new(),
            };
            (
                format!("/subscriptions/{}{group}/resources", subscription()?),
                "2021-04-01",
            )
        }
        "regions" => (format!("/subscriptions/{}/locations", subscription()?), "2022-12-01"),
        "workspaces" => (
            format!(
                "/subscriptions/{}/providers/Microsoft.OperationalInsights/workspaces",
                subscription()?
            ),
            "2021-06-01",
        ),
        "metricNamespaces" => (
            format!("{}/providers/microsoft.insights/metricNamespaces", resource()?),
            "2017-12-01-preview",
        ),
        "metricNames" => (
            format!("{}/providers/microsoft.insights/metricDefinitions", resource()?),
            "2018-01-01",
        ),
        other => return Err(format!("Unknown lookup '{other}'")),
    };
    let (client, base, bearer) = cloud::azure_management(source, secrets).await?;
    let mut url = format!("{base}{path}?api-version={version}");
    if let Some(namespace) = query["metricNamespace"].as_str().filter(|v| !v.is_empty()) {
        let namespace = cloud::plain(&namespace.replace('/', ":"))?.replace(':', "/");
        match lookup {
            "resources" => url.push_str(&format!("&$filter=resourceType eq '{namespace}'")),
            "metricNames" => url.push_str(&format!("&metricnamespace={namespace}")),
            _ => {}
        }
    }
    let mut found = Vec::new();
    for _ in 0..MAX_PAGES {
        let data = http::json(source, secrets, client.get(&url).bearer_auth(&bearer)).await?;
        for one in data["value"].as_array().into_iter().flatten() {
            let entry = |text: &Value, value: &Value| Some((text.as_str()?.to_owned(), value.as_str()?.to_owned()));
            found.extend(match lookup {
                "subscriptions" => entry(&one["displayName"], &one["subscriptionId"]),
                "regions" => entry(&one["displayName"], &one["name"]),
                "namespaces" => entry(&one["type"], &one["type"]),
                "workspaces" => entry(&one["name"], &one["properties"]["customerId"]),
                "metricNamespaces" => entry(
                    &one["properties"]["metricNamespaceName"],
                    &one["properties"]["metricNamespaceName"],
                ),
                "metricNames" => entry(&one["name"]["value"], &one["name"]["value"]),
                _ => entry(&one["name"], &one["name"]),
            });
        }
        match data["nextLink"].as_str() {
            // The token only goes to where the first page came from.
            Some(next) if next.starts_with(&format!("{base}/")) => url = next.to_owned(),
            Some(_) => return Ok(frame(found, true)),
            None => return Ok(frame(found, false)),
        }
    }
    Ok(frame(found, true))
}

const ALIGNERS: [&str; 19] = [
    "ALIGN_NONE",
    "ALIGN_DELTA",
    "ALIGN_RATE",
    "ALIGN_INTERPOLATE",
    "ALIGN_NEXT_OLDER",
    "ALIGN_MIN",
    "ALIGN_MAX",
    "ALIGN_MEAN",
    "ALIGN_COUNT",
    "ALIGN_SUM",
    "ALIGN_STDDEV",
    "ALIGN_COUNT_TRUE",
    "ALIGN_COUNT_FALSE",
    "ALIGN_FRACTION_TRUE",
    "ALIGN_PERCENTILE_99",
    "ALIGN_PERCENTILE_95",
    "ALIGN_PERCENTILE_50",
    "ALIGN_PERCENTILE_05",
    "ALIGN_PERCENT_CHANGE",
];

const REDUCERS: [&str; 13] = [
    "REDUCE_NONE",
    "REDUCE_MEAN",
    "REDUCE_MIN",
    "REDUCE_MAX",
    "REDUCE_SUM",
    "REDUCE_STDDEV",
    "REDUCE_COUNT",
    "REDUCE_COUNT_TRUE",
    "REDUCE_COUNT_FALSE",
    "REDUCE_FRACTION_TRUE",
    "REDUCE_PERCENTILE_99",
    "REDUCE_PERCENTILE_95",
    "REDUCE_PERCENTILE_50",
];

pub async fn google(source: &DataSource, secrets: &Secrets, query: &Value, range: Range) -> Outcome {
    let lookup = match text(query, "lookup")? {
        "slo" => "slos",
        "sloServices" => "services",
        other => other,
    };
    // Lists that the API has no call for.
    let fixed: &[&str] = match lookup {
        "aligners" => &ALIGNERS,
        "aggregations" => &REDUCERS,
        "alignmentPeriods" => &["cloud-monitoring-auto", "+60s", "+300s", "+3600s", "+86400s"],
        "selectors" => &[
            "select_slo_health",
            "select_slo_compliance",
            "select_slo_budget_fraction",
            "select_slo_burn_rate",
            "select_slo_counts",
        ],
        _ => &[],
    };
    if !fixed.is_empty() {
        return Ok(frame(fixed.iter().copied().map(same).collect(), false));
    }
    if lookup == "defaultProject" {
        return Ok(frame(vec![same(cloud::project(source, &Value::Null)?)], false));
    }
    let project = || cloud::project(source, query);
    let (host, path, list) = match lookup {
        "projects" => (
            "https://cloudresourcemanager.googleapis.com",
            "/v1/projects".to_owned(),
            "projects",
        ),
        "metricTypes" => (
            cloud::MONITORING,
            format!("/v3/projects/{}/metricDescriptors", project()?),
            "metricDescriptors",
        ),
        "labelKeys" | "labelValues" => (
            cloud::MONITORING,
            format!("/v3/projects/{}/timeSeries", project()?),
            "timeSeries",
        ),
        "resourceTypes" => (
            cloud::MONITORING,
            format!("/v3/projects/{}/monitoredResourceDescriptors", project()?),
            "resourceDescriptors",
        ),
        "services" => (
            cloud::MONITORING,
            format!("/v3/projects/{}/services", project()?),
            "services",
        ),
        "slos" => {
            let service = cloud::plain(text(query, "serviceId")?)?;
            let path = format!("/v3/projects/{}/services/{service}/serviceLevelObjectives", project()?);
            (cloud::MONITORING, path, "serviceLevelObjectives")
        }
        other => return Err(format!("Unknown lookup '{other}'")),
    };
    let mut parameters = Vec::new();
    if list == "timeSeries" {
        let kind = text(query, "metricType")?.replace('\\', "\\\\").replace('"', "\\\"");
        parameters = vec![
            ("filter", format!("metric.type=\"{kind}\"")),
            ("view", "HEADERS".to_owned()),
            ("interval.startTime", cloud::rfc3339(range.from)),
            ("interval.endTime", cloud::rfc3339(range.to)),
        ];
    }
    let key = match lookup {
        "labelValues" => text(query, "labelKey")?,
        _ => "",
    };
    let bearer = cloud::google_token(source, secrets).await?;
    let (client, base) = cloud::endpoint(source, host).await?;
    let mut found = Vec::new();
    let mut page = String::new();
    for _ in 0..MAX_PAGES {
        let mut request = client
            .get(format!("{base}{path}"))
            .query(&parameters)
            .bearer_auth(&bearer);
        if !page.is_empty() {
            request = request.query(&[("pageToken", &page)]);
        }
        let data = http::json(source, secrets, request).await?;
        for one in data[list].as_array().into_iter().flatten() {
            let last = |name: &str| one[name].as_str().and_then(|n| n.rsplit('/').next()).map(str::to_owned);
            let titled = |value: Option<String>, title: &str| {
                value.map(|value| (one[title].as_str().unwrap_or(&value).to_owned(), value))
            };
            match lookup {
                "projects" => found.extend(titled(one["projectId"].as_str().map(str::to_owned), "name")),
                "metricTypes" => found.extend(titled(one["type"].as_str().map(str::to_owned), "displayName")),
                "resourceTypes" => found.extend(titled(one["type"].as_str().map(str::to_owned), "displayName")),
                "services" | "slos" => found.extend(titled(last("name"), "displayName")),
                _ => {
                    for (prefix, group) in [("metric.label.", "metric"), ("resource.label.", "resource")] {
                        for (name, value) in one[group]["labels"].as_object().into_iter().flatten() {
                            let name = format!("{prefix}{name}");
                            if lookup == "labelKeys" {
                                found.push(same(&name));
                            } else if name == key {
                                found.extend(value.as_str().map(same));
                            }
                        }
                    }
                }
            }
        }
        match data["nextPageToken"].as_str() {
            Some(next) if !next.is_empty() => page = next.to_owned(),
            _ => return Ok(frame(found, false)),
        }
    }
    Ok(frame(found, true))
}
