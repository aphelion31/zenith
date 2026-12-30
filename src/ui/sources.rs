//! Data source pages: the list, one source's settings and the correlations between sources.
//! Dependencies: data and data::correlations (API handlers).
//! Main functions: router. Side effects: Saves through the data source API, a test calls the source.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
    routing::get,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{
    AppState, access,
    data::{self, Key, correlations, lbac},
    error::Error,
    session::Session,
    stars,
};

#[derive(Clone, Copy, PartialEq)]
enum Fields {
    /// An HTTP server.
    Http,
    /// A database server, `ssl` when the TLS mode can be chosen.
    Sql {
        ssl: bool,
    },
    Builtin,
    /// The services of a cloud vendor. The URL is only for a private endpoint or an emulator.
    Cloud,
}

/// (type, name, what it reads, settings)
const TYPES: [(&str, &str, &str, Fields); 19] = [
    (
        "prometheus",
        "Prometheus",
        "Metrics over time, asked in PromQL.",
        Fields::Http,
    ),
    ("loki", "Loki", "Log lines, asked in LogQL.", Fields::Http),
    (
        "influxdb",
        "InfluxDB",
        "Time series, asked in InfluxQL, Flux or SQL.",
        Fields::Http,
    ),
    (
        "elasticsearch",
        "Elasticsearch",
        "Documents and logs in a search index.",
        Fields::Http,
    ),
    (
        "graphite",
        "Graphite",
        "Metrics over time, asked by target path.",
        Fields::Http,
    ),
    (
        "opentsdb",
        "OpenTSDB",
        "Metrics over time, asked by metric and tags.",
        Fields::Http,
    ),
    ("tempo", "Tempo", "Traces, searched in TraceQL.", Fields::Http),
    ("jaeger", "Jaeger", "Traces from a Jaeger server.", Fields::Http),
    ("zipkin", "Zipkin", "Traces from a Zipkin server.", Fields::Http),
    (
        "alertmanager",
        "Alertmanager",
        "Firing alerts and silences.",
        Fields::Http,
    ),
    (
        "postgres",
        "PostgreSQL",
        "Rows from a database, asked in SQL.",
        Fields::Sql { ssl: true },
    ),
    (
        "mysql",
        "MySQL",
        "Rows from MySQL or MariaDB, asked in SQL.",
        Fields::Sql { ssl: false },
    ),
    (
        "grafana-opensearch-datasource",
        "OpenSearch",
        "Documents and logs in OpenSearch.",
        Fields::Http,
    ),
    (
        "grafana-pyroscope-datasource",
        "Pyroscope",
        "Profiles from a Pyroscope server.",
        Fields::Http,
    ),
    ("parca", "Parca", "Profiles from a Parca server.", Fields::Http),
    (
        "cloudwatch",
        "CloudWatch",
        "Metrics and logs of Amazon Web Services.",
        Fields::Cloud,
    ),
    (
        "grafana-azure-monitor-datasource",
        "Azure Monitor",
        "Metrics, logs and resources of Microsoft Azure.",
        Fields::Cloud,
    ),
    (
        "stackdriver",
        "Google Cloud Monitoring",
        "Metrics of Google Cloud.",
        Fields::Cloud,
    ),
    (
        "testdata",
        "Test data",
        "Made-up numbers, to try dashboards without a server.",
        Fields::Builtin,
    ),
];

/// Where one extra setting of a source is stored, and how the form asks for it.
#[derive(Clone, Copy, PartialEq)]
enum Store {
    /// In `jsonData`.
    Setting,
    /// In `jsonData`, one of these values. The first is what an unset source does.
    Choice(&'static [(&'static str, &'static str)]),
    /// In `jsonData` as true or false, a tick box. `a.b` is `b` inside the object `a`.
    Flag,
    /// Encrypted, never sent back.
    Secret,
    /// A secret of several lines.
    SecretText,
    /// The `user` of the source.
    User,
    /// In `jsonData` as a list of `{ key, value }`, typed `key=value, key`.
    Tags,
    /// In `jsonData` as a list of objects with these settings.
    Table(&'static [Setup]),
}

type Setup = (&'static str, &'static str, Store);

const AWS_PROVIDERS: &[(&str, &str)] = &[
    ("keys", "Access and secret key"),
    ("default", "The default credentials of this server"),
    ("credentials", "A profile of the credentials file of this server"),
    ("ec2_iam_role", "The role of the machine"),
];

const PROXIES: &[(&str, &str)] = &[
    ("", "None"),
    ("env", "The one of this server"),
    ("url", "The address below"),
];

const AZURE_SIGN_IN: &[(&str, &str)] = &[
    ("clientsecret", "Client secret"),
    ("clientcertificate", "Client certificate"),
    ("msi", "Managed identity of this server"),
    ("workloadidentity", "Workload identity of this server"),
];

const GOOGLE_SIGN_IN: &[(&str, &str)] = &[("jwt", "Service account key"), ("gce", "The account of the machine")];

const SEARCH: &[Setup] = {
    use Store::{Choice, Flag, Secret, Setting};
    &[
        ("index", "Index name or pattern, such as logs-*", Setting),
        ("logMessageField", "Field that holds the log line", Setting),
        ("logLevelField", "Field that holds the log level", Setting),
        (
            "maxConcurrentShardRequests",
            "Shard requests at once, per search",
            Setting,
        ),
        (
            "serverName",
            "Name the server certificate is issued for, if not the address",
            Setting,
        ),
        ("timeField", "Time field, @timestamp when empty", Setting),
        ("apiKey", "API key, instead of a user and password", Secret),
        (
            "sigV4Auth",
            "Sign requests with AWS SigV4, if the server allows it",
            Flag,
        ),
        ("sigV4AuthType", "SigV4: sign in with", Choice(AWS_PROVIDERS)),
        ("sigV4Region", "SigV4: region", Setting),
        ("sigV4Service", "SigV4: service, es when empty", Setting),
        ("sigV4Profile", "SigV4: credentials profile", Setting),
        ("sigV4AssumeRoleArn", "SigV4: role to assume", Setting),
        ("sigV4ExternalId", "SigV4: external id of the role", Setting),
        ("sigV4AccessKey", "SigV4: access key", Secret),
        ("sigV4SecretKey", "SigV4: secret key", Secret),
    ]
};

const HTTP_MODES: &[(&str, &str)] = &[("POST", "POST"), ("GET", "GET")];

const CACHE_LEVELS: &[(&str, &str)] = &[
    ("", "As the cache page says"),
    ("Low", "One minute"),
    ("Medium", "Ten minutes"),
    ("High", "One hour"),
    ("None", "Not kept"),
];

const TSDB_VERSIONS: &[(&str, &str)] = &[("3", "2.3 or newer"), ("2", "2.2"), ("1", "2.1 or older")];

const TSDB_RESOLUTIONS: &[(&str, &str)] = &[("1", "Seconds"), ("2", "Milliseconds")];

const CUSTOM: Setup = (
    "customQueryParameters",
    "Extra query parameters, such as partial_response=true",
    Store::Setting,
);

const SERVER_NAME: Setup = (
    "serverName",
    "Name the server certificate is issued for, if not the address",
    Store::Setting,
);

fn extras(kind: &str) -> &'static [Setup] {
    use Store::{Choice, Flag, Secret, SecretText, Setting, User};
    match kind {
        "prometheus" => &[
            ("timeInterval", "Scrape interval, such as 15s", Setting),
            (
                "incrementalQuerying",
                "Keep the points of a moving time range and ask only for the new ones",
                Flag,
            ),
            (
                "incrementalQueryOverlapWindow",
                "How much of the kept points to ask for again, 10m when empty",
                Setting,
            ),
            ("httpMode", "Send queries with", Choice(HTTP_MODES)),
            CUSTOM,
            SERVER_NAME,
            (
                "cacheLevel",
                "Keep label lookups, when caching is on",
                Choice(CACHE_LEVELS),
            ),
            ("cloudName", "Azure cloud, the public one when empty", Setting),
            ("tenantId", "Azure tenant", Setting),
            ("clientId", "Azure application (client) id", Setting),
            ("clientSecret", "Azure client secret", Secret),
            (
                "azureEndpointResourceId",
                "Azure audience, when not the usual one",
                Setting,
            ),
            (
                "exemplarTraceIdDestinations.0.name",
                "Exemplars: label that holds the trace id",
                Setting,
            ),
            (
                "exemplarTraceIdDestinations.0.datasourceUid",
                "Exemplars: uid of the trace source",
                Setting,
            ),
            (
                "exemplarTraceIdDestinations.0.url",
                "Exemplars: or an address, ${__value.raw} is the id",
                Setting,
            ),
        ],
        "influxdb" => &[
            (
                "version",
                "Query language",
                Choice(&[("InfluxQL", "InfluxQL"), ("Flux", "Flux"), ("SQL", "SQL")]),
            ),
            ("dbName", "Database, for InfluxQL and SQL", Setting),
            (
                "product",
                "Product, such as InfluxDB Cloud Serverless, for SQL over FlightSQL",
                Setting,
            ),
            ("user", "User, for InfluxDB 1", User),
            ("password", "Password, for InfluxDB 1", Secret),
            ("organization", "Organization, for Flux", Setting),
            ("defaultBucket", "Bucket, for Flux", Setting),
            ("token", "Token, for InfluxDB 2 and 3", Secret),
            ("insecureGrpc", "Connect to FlightSQL without TLS", Flag),
            ("maxSeries", "Most series or tables shown", Setting),
            SERVER_NAME,
        ],
        "elasticsearch" | "grafana-opensearch-datasource" => SEARCH,
        "loki" => &[
            CUSTOM,
            SERVER_NAME,
            (
                "splitDuration",
                "Ask long ranges in parts this long, such as 1d",
                Setting,
            ),
            ("shardSplitting", "Ask large queries one stream shard at a time", Flag),
            (
                "logsDataplane",
                "Answer the query API in the log data plane shape",
                Flag,
            ),
        ],
        "alertmanager" => &[(
            "implementation",
            "Kind of Alertmanager",
            Choice(&[("", "Prometheus"), ("mimir", "Mimir"), ("cortex", "Cortex")]),
        )],
        "graphite" => &[CUSTOM, SERVER_NAME],
        "opentsdb" => &[
            ("tsdbVersion", "Server version", Choice(TSDB_VERSIONS)),
            ("tsdbResolution", "Time resolution", Choice(TSDB_RESOLUTIONS)),
            SERVER_NAME,
        ],
        "grafana-pyroscope-datasource" => &[("minStep", "Shortest step, such as 15s", Setting), SERVER_NAME],
        "jaeger" | "zipkin" | "parca" => &[SERVER_NAME],
        "postgres" => &[
            ("timescaledb", "The database has TimescaleDB", Flag),
            ("maxOpenConns", "Most connections at once", Setting),
            ("connectionTimeout", "Seconds to wait for a connection", Setting),
            ("tlsCACert", "Certificate authority, PEM", SecretText),
            ("tlsClientCert", "Client certificate, PEM", SecretText),
            ("tlsClientKey", "Client key, PEM", SecretText),
        ],
        "mysql" => &[
            ("maxOpenConns", "Most connections at once", Setting),
            ("connectionTimeout", "Seconds to wait for a connection", Setting),
        ],
        "tempo" => &[
            SERVER_NAME,
            (
                "streamingEnabled.search",
                "Show a search in explore while it still runs",
                Flag,
            ),
            (
                "serviceMap.datasourceUid",
                "Service graph: uid of the Prometheus source",
                Setting,
            ),
        ],
        "cloudwatch" => &[
            ("authType", "Sign in with", Choice(AWS_PROVIDERS)),
            ("defaultRegion", "Default region, such as eu-west-1", Setting),
            ("accessKey", "Access key", Secret),
            ("secretKey", "Secret key", Secret),
            ("sessionToken", "Session token, for temporary keys", Secret),
            ("profile", "Credentials profile", Setting),
            ("assumeRoleArn", "Role to assume", Setting),
            ("externalId", "External id of the role", Setting),
            (
                "customMetricsNamespaces",
                "Namespaces of your own metrics, separated by commas",
                Setting,
            ),
            ("proxyType", "HTTP proxy", Choice(PROXIES)),
            ("proxyUrl", "Proxy address", Setting),
            ("proxyUsername", "Proxy user", Setting),
            ("proxyPassword", "Proxy password", Secret),
        ],
        "grafana-azure-monitor-datasource" => &[
            ("azureAuthType", "Sign in with", Choice(AZURE_SIGN_IN)),
            (
                "cloudName",
                "Cloud, such as AzureChinaCloud, empty for the server's",
                Setting,
            ),
            ("tenantId", "Directory (tenant) id", Setting),
            ("clientId", "Application (client) id", Setting),
            ("clientSecret", "Client secret", Secret),
            ("subscriptionId", "Default subscription id", Setting),
            (
                "certificateFormat",
                "Certificate sign-in: format of the certificate",
                Choice(&[("pem", "PEM"), ("pfx", "PFX")]),
            ),
            (
                "clientCertificate",
                "Certificate sign-in: certificate, PEM, or a PFX file in base64",
                SecretText,
            ),
            ("privateKey", "Certificate sign-in: private key, PEM", SecretText),
            (
                "certificatePassword",
                "Certificate sign-in: password of the PFX file",
                Secret,
            ),
            ("disableGrafanaCache", "Never keep its answers", Flag),
        ],
        "stackdriver" => &[
            ("authenticationType", "Sign in with", Choice(GOOGLE_SIGN_IN)),
            ("defaultProject", "Default project id", Setting),
            ("clientEmail", "Service account email", Setting),
            ("privateKey", "Private key of the service account, PEM", SecretText),
            ("universeDomain", "Universe domain, googleapis.com when empty", Setting),
            ("tokenUri", "Token address, the usual one when empty", Setting),
        ],
        _ => &[],
    }
}

const AROUND: [&str; 2] = [
    "Start looking this far from the start of the span, such as -5m",
    "Stop looking this far from the end of the span, such as 5m",
];

/// Where a trace, the lines of a log or the alerts of a source lead.
const TRACES: &[Setup] = {
    use Store::{Choice, Flag, Setting, Table, Tags};
    const TAGS: &str = "Tags of the span to look for, as tag=label, separated by commas";
    const OWN: &str = "Use the query below instead of the tags";
    const QUERY: &str = "Query, ${__tags} are the tags and ${__span.traceId} the trace";
    &[
        (
            "tracesToLogsV2.datasourceUid",
            "Trace to logs: uid of the source",
            Setting,
        ),
        ("tracesToLogsV2.spanStartTimeShift", AROUND[0], Setting),
        ("tracesToLogsV2.spanEndTimeShift", AROUND[1], Setting),
        ("tracesToLogsV2.tags", TAGS, Tags),
        (
            "tracesToLogsV2.filterByTraceID",
            "Only lines with the id of the trace",
            Flag,
        ),
        (
            "tracesToLogsV2.filterBySpanID",
            "Only lines with the id of the span",
            Flag,
        ),
        ("tracesToLogsV2.customQuery", OWN, Flag),
        ("tracesToLogsV2.query", QUERY, Setting),
        (
            "tracesToMetrics.datasourceUid",
            "Trace to metrics: uid of the source",
            Setting,
        ),
        ("tracesToMetrics.spanStartTimeShift", AROUND[0], Setting),
        ("tracesToMetrics.spanEndTimeShift", AROUND[1], Setting),
        ("tracesToMetrics.tags", TAGS, Tags),
        (
            "tracesToMetrics.queries",
            "Trace to metrics: queries",
            Table(&[("query", QUERY, Setting), ("name", "Link text", Setting)]),
        ),
        (
            "tracesToProfiles.datasourceUid",
            "Trace to profiles: uid of the source",
            Setting,
        ),
        ("tracesToProfiles.spanStartTimeShift", AROUND[0], Setting),
        ("tracesToProfiles.spanEndTimeShift", AROUND[1], Setting),
        ("tracesToProfiles.tags", TAGS, Tags),
        (
            "tracesToProfiles.profileTypeId",
            "Profile type, such as process_cpu:cpu:nanoseconds:cpu:nanoseconds",
            Setting,
        ),
        ("tracesToProfiles.customQuery", OWN, Flag),
        ("tracesToProfiles.query", QUERY, Setting),
        (
            "spanBar.type",
            "Beside the name of a span",
            Choice(&[
                ("Duration", "How long it took"),
                ("None", "Nothing"),
                ("Tag", "The tag below"),
            ]),
        ),
        ("spanBar.tag", "Tag beside the name of a span", Setting),
    ]
};

const ALERTS: Setup = (
    "alertmanagerUid",
    "Uid of the Alertmanager that gets its alerts",
    Store::Setting,
);

/// The settings about where the results of a source lead, after its own.
fn leads(kind: &str) -> &'static [&'static [Setup]] {
    use Store::{Choice, Flag, Setting, Table};
    match kind {
        "prometheus" => &[&[ALERTS]],
        "loki" => &[&[
            ALERTS,
            (
                "derivedFields",
                "Fields read out of a line",
                Table(&[
                    ("name", "Name of the field", Setting),
                    (
                        "matcherType",
                        "Found in",
                        Choice(&[("regex", "The line"), ("label", "A label")]),
                    ),
                    (
                        "matcherRegex",
                        "Regular expression, such as trace_id=(\\w+), or one for the name of the label",
                        Setting,
                    ),
                    (
                        "datasourceUid",
                        "Uid of the source it opens, empty for a web address",
                        Setting,
                    ),
                    ("url", "Web address or query, ${__value.raw} is the value", Setting),
                    ("urlDisplayLabel", "Link text", Setting),
                    ("targetBlank", "Open in a new tab", Flag),
                ]),
            ),
        ]],
        "zipkin" => &[TRACES],
        "jaeger" => &[
            TRACES,
            &[(
                "traceIdTimeParams.enabled",
                "Look a trace up within the time range",
                Flag,
            )],
        ],
        "tempo" => &[
            TRACES,
            &[
                (
                    "traceQuery.timeShiftEnabled",
                    "Look a trace up within the time range",
                    Flag,
                ),
                (
                    "traceQuery.spanStartTimeShift",
                    "Start this long before the range, 30m when empty",
                    Setting,
                ),
                (
                    "traceQuery.spanEndTimeShift",
                    "Stop this long after the range, 30m when empty",
                    Setting,
                ),
            ],
        ],
        _ => &[],
    }
}

fn boxes(kind: &str) -> impl Iterator<Item = &'static Setup> {
    extras(kind).iter().chain(leads(kind).iter().copied().flatten())
}

/// One extra setting as the form shows it.
struct Extra {
    key: String,
    label: &'static str,
    value: String,
    /// `text`, `secret`, `lines`, `choice`, `flag` or `table`.
    shape: &'static str,
    options: Vec<(String, String)>,
    /// A secret is stored, or the box is ticked.
    on: bool,
    /// The entries of a table and an empty one, each as its boxes.
    rows: Vec<Vec<Extra>>,
}

/// `{ key, value }` objects as `key=value, key`. Older sources store only the keys.
fn tags_text(tags: &Value) -> String {
    let tags = tags.as_array().into_iter().flatten().map(|tag| {
        let key = text(if tag.is_string() { tag } else { &tag["key"] });
        match text(&tag["value"]) {
            value if value.is_empty() => key,
            value => format!("{key}={value}"),
        }
    });
    tags.collect::<Vec<_>>().join(", ")
}

fn extra_of(source: &Value, &(key, label, store): &Setup) -> Extra {
    let json_data = &source["jsonData"];
    let at = json_data.pointer(&format!("/{}", key.replace('.', "/")));
    let mut rows = Vec::new();
    let stored = source["secureJsonFields"][key] == true;
    let mut options: Vec<(String, String)> = Vec::new();
    let (shape, value, on) = match store {
        Store::Setting => ("text", at.map(text).unwrap_or_default(), false),
        Store::Tags => ("text", at.map(tags_text).unwrap_or_default(), false),
        Store::Table(cells) => {
            let stored = at.and_then(Value::as_array).into_iter().flatten().cloned();
            let row = |(i, entry): (usize, Value)| {
                let entry = json!({ "jsonData": entry });
                let mut row: Vec<Extra> = cells.iter().map(|cell| extra_of(&entry, cell)).collect();
                row.iter_mut()
                    .for_each(|cell| cell.key = format!("{key}.{i}.{}", cell.key));
                row
            };
            rows = stored.chain([json!({})]).enumerate().map(row).collect();
            ("table", String::new(), false)
        }
        Store::User => ("text", text(&source["user"]), false),
        Store::Secret => ("secret", String::new(), stored),
        Store::SecretText => ("lines", String::new(), stored),
        Store::Flag => ("flag", String::new(), at == Some(&json!(true))),
        Store::Choice(all) => {
            let value = at.map(text).unwrap_or_default();
            options = all.iter().map(|&(v, l)| (v.to_owned(), l.to_owned())).collect();
            // A value set through the API is kept, not silently replaced by the first choice.
            if !value.is_empty() && !options.iter().any(|o| o.0 == value) {
                options.push((value.clone(), value.clone()));
            }
            ("choice", value, false)
        }
    };
    Extra {
        key: key.to_owned(),
        rows,
        label,
        value,
        shape,
        options,
        on,
    }
}

const SSL_MODES: [(&str, &str); 4] = [
    ("disable", "Off"),
    ("prefer", "Use it when the server offers it"),
    ("require", "Always"),
    ("verify-full", "Always, and check the certificate"),
];

fn type_of(kind: &str) -> (String, Fields) {
    let kind = match kind {
        "grafana-postgresql-datasource" => "postgres",
        "grafana-testdata-datasource" => "testdata",
        "pyroscope" => "grafana-pyroscope-datasource",
        other => other,
    };
    TYPES
        .iter()
        .find(|t| t.0 == kind)
        .map_or_else(|| (kind.to_owned(), Fields::Http), |t| (t.1.to_owned(), t.3))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/sources", get(list))
        .route("/sources/new", get(choose))
        .route("/sources/new/{kind}", get(new_form).post(create))
        .route("/sources/edit/{uid}", get(edit_form).post(edit))
        .route("/sources/correlations", get(links).post(change_links))
        .layer(Extension(Key::from_env()))
}

/// Whether the permissions of the source let this account change it.
async fn may_change(pool: &PgPool, me: &Session, uid: &str) -> Result<bool, Error> {
    Ok(access::source_level(pool, me, uid)
        .await?
        .is_some_and(|level| level >= 2))
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// The sources of the org, as the API lists them.
async fn all(me: &Session, pool: &PgPool, key: &Key) -> Result<Vec<Value>, Error> {
    let Json(found) = data::list(me.clone(), State(pool.clone()), Extension(key.clone())).await?;
    Ok(found.as_array().cloned().unwrap_or_default())
}

// ---- list

#[derive(Template)]
#[template(path = "sources.html")]
struct List {
    shell: Shell,
    sources: Vec<Row>,
    can_edit: bool,
}

struct Row {
    uid: String,
    name: String,
    kind: String,
    url: String,
    default: bool,
    starred: bool,
}

async fn list(
    Extension(base): Extension<Base>,
    Extension(key): Extension<Key>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "sources").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let found = match all(&me, &pool, &key).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let starred = match stars::starred(&pool, &me, "datasource").await {
        Ok(starred) => starred,
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let mut sources: Vec<Row> = found
        .iter()
        .map(|s| Row {
            uid: text(&s["uid"]),
            name: text(&s["name"]),
            kind: type_of(&text(&s["type"])).0,
            url: text(&s["url"]),
            default: s["isDefault"] == true,
            starred: starred.contains(s["uid"].as_str().unwrap_or_default()),
        })
        .collect();
    sources.sort_by_key(|s| !s.starred);
    let can_edit = me.require_editor().is_ok();
    page(
        StatusCode::OK,
        &List {
            shell,
            sources,
            can_edit,
        },
    )
}

#[derive(Template)]
#[template(path = "sources_new.html")]
struct Choose {
    shell: Shell,
    types: Vec<(&'static str, &'static str, &'static str)>,
}

async fn choose(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    let (shell, me) = match open(&base, &pool, me, "sources").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let types = TYPES.iter().map(|t| (t.0, t.1, t.2)).collect();
    page(StatusCode::OK, &Choose { shell, types })
}

// ---- one source

#[derive(Template)]
#[template(path = "sources_edit.html")]
struct Edit {
    /// (jsonData key, label, on)
    toggles: Vec<(&'static str, &'static str, bool)>,
    shell: Shell,
    heading: String,
    kind_name: String,
    action: String,
    uid: String,
    can_edit: bool,
    http: bool,
    cloud: bool,
    sql: bool,
    ssl_field: bool,
    name: String,
    url: String,
    user: String,
    database: String,
    password_set: bool,
    basic_auth: bool,
    basic_user: String,
    basic_password_set: bool,
    /// (number, name, a value is stored)
    headers: Vec<(u32, String, bool)>,
    extras: Vec<Extra>,
    /// Offer the SOCKS proxy.
    socks_ui: bool,
    socks_user: String,
    socks_password_set: bool,
    tls_skip: bool,
    tls_ca: bool,
    tls_ca_set: bool,
    tls_auth: bool,
    tls_key_set: bool,
    sslmode: String,
    ssl_modes: Vec<(String, String)>,
    default: bool,
    version: String,
    saved: bool,
    /// Whether the test passed, and what it said.
    tested: Option<(bool, String)>,
    error: String,
    /// (team id, team name, one selector per line), for who may change the label rules.
    label_rules: Option<Vec<(String, String, String)>>,
}

fn header_numbers(json_data: &Value) -> Vec<u32> {
    let mut numbers: Vec<u32> = json_data
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, _)| key.strip_prefix("httpHeaderName")?.parse().ok())
        .collect();
    numbers.sort_unstable();
    numbers
}

/// The form of a source in the API shape. A new one only has its `type`.
/// Server settings that decide which switches the form has and how they start.
struct Switches {
    manage_alerts: bool,
    record_target: bool,
    socks: bool,
    azure: bool,
}

async fn switches(pool: &PgPool) -> Switches {
    let is_not = async |key: &str| crate::platform::stored(pool, key).await.as_deref() != Some("false");
    let proxied = crate::platform::stored(pool, "secure_socks_datasource_proxy.enabled").await;
    Switches {
        manage_alerts: is_not("datasources.default_manage_alerts_ui_toggle").await,
        record_target: is_not("datasources.default_allow_recording_rules_target_alerts_ui_toggle").await,
        azure: crate::platform::stored(pool, "auth.azure_auth_enabled")
            .await
            .as_deref()
            == Some("true"),
        socks: proxied.as_deref() == Some("true") && is_not("secure_socks_datasource_proxy.show_ui").await,
    }
}

fn form_of(base: &Base, shell: Shell, source: &Value, can_edit: bool, server: &Switches) -> Edit {
    let kind = text(&source["type"]);
    let uid = text(&source["uid"]);
    let (kind_name, fields) = type_of(&kind);
    let set = |name: &str| source["secureJsonFields"][name] == true;
    let json_data = &source["jsonData"];
    let numbers = header_numbers(json_data);
    let mut headers: Vec<(u32, String, bool)> = numbers
        .iter()
        .map(|i| {
            let name = text(&json_data[format!("httpHeaderName{i}")]);
            (*i, name, set(&format!("httpHeaderValue{i}")))
        })
        .collect();
    // One empty row to add another.
    headers.push((numbers.last().map_or(1, |n| n.saturating_add(1)), String::new(), false));
    let sslmode = json_data["sslmode"].as_str().unwrap_or("prefer").to_owned();
    let mut ssl_modes: Vec<(String, String)> = SSL_MODES.map(|(v, l)| (v.to_owned(), l.to_owned())).into();
    // A mode set through the API is kept, not silently replaced by the first choice.
    if !ssl_modes.iter().any(|m| m.0 == sslmode) {
        ssl_modes.push((sslmode.clone(), sslmode.clone()));
    }
    let name = text(&source["name"]);
    let (heading, action) = if uid.is_empty() {
        (format!("Add a {kind_name} source"), format!("/sources/new/{kind}"))
    } else {
        (name.clone(), format!("/sources/edit/{uid}"))
    };
    let mut toggles = Vec::new();
    let mut offer = |key: &'static str, label: &'static str, default: bool| {
        toggles.push((key, label, json_data[key].as_bool().unwrap_or(default)));
    };
    if matches!(kind.as_str(), "prometheus" | "loki") {
        offer(
            "manageAlerts",
            "Show its own alert rules under Alerting",
            server.manage_alerts,
        );
    }
    if kind == "prometheus" {
        offer(
            "allowAsRecordingRulesTarget",
            "Recording rules may write to it",
            server.record_target,
        );
    }
    if server.azure && kind == "prometheus" {
        offer("azureAuth", "Sign in to Azure with the client secret below", false);
    }
    if server.socks && fields != Fields::Builtin {
        offer(
            "enableSecureSocksProxy",
            "Connect through the secure socks proxy",
            false,
        );
    }
    Edit {
        toggles,
        action: base.url(&action),
        shell,
        heading,
        kind_name,
        uid,
        can_edit,
        http: fields == Fields::Http,
        cloud: fields == Fields::Cloud,
        extras: boxes(&kind).map(|setup| extra_of(source, setup)).collect(),
        sql: matches!(fields, Fields::Sql { .. }),
        ssl_field: fields == Fields::Sql { ssl: true },
        name,
        url: text(&source["url"]),
        user: text(&source["user"]),
        database: text(&source["database"]),
        password_set: set("password"),
        basic_auth: source["basicAuth"] == true,
        basic_user: text(&source["basicAuthUser"]),
        basic_password_set: set("basicAuthPassword"),
        headers,
        socks_ui: fields != Fields::Builtin && server.socks,
        socks_user: text(&json_data["secureSocksProxyUsername"]),
        socks_password_set: set("secureSocksProxyPassword"),
        tls_skip: json_data["tlsSkipVerify"] == true,
        tls_ca: json_data["tlsAuthWithCACert"] == true,
        tls_ca_set: set("tlsCACert"),
        tls_auth: json_data["tlsAuth"] == true,
        tls_key_set: set("tlsClientKey"),
        sslmode,
        ssl_modes,
        default: source["isDefault"] == true,
        version: source["version"].as_i64().map(|v| v.to_string()).unwrap_or_default(),
        saved: false,
        tested: None,
        error: String::new(),
        label_rules: None,
    }
}

/// The teams of the org with their label rules, when the source can enforce rules and the account
/// has the Admin permission on it.
async fn team_rules(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    kind: &str,
) -> Result<Option<Vec<(String, String, String)>>, Error> {
    if !lbac::enforceable(kind) || access::source_level(pool, me, uid).await?.unwrap_or(0) < 4 {
        return Ok(None);
    }
    let Json(found) = lbac::read(me.clone(), State(pool.clone()), Path(uid.to_owned())).await?;
    let teams: Vec<(String, String)> =
        sqlx::query_as("SELECT id::text, name FROM team WHERE org_id = $1 ORDER BY lower(name), id")
            .bind(me.org_id)
            .fetch_all(pool)
            .await?;
    let of = |team: &str| {
        let rules = found["rules"].as_array().into_iter().flatten();
        let own = rules.filter(|entry| entry["teamUid"] == team);
        let lines = own.flat_map(|entry| entry["rules"].as_array().into_iter().flatten());
        lines.filter_map(Value::as_str).collect::<Vec<_>>().join("\n")
    };
    Ok(Some(
        teams
            .into_iter()
            .map(|(id, name)| {
                let rules = of(&id);
                (id, name, rules)
            })
            .collect(),
    ))
}

/// The posted boxes, one per team.
fn posted_rules(form: &HashMap<String, String>) -> lbac::Update {
    let rules = form
        .iter()
        .filter_map(|(key, text)| {
            Some(lbac::TeamRules {
                team_uid: key.strip_prefix("rules_")?.to_owned(),
                rules: text.lines().map(str::to_owned).collect(),
                ..lbac::TeamRules::default()
            })
        })
        .collect();
    lbac::Update { rules }
}

/// Writes `value` at a path such as `0.name` inside `at`, where a number is a place in a list.
/// An empty value removes it, and with it whatever is left empty.
fn set_path(at: &mut Value, path: &str, value: &str) {
    let (key, rest) = path.split_once('.').map_or((path, None), |(k, r)| (k, Some(r)));
    let index = key.parse::<usize>().ok();
    if at.is_null() {
        if value.is_empty() {
            return;
        }
        *at = if index.is_some() { json!([]) } else { json!({}) };
    }
    let mut child = match (index, &*at) {
        (Some(i), Value::Array(list)) => list.get(i).cloned().unwrap_or_default(),
        (None, Value::Object(map)) => map.get(key).cloned().unwrap_or_default(),
        // Stored as something else, set through the API. It stays.
        _ => return,
    };
    match rest {
        Some(rest) => set_path(&mut child, rest, value),
        None if value.is_empty() => child = Value::Null,
        None => child = json!(value),
    }
    match (index, &mut *at) {
        (Some(i), Value::Array(list)) => match (i < list.len(), child.is_null()) {
            (true, true) => drop(list.remove(i)),
            (true, false) => list[i] = child,
            (false, false) => list.push(child),
            (false, true) => {}
        },
        (None, Value::Object(map)) if child.is_null() => drop(map.remove(key)),
        (None, Value::Object(map)) => drop(map.insert(key.to_owned(), child)),
        _ => {}
    }
    if at.as_array().is_some_and(Vec::is_empty) || at.as_object().is_some_and(Map::is_empty) {
        *at = Value::Null;
    }
}

/// `key=value, key` as `{ key, value }` objects.
fn tags_of(typed: &str) -> Value {
    let tags = typed.split(',').map(str::trim).filter(|tag| !tag.is_empty());
    tags.map(|tag| match tag.split_once('=') {
        Some((key, value)) => json!({ "key": key.trim(), "value": value.trim() }),
        None => json!({ "key": tag }),
    })
    .collect()
}

/// The entries of a table as the form has them. One whose first box is empty goes.
fn entries(old: &Value, name: &str, cells: &[Setup], form: &HashMap<String, String>) -> Value {
    let rows = (0..).take_while(|i| form.contains_key(&format!("{name}.{i}.{}", cells[0].0)));
    let row = |i: usize| {
        // What the form does not show of an entry stays.
        let mut entry = old[i].as_object().cloned().unwrap_or_default();
        for &(key, _, store) in cells {
            let name = format!("{name}.{i}.{key}");
            let typed = form.get(&name).map(|v| v.trim()).unwrap_or_default();
            let value = match store {
                Store::Flag if form.contains_key(&name) => json!(true),
                Store::Flag => Value::Null,
                _ if typed.is_empty() => Value::Null,
                _ => json!(typed),
            };
            match value {
                Value::Null => drop(entry.remove(key)),
                value => drop(entry.insert(key.to_owned(), value)),
            }
        }
        entry.contains_key(cells[0].0).then_some(Value::Object(entry))
    };
    rows.filter_map(row).collect()
}

/// The API request body: what is stored, with what the form shows written over it.
fn settings(old: &Value, form: &HashMap<String, String>) -> Value {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let (_, fields) = type_of(&text(&old["type"]));
    let mut json_data: Map<String, Value> = old["jsonData"].as_object().cloned().unwrap_or_default();
    let mut secrets = Map::new();
    // An empty box keeps the stored secret, so only typed ones are sent.
    let typed = |secrets: &mut Map<String, Value>, secret: String, name: &str| {
        if let Some(value) = form.get(name).filter(|v| !v.is_empty()) {
            secrets.insert(secret, json!(value));
        }
    };
    let mut put = |key: &str, value: &str| match key.split_once('.') {
        None if value.is_empty() => drop(json_data.remove(key)),
        None => drop(json_data.insert(key.to_owned(), json!(value))),
        Some((first, rest)) => {
            let mut group = json_data.remove(first).unwrap_or(Value::Null);
            set_path(&mut group, rest, value);
            if !group.is_null() {
                json_data.insert(first.to_owned(), group);
            }
        }
    };
    let mut body = json!({
        "uid": old["uid"],
        "type": old["type"],
        "name": field("name"),
        "url": field("url"),
        "access": old["access"].as_str().unwrap_or_default(),
        "user": old["user"].as_str().unwrap_or_default(),
        "database": old["database"].as_str().unwrap_or_default(),
        "basicAuth": old["basicAuth"].as_bool().unwrap_or_default(),
        "basicAuthUser": old["basicAuthUser"].as_str().unwrap_or_default(),
        "withCredentials": old["withCredentials"].as_bool().unwrap_or_default(),
        "isDefault": form.contains_key("default"),
        "version": field("version").parse::<i32>().ok(),
    });
    match fields {
        Fields::Http => {
            body["basicAuth"] = json!(form.contains_key("basic_auth"));
            body["basicAuthUser"] = json!(field("basic_user"));
            if form.contains_key("basic_auth") {
                typed(&mut secrets, "basicAuthPassword".into(), "basic_password");
            } else if old["basicAuth"] == true || old["url"].as_str().unwrap_or_default() != field("url") {
                // Not signing in any more, so the stored password goes.
                secrets.insert("basicAuthPassword".into(), json!(""));
            }
            let rows = form
                .keys()
                .filter_map(|k| k.strip_prefix("header_name")?.parse::<u32>().ok());
            for i in rows {
                let name = field(&format!("header_name{i}"));
                put(&format!("httpHeaderName{i}"), name);
                if name.is_empty() {
                    // An empty value removes the stored one.
                    secrets.insert(format!("httpHeaderValue{i}"), json!(""));
                } else {
                    typed(&mut secrets, format!("httpHeaderValue{i}"), &format!("header_value{i}"));
                }
            }
        }
        Fields::Sql { ssl } => {
            body["user"] = json!(field("user"));
            body["database"] = json!(field("database"));
            typed(&mut secrets, "password".into(), "password");
            // An existing source that names no mode goes on naming none.
            let unset = !old["uid"].is_null() && old["jsonData"]["sslmode"].is_null();
            if ssl && !(unset && field("sslmode") == "prefer") {
                put("sslmode", field("sslmode"));
            }
        }
        Fields::Builtin => body["url"] = json!(old["url"].as_str().unwrap_or_default()),
        Fields::Cloud => {}
    }
    let mut whole = Vec::new();
    for setup @ &(key, _, store) in boxes(&text(&old["type"])) {
        let name = format!("x_{key}");
        // What is stored stays as it is unless its box was changed: a box cannot show every value,
        // such as a number set through the API.
        let shown = extra_of(old, setup);
        let preset = !old["uid"].is_null()
            && shown.value.is_empty()
            && shown.options.first().is_some_and(|o| o.0 == field(&name));
        let untouched = match store {
            // A box that was not on the form keeps what is stored.
            Store::Tags | Store::Setting if !form.contains_key(&name) => true,
            Store::Setting | Store::Choice(_) | Store::User | Store::Tags => {
                field(&name) == shown.value.trim() || preset
            }
            Store::Flag => form.contains_key(&name) == shown.on,
            Store::Secret | Store::SecretText | Store::Table(_) => false,
        };
        if untouched {
            continue;
        }
        match store {
            Store::Setting | Store::Choice(_) => put(key, field(&name)),
            Store::User => body["user"] = json!(field(&name)),
            Store::Secret | Store::SecretText => typed(&mut secrets, key.into(), &name),
            // A box that was not on the form keeps what is stored.
            Store::Flag if form.contains_key(&format!("has_{name}")) => {
                whole.push((key, json!(form.contains_key(&name))));
            }
            Store::Flag => {}
            Store::Tags => whole.push((key, tags_of(field(&name)))),
            Store::Table(cells) if form.contains_key(&format!("{name}.0.{}", cells[0].0)) => {
                let path = format!("/jsonData/{}", key.replace('.', "/"));
                whole.push((
                    key,
                    entries(old.pointer(&path).unwrap_or(&Value::Null), &name, cells, form),
                ));
            }
            Store::Table(_) => {}
        }
    }
    for (key, value) in whole {
        let (group, name) = key.split_once('.').unwrap_or((key, ""));
        let empty = value.as_array().is_some_and(Vec::is_empty);
        if name.is_empty() {
            match empty {
                true => drop(json_data.remove(group)),
                false => drop(json_data.insert(group.to_owned(), value)),
            }
            continue;
        }
        if empty && !json_data.contains_key(group) {
            continue;
        }
        let group = json_data.entry(group).or_insert_with(|| json!({}));
        if !group.is_object() {
            *group = json!({});
        }
        group[name] = value;
    }
    // A switch the form did not offer keeps what is stored.
    for key in [
        "manageAlerts",
        "allowAsRecordingRulesTarget",
        "enableSecureSocksProxy",
        "azureAuth",
    ] {
        if form.contains_key(&format!("has_{key}")) {
            json_data.insert(key.to_owned(), json!(form.contains_key(key)));
        }
    }
    // A box that is off is stored as nothing at all.
    let mut toggle = |key: &str, name: &str| {
        if form.contains_key(name) {
            json_data.insert(key.to_owned(), json!(true));
        } else {
            json_data.remove(key);
        }
    };
    if fields == Fields::Http {
        toggle("tlsSkipVerify", "tls_skip");
        toggle("tlsAuthWithCACert", "tls_ca");
        toggle("tlsAuth", "tls_auth");
        typed(&mut secrets, "tlsCACert".into(), "tls_ca_cert");
        typed(&mut secrets, "tlsClientCert".into(), "tls_client_cert");
        typed(&mut secrets, "tlsClientKey".into(), "tls_client_key");
    }
    // Only a form that offered the proxy may change who signs in to it.
    if form.contains_key("socks_offered") {
        match field("socks_user") {
            "" => json_data.remove("secureSocksProxyUsername"),
            user => json_data.insert("secureSocksProxyUsername".into(), json!(user)),
        };
        typed(&mut secrets, "secureSocksProxyPassword".into(), "socks_password");
    }
    body["jsonData"] = Value::Object(json_data);
    body["secureJsonData"] = Value::Object(secrets);
    body
}

/// The fields the chosen InfluxDB query language cannot do without, when one is empty.
fn unfilled(old: &Value, body: &Value) -> Option<Error> {
    if body["type"] != "influxdb" {
        return None;
    }
    let language = text(&body["jsonData"]["version"]).to_ascii_lowercase();
    let filled = |name: &str| !text(&body["jsonData"][name]).is_empty();
    let token = body["secureJsonData"]["token"].is_string() || old["secureJsonFields"]["token"] == true;
    let missing = match language.as_str() {
        "flux" if !(filled("organization") && filled("defaultBucket") && token) => {
            "Flux needs the organization, the bucket and a token"
        }
        "sql" if !(filled("dbName") && token) => "SQL needs the database and a token",
        "" | "influxql" if !filled("dbName") => "InfluxQL needs the database",
        "" | "influxql" | "flux" | "sql" => return None,
        _ => "The query language is InfluxQL, Flux or SQL",
    };
    Some(Error::new(StatusCode::BAD_REQUEST, missing))
}

/// What the person typed, put over the stored source so a refused save loses nothing but secrets.
fn retyped(mut shown: Value, body: &Value) -> Value {
    for key in [
        "name",
        "url",
        "user",
        "database",
        "basicAuth",
        "basicAuthUser",
        "isDefault",
        "jsonData",
    ] {
        shown[key] = body[key].clone();
    }
    shown
}

async fn starting(
    base: &Base,
    pool: &PgPool,
    me: Result<Session, Error>,
    kind: &str,
) -> Result<(Shell, Session, Value), StatusCode> {
    let (shell, me) = open(base, pool, me, "sources").await?;
    me.require_editor().map_err(|e| e.status())?;
    if !TYPES.iter().any(|t| t.0 == kind) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok((shell, me, json!({ "type": kind })))
}

async fn new_form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(kind): Path<String>,
) -> Response {
    match starting(&base, &pool, me, &kind).await {
        Ok((shell, _, source)) => page(
            StatusCode::OK,
            &form_of(&base, shell, &source, true, &switches(&pool).await),
        ),
        Err(status) => problem(base, status),
    }
}

fn after_save(base: &Base, uid: &str, form: &HashMap<String, String>) -> Response {
    let test = form.get("action").is_some_and(|a| a == "test");
    let what = if test { "test" } else { "saved" };
    Redirect::to(&base.url(&format!("/sources/edit/{uid}?{what}=1"))).into_response()
}

async fn create(
    Extension(base): Extension<Base>,
    Extension(key): Extension<Key>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(kind): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me, blank) = match starting(&base, &pool, me, &kind).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let mut body = settings(&blank, &form);
    body["uid"] = json!("");
    let saved = match serde_json::from_value(body.clone()) {
        Ok(new) => match unfilled(&blank, &body) {
            Some(refused) => Err(refused),
            None => data::create(me, State(pool.clone()), Extension(key), Json(new)).await,
        },
        Err(_) => return problem(base, StatusCode::BAD_REQUEST),
    };
    match saved {
        Ok(Json(saved)) => after_save(&base, &text(&saved["datasource"]["uid"]), &form),
        Err(error) => {
            let mut shown = form_of(&base, shell, &retyped(blank, &body), true, &switches(&pool).await);
            shown.error = error.to_string();
            page(error.status(), &shown)
        }
    }
}

async fn one(me: &Session, pool: &PgPool, key: &Key, uid: String) -> Result<Value, Error> {
    let Json(found) = data::by_uid(me.clone(), State(pool.clone()), Extension(key.clone()), Path(uid)).await?;
    Ok(found)
}

async fn edit_form(
    Extension(base): Extension<Base>,
    Extension(key): Extension<Key>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "sources").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let source = match one(&me, &pool, &key, uid.clone()).await {
        Ok(source) => source,
        Err(error) => return problem(base, error.status()),
    };
    let can_edit = match may_change(&pool, &me, &uid).await {
        Ok(can_edit) => can_edit,
        Err(error) => return problem(base, error.status()),
    };
    let mut shown = form_of(&base, shell, &source, can_edit, &switches(&pool).await);
    shown.saved = params.contains_key("saved");
    shown.label_rules = match team_rules(&pool, &me, &uid, &text(&source["type"])).await {
        Ok(rules) => rules,
        Err(error) => return problem(base, error.status()),
    };
    if params.contains_key("test") {
        shown.tested = match data::check_health(&pool, &key, &me, &uid).await {
            Ok(Ok(())) => Some((true, "Connected, the source answered.".into())),
            Ok(Err(message)) => Some((false, message)),
            Err(error) => return problem(base, error.status()),
        };
    }
    page(StatusCode::OK, &shown)
}

async fn edit(
    Extension(base): Extension<Base>,
    Extension(key): Extension<Key>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "sources").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let source = match one(&me, &pool, &key, uid.clone()).await {
        Ok(source) => source,
        Err(error) => return problem(base, error.status()),
    };
    match may_change(&pool, &me, &uid).await {
        Ok(true) => {}
        Ok(false) => return problem(base, StatusCode::FORBIDDEN),
        Err(error) => return problem(base, error.status()),
    }
    if form.get("action").is_some_and(|a| a == "label-rules") {
        let saved = lbac::write(
            me.clone(),
            State(pool.clone()),
            Path(uid.clone()),
            Json(posted_rules(&form)),
        )
        .await;
        let Err(refused) = saved else {
            return Redirect::to(&base.url(&format!("/sources/edit/{uid}?saved=1"))).into_response();
        };
        let mut shown = form_of(&base, shell, &source, true, &switches(&pool).await);
        shown.error = refused.to_string();
        shown.label_rules = match team_rules(&pool, &me, &uid, &text(&source["type"])).await {
            // What was typed stays in the boxes.
            Ok(rules) => rules.map(|mut rules| {
                for (id, _, lines) in &mut rules {
                    if let Some(typed) = form.get(&format!("rules_{id}")) {
                        lines.clone_from(typed);
                    }
                }
                rules
            }),
            Err(error) => return problem(base, error.status()),
        };
        return page(refused.status(), &shown);
    }
    let body = settings(&source, &form);
    let refused = if form.get("action").is_some_and(|a| a == "delete") {
        if !form.contains_key("confirm") {
            Error::new(StatusCode::BAD_REQUEST, "Tick the box to confirm the removal")
        } else {
            match data::remove_uid(me, State(pool.clone()), Path(uid)).await {
                Ok(_) => return Redirect::to(&base.url("/sources")).into_response(),
                Err(error) => error,
            }
        }
    } else {
        let Ok(new) = serde_json::from_value(body.clone()) else {
            return problem(base, StatusCode::BAD_REQUEST);
        };
        let saved = match unfilled(&source, &body) {
            Some(refused) => Err(refused),
            None => data::update(me, State(pool.clone()), Extension(key), Path(uid.clone()), Json(new)).await,
        };
        match saved {
            Ok(_) => return after_save(&base, &uid, &form),
            Err(error) => error,
        }
    };
    let shown = if form.contains_key("name") {
        retyped(source, &body)
    } else {
        source
    };
    let mut shown = form_of(&base, shell, &shown, true, &switches(&pool).await);
    shown.error = refused.to_string();
    page(refused.status(), &shown)
}

// ---- correlations

#[derive(Template)]
#[template(path = "sources_correlations.html")]
struct Links {
    shell: Shell,
    /// (uid, name)
    sources: Vec<(String, String)>,
    links: Vec<Link>,
    /// One empty row, for a new correlation.
    blank: Vec<Reading>,
    can_edit: bool,
    error: String,
}

/// How a correlation gets more variables out of a field.
#[derive(Default)]
struct Reading {
    kind: String,
    field: String,
    pattern: String,
    name: String,
}

struct Link {
    uid: String,
    source: String,
    source_name: String,
    target_uid: String,
    target_name: String,
    label: String,
    description: String,
    external: bool,
    field: String,
    query: String,
    /// The stored ones and an empty one.
    readings: Vec<Reading>,
    provisioned: bool,
}

/// The fields of a target that may hold the text of its query, the first found is edited.
const QUERY_FIELDS: [&str; 7] = ["expr", "rawSql", "stringInput", "query", "target", "metric", "url"];

/// The field of a target query that holds its text.
fn query_field(kind: &str) -> &'static str {
    match type_of(kind).1 {
        Fields::Sql { .. } => "rawSql",
        Fields::Builtin => "stringInput",
        Fields::Cloud => "expr",
        Fields::Http => match kind {
            "influxdb" | "elasticsearch" | "tempo" => "query",
            "graphite" => "target",
            "opentsdb" => "metric",
            _ => "expr",
        },
    }
}

async fn links_page(base: Base, shell: Shell, me: Session, pool: PgPool, key: Key, refused: Option<Error>) -> Response {
    let found = async {
        let sources = all(&me, &pool, &key).await?;
        let every = serde_json::from_value(json!({ "limit": 1000 }))
            .map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "Cannot list correlations"))?;
        let Json(links) = correlations::list_all(me.clone(), State(pool.clone()), Query(every)).await?;
        Ok::<_, Error>((sources, links))
    };
    let (sources, links) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let sources: Vec<(String, String)> = sources.iter().map(|s| (text(&s["uid"]), text(&s["name"]))).collect();
    let name = |uid: &Value| {
        let uid = text(uid);
        sources.iter().find(|s| s.0 == uid).map_or(uid, |s| s.1.clone())
    };
    let links = links
        .as_array()
        .into_iter()
        .flatten()
        .map(|l| {
            let target = &l["config"]["target"];
            let query = QUERY_FIELDS.iter().find_map(|key| target[*key].as_str());
            let stored = l["config"]["transformations"].as_array().into_iter().flatten();
            let readings = stored.map(|r| Reading {
                kind: text(&r["type"]),
                field: text(&r["field"]),
                pattern: text(&r["expression"]),
                name: text(&r["mapValue"]),
            });
            Link {
                readings: readings.chain([Reading::default()]).collect(),
                uid: text(&l["uid"]),
                source: text(&l["sourceUID"]),
                source_name: name(&l["sourceUID"]),
                target_name: name(&l["targetUID"]),
                label: text(&l["label"]),
                description: text(&l["description"]),
                external: l["type"] == "external",
                target_uid: text(&l["targetUID"]),
                field: text(&l["config"]["field"]),
                query: query.unwrap_or_default().to_owned(),
                provisioned: l["provisioned"] == true,
            }
        })
        .collect();
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    let shown = Links {
        shell,
        sources,
        links,
        blank: vec![Reading::default()],
        can_edit: me.require_editor().is_ok(),
        error: refused.map(|e| e.to_string()).unwrap_or_default(),
    };
    page(status, &shown)
}

async fn links(
    Extension(base): Extension<Base>,
    Extension(key): Extension<Key>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
) -> Response {
    match open(&base, &pool, me, "sources").await {
        Ok((shell, me)) => links_page(base, shell, me, pool, key, None).await,
        Err(status) => problem(base, status),
    }
}

async fn change_link(me: Session, pool: &PgPool, key: &Key, form: &HashMap<String, String>) -> Result<(), Error> {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let bad = |_: serde_json::Error| Error::new(StatusCode::BAD_REQUEST, "The form is not complete");
    let path = Path((field("source").to_owned(), field("uid").to_owned()));
    let pool = State(pool.clone());
    let action = field("action");
    if action == "delete" {
        let _ = correlations::remove(me, pool, path).await?;
        return Ok(());
    }
    let external = field("type") == "external";
    let kind = if external { "external" } else { "query" };
    // The kind of the target decides where its query text goes.
    let target = if external {
        "url"
    } else {
        let uid = match action {
            "add" => field("target").to_owned(),
            _ => field("target_uid").to_owned(),
        };
        let target = one(&me, &pool.0, key, uid).await;
        target.map_or("expr", |t| query_field(&text(&t["type"])))
    };
    // The form shows one field of the target, the rest of it stays.
    let mut kept = Map::new();
    if action != "add" {
        let every = serde_json::from_value(json!({ "limit": 1000 })).map_err(bad)?;
        let Json(links) = correlations::list_all(me.clone(), pool.clone(), Query(every)).await?;
        let old = links
            .as_array()
            .into_iter()
            .flatten()
            .find(|l| l["uid"] == field("uid") && l["sourceUID"] == field("source"));
        kept = old
            .and_then(|l| l["config"]["target"].as_object().cloned())
            .unwrap_or_default();
    }
    let target = QUERY_FIELDS
        .into_iter()
        .find(|name| kept.get(*name).is_some_and(Value::is_string))
        .unwrap_or(target);
    let query = field("query").replace("\r\n", "\n");
    if !query.is_empty() || kept.contains_key(target) {
        kept.insert(target.to_owned(), json!(query));
    }
    let mut config = json!({ "field": field("field"), "target": kept });
    if form.contains_key("read0") {
        let readings = (0..).take_while(|i| form.contains_key(&format!("read{i}")));
        let readings = readings.filter_map(|i| {
            let mut reading = Map::new();
            for (key, name) in [
                ("type", format!("read{i}")),
                ("field", format!("read_field{i}")),
                ("expression", format!("read_pattern{i}")),
                ("mapValue", format!("read_name{i}")),
            ] {
                if !field(&name).is_empty() {
                    reading.insert(key.to_owned(), json!(field(&name)));
                }
            }
            reading.contains_key("type").then_some(Value::Object(reading))
        });
        config["transformations"] = readings.collect();
    }
    let mut body = json!({
        "label": field("label"),
        "description": field("description"),
        "type": kind,
        "config": config,
    });
    if action == "add" {
        if !external {
            body["targetUID"] = json!(field("target"));
        }
        let new = serde_json::from_value(body).map_err(bad)?;
        let _ = correlations::create(me, pool, Path(field("source").to_owned()), Json(new)).await?;
    } else {
        let change = serde_json::from_value(body).map_err(bad)?;
        let _ = correlations::update(me, pool, path, Json(change)).await?;
    }
    Ok(())
}

async fn change_links(
    Extension(base): Extension<Base>,
    Extension(key): Extension<Key>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "sources").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match change_link(me.clone(), &pool, &key, &form).await {
        Ok(()) => Redirect::to(&base.url("/sources/correlations")).into_response(),
        Err(error) => links_page(base, shell, me, pool, key, Some(error)).await,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod setting_tests {
    use super::*;

    #[test]
    fn every_setting_marked_done_has_its_box() {
        let mut seen = 0;
        for line in include_str!("../../docs/parity/source-settings.tsv").lines() {
            let columns: Vec<&str> = line.split('\t').collect();
            if line.starts_with('#') || columns[2] != "done" {
                continue;
            }
            let kind = match columns[0] {
                "pyroscope" => "grafana-pyroscope-datasource",
                "azure" => "grafana-azure-monitor-datasource",
                other => other,
            };
            // Headers have their own numbered rows on every HTTP form.
            let found = columns[3] == "headers" || boxes(kind).any(|setup| setup.0 == columns[3]);
            assert!(found, "{line}");
            seen += 1;
        }
        assert!(seen > 30);
    }
}
