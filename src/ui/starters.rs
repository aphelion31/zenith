//! Ready-made dashboards of our own, one or two for each kind of source they query.
//! Dependencies: none. Main functions: offered, build. Side effects: None.

use serde_json::{Value, json};

/// (id, name, what it shows)
type Starter = (&'static str, &'static str, &'static str);

const PROMETHEUS: [Starter; 2] = [
    (
        "node",
        "Server overview",
        "Processor, memory, disk and network of hosts that run node_exporter.",
    ),
    (
        "prometheus",
        "Prometheus health",
        "Targets, samples, series and query time of the server itself.",
    ),
];
const LOKI: [Starter; 1] = [("lines", "Log overview", "How many lines arrive, and the latest ones.")];
const POSTGRES: [Starter; 1] = [(
    "database",
    "PostgreSQL overview",
    "Connections, sizes and the busiest tables.",
)];

/// What can be made for a source of this kind.
pub fn offered(kind: &str) -> &'static [Starter] {
    match kind {
        "prometheus" => &PROMETHEUS,
        "loki" => &LOKI,
        "postgres" | "grafana-postgresql-datasource" => &POSTGRES,
        _ => &[],
    }
}

/// (type, title, unit, query) of each panel. A `*` before a query asks for a table.
type Plan = (&'static str, &'static str, &'static str, &'static str);

fn plan(id: &str) -> &'static [Plan] {
    match id {
        "node" => &[
            ("stat", "Hosts up", "", "count(up{job=~\".*node.*\"} == 1)"),
            (
                "timeseries",
                "Processor in use",
                "percent",
                "100 * (1 - avg by (instance) (rate(node_cpu_seconds_total{mode=\"idle\"}[5m])))",
            ),
            (
                "timeseries",
                "Memory in use",
                "percent",
                "100 * (1 - node_memory_MemAvailable_bytes / node_memory_MemTotal_bytes)",
            ),
            (
                "bargauge",
                "Disk in use",
                "percent",
                "100 * (1 - node_filesystem_avail_bytes{fstype!~\"tmpfs|overlay\"} / node_filesystem_size_bytes)",
            ),
            (
                "timeseries",
                "Network received",
                "Bps",
                "sum by (instance) (rate(node_network_receive_bytes_total{device!=\"lo\"}[5m]))",
            ),
            (
                "timeseries",
                "Network sent",
                "Bps",
                "sum by (instance) (rate(node_network_transmit_bytes_total{device!=\"lo\"}[5m]))",
            ),
        ],
        "prometheus" => &[
            ("stat", "Targets up", "", "sum(up)"),
            ("stat", "Active series", "", "sum(prometheus_tsdb_head_series)"),
            (
                "timeseries",
                "Samples taken in a second",
                "",
                "rate(prometheus_tsdb_head_samples_appended_total[5m])",
            ),
            (
                "timeseries",
                "Query time, 90th percentile",
                "s",
                "prometheus_engine_query_duration_seconds{quantile=\"0.9\"}",
            ),
        ],
        "lines" => &[
            (
                "timeseries",
                "Lines by job",
                "",
                "sum by (job) (count_over_time({job=~\".+\"}[5m]))",
            ),
            ("logs", "Latest lines", "", "{job=~\".+\"}"),
        ],
        "database" => &[
            (
                "stat",
                "Connections",
                "",
                "*SELECT count(*) AS connections FROM pg_stat_activity",
            ),
            (
                "stat",
                "Database size",
                "bytes",
                "*SELECT pg_database_size(current_database()) AS size",
            ),
            (
                "table",
                "Largest tables",
                "",
                "*SELECT relname AS table, pg_total_relation_size(relid) AS bytes FROM pg_statio_user_tables \
              ORDER BY 2 DESC LIMIT 20",
            ),
            (
                "table",
                "Most read tables",
                "",
                "*SELECT relname AS table, seq_scan, idx_scan FROM pg_stat_user_tables \
              ORDER BY coalesce(seq_scan, 0) + coalesce(idx_scan, 0) DESC LIMIT 20",
            ),
        ],
        _ => &[],
    }
}

/// The dashboard of starter `id` on the source, `None` when that kind of source does not offer it.
pub fn build(id: &str, uid: &str, kind: &str) -> Option<Value> {
    let (_, name, description) = offered(kind).iter().find(|s| s.0 == id)?;
    let source = json!({ "type": kind, "uid": uid });
    let panels: Vec<Value> = plan(id)
        .iter()
        .enumerate()
        .map(|(i, (shape, title, unit, query))| {
            let mut target = json!({ "refId": "A", "datasource": source });
            match query.strip_prefix('*') {
                Some(sql) => (target["rawSql"], target["format"]) = (json!(sql), json!("table")),
                None => target["expr"] = json!(query),
            }
            json!({ "id": i + 1, "type": shape, "title": title, "datasource": source, "targets": [target],
                    "gridPos": { "x": (i % 2) * 12, "y": (i / 2) * 8, "w": 12, "h": 8 },
                    "fieldConfig": { "defaults": { "unit": unit } } })
        })
        .collect();
    Some(json!({ "title": name, "description": description, "panels": panels }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_starter_builds_panels_on_its_source() {
        for kind in ["prometheus", "loki", "postgres"] {
            for (id, ..) in offered(kind) {
                let board = build(id, "s", kind).unwrap();
                let panels = board["panels"].as_array().unwrap();
                assert!(!panels.is_empty(), "{id}");
                assert!(panels.iter().all(|p| p["targets"][0]["datasource"]["uid"] == "s"));
            }
        }
        assert!(build("node", "s", "loki").is_none());
    }
}
