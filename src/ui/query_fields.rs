//! What a query of each data source kind is made of, one table for every page that edits queries:
//! the panel editor, explore, alert rules, annotation queries and query variables.
//! A form only writes what changed, so a field the table does not know stays in the target.
//! Dependencies: none. Main functions: fields, inputs, apply, get, set. Side effects: none.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

type Options = &'static [(&'static str, &'static str)];

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Shape {
    Line,
    Text,
    Number,
    /// The first option is the one an unset field means.
    Choice(Options),
    /// A tick box, with what an unset field means.
    Tick(bool),
    /// Separated by commas, stored as a list.
    List,
    /// Separated by spaces, stored as a list.
    Words,
    /// `name=value` lines, stored as an object. Several values are separated by commas.
    Pairs,
}

/// (path in the target, label, shape)
pub(super) type Field = (&'static str, &'static str, Shape);

use Shape::{Choice, Line, List, Number, Pairs, Text, Tick, Words};

const PROMETHEUS: &[Field] = &[
    ("expr", "PromQL", Text),
    ("legendFormat", "Legend, such as {{instance}}", Line),
    ("instant", "Instant: the value now, not over time", Tick(false)),
    ("range", "Over time as well", Tick(false)),
    ("interval", "Smallest step, such as 30s", Line),
    ("intervalFactor", "Every nth point", Number),
    (
        "format",
        "Shape of the answer",
        Choice(&[("", "Series"), ("table", "Table"), ("heatmap", "Heatmap buckets")]),
    ),
    ("exemplar", "Show exemplars", Tick(false)),
];

const LOKI: &[Field] = &[
    ("expr", "LogQL", Text),
    ("legendFormat", "Legend, such as {{instance}}", Line),
    (
        "queryType",
        "Ask for",
        Choice(&[("", "A range"), ("instant", "The value now")]),
    ),
    ("maxLines", "Most lines", Number),
    ("step", "Smallest step, such as 30s", Line),
    ("resolution", "Every nth point", Number),
    (
        "direction",
        "Order",
        Choice(&[("", "Newest first"), ("forward", "Oldest first")]),
    ),
];

/// The result format follows the panel, so it has no box.
const SQL: &[Field] = &[("rawSql", "SQL", Text)];

/// What the built-in source asks, by query type.
const GRAFANA: &[Field] = &[
    ("channel", "Live measurements: channel, such as stream/boiler", Line),
    ("filter.fields", "Live measurements: only these values", List),
    ("search.query", "Search: words in the title", Line),
    ("search.tags", "Search: tags", List),
    ("tags", "Annotations: tags", List),
    ("matchAny", "Annotations: any of the tags is enough", Tick(false)),
    ("limit", "Annotations and search: most rows", Number),
    ("timeRegion.fromDayOfWeek", "Time region: from day", Choice(DAYS)),
    ("timeRegion.from", "Time region: from time, such as 08:00", Line),
    ("timeRegion.toDayOfWeek", "Time region: to day", Choice(DAYS)),
    ("timeRegion.to", "Time region: to time, such as 17:00", Line),
    ("timezone", "Time region: time zone, UTC when empty", Line),
    ("buffer", "Live measurements: newest messages kept", Number),
    (
        "type",
        "Annotations: which",
        Choice(&[("", "By tags"), ("dashboard", "This dashboard's")]),
    ),
];
const DAYS: Options = &[
    ("", "Any day"),
    ("1", "Monday"),
    ("2", "Tuesday"),
    ("3", "Wednesday"),
    ("4", "Thursday"),
    ("5", "Friday"),
    ("6", "Saturday"),
    ("7", "Sunday"),
];

const TESTDATA: &[Field] = &[
    ("stringInput", "Numbers or text", Text),
    (
        "scenarioId",
        "Scenario",
        Choice(&[
            ("", "The numbers above, random when empty"),
            ("random_walk", "Random walk"),
            ("random_walk_table", "Random walk as a table"),
            ("random_walk_with_error", "Random walk with a warning"),
            ("csv_content", "CSV typed below"),
            ("csv_file", "CSV file"),
            ("csv_metric_values", "The numbers above"),
            ("manual_entry", "Points typed below"),
            ("steps", "Counting up"),
            ("predictable_pulse", "Pulse"),
            ("predictable_csv_wave", "Repeating wave"),
            ("linear_heatmap_bucket_data", "Heatmap buckets, linear"),
            ("exponential_heatmap_bucket_data", "Heatmap buckets, exponential"),
            ("logs", "Log lines"),
            ("node_graph", "Node graph"),
            ("flame_graph", "Flame graph"),
            ("trace", "Trace"),
            ("exemplars", "Exemplars"),
            ("annotations", "Annotations"),
            ("table_static", "Fixed table"),
            ("grafana_api", "A local API, named above"),
            ("query_meta", "Who asks"),
            ("usa", "Readings per US state"),
            ("raw_frame", "Frames typed below as JSON"),
            ("arrow", "Arrow data typed above as base64"),
            ("variables-query", "Variable values, the text above"),
            ("live", "Live"),
            ("streaming_client", "Streaming"),
            ("simulation", "Simulation"),
            ("no_data_points", "No data"),
            ("datapoints_outside_range", "A point outside the range"),
            ("slow_query", "Slow query, the time above"),
            ("flaky_query", "Fails now and then"),
            ("errors_and_notices", "A notice"),
            ("error_with_source", "Error with a source"),
            ("server_error_500", "Server error when the numbers above are empty"),
        ]),
    ),
    ("alias", "Series name", Line),
    ("labels", "Labels, such as host=web-$seriesIndex", Line),
    ("seriesCount", "Random walk: series", Number),
    ("startValue", "Random walk: starts at", Number),
    ("spread", "Random walk: largest step", Number),
    ("noise", "Random walk: noise", Number),
    ("min", "Random walk: lowest", Number),
    ("max", "Random walk: highest", Number),
    ("dropPercent", "Random walk: percent of points left out", Number),
    ("csvContent", "CSV", Text),
    (
        "csvFileName",
        "CSV file",
        Choice(&[
            ("", "cities.csv"),
            ("sales.csv", "sales.csv"),
            ("servers.csv", "servers.csv"),
        ]),
    ),
    (
        "pointsText",
        "Points: a time in milliseconds, a comma and a value per line",
        Text,
    ),
    ("pulseWave.timeStep", "Pulse: seconds between points", Number),
    ("pulseWave.onCount", "Pulse: points high", Number),
    ("pulseWave.offCount", "Pulse: points low", Number),
    ("pulseWave.onValue", "Pulse: high value", Number),
    ("pulseWave.offValue", "Pulse: low value", Number),
    ("csvWave.0.valuesCSV", "Wave: values", Line),
    ("csvWave.0.timeStep", "Wave: seconds between points", Number),
    ("csvWave.0.name", "Wave: series name", Line),
    ("lines", "Log lines or annotations", Number),
    ("levelColumn", "Logs: a level column", Tick(false)),
    ("csvWave.0.labels", "Wave: labels, such as host=web", Line),
    ("nodes.count", "Node graph: nodes", Number),
    (
        "nodes.type",
        "Node graph: shape",
        Choice(&[
            ("", "The shop"),
            ("random", "Random tree"),
            ("random edges", "Random links"),
            ("response_medium", "Larger random tree"),
            ("feature_showcase", "With every column"),
        ]),
    ),
    ("nodes.seed", "Node graph: random seed", Number),
    ("exemplarLabels", "Exemplars: label names", List),
    (
        "usa.mode",
        "US states: shape",
        Choice(&[
            ("", "A series for each state"),
            ("timeseries-wide", "One wide table over time"),
            ("values-as-rows", "A row for each state"),
            ("values-as-fields", "A column for each state"),
            ("values-as-labeled-fields", "A labelled column for each state"),
        ]),
    ),
    ("queryDelay", "Flaky: wait, such as 1s", Line),
    ("queryDelayVariability", "Flaky: wait varies by percent", Number),
    ("errorStatusCode", "Flaky: status of the error", Number),
    ("channel", "Live: channel, such as random-2s-stream", Line),
    (
        "stream.type",
        "Streaming: what arrives",
        Choice(&[("", "Signal"), ("logs", "Log lines"), ("traces", "Trace")]),
    ),
    ("stream.speed", "Streaming: milliseconds between readings", Number),
    ("stream.spread", "Streaming: largest step", Number),
    ("stream.noise", "Streaming: noise", Number),
    ("stream.bands", "Streaming: bands around the signal", Number),
    (
        "sim.key.type",
        "Simulation: what",
        Choice(&[("", "Flight"), ("sine", "Sine wave"), ("tank", "Tank")]),
    ),
    ("sim.key.tick", "Simulation: readings a second", Number),
    ("sim.config", "Simulation: settings, one name=value a line", Pairs),
    ("sim.stream", "Simulation: keep streaming", Tick(false)),
    ("spanCount", "Trace: spans", Number),
    ("exemplarCount", "Exemplars", Number),
    ("usa.states", "US states: codes, all when empty", List),
    ("usa.fields", "US states: measures", List),
    ("usa.period", "US states: time between points, such as 10m", Line),
    ("rawFrameContent", "Frames as JSON", Text),
    ("errorMessage", "Message of an error or notice", Line),
    ("errorProbability", "Chance of failing, 0 to 1", Number),
    (
        "errorSource",
        "Error source",
        Choice(&[("", "Plugin"), ("downstream", "Downstream")]),
    ),
];

const INFLUXDB: &[Field] = &[
    ("query", "InfluxQL or Flux", Text),
    ("rawSql", "SQL, when the source speaks SQL", Text),
    ("rawQuery", "Use the written InfluxQL, not the builder", Tick(true)),
    ("measurement", "Builder: measurement", Line),
    ("policy", "Builder: retention policy", Line),
    ("alias", "Series name", Line),
    (
        "resultFormat",
        "InfluxQL result is",
        Choice(&[("", "Series over time"), ("table", "A table"), ("logs", "Log lines")]),
    ),
    (
        "orderByTime",
        "Order",
        Choice(&[("", "Oldest first"), ("DESC", "Newest first")]),
    ),
    ("limit", "Limit", Number),
    ("tz", "Time zone", Line),
    ("select", "Builder: selected, such as mean(\"value\")", Line),
    ("tags", "Builder: conditions, such as \"host\" = 'a'", Line),
    ("groupBy", "Builder: group by, such as time(1m), \"host\"", Line),
    ("adhocFilters", "Builder: more conditions, one a line", Text),
    ("slimit", "Series limit", Number),
];

const METRIC_AGGREGATIONS: Options = &[
    ("", "Count"),
    ("avg", "Average"),
    ("sum", "Sum"),
    ("max", "Highest"),
    ("min", "Lowest"),
    ("cardinality", "Distinct values"),
    ("percentiles", "Percentiles"),
    ("logs", "The documents as logs"),
    ("raw_data", "The documents as a table"),
    ("raw_document", "The documents as they are"),
    ("extended_stats", "Extended statistics"),
    ("rate", "Rate"),
    ("top_metrics", "Top metrics"),
    ("moving_avg", "Moving average"),
    ("moving_fn", "Moving function"),
    ("derivative", "Derivative"),
    ("cumulative_sum", "Running total"),
    ("serial_diff", "Difference from earlier"),
    ("bucket_script", "Script over other measures"),
];

const BUCKET_AGGREGATIONS: Options = &[
    ("", "None"),
    ("date_histogram", "Time"),
    ("terms", "Values of a field"),
    ("histogram", "Number ranges of a field"),
    ("filters", "Searches"),
    ("geohash_grid", "Map cells of a place field"),
    ("nested", "Nested documents"),
];

const SEARCH: &[Field] = &[
    ("query", "Lucene search, or ES|QL", Text),
    ("queryType", "Written in", Choice(&[("", "Lucene"), ("esql", "ES|QL")])),
    ("metrics.0.type", "Measure", Choice(METRIC_AGGREGATIONS)),
    ("metrics.0.field", "Measured field", Line),
    ("bucketAggs.0.type", "Group by", Choice(BUCKET_AGGREGATIONS)),
    ("bucketAggs.0.field", "Grouping field, the time field when empty", Line),
    ("bucketAggs.0.settings.interval", "Time step, such as 1m", Line),
    ("bucketAggs.0.settings.size", "Most groups", Number),
    ("bucketAggs.1.type", "Then group by", Choice(BUCKET_AGGREGATIONS)),
    ("bucketAggs.1.field", "Second grouping field", Line),
    ("alias", "Series name, such as {{term host}}", Line),
    ("timeField", "Time field, when not the source's", Line),
    ("metrics.0.hide", "Hide the measure", Tick(false)),
    ("metrics.0.settings.size", "Documents: most rows", Number),
    ("metrics.0.settings.limit", "Documents: most lines", Number),
    ("metrics.0.settings.percents", "Measure: percentiles", List),
    (
        "metrics.0.settings.missing",
        "Measure: value when the field is missing",
        Line,
    ),
    ("metrics.0.settings.script", "Measure: script", Line),
    (
        "metrics.0.settings.sigma",
        "Measure: standard deviations of the bounds",
        Number,
    ),
    ("metrics.0.meta", "Measure: statistics shown, such as avg=true", Pairs),
    ("metrics.0.settings.unit", "Measure: rate per, such as minute", Line),
    ("metrics.0.settings.mode", "Measure: rate of, sum or value_count", Line),
    ("metrics.0.settings.metrics", "Measure: top fields", List),
    ("metrics.0.settings.orderBy", "Measure: top by this field", Line),
    ("metrics.0.settings.order", "Measure: top order, asc or desc", Line),
    ("metrics.0.pipelineAgg", "Measure: id of the measure it reads", Line),
    (
        "metrics.0.pipelineVariables",
        "Measure: script variables, one name=id a line",
        Pairs,
    ),
    (
        "bucketAggs.0.settings.min_doc_count",
        "Groups: fewest documents",
        Number,
    ),
    (
        "bucketAggs.0.settings.trimEdges",
        "Groups: points cut from each end",
        Number,
    ),
    ("bucketAggs.0.settings.offset", "Groups: shift, such as +1h", Line),
    ("bucketAggs.0.settings.timeZone", "Groups: time zone", Line),
    ("bucketAggs.0.settings.order", "Groups: order, asc or desc", Line),
    (
        "bucketAggs.0.settings.orderBy",
        "Groups: order by _key, _count or a measure id",
        Line,
    ),
    (
        "bucketAggs.0.settings.missing",
        "Groups: value when the field is missing",
        Line,
    ),
    ("bucketAggs.0.settings.filters", "Groups: searches", List),
    ("bucketAggs.0.settings.precision", "Groups: map cell precision", Number),
    (
        "editorType",
        "Query editor",
        Choice(&[("", "Boxes"), ("code", "Elasticsearch DSL")]),
    ),
    (
        "rawDSLQuery",
        "Elasticsearch DSL, $__from and $__to are the range",
        Text,
    ),
];

const GRAPHITE: &[Field] = &[
    ("target", "Target path", Text),
    ("maxDataPoints", "Most points", Number),
    ("fromAnnotations", "Events instead of series", Tick(false)),
    ("queryType", "Events by", Choice(&[("", "Target"), ("tags", "Tags")])),
    ("tags", "Event tags", List),
];

const OPENTSDB: &[Field] = &[
    ("metric", "Metric", Line),
    (
        "aggregator",
        "Aggregator",
        Choice(&[
            ("", "Sum"),
            ("avg", "Average"),
            ("min", "Lowest"),
            ("max", "Highest"),
            ("count", "Count"),
        ]),
    ),
    ("tags", "Tags, one name=value per line", Pairs),
    ("alias", "Series name", Line),
    ("disableDownsampling", "Do not downsample", Tick(false)),
    ("downsampleInterval", "Downsample interval, such as 1m", Line),
    ("downsampleAggregator", "Downsample with, such as avg", Line),
    ("downsampleFillPolicy", "Fill gaps with, such as zero", Line),
    ("shouldComputeRate", "Show the rate", Tick(false)),
    ("isCounter", "The metric is a counter", Tick(false)),
    ("counterMax", "Counter highest value", Number),
    ("counterResetValue", "Counter reset value", Number),
    ("filters", "Filters, one tag=type(filter) a line", Text),
    ("explicitTags", "Only series with exactly these tags", Tick(false)),
];

const TEMPO: &[Field] = &[
    ("query", "TraceQL or a trace id", Text),
    (
        "queryType",
        "Query is",
        Choice(&[
            ("", "TraceQL"),
            ("traceId", "A trace id"),
            ("traceqlSearch", "A search by conditions"),
            ("nativeSearch", "The old tag search"),
            ("serviceMap", "Service map"),
        ]),
    ),
    (
        "filters",
        "Conditions, one a line, such as span.http.status_code>=500",
        Text,
    ),
    ("groupBy", "Count by these attributes", List),
    ("tableType", "One row per", Choice(&[("", "Trace"), ("spans", "Span")])),
    ("serviceName", "Old search: service", Line),
    ("spanName", "Old search: span name", Line),
    ("search", "Old search: tags, such as error=true", Line),
    ("minDuration", "Old search: at least, such as 100ms", Line),
    ("maxDuration", "Old search: at most", Line),
    (
        "metricsQueryType",
        "Metrics over",
        Choice(&[("", "Each step"), ("instant", "The whole range")]),
    ),
    ("exemplars", "Most exemplars of a metric", Number),
    (
        "serviceMapQuery",
        "Service map: selector, such as {client=\"api\"}",
        Line,
    ),
    (
        "serviceMapIncludeNamespace",
        "Service map: with namespaces",
        Tick(false),
    ),
    (
        "serviceMapUseNativeHistograms",
        "Service map: native histograms",
        Tick(false),
    ),
    ("limit", "Most traces", Number),
    ("spss", "Spans per trace", Number),
    ("maxSpans", "Spans of an opened trace", Number),
    ("step", "Metrics step, such as 30s", Line),
];

const JAEGER: &[Field] = &[
    ("query", "Trace id", Line),
    (
        "queryType",
        "Show",
        Choice(&[
            ("", "One trace"),
            ("search", "A search"),
            ("dependencyGraph", "The dependencies"),
        ]),
    ),
    ("service", "Search: service", Line),
    ("operation", "Search: operation", Line),
    ("tags", "Search: tags, such as error=true", Line),
    ("minDuration", "Search: at least, such as 100ms", Line),
    ("maxDuration", "Search: at most", Line),
    ("limit", "Search: most traces", Number),
];

const ZIPKIN: &[Field] = &[
    ("query", "Trace id", Line),
    (
        "queryType",
        "Show",
        Choice(&[("", "One trace"), ("upload", "A file, its text as the trace id")]),
    ),
];

const PYROSCOPE: &[Field] = &[
    (
        "profileTypeId",
        "Profile type, such as process_cpu:cpu:nanoseconds:cpu:nanoseconds",
        Line,
    ),
    ("labelSelector", "Labels, such as {service_name=\"api\"}", Line),
    ("spanSelector", "Ids of spans, separated by commas", List),
    (
        "queryType",
        "Show",
        Choice(&[
            ("", "Flame graph and series"),
            ("profile", "Flame graph"),
            ("metrics", "Series"),
            ("heatmap", "Heatmap: how many profiles of which size"),
        ]),
    ),
    (
        "heatmapType",
        "Heatmap of",
        Choice(&[("", "Profiles"), ("span", "Span profiles")]),
    ),
    ("groupBy", "Series by labels", List),
    ("limit", "Most series", Number),
    ("maxNodes", "Most flame graph nodes", Number),
    ("spanSelector", "Flame graph of these span ids only", List),
    ("annotations", "Show annotations of the series", Tick(false)),
    ("exemplars", "Show exemplars", Tick(false)),
];

const PARCA: &[Field] = &[
    (
        "profileTypeId",
        "Profile type, such as process_cpu:cpu:nanoseconds:cpu:nanoseconds",
        Line,
    ),
    ("labelSelector", "Labels, such as {service_name=\"api\"}", Line),
    (
        "queryType",
        "Show",
        Choice(&[
            ("", "Flame graph and series"),
            ("profile", "Flame graph"),
            ("metrics", "Series"),
        ]),
    ),
    ("groupBy", "Series by labels", List),
    ("limit", "Most series", Number),
];

const CLOUDWATCH: &[Field] = &[
    ("expression", "Logs Insights query or metric math", Text),
    (
        "queryMode",
        "Read",
        Choice(&[("", "Metrics"), ("Logs", "Logs"), ("Annotations", "Alarm changes")]),
    ),
    ("region", "Region, the source's when empty", Line),
    ("namespace", "Namespace, such as AWS/EC2", Line),
    ("metricName", "Metric", Line),
    ("statistic", "Statistic, Average when empty", Line),
    ("period", "Period, such as 5m", Line),
    ("dimensions", "Dimensions, one name=value per line", Pairs),
    ("matchExact", "Only these dimensions", Tick(true)),
    ("id", "Id, to use in another expression", Line),
    ("label", "Series name", Line),
    ("accountId", "Account id", Line),
    (
        "metricQueryType",
        "Metrics: written as",
        Choice(&[("", "Builder"), ("1", "Metrics Insights"), ("2", "PromQL")]),
    ),
    ("sqlExpression", "Metrics Insights query", Text),
    ("promqlExpression", "Metrics: PromQL query", Text),
    ("legendFormat", "Metrics: PromQL legend, such as {{instance}}", Line),
    ("instant", "Metrics: PromQL value now, not over time", Tick(false)),
    ("range", "Metrics: PromQL over time as well", Tick(false)),
    ("interval", "Metrics: PromQL step, such as 30s", Line),
    ("alias", "Series name, when no series name is written above", Line),
    (
        "metricEditorMode",
        "Metrics: mode",
        Choice(&[("", "Builder"), ("1", "Expression above")]),
    ),
    ("logGroupNames", "Logs: log groups", List),
    ("logGroups", "Logs: log groups by ARN, used before the names", List),
    (
        "queryLanguage",
        "Logs: written in",
        Choice(&[("", "Logs Insights"), ("PPL", "PPL"), ("SQL", "SQL")]),
    ),
    (
        "logsQueryScope",
        "Logs: read",
        Choice(&[
            ("", "The groups above"),
            ("namePrefix", "Groups by the start of their name"),
            ("allLogGroups", "Every log group"),
        ]),
    ),
    ("logGroupPrefixes", "Logs: starts of group names", List),
    (
        "logGroupClass",
        "Logs: class of groups",
        Choice(&[("", "Standard"), ("INFREQUENT_ACCESS", "Infrequent access")]),
    ),
    ("selectedAccountIds", "Logs: only these accounts", List),
    ("logDataSources", "Logs: data sources, such as amazon_vpc.flow", List),
    ("statsGroups", "Logs: one series for each of these fields", List),
    ("anomalyDetectionARN", "Logs: anomaly detector ARN", Line),
    ("suppressionState", "Logs: suppression state of anomalies", Line),
    (
        "logsMode",
        "Logs: show",
        Choice(&[("", "Query results"), ("Anomalies", "Anomalies")]),
    ),
    ("prefixMatching", "Alarms: by name prefix", Tick(false)),
    ("alarmNamePrefix", "Alarms: name prefix", Line),
    ("actionPrefix", "Alarms: action prefix", Line),
];

const AZURE: &[Field] = &[
    ("azureLogAnalytics.query", "Logs query (KQL)", Text),
    (
        "queryType",
        "Read",
        Choice(&[
            ("", "Metrics"),
            ("Azure Log Analytics", "Logs"),
            ("Azure Resource Graph", "Resource graph"),
            ("Azure Traces", "Traces"),
        ]),
    ),
    ("subscription", "Subscription id, the source's when empty", Line),
    (
        "azureMonitor.resources.0.resourceGroup",
        "Metrics: resource group",
        Line,
    ),
    ("azureMonitor.resources.0.resourceName", "Metrics: resource name", Line),
    (
        "azureMonitor.metricNamespace",
        "Metrics: resource type, such as Microsoft.Compute/virtualMachines",
        Line,
    ),
    ("azureMonitor.metricName", "Metrics: metric", Line),
    (
        "azureMonitor.aggregation",
        "Metrics: aggregation, Average when empty",
        Line,
    ),
    ("azureMonitor.timeGrain", "Metrics: time grain, such as PT5M", Line),
    ("azureMonitor.top", "Metrics: most series", Line),
    ("alias", "Series name", Line),
    ("azureLogAnalytics.workspace", "Logs: workspace id", Line),
    ("azureLogAnalytics.resources.0", "Logs: or a resource id", Line),
    (
        "azureLogAnalytics.builder.table",
        "Logs builder: table, such as Heartbeat (when set, the builder writes the query)",
        Line,
    ),
    (
        "azureLogAnalytics.builder.columns",
        "Logs builder: columns, all when empty",
        List,
    ),
    (
        "azureLogAnalytics.builder.filters",
        "Logs builder: conditions, one per line, such as Level == \"Error\"",
        Text,
    ),
    ("azureLogAnalytics.builder.groupBy", "Logs builder: count rows by", List),
    ("azureLogAnalytics.builder.limit", "Logs builder: most rows", Number),
    ("azureResourceGraph.query", "Resource graph query", Text),
    ("subscriptions", "Resource graph: subscriptions", List),
    (
        "azureTraces.resources.0",
        "Traces: Application Insights resource id",
        Line,
    ),
    ("azureTraces.operationId", "Traces: operation id, all when empty", Line),
    (
        "azureTraces.traceTypes",
        "Traces: tables, such as requests, exceptions",
        List,
    ),
    (
        "azureTraces.filters",
        "Traces: conditions, one a line, such as cloud_RoleName eq api",
        Text,
    ),
    ("azureTraces.query", "Traces: your own KQL instead", Text),
    (
        "azureMonitor.resources.0.subscription",
        "Metrics: subscription of the resource",
        Line,
    ),
    (
        "azureMonitor.resources.1.resourceName",
        "Metrics: a second resource",
        Line,
    ),
    ("azureMonitor.customNamespace", "Metrics: custom metric namespace", Line),
    (
        "azureMonitor.dimensionFilters",
        "Metrics: filters, one a line, such as LUN eq 0,1",
        Text,
    ),
    (
        "azureMonitor.alias",
        "Metrics: series name, such as {{resourceName}}",
        Line,
    ),
    (
        "azureLogAnalytics.resultFormat",
        "Logs: result is",
        Choice(&[("", "A table"), ("time_series", "Series over time")]),
    ),
    (
        "azureLogAnalytics.dashboardTime",
        "Logs: range applies to a time column",
        Tick(false),
    ),
    ("azureLogAnalytics.timeColumn", "Logs: the time column", Line),
    (
        "azureLogAnalytics.basicLogsQuery",
        "Logs: a basic logs table",
        Tick(false),
    ),
];

const ALIGNERS: Options = &[
    ("", "Mean when empty"),
    ("ALIGN_MEAN", "ALIGN_MEAN"),
    ("ALIGN_NONE", "ALIGN_NONE"),
    ("ALIGN_DELTA", "ALIGN_DELTA"),
    ("ALIGN_RATE", "ALIGN_RATE"),
    ("ALIGN_INTERPOLATE", "ALIGN_INTERPOLATE"),
    ("ALIGN_NEXT_OLDER", "ALIGN_NEXT_OLDER"),
    ("ALIGN_MIN", "ALIGN_MIN"),
    ("ALIGN_MAX", "ALIGN_MAX"),
    ("ALIGN_COUNT", "ALIGN_COUNT"),
    ("ALIGN_SUM", "ALIGN_SUM"),
    ("ALIGN_STDDEV", "ALIGN_STDDEV"),
    ("ALIGN_COUNT_TRUE", "ALIGN_COUNT_TRUE"),
    ("ALIGN_COUNT_FALSE", "ALIGN_COUNT_FALSE"),
    ("ALIGN_FRACTION_TRUE", "ALIGN_FRACTION_TRUE"),
    ("ALIGN_PERCENTILE_99", "ALIGN_PERCENTILE_99"),
    ("ALIGN_PERCENTILE_95", "ALIGN_PERCENTILE_95"),
    ("ALIGN_PERCENTILE_50", "ALIGN_PERCENTILE_50"),
    ("ALIGN_PERCENTILE_05", "ALIGN_PERCENTILE_05"),
    ("ALIGN_PERCENT_CHANGE", "ALIGN_PERCENT_CHANGE"),
];

const REDUCERS: Options = &[
    ("", "None"),
    ("REDUCE_NONE", "REDUCE_NONE"),
    ("REDUCE_MEAN", "REDUCE_MEAN"),
    ("REDUCE_MIN", "REDUCE_MIN"),
    ("REDUCE_MAX", "REDUCE_MAX"),
    ("REDUCE_SUM", "REDUCE_SUM"),
    ("REDUCE_STDDEV", "REDUCE_STDDEV"),
    ("REDUCE_COUNT", "REDUCE_COUNT"),
    ("REDUCE_COUNT_TRUE", "REDUCE_COUNT_TRUE"),
    ("REDUCE_COUNT_FALSE", "REDUCE_COUNT_FALSE"),
    ("REDUCE_FRACTION_TRUE", "REDUCE_FRACTION_TRUE"),
    ("REDUCE_PERCENTILE_99", "REDUCE_PERCENTILE_99"),
    ("REDUCE_PERCENTILE_95", "REDUCE_PERCENTILE_95"),
    ("REDUCE_PERCENTILE_50", "REDUCE_PERCENTILE_50"),
];

const GOOGLE: &[Field] = &[
    ("promQLQuery.expr", "PromQL", Text),
    (
        "queryType",
        "Query is",
        Choice(&[
            ("", "Filters"),
            ("promQL", "PromQL"),
            ("timeSeriesQuery", "MQL"),
            ("slo", "An objective"),
        ]),
    ),
    (
        "timeSeriesList.projectName",
        "Filters: project, the source's when empty",
        Line,
    ),
    (
        "timeSeriesList.filters",
        "Filters, such as metric.type = compute.googleapis.com/instance/cpu/utilization",
        Words,
    ),
    (
        "timeSeriesList.crossSeriesReducer",
        "Filters: reducer",
        Choice(REDUCERS),
    ),
    ("timeSeriesList.perSeriesAligner", "Filters: aligner", Choice(ALIGNERS)),
    (
        "timeSeriesList.preprocessor",
        "Filters: before aligning",
        Choice(&[("", "Nothing"), ("delta", "Difference"), ("rate", "Rate")]),
    ),
    (
        "timeSeriesList.secondaryCrossSeriesReducer",
        "Filters: second reducer",
        Choice(REDUCERS),
    ),
    (
        "timeSeriesList.secondaryPerSeriesAligner",
        "Filters: second aligner",
        Choice(ALIGNERS),
    ),
    (
        "timeSeriesList.secondaryAlignmentPeriod",
        "Filters: second alignment period, such as 60s",
        Line,
    ),
    ("timeSeriesList.secondaryGroupBys", "Filters: second group by", List),
    (
        "timeSeriesList.view",
        "Filters: answer with",
        Choice(&[("", "Points and labels"), ("HEADERS", "Labels only")]),
    ),
    (
        "timeSeriesList.title",
        "Filters: annotation title, when this is an annotation",
        Line,
    ),
    ("timeSeriesList.text", "Filters: annotation text", Line),
    (
        "timeSeriesList.alignmentPeriod",
        "Filters: alignment period, such as 60s",
        Line,
    ),
    ("timeSeriesList.groupBys", "Filters: group by", List),
    ("promQLQuery.projectName", "PromQL: project", Line),
    ("promQLQuery.step", "PromQL: step, such as 30s", Line),
    ("aliasBy", "Series name, such as {{resource.label.zone}}", Line),
    ("timeSeriesQuery.query", "MQL query", Text),
    ("timeSeriesQuery.projectName", "MQL: project", Line),
    (
        "timeSeriesQuery.graphPeriod",
        "MQL: time between points, such as 1m",
        Line,
    ),
    ("sloQuery.projectName", "Objective: project", Line),
    ("sloQuery.serviceId", "Objective: service id", Line),
    ("sloQuery.sloId", "Objective: objective id", Line),
    (
        "sloQuery.serviceName",
        "Objective: service name, for the series name",
        Line,
    ),
    (
        "sloQuery.sloName",
        "Objective: objective name, for the series name",
        Line,
    ),
    ("sloQuery.goal", "Objective: target, for the series name", Number),
    (
        "sloQuery.alignmentPeriod",
        "Objective: alignment period, such as 60s",
        Line,
    ),
    ("sloQuery.perSeriesAligner", "Objective: aligner", Choice(ALIGNERS)),
    (
        "sloQuery.selectorName",
        "Objective: show",
        Choice(&[
            ("", "Choose"),
            ("select_slo_health", "Service level"),
            ("select_slo_compliance", "Compliance"),
            ("select_slo_budget_fraction", "Error budget left"),
            ("select_slo_burn_rate", "Burn rate"),
            ("select_slo_counts", "Good and bad counts"),
        ]),
    ),
    (
        "sloQuery.lookbackPeriod",
        "Objective: burn rate window, such as 3600s",
        Line,
    ),
];

// What a query variable of a cloud source asks for. Other sources use their query fields.

const CLOUDWATCH_VARIABLE: &[Field] = &[
    (
        "lookup",
        "List",
        Choice(&[
            ("", "Choose"),
            ("regions", "Regions"),
            ("namespaces", "Namespaces"),
            ("metrics", "Metrics"),
            ("dimensionKeys", "Dimension names"),
            ("dimensionValues", "Dimension values"),
            ("accounts", "Accounts"),
            ("logGroups", "Log groups"),
            ("statistics", "Statistics"),
            ("ec2InstanceAttribute", "An attribute of EC2 instances"),
            ("ebsVolumeIDs", "EBS volumes of an instance"),
            ("resourceARNs", "Resources with these tags"),
        ]),
    ),
    (
        "attributeName",
        "Instance attribute, such as InstanceId or Tags.Name",
        Line,
    ),
    ("ec2Filters", "Instance filters, one name=value a line", Pairs),
    ("instanceID", "Instance ID", Line),
    ("resourceType", "Resource type, such as ec2:instance", Line),
    ("tags", "Resource tags, one name=value a line", Pairs),
    ("logGroupPrefix", "Start of the log group name", Line),
    ("region", "Region", Line),
    ("namespace", "Namespace", Line),
    ("metricName", "Metric", Line),
    ("dimensionKey", "Dimension", Line),
    ("dimensions", "Only where, one name=value per line", Pairs),
];

const AZURE_VARIABLE: &[Field] = &[
    (
        "lookup",
        "List",
        Choice(&[
            ("", "Choose"),
            ("subscriptions", "Subscriptions"),
            ("resourceGroups", "Resource groups"),
            ("namespaces", "Resource types"),
            ("resources", "Resources"),
            ("workspaces", "Workspaces"),
            ("metricNamespaces", "Metric namespaces"),
            ("metricNames", "Metrics"),
            ("regions", "Regions"),
        ]),
    ),
    ("subscription", "Subscription id", Line),
    ("resourceGroup", "Resource group", Line),
    ("metricNamespace", "Resource type", Line),
    ("resourceUri", "Resource id", Line),
];

const GOOGLE_VARIABLE: &[Field] = &[
    ("lookup", "List, such as projects, metricTypes or labelValues", Line),
    ("projectName", "Project", Line),
    ("metricType", "Metric type", Line),
    ("labelKey", "Label", Line),
];

/// The fields of a kind, the main one first. None for a kind that cannot be queried.
pub(super) fn fields(kind: &str) -> &'static [Field] {
    match kind {
        "prometheus" => PROMETHEUS,
        "loki" => LOKI,
        "postgres" | "grafana-postgresql-datasource" | "mysql" => SQL,
        "testdata" | "grafana-testdata-datasource" => TESTDATA,
        "-- Grafana --" => GRAFANA,
        "influxdb" => INFLUXDB,
        "elasticsearch" | "grafana-opensearch-datasource" => SEARCH,
        "graphite" => GRAPHITE,
        "opentsdb" => OPENTSDB,
        "tempo" => TEMPO,
        "jaeger" => JAEGER,
        "zipkin" => ZIPKIN,
        "pyroscope" | "grafana-pyroscope-datasource" => PYROSCOPE,
        "parca" => PARCA,
        "cloudwatch" => CLOUDWATCH,
        "grafana-azure-monitor-datasource" => AZURE,
        "stackdriver" => GOOGLE,
        _ => &[],
    }
}

/// The fields of a query variable of this kind. None where its text says it all.
pub(super) fn variable_fields(kind: &str) -> &'static [Field] {
    match kind {
        "prometheus"
        | "loki"
        | "postgres"
        | "grafana-postgresql-datasource"
        | "mysql"
        | "testdata"
        | "grafana-testdata-datasource" => &[],
        "cloudwatch" => CLOUDWATCH_VARIABLE,
        "grafana-azure-monitor-datasource" => AZURE_VARIABLE,
        "stackdriver" => GOOGLE_VARIABLE,
        other => fields(other),
    }
}

/// The path of the text a query is mostly about.
pub(super) fn main(kind: &str) -> Option<&'static str> {
    fields(kind).first().map(|f| f.0)
}

pub(super) fn get<'a>(target: &'a Value, path: &str) -> &'a Value {
    path.split('.').fold(target, |value, key| match key.parse::<usize>() {
        Ok(index) => &value[index],
        Err(_) => &value[key],
    })
}

/// Writes at `path`, making what is missing. `null` removes, along with what that leaves empty.
pub(super) fn set(target: &mut Value, path: &str, value: Value) {
    let (key, rest) = path.split_once('.').map_or((path, None), |(k, r)| (k, Some(r)));
    let put = |place: &mut Value| match rest {
        Some(rest) => set(place, rest, value),
        None => *place = value,
    };
    match key.parse::<usize>() {
        Ok(index) => {
            if !target.is_array() {
                *target = json!([]);
            }
            if let Some(list) = target.as_array_mut() {
                while list.len() <= index {
                    list.push(Value::Null);
                }
                put(&mut list[index]);
                while list.last().is_some_and(Value::is_null) {
                    list.pop();
                }
            }
            if target.as_array().is_some_and(Vec::is_empty) {
                *target = Value::Null;
            }
        }
        Err(_) => {
            if !target.is_object() {
                *target = Value::Object(Map::new());
            }
            put(&mut target[key]);
            if let Some(map) = target.as_object_mut() {
                if map.get(key).is_some_and(Value::is_null) {
                    map.remove(key);
                }
                if map.is_empty() {
                    *target = Value::Null;
                }
            }
        }
    }
}

/// What a box shows for a stored value.
fn shown(shape: Shape, value: &Value) -> String {
    let one = |value: &Value| match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let joined = |list: &[Value], with: &str| list.iter().map(one).collect::<Vec<_>>().join(with);
    match (shape, value) {
        (Tick(unset), value) => value.as_bool().unwrap_or(unset).to_string(),
        // A list of named things, such as log groups with their ARN, shows the name of each.
        (List, Value::Array(list)) => {
            let named = |v: &Value| {
                v["arn"]
                    .as_str()
                    .or_else(|| v["name"].as_str())
                    .or_else(|| v["tag"].as_str())
                    .map(str::to_owned)
            };
            let each = list.iter().map(|v| named(v).unwrap_or_else(|| one(v)));
            each.collect::<Vec<_>>().join(", ")
        }
        (Words, Value::Array(list)) => joined(list, " "),
        // The parts of an InfluxQL builder query, and OpenTSDB filters.
        (Line | Text, Value::Array(list))
            if list
                .iter()
                .any(|v| v.is_array() || v["params"].is_array() || v["key"].is_string() || v["tagk"].is_string()) =>
        {
            let part = |v: &Value| {
                let params = |v: &Value| {
                    let all = v["params"].as_array().into_iter().flatten().map(one);
                    format!("{}({})", one(&v["type"]), all.collect::<Vec<_>>().join(", "))
                };
                if let Some(parts) = v.as_array() {
                    parts.iter().map(params).collect::<Vec<_>>().join(" ")
                } else if v["tagk"].is_string() {
                    format!("{}={}({})", one(&v["tagk"]), one(&v["type"]), one(&v["filter"]))
                } else if v["key"].is_string() {
                    let operator = v["operator"].as_str().unwrap_or("=");
                    format!("\"{}\" {operator} '{}'", one(&v["key"]), one(&v["value"]))
                } else {
                    params(v)
                }
            };
            list.iter().map(part).collect::<Vec<_>>().join("\n")
        }
        // Dimension filters of Azure metrics and trace conditions.
        (Text, Value::Array(list))
            if list
                .iter()
                .any(|v| v["dimension"].is_string() || v["property"].is_string()) =>
        {
            let line = |v: &Value| {
                let name = v["dimension"].as_str().or_else(|| v["property"].as_str());
                let operator = v["operator"].as_str().or_else(|| v["operation"].as_str());
                let values = v["filters"].as_array().map(|all| joined(all, ","));
                format!(
                    "{} {} {}",
                    name.unwrap_or_default(),
                    operator.unwrap_or("eq"),
                    values.unwrap_or_default()
                )
            };
            list.iter().map(line).collect::<Vec<_>>().join("\n")
        }
        // Conditions of a search as dashboards store them.
        (Text, Value::Array(list)) => {
            let line = |v: &Value| match v["tag"].as_str() {
                Some(tag) => {
                    let scope = v["scope"].as_str().filter(|s| matches!(*s, "span" | "resource"));
                    let name = scope.map_or_else(|| tag.to_owned(), |scope| format!("{scope}.{tag}"));
                    let operator = v["operator"].as_str().unwrap_or("=");
                    format!("{name}{operator}{}", one(&v["value"]))
                }
                None => one(v),
            };
            list.iter().map(line).collect::<Vec<_>>().join("\n")
        }
        // Script variables as dashboards write them.
        (Pairs, Value::Array(list)) if list.iter().all(|v| v["name"].is_string()) => {
            let line = |v: &Value| format!("{}={}", one(&v["name"]), one(&v["pipelineAgg"]));
            list.iter().map(line).collect::<Vec<_>>().join("\n")
        }
        (Pairs, Value::Object(map)) => {
            let line = |(name, value): (&String, &Value)| match value {
                Value::Array(list) => format!("{name}={}", joined(list, ",")),
                other => format!("{name}={}", one(other)),
            };
            map.iter().map(line).collect::<Vec<_>>().join("\n")
        }
        (_, value) => one(value),
    }
}

/// The stored form of what was typed, `null` for an empty box.
fn typed_value(shape: Shape, typed: &str) -> Value {
    if typed.is_empty() {
        return Value::Null;
    }
    let split = |by: &dyn Fn(char) -> bool| -> Value {
        json!(
            typed
                .split(by)
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>()
        )
    };
    match shape {
        Number => typed
            .parse::<i64>()
            .map(|n| json!(n))
            .or_else(|_| typed.parse::<f64>().map(|n| json!(n)))
            .unwrap_or_else(|_| json!(typed)),
        // Numbered choices are numbers to the clients that read them.
        Choice(_) => typed.parse::<i64>().map_or_else(|_| json!(typed), |n| json!(n)),
        List => split(&|c| c == ',' || c == '\n'),
        Words => split(&char::is_whitespace),
        Pairs => Value::Object(
            typed
                .lines()
                .filter_map(|line| line.split_once('='))
                .map(|(name, value)| {
                    let value = value.trim();
                    let value = match value.contains(',') {
                        true => json!(value.split(',').map(str::trim).collect::<Vec<_>>()),
                        false => json!(value),
                    };
                    (name.trim().to_owned(), value)
                })
                .filter(|(name, _)| !name.is_empty())
                .collect(),
        ),
        Line | Text | Tick(_) => json!(typed),
    }
}

/// What a box is for, by the start of its label: the box that decides, the labels, and the choices
/// they count for. The first match holds.
const WHEN: &[(&str, &str, &[&str])] = &[
    (
        "scenarioId",
        "Random walk: ",
        &["random_walk", "random_walk_table", "random_walk_with_error"],
    ),
    ("scenarioId", "CSV file", &["csv_file"]),
    ("scenarioId", "CSV", &["csv_content"]),
    ("scenarioId", "Points: ", &["manual_entry"]),
    ("scenarioId", "Pulse: ", &["predictable_pulse"]),
    ("scenarioId", "Wave: ", &["predictable_csv_wave"]),
    ("scenarioId", "Log lines", &["logs", "annotations"]),
    ("scenarioId", "Logs: ", &["logs"]),
    ("scenarioId", "Node graph: ", &["node_graph"]),
    ("scenarioId", "Trace: ", &["trace"]),
    ("scenarioId", "Exemplars", &["exemplars"]),
    ("scenarioId", "US states: ", &["usa"]),
    ("scenarioId", "Flaky: ", &["flaky_query"]),
    ("scenarioId", "Live: ", &["live"]),
    ("scenarioId", "Streaming: ", &["streaming_client"]),
    ("scenarioId", "Simulation: ", &["simulation"]),
    ("scenarioId", "Frames as", &["raw_frame"]),
    (
        "scenarioId",
        "Message of",
        &["errors_and_notices", "error_with_source", "flaky_query"],
    ),
    ("scenarioId", "Chance of", &["flaky_query"]),
    ("scenarioId", "Error source", &["error_with_source"]),
    ("queryMode", "Metrics", &[""]),
    ("queryMode", "Logs: ", &["Logs"]),
    ("queryMode", "Alarms: ", &["Annotations"]),
    ("queryType", "Metrics: ", &[""]),
    ("queryType", "Logs", &["Azure Log Analytics"]),
    ("queryType", "Resource graph", &["Azure Resource Graph"]),
    ("queryType", "Traces: ", &["Azure Traces"]),
    ("queryType", "Filters", &[""]),
    ("queryType", "PromQL: ", &["promQL"]),
    ("queryType", "MQL", &["timeSeriesQuery"]),
    ("queryType", "Objective: ", &["slo"]),
    ("queryType", "Search: ", &["search"]),
    ("queryType", "Heatmap of", &["heatmap"]),
    ("queryType", "Live measurements: ", &["measurements"]),
    ("queryType", "Annotations: ", &["annotations"]),
    ("queryType", "Annotations and", &["annotations", "search"]),
    ("queryType", "Time region: ", &["timeRegions"]),
];

/// One box of a query form.
pub(super) struct Input {
    pub(super) name: String,
    pub(super) label: &'static str,
    /// `line`, `text`, `number`, `choice` or `tick`.
    pub(super) shape: &'static str,
    pub(super) value: String,
    pub(super) options: Vec<(String, String)>,
    /// What an unset tick box means.
    pub(super) unset: bool,
    /// The box that decides whether this one counts, and its choices for which it does.
    pub(super) when: Option<(String, String)>,
}

/// The boxes of `fields` for a stored target, named `prefix` and the path.
pub(super) fn inputs(fields: &[Field], target: &Value, prefix: &str) -> Vec<Input> {
    fields
        .iter()
        .map(|&(path, label, shape)| {
            let value = shown(shape, get(target, path));
            let mut options: Vec<(String, String)> = Vec::new();
            let name = match shape {
                Line | List | Words => "line",
                Text | Pairs => "text",
                Number => "number",
                Tick(_) => "tick",
                Choice(all) => {
                    options = all.iter().map(|&(v, l)| (v.to_owned(), l.to_owned())).collect();
                    // A value the list does not know is offered as it is, so saving keeps it.
                    if !options.iter().any(|o| o.0 == value) {
                        options.push((value.clone(), value.clone()));
                    }
                    "choice"
                }
            };
            Input {
                name: format!("{prefix}{path}"),
                label,
                shape: name,
                value,
                options,
                unset: matches!(shape, Tick(true)),
                when: WHEN
                    .iter()
                    .find(|(by, start, _)| {
                        // The page draws the query type of the built-in source itself.
                        label.starts_with(start)
                            && fields
                                .iter()
                                .any(|f| f.0 == *by || (f.0 == "channel" && *by == "queryType"))
                    })
                    .map(|(by, _, choices)| (format!("{prefix}{by}"), choices.join("|"))),
            }
        })
        .collect()
}

/// Whether the form says anything for these fields: a filled box or a choice other than the
/// default. A tick box always has a value, so it alone does not make a query.
pub(super) fn said(fields: &[Field], form: &HashMap<String, String>, prefix: &str) -> bool {
    fields.iter().any(|&(path, _, shape)| {
        !matches!(shape, Tick(_))
            && form
                .get(&format!("{prefix}{path}"))
                .is_some_and(|v| !v.trim().is_empty())
    })
}

/// Writes the boxes of `fields` that changed into `target`.
pub(super) fn apply(fields: &[Field], target: &mut Value, form: &HashMap<String, String>, prefix: &str) {
    let before = target.clone();
    apply_since(fields, &before, target, form, prefix);
}

/// Like `apply`, for a target that was changed since the boxes showed `before`.
pub(super) fn apply_since(
    fields: &[Field],
    before: &Value,
    target: &mut Value,
    form: &HashMap<String, String>,
    prefix: &str,
) {
    for &(path, _, shape) in fields {
        let typed = form.get(&format!("{prefix}{path}"));
        let typed = match (shape, typed) {
            // An unticked box sends nothing, its marker says it was on the form.
            (Tick(_), typed) if form.contains_key(&format!("has_{prefix}{path}")) => typed.is_some().to_string(),
            (Tick(_), _) | (_, None) => continue,
            (_, Some(typed)) => typed.trim().replace("\r\n", "\n"),
        };
        if typed == shown(shape, get(before, path)).trim() {
            continue;
        }
        let value = match shape {
            Tick(_) => json!(typed == "true"),
            shape => typed_value(shape, &typed),
        };
        set(target, path, value);
        // Graphite reads the expanded target first, which no longer matches.
        if path == "target"
            && let Some(target) = target.as_object_mut()
        {
            target.remove("targetFull");
        }
    }
}

/// The KQL of the logs builder, `None` while no table is chosen. The conditions are KQL as typed:
/// whoever edits the query could write any other.
fn built_kql(builder: &Value) -> Option<String> {
    let table = builder["table"].as_str()?;
    let names = |key: &str| shown(List, &builder[key]);
    let mut query = table.to_owned();
    let conditions = builder["filters"].as_str().unwrap_or_default();
    for condition in conditions.lines().map(str::trim).filter(|line| !line.is_empty()) {
        query.push_str(&format!("\n| where {condition}"));
    }
    let group = names("groupBy");
    if !group.is_empty() {
        query.push_str(&format!("\n| summarize count() by {group}"));
    } else if !names("columns").is_empty() {
        query.push_str(&format!("\n| project {}", names("columns")));
    }
    if let Some(limit) = builder["limit"].as_i64() {
        query.push_str(&format!("\n| take {limit}"));
    }
    Some(query)
}

/// What a kind needs besides the boxes: Elasticsearch names its aggregations by id and needs one
/// to group by.
pub(super) fn finish(kind: &str, target: &mut Value) {
    if kind == "grafana-azure-monitor-datasource"
        && let Some(query) = built_kql(&target["azureLogAnalytics"]["builder"])
    {
        target["azureLogAnalytics"]["query"] = json!(query);
    }
    if !matches!(kind, "elasticsearch" | "grafana-opensearch-datasource") || target["queryType"] == "esql" {
        return;
    }
    if target["metrics"][0].is_null() {
        target["metrics"] = json!([{}]);
    }
    if target["metrics"][0]["type"].is_null() {
        target["metrics"][0]["type"] = json!("count");
    }
    let documents = ["logs", "raw_data", "raw_document"]
        .iter()
        .any(|d| target["metrics"][0]["type"] == *d);
    let grouped = target["bucketAggs"]
        .as_array()
        .is_some_and(|b| b.iter().any(|b| b["type"].is_string()));
    if !documents && !grouped {
        target["bucketAggs"] = json!([{ "type": "date_histogram" }]);
    }
    for (list, first) in [("metrics", 1), ("bucketAggs", 101)] {
        if let Some(entries) = target[list].as_array_mut() {
            entries.retain(|e| e["type"].is_string());
            for (i, entry) in entries.iter_mut().enumerate() {
                if entry["id"].is_null() {
                    entry["id"] = json!((first + i).to_string());
                }
            }
        }
    }
}

/// The stored query of a variable as the object its boxes edit. Text that is not one starts empty.
pub(super) fn variable_query(stored: &Value) -> Value {
    let parsed = stored.as_str().and_then(|text| serde_json::from_str(text).ok());
    match parsed.unwrap_or_else(|| stored.clone()) {
        object @ Value::Object(_) => object,
        _ => json!({}),
    }
}

/// The text a variable keeps for these fields. The variable list reads it as a query of the source.
pub(super) fn variable_text(kind: &str, mut query: Value) -> Value {
    match kind {
        "cloudwatch" => query["queryMode"] = json!("Variable"),
        "grafana-azure-monitor-datasource" | "stackdriver" => query["queryType"] = json!("Variable"),
        _ => finish(kind, &mut query),
    }
    json!(query.to_string())
}

#[cfg(test)]
mod tests;
