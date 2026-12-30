//! Running the server: settings from the environment, health, and the command line.

use anyhow::{Context as _, bail};
use axum::http::{HeaderName, HeaderValue, header};
use axum::response::Response;
use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use axum::{extract::Request, middleware::Next, response::IntoResponse as _};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::{AppState, access, error::Error, orgs, session::Session};

pub const USAGE: &str = "usage: zenith [serve | version | plugins | migrate | create-org <name> | set-role <email> <Viewer|Editor|Admin> [org-id] | rotate-key | rotate-data-key]";

type Check = fn(&str) -> bool;

/// A content security policy that can be sent as it is. Placeholders are not filled in.
fn policy(value: &str) -> bool {
    !value.replace(FORM_HOSTS, "").contains('$') && HeaderValue::from_str(value).is_ok()
}

/// The one placeholder a policy may hold, for `security.form_action_additional_hosts`.
const FORM_HOSTS: &str = "$FORM_ACTION_ADDITIONAL_HOSTS";

/// Host names separated by spaces, with nothing that would start another directive.
fn hosts(value: &str) -> bool {
    value.chars().all(|c| c.is_ascii_alphanumeric() || " .-:*/".contains(c))
}

const DEFAULT_POLICY: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
     object-src 'none'; base-uri 'self'";

/// The headers that the security settings add to every response. Zenith is embedded by Orbit, so
/// embedding is only forbidden on request.
pub fn security_headers(settings: &Settings) -> Vec<(HeaderName, HeaderValue)> {
    let on = |key: &str, default: bool| value(settings, key).map_or(default, |v| v == "true");
    let mut found = Vec::new();
    let mut add = |name: HeaderName, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            found.push((name, value));
        }
    };
    if on("security.x_content_type_options", true) {
        add(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    }
    if on("security.x_xss_protection", false) {
        add(header::X_XSS_PROTECTION, "1; mode=block");
    }
    if !on("security.allow_embedding", true) {
        add(header::X_FRAME_OPTIONS, "deny");
        add(header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'");
    }
    if on("security.strict_transport_security", false) {
        let age = value(settings, "security.strict_transport_security_max_age_seconds").unwrap_or("86400");
        let mut text = format!("max-age={age}");
        if on("security.strict_transport_security_preload", false) {
            text += "; preload";
        }
        if on("security.strict_transport_security_subdomains", false) {
            text += "; includeSubDomains";
        }
        add(header::STRICT_TRANSPORT_SECURITY, &text);
    }
    for (switch, template, name) in [
        (
            "security.content_security_policy",
            "security.content_security_policy_template",
            header::CONTENT_SECURITY_POLICY,
        ),
        (
            "security.content_security_policy_report_only",
            "security.content_security_policy_report_only_template",
            header::CONTENT_SECURITY_POLICY_REPORT_ONLY,
        ),
    ] {
        if on(switch, false) {
            let hosts = value(settings, "security.form_action_additional_hosts").unwrap_or_default();
            let policy = value(settings, template).unwrap_or(DEFAULT_POLICY);
            add(name, &policy.replace(FORM_HOSTS, hosts));
        }
    }
    found
}

fn flag(value: &str) -> bool {
    matches!(value, "true" | "false")
}

fn positive(value: &str) -> bool {
    value.parse::<u32>().is_ok_and(|n| n > 0)
}

fn count(value: &str) -> bool {
    value.parse::<u32>().is_ok()
}

fn web(value: &str) -> bool {
    // A login in the address would be stored and shown with it.
    reqwest::Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https") && url.username().is_empty() && url.password().is_none()
    })
}

fn span(value: &str) -> bool {
    crate::alerting::duration(value).is_some_and(|seconds| seconds > 0)
}

fn limit(value: &str) -> bool {
    value.parse::<i64>().is_ok_and(|n| n >= -1)
}

/// A page of Zenith itself, other than the one it would be shown instead of.
fn local_page(value: &str) -> bool {
    value.len() > 1
        && value.starts_with('/')
        && !value.starts_with("//")
        && !value.chars().any(|c| c == '\\' || c.is_whitespace() || c.is_control())
}

/// The `from`, `to` and name of each range in a JSON list, when it is one and names any.
pub fn quick_ranges(text: &str) -> Option<Vec<(String, String, String)>> {
    let list: Vec<Value> = serde_json::from_str(text).ok()?;
    let part = |range: &Value, key: &str| Some(range[key].as_str().filter(|v| !v.is_empty())?.to_owned());
    let ranges: Vec<_> = list
        .iter()
        .map(|range| Some((part(range, "from")?, part(range, "to")?, part(range, "display")?)))
        .collect::<Option<_>>()?;
    (!ranges.is_empty()).then_some(ranges)
}

/// The age public keys in a list separated by whitespace, when all of them are and there is one.
fn recipients(text: &str) -> Option<Vec<age::x25519::Recipient>> {
    let keys: Vec<_> = text
        .split_whitespace()
        .map(|key| key.parse().ok())
        .collect::<Option<_>>()?;
    (!keys.is_empty()).then_some(keys)
}

/// What helps someone find a fault, as a file name and its bytes: version, counts and settings,
/// which hold no secrets. Encrypted for `support_bundles.public_keys` when there are any.
pub async fn support_bundle(pool: &PgPool, statistics: Value) -> Result<(&'static str, Vec<u8>), Error> {
    let settings = all_settings(pool).await?;
    let bundle = json!({ "version": env!("CARGO_PKG_VERSION"), "statistics": statistics, "settings": settings });
    let bundle = format!("{bundle:#}").into_bytes();
    let Some(keys) = stored(pool, "support_bundles.public_keys").await else {
        return Ok(("zenith-support.json", bundle));
    };
    let failed = || Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The bundle could not be encrypted");
    let keys = recipients(&keys).ok_or_else(failed)?;
    let encryptor = age::Encryptor::with_recipients(keys.iter().map(|key| key as &dyn age::Recipient));
    let mut sealed = Vec::new();
    let mut writer = encryptor
        .map_err(|_| failed())?
        .wrap_output(&mut sealed)
        .map_err(|_| failed())?;
    std::io::Write::write_all(&mut writer, &bundle).map_err(|_| failed())?;
    writer.finish().map_err(|_| failed())?;
    Ok(("zenith-support.json.age", sealed))
}

/// What is left of the browser error allowance, and when that was counted.
static REPORTS: std::sync::Mutex<Option<(f64, std::time::Instant)>> = std::sync::Mutex::new(None);

fn allowance(per_second: f64, burst: f64) -> bool {
    let mut reports = REPORTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let left = reports.map_or(burst, |(left, at)| {
        (left + at.elapsed().as_secs_f64() * per_second).min(burst)
    });
    let spend = left >= 1.0;
    *reports = Some((if spend { left - 1.0 } else { left }, std::time::Instant::now()));
    spend
}

async fn number(pool: &PgPool, key: &str, default: f64) -> f64 {
    let set = stored(pool, key).await;
    set.and_then(|n| n.parse().ok()).unwrap_or(default)
}

#[derive(serde::Deserialize)]
struct Report {
    message: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    page: String,
    /// The trace id the page's requests carry, when it traces.
    #[serde(default)]
    trace: String,
}

/// Takes an error from a browser and writes it to the log, when `log.frontend.enabled` says so.
async fn report(
    _me: Session,
    State(pool): State<PgPool>,
    headers: axum::http::HeaderMap,
    Json(report): Json<Report>,
) -> Result<StatusCode, Error> {
    if stored(&pool, "log.frontend.enabled").await.as_deref() != Some("true") {
        return Err(Error::new(StatusCode::NOT_FOUND, "Browser errors are not collected"));
    }
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok());
    let agent = agent.unwrap_or_default().to_lowercase();
    let robot = ["bot", "crawler", "spider"].iter().any(|word| agent.contains(word));
    if robot && stored(&pool, "log.frontend.bot_filter_enabled").await.as_deref() == Some("true") {
        return Ok(StatusCode::NO_CONTENT);
    }
    let per_second = number(&pool, "log.frontend.log_endpoint_requests_per_second_limit", 3.0).await;
    let burst = number(&pool, "log.frontend.log_endpoint_burst_limit", 15.0).await;
    if !allowance(per_second, burst) {
        return Err(Error::new(StatusCode::TOO_MANY_REQUESTS, "Too many browser errors"));
    }
    let short = |text: &str| text.chars().take(2000).collect::<String>();
    // Debug formatting keeps a line break in the text from forging a log line.
    tracing::warn!(
        kind = ?short(&report.kind),
        page = ?short(&report.page),
        message = ?short(&report.message),
        trace = ?short(&report.trace),
        "browser report"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Every optional setting. `section.key` is read from `ZENITH_SECTION_KEY`.
const SETTINGS: &[(&str, Check)] = &[
    ("advisor.interval", |v| {
        crate::data::query::duration(v).is_some_and(|every| !every.is_zero())
    }),
    ("auditing.enabled", flag),
    ("secretscan.enabled", flag),
    ("secretscan.base_url", crate::access::leaks::private_address),
    ("secretscan.interval", |v| crate::data::query::duration(v).is_some()),
    ("secretscan.oncall_url", crate::access::leaks::private_address),
    ("secretscan.revoke", flag),
    ("security.egress.host_deny_list", |v| !v.is_empty()),
    ("security.egress.header_drop_list", |v| !v.is_empty()),
    ("security.egress.cookie_drop_list", |v| !v.is_empty()),
    ("auditing.file.path", |v| std::path::Path::new(v).is_absolute()),
    ("auditing.loki.url", |v| {
        v.starts_with("http://") || v.starts_with("https://")
    }),
    ("auditing.loki.tenant_id", |v| !v.is_empty()),
    ("emails.content_types", |v| {
        v.split(',')
            .all(|kind| matches!(kind.trim(), "text/html" | "text/plain"))
            && v.contains("text/plain")
    }),
    ("dashboards.catalogue_import", flag),
    ("dashboards.catalogue_url", |v| {
        v.starts_with("http://") || v.starts_with("https://")
    }),
    ("dashboards.default_home_dashboard_path", |v| {
        std::path::Path::new(v).is_absolute()
    }),
    (
        "datasources.default_allow_recording_rules_target_alerts_ui_toggle",
        flag,
    ),
    ("datasources.default_manage_alerts_ui_toggle", flag),
    ("sql_datasources.max_open_conns_default", count),
    ("sql_datasources.max_idle_conns_default", count),
    ("sql_datasources.max_conn_lifetime_default", count),
    ("secure_socks_datasource_proxy.show_ui", flag),
    ("date_formats.full_date", |v| !v.is_empty()),
    ("date_formats.interval_day", |v| !v.is_empty()),
    ("date_formats.interval_hour", |v| !v.is_empty()),
    ("date_formats.interval_millisecond", |v| !v.is_empty()),
    ("date_formats.interval_minute", |v| !v.is_empty()),
    ("date_formats.interval_month", |v| !v.is_empty()),
    ("date_formats.interval_second", |v| !v.is_empty()),
    ("date_formats.interval_year", |v| !v.is_empty()),
    ("date_formats.use_browser_locale", flag),
    ("date_formats.default_week_start", |v| {
        matches!(v, "browser" | "saturday" | "sunday" | "monday")
    }),
    ("date_formats.default_timezone", |v| {
        v == "browser" || v.eq_ignore_ascii_case("utc") || v.parse::<chrono_tz::Tz>().is_ok()
    }),
    ("log.console.level", |v| v.parse::<tracing::Level>().is_ok()),
    ("log.filters", |v| filters(v).is_some()),
    ("log.user_facing_default_error", |_| true),
    ("paths.logs", |v| std::path::Path::new(v).is_absolute()),
    ("metrics.basic_auth_username", |_| true),
    ("metrics.classic_http_histogram_enabled", flag),
    ("metrics.interval_seconds", positive),
    ("metrics.graphite.address", |v| v.contains(':')),
    ("metrics.graphite.prefix", |v| !v.contains(char::is_whitespace)),
    ("dashboard_cleanup.interval", |v| {
        crate::alerting::duration(v).is_some_and(|seconds| seconds >= 10)
    }),
    ("dashboard_cleanup.batch_size", positive),
    ("dashboards.min_refresh_interval", |v| {
        crate::alerting::duration(v).is_some()
    }),
    ("dashboards.panel_series_limit", positive),
    ("geomap.tile_url", |v| {
        web(v) && ["{z}", "{x}", "{y}"].iter().all(|part| v.contains(part))
    }),
    ("geomap.tile_attribution", |v| v.len() <= 200),
    ("geomap.pmtiles_url", web),
    ("geomap.default_baselayer_config", crate::ui::baselayer),
    ("geomap.enable_custom_baselayers", flag),
    ("explore.enabled", flag),
    ("explore.hide_logs_download", flag),
    ("storage.allow_unsanitized_svg_upload", flag),
    ("explore.defaultTimeOffset", |v| {
        crate::alerting::duration(v).is_some_and(|seconds| seconds > 0)
    }),
    ("profile.enabled", flag),
    ("annotations.tags_length", |v| {
        positive(v) && v.parse::<u32>().is_ok_and(|n| n <= 4096)
    }),
    ("annotations.cleanupjob_batchsize", positive),
    ("annotations.api.max_age", |v| crate::alerting::duration(v).is_some()),
    ("annotations.api.max_annotations_to_keep", |v| v.parse::<u32>().is_ok()),
    ("annotations.dashboard.max_age", |v| {
        crate::alerting::duration(v).is_some()
    }),
    ("annotations.dashboard.max_annotations_to_keep", |v| {
        v.parse::<u32>().is_ok()
    }),
    ("datasources.datasource_limit", positive),
    ("datasources.concurrent_query_count", positive),
    ("dataproxy.timeout", positive),
    ("dataproxy.dialTimeout", positive),
    ("dataproxy.keep_alive_seconds", positive),
    ("dataproxy.response_limit", positive),
    ("dataproxy.row_limit", positive),
    ("dataproxy.user_agent", |v| v.bytes().all(|b| (32..127).contains(&b))),
    ("dataproxy.logging", flag),
    ("expressions.enabled", flag),
    ("expressions.math_expression_memory_limit", |v| v.parse::<u64>().is_ok()),
    ("query.concurrent_query_limit", positive),
    ("dataproxy.series_limit", positive),
    ("dataproxy.send_user_header", flag),
    ("dataproxy.forward_user_agent", flag),
    ("auth.sigv4_auth_enabled", flag),
    ("auth.sigv4_verbose_logging", flag),
    ("security.data_source_proxy_whitelist", |v| {
        v.split_whitespace().all(|entry| entry.contains(':'))
    }),
    ("secure_socks_datasource_proxy.enabled", flag),
    ("secure_socks_datasource_proxy.allow_insecure", flag),
    ("secure_socks_datasource_proxy.proxy_address", |v| v.contains(':')),
    ("secure_socks_datasource_proxy.server_name", |v| !v.is_empty()),
    ("secure_socks_datasource_proxy.root_ca_cert", |v| {
        std::path::Path::new(v).is_absolute()
    }),
    ("secure_socks_datasource_proxy.client_cert", |v| {
        std::path::Path::new(v).is_absolute()
    }),
    ("secure_socks_datasource_proxy.client_key", |v| {
        std::path::Path::new(v).is_absolute()
    }),
    ("aws.allowed_auth_providers", |v| {
        v.split(',')
            .all(|p| matches!(p.trim(), "keys" | "default" | "credentials" | "ec2_iam_role"))
    }),
    ("aws.assume_role_enabled", flag),
    ("aws.list_metrics_page_limit", positive),
    ("google.machine_identity_enabled", flag),
    ("azure.cloud", |v| !v.is_empty()),
    ("azure.clouds_config", |v| !v.is_empty()),
    ("azure.managed_identity_enabled", flag),
    ("azure.managed_identity_client_id", |v| !v.is_empty()),
    ("azure.workload_identity_enabled", flag),
    ("azure.workload_identity_tenant_id", |v| !v.is_empty()),
    ("azure.workload_identity_client_id", |v| !v.is_empty()),
    ("azure.workload_identity_token_file", |v| !v.is_empty()),
    ("aws.external_id", |v| !v.is_empty()),
    ("aws.session_duration", |v| crate::alerting::duration(v).is_some()),
    ("provisioning.enabled", flag),
    ("provisioning.repository_types", |v| {
        v.split(['|', ','])
            .all(|kind| matches!(kind.trim(), "git" | "github" | "gitlab" | "bitbucket" | "local"))
    }),
    ("provisioning.public_root_url", web),
    ("provisioning.webhook_rate_limit_rps", count),
    ("provisioning.webhook_trusted_ip_header", |v| {
        v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }),
    ("provisioning.allow_insecure", flag),
    ("provisioning.allowed_targets", |v| {
        v.split(['|', ','])
            .all(|target| matches!(target.trim(), "folder" | "folderless"))
    }),
    ("provisioning.max_job_body_size", count),
    ("provisioning.resources", |v| {
        v.split(',').all(|entry| entry.trim().contains('/'))
    }),
    ("provisioning.connection_types", |v| {
        v.split(['|', ','])
            .all(|kind| matches!(kind.trim(), "github" | "githubOAuth" | "gitOAuth"))
    }),
    ("provisioning.max_repositories", count),
    ("provisioning.max_file_size", positive),
    ("provisioning.max_resources_per_repository", count),
    ("provisioning.min_sync_interval", span),
    ("provisioning.allowed_git_urls", |v| {
        v.split(',').all(|url| web(url.trim()))
    }),
    ("provisioning.sync_resource_timeout", span),
    ("public_dashboards.enabled", flag),
    ("query_history.enabled", flag),
    ("snapshots.enabled", flag),
    ("snapshots.public_mode", flag),
    ("unified_alerting.execute_alerts", flag),
    ("unified_alerting.ha_single_node_evaluation", flag),
    ("unified_alerting.screenshots.capture", flag),
    ("unified_alerting.screenshots.include_alert_history", flag),
    ("unified_alerting.screenshots.capture_timeout", |v| {
        crate::alerting::duration(v).is_some_and(|seconds| (1..=30).contains(&seconds))
    }),
    ("unified_alerting.screenshots.max_concurrent_screenshots", |v| {
        positive(v) && v.len() < 3
    }),
    ("unified_alerting.screenshots.upload_external_image_storage", flag),
    ("security.allow_embedding", flag),
    ("security.content_security_policy", flag),
    ("security.content_security_policy_template", policy),
    ("security.content_security_policy_report_only", flag),
    ("security.content_security_policy_report_only_template", policy),
    ("security.strict_transport_security", flag),
    ("security.strict_transport_security_max_age_seconds", positive),
    ("security.strict_transport_security_preload", flag),
    ("security.strict_transport_security_subdomains", flag),
    ("security.x_content_type_options", flag),
    ("security.x_xss_protection", flag),
    ("quota.global_alert_rule", limit),
    ("quota.global_api_key", limit),
    ("quota.global_correlations", limit),
    ("quota.global_dashboard", limit),
    ("quota.global_file", limit),
    ("quota.global_org", limit),
    ("quota.global_user", limit),
    ("quota.org_alert_rule", limit),
    ("quota.org_dashboard", limit),
    ("quota.org_data_source", limit),
    ("live.client_queue_max_size", positive),
    ("live.ha_engine", |v| matches!(v, "redis" | "nats")),
    ("live.ha_engine_address", |v| {
        v.contains(':') && !v.contains(['/', '@', ' '])
    }),
    ("live.ha_prefix", |v| {
        v.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
    }),
    ("live.max_connections", count),
    ("live.message_size_limit", positive),
    ("log.console.format", |v| matches!(v, "text" | "console" | "json")),
    ("metrics.enabled", flag),
    ("support_bundles.enabled", flag),
    ("support_bundles.server_admin_only", flag),
    ("support_bundles.public_keys", |v| recipients(v).is_some()),
    ("log.frontend.enabled", flag),
    ("log.frontend.custom_endpoint", |v| web(v) || local_page(v)),
    ("log.frontend.log_endpoint_requests_per_second_limit", positive),
    ("log.frontend.log_endpoint_burst_limit", positive),
    ("log.frontend.instrumentations_console_enabled", flag),
    ("log.frontend.instrumentations_csp_enabled", flag),
    ("log.frontend.bot_filter_enabled", flag),
    ("log.frontend.api_key", |v| !v.is_empty()),
    ("log.frontend.instrumentations_performance_enabled", flag),
    ("log.frontend.instrumentations_tracing_enabled", flag),
    ("log.frontend.track_resources", flag),
    ("instance_name", |v| {
        v.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    }),
    ("database.locking_attempt_timeout_sec", count),
    ("security.asset_sri_checks_enabled", flag),
    ("security.form_action_additional_hosts", hosts),
    ("server.cdn_url", web),
    ("server.protocol", |v| matches!(v, "http" | "https")),
    ("server.cert_file", |v| std::path::Path::new(v).is_absolute()),
    ("server.cert_key", |v| std::path::Path::new(v).is_absolute()),
    ("server.certs_watch_interval", |v| {
        crate::data::query::duration(v).is_some()
    }),
    ("server.min_tls_version", |v| matches!(v, "TLS1.2" | "TLS1.3")),
    ("server.enable_gzip", flag),
    ("metrics.disable_total_stats", flag),
    ("metrics.total_stats_collector_interval_seconds", positive),
    ("smtp.enable_tracing", flag),
    ("tracing.opentelemetry.custom_attributes", |v| {
        v.split(',').all(|pair| pair.contains(':'))
    }),
    ("tracing.opentelemetry.sampler_type", |v| {
        matches!(v, "const" | "probabilistic" | "rateLimiting" | "remote")
    }),
    ("tracing.opentelemetry.sampler_param", |v| {
        v.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0)
    }),
    ("tracing.opentelemetry.sampling_server_url", web),
    ("tracing.opentelemetry.filter_operational_endpoints", flag),
    ("tracing.opentelemetry.otlp.propagation", |v| {
        v.split(',').all(|name| matches!(name.trim(), "w3c" | "jaeger"))
    }),
    ("tracing.opentelemetry.file.path", |v| {
        std::path::Path::new(v).is_absolute()
    }),
    ("tracing.opentelemetry.file.max_file_size_bytes", |v| {
        v.parse::<u64>().is_ok_and(|n| n > 0)
    }),
    ("tracing.opentelemetry.file.capture_duration", span),
    ("server.read_timeout", |v| crate::alerting::duration(v).is_some()),
    ("server.router_logging", flag),
    ("tracing.opentelemetry.otlp.address", |v| {
        v.starts_with("http://") || v.starts_with("https://")
    }),
    ("database.max_idle_conn", count),
    ("database.max_open_conn", positive),
    ("database.conn_max_lifetime", positive),
    ("database.log_queries", flag),
    ("database.skip_migrations", flag),
    ("security.actions_allow_post_url", |v| v.starts_with('/')),
    ("rbac.permission_validation_enabled", flag),
    ("auth.azure_auth_enabled", flag),
    ("database.instrument_queries", flag),
    ("environment.local_file_system_available", flag),
    ("log.level", |v| v.parse::<tracing::Level>().is_ok()),
    ("paths.provisioning", |v| std::path::Path::new(v).is_absolute()),
    ("paths.permitted_provisioning_paths", |v| {
        v.split('|').all(|path| std::path::Path::new(path.trim()).is_absolute())
    }),
    ("provisioning.bootstrap_path", |v| std::path::Path::new(v).is_absolute()),
    ("quota.alerting_rule_evaluation_results", limit),
    ("recording_rules.max_write_concurrency", positive),
    ("recording_rules.enabled", flag),
    ("recording_rules.max_write_batch_size", positive),
    ("recording_rules.timeout", span),
    ("quota.alerting_rule_group_rules", limit),
    ("quota.org_api_key", limit),
    ("quota.org_user", limit),
    ("quota.user_org", limit),
    ("recording_rules.default_datasource_uid", |v| !v.is_empty()),
    ("remote.alertmanager.tenant", |v| !v.is_empty()),
    ("remote.alertmanager.timeout", span),
    ("remote.alertmanager.url", web),
    ("server.root_url", |v| {
        v.starts_with("https://") || v.starts_with("http://")
    }),
    ("service_accounts.token_expiration_day_limit", |v| {
        positive(v) && v.len() < 6
    }),
    ("unified_alerting.allowed_integrations", |v| !v.is_empty()),
    ("unified_alerting.alertmanager_max_silence_size_bytes", positive),
    ("unified_alerting.alertmanager_max_silences_count", positive),
    ("unified_alerting.alertmanager_max_template_output_bytes", count),
    ("unified_alerting.deleted_rule_retention", |v| {
        crate::alerting::duration(v).is_some()
    }),
    ("unified_alerting.disable_jitter", flag),
    ("unified_alerting.enabled", flag),
    ("unified_alerting.evaluation_timeout", span),
    ("unified_alerting.rule_version_record_limit", positive),
    ("unified_alerting.ignore_pending_for_no_data_and_error", flag),
    ("unified_alerting.initial_retry_delay", span),
    ("unified_alerting.limit_email_to_org_members", flag),
    ("unified_alerting.max_attempts", positive),
    ("unified_alerting.max_retry_delay", span),
    ("unified_alerting.randomization_factor", |v| {
        v.parse::<f64>().is_ok_and(|factor| (0.0..=1.0).contains(&factor))
    }),
    ("unified_alerting.reserved_labels.disabled_labels", |v| !v.is_empty()),
    ("unified_alerting.notification_history.loki_basic_auth_username", |v| {
        !v.is_empty()
    }),
    ("unified_alerting.notification_history.loki_remote_url", web),
    ("unified_alerting.notification_history.loki_tenant_id", |v| {
        !v.is_empty()
    }),
    ("unified_alerting.resolved_alert_retention", |v| {
        crate::alerting::duration(v).is_some()
    }),
    ("unified_alerting.scheduler_tick_interval", span),
    ("unified_alerting.min_interval", |v| {
        crate::alerting::duration(v).is_some_and(|seconds| seconds >= 10 && seconds % 10 == 0)
    }),
    ("unified_alerting.state_history.annotations.max_age", span),
    (
        "unified_alerting.state_history.annotations.max_annotations_to_keep",
        count,
    ),
    ("unified_alerting.state_history.enabled", flag),
    ("unified_alerting.state_history.backend", |v| {
        matches!(v, "annotations" | "loki" | "prometheus" | "multiple")
    }),
    ("unified_alerting.state_history.loki_basic_auth_username", |v| {
        !v.is_empty()
    }),
    ("unified_alerting.state_history.loki_max_query_length", span),
    ("unified_alerting.state_history.loki_max_query_size", positive),
    ("unified_alerting.state_history.loki_remote_read_url", web),
    ("unified_alerting.state_history.loki_remote_url", web),
    ("unified_alerting.state_history.loki_remote_write_url", web),
    ("unified_alerting.state_history.loki_tenant_id", |v| !v.is_empty()),
    ("unified_alerting.state_history.prometheus_metric_name", |v| {
        !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
    }),
    ("unified_alerting.state_history.prometheus_target_datasource_uid", |v| {
        !v.is_empty()
    }),
    ("unified_alerting.state_history.prometheus_write_timeout", span),
    ("unified_alerting.validate_template_external_url", flag),
    ("unified_alerting.state_history.primary", |v| {
        matches!(v, "annotations" | "loki")
    }),
    ("unified_alerting.state_history.secondaries", |v| {
        v.split(',').all(|name| matches!(name.trim(), "annotations" | "loki"))
    }),
    ("unified_alerting.disabled_orgs", |v| {
        v.split(',').all(|id| id.trim().parse::<i64>().is_ok())
    }),
    ("unified_alerting.execute_alerts", flag),
    ("unified_alerting.notification_history.enabled", flag),
    ("unified_alerting.prometheus_conversion.default_datasource_uid", |v| {
        !v.is_empty()
    }),
    (
        "unified_alerting.prometheus_conversion.max_request_body_bytes",
        positive,
    ),
    ("unified_alerting.prometheus_conversion.rule_query_offset", |v| {
        crate::alerting::duration(v).is_some()
    }),
    ("users.auto_assign_org", flag),
    // `detect` follows the browser; a language there is no catalogue of shows English.
    ("users.default_language", |v| {
        v.len() <= 16 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }),
    ("users.default_theme", |v| matches!(v, "dark" | "light" | "system")),
    ("users.home_page", local_page),
    ("users.last_seen_update_interval", |v| {
        crate::alerting::duration(v).is_some_and(|seconds| (300..=3600).contains(&seconds))
    }),
    ("time_picker.quick_ranges", |v| quick_ranges(v).is_some()),
    ("short_links.expire_time", |v| {
        v == "-1" || v.parse::<u16>().is_ok_and(|days| (1..=365).contains(&days))
    }),
    ("users.hidden_users", |v| !v.is_empty()),
    ("users.auto_assign_org_id", positive),
    ("users.auto_assign_org_role", |v| {
        matches!(v, "Viewer" | "Editor" | "Admin")
    }),
];

/// Settings that are default quotas: key, quota kind, quota target.
const QUOTAS: [(&str, &str, &str); 12] = [
    ("quota.org_alert_rule", "org", "alert_rule"),
    ("quota.global_api_key", "global", "api_key"),
    ("quota.global_correlations", "global", "correlation"),
    ("quota.global_dashboard", "global", "dashboard"),
    ("quota.global_file", "global", "file"),
    ("quota.global_org", "global", "org"),
    ("quota.global_user", "global", "user"),
    ("quota.org_dashboard", "org", "dashboard"),
    ("quota.org_data_source", "org", "data_source"),
    ("quota.org_api_key", "org", "api_key"),
    ("quota.org_user", "org", "org_user"),
    ("quota.user_org", "user", "org_user"),
];

pub type Settings = Vec<(&'static str, String)>;

/// Reads the settings that are set. A wrong value stops the server instead of being ignored.
pub fn read(env: impl Fn(&str) -> Option<String>) -> anyhow::Result<Settings> {
    let mut found = Vec::new();
    for &(key, valid) in SETTINGS {
        let name = format!("ZENITH_{}", key.replace('.', "_").to_uppercase());
        let Some(value) = env(&name).filter(|value| !value.is_empty()) else {
            continue;
        };
        if !valid(&value) {
            bail!("{name} has an invalid value");
        }
        found.push((key, value));
    }
    Ok(found)
}

pub fn value<'a>(settings: &'a Settings, key: &str) -> Option<&'a str> {
    settings.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str())
}

pub fn bind_address(env: impl Fn(&str) -> Option<String>) -> String {
    env("ZENITH_BIND").unwrap_or_else(|| "127.0.0.1:3000".into())
}

/// `name:level` pairs separated by spaces or commas, each the level of one part of the server.
pub fn filters(text: &str) -> Option<Vec<(String, tracing::Level)>> {
    text.split([' ', ','])
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, level) = pair.rsplit_once(':')?;
            Some((name.to_owned(), level.parse().ok()?))
        })
        .collect()
}

/// One stored setting, for code that has the database but not the settings read at start.
pub async fn stored(pool: &PgPool, key: &str) -> Option<String> {
    sqlx::query_scalar("SELECT value FROM server_setting WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, key, "a setting could not be read");
            None
        })
}

/// Gives a request `server.read_timeout` to send its body, 0 or unset gives it all the time it
/// takes. The headers are not covered.
pub fn read_timeout(router: Router, settings: &Settings) -> Router {
    let limit = value(settings, "server.read_timeout").and_then(crate::alerting::duration);
    let limit = u64::try_from(limit.unwrap_or_default()).unwrap_or_default();
    if limit == 0 {
        return router;
    }
    let limit = std::time::Duration::from_secs(limit);
    router.layer(axum::middleware::map_request(
        move |request: axum::extract::Request| async move { request.map(|body| deadline(body, limit)) },
    ))
}

/// The same body, which fails once `limit` has passed.
fn deadline(body: axum::body::Body, limit: std::time::Duration) -> axum::body::Body {
    use futures_util::StreamExt as _;
    let until = tokio::time::Instant::now() + limit;
    let chunks = futures_util::stream::unfold(Some(body.into_data_stream()), move |body| async move {
        let mut body = body?;
        match tokio::time::timeout_at(until, body.next()).await {
            Ok(chunk) => Some((chunk?, Some(body))),
            Err(_) => Some((Err(axum::Error::new("the request was not sent in time")), None)),
        }
    });
    axum::body::Body::from_stream(chunks)
}

/// Replaces the stored settings, so that removing a variable restores the default.
pub async fn store(pool: &PgPool, settings: &Settings) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM server_setting").execute(&mut *tx).await?;
    // Subject 0 holds the default quotas. No org or account has that id.
    sqlx::query("DELETE FROM quota WHERE subject_id = 0")
        .execute(&mut *tx)
        .await?;
    for (key, value) in settings {
        sqlx::query("INSERT INTO server_setting (key, value) VALUES ($1, $2)")
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        if let Some((_, kind, target)) = QUOTAS.iter().find(|quota| quota.0 == *key) {
            sqlx::query("INSERT INTO quota (kind, subject_id, target, max) VALUES ($1, 0, $2, $3::bigint)")
                .bind(kind)
                .bind(target)
                .bind(value)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await
}

/// The line `zenith version` prints.
pub fn version() -> String {
    let commit = std::env::var("ZENITH_COMMIT").unwrap_or_default();
    format!("zenith {} {commit}", env!("CARGO_PKG_VERSION"))
        .trim_end()
        .to_owned()
}

/// Runs one administration command and returns what to print.
pub async fn command(pool: &PgPool, args: &[&str]) -> anyhow::Result<String> {
    match args {
        ["create-org", name] => {
            let id = orgs::create(pool, name, None).await?;
            Ok(format!("Created org {id}"))
        }
        ["set-role", email, role, org @ ..] if org.len() <= 1 => {
            let org_id = match org.first() {
                Some(id) => id.parse().context("org-id must be a number")?,
                None => 1,
            };
            access::set_role(pool, org_id, email, role).await?;
            Ok(format!("{email} is now {role} of org {org_id}"))
        }
        _ => bail!(USAGE),
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/admin/settings", get(settings))
        .route("/api/frontend-log", axum::routing::post(report))
}

async fn health(State(pool): State<PgPool>) -> (StatusCode, Json<Value>) {
    let up = sqlx::query("SELECT 1").execute(&pool).await.is_ok();
    let status = if up {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let database = if up { "ok" } else { "failing" };
    (
        status,
        Json(json!({ "database": database, "version": env!("CARGO_PKG_VERSION"),
            "commit": std::env::var("ZENITH_COMMIT").unwrap_or_default() })),
    )
}

/// The optional settings in force, by section. Secrets are never stored, so never listed.
pub(crate) async fn settings(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_admin()?;
    Ok(Json(all_settings(&pool).await?))
}

async fn all_settings(pool: &PgPool) -> Result<Value, Error> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM server_setting")
        .fetch_all(pool)
        .await?;
    let mut sections = Map::new();
    for (key, value) in rows {
        let (section, name) = key.rsplit_once('.').unwrap_or(("", &key));
        let section = sections.entry(section).or_insert_with(|| json!({}));
        section[name] = value.into();
    }
    Ok(sections.into())
}

/// Adds the security headers, next to what a handler already set: a browser applies every policy.
pub fn secure(router: Router, headers: Vec<(HeaderName, HeaderValue)>) -> Router {
    router.layer(axum::middleware::map_response(move |mut response: Response| {
        for (name, value) in &headers {
            let repeatable = *name == header::CONTENT_SECURITY_POLICY;
            if repeatable || !response.headers().contains_key(name) {
                response.headers_mut().append(name, value.clone());
            }
        }
        std::future::ready(response)
    }))
}

/// Gzips text for browsers that take it, when `server.enable_gzip` asks for it.
pub fn compress(router: Router, settings: &Settings) -> Router {
    if value(settings, "server.enable_gzip") != Some("true") {
        return router;
    }
    router.layer(axum::middleware::from_fn(gzip))
}

async fn gzip(request: Request, next: Next) -> Response {
    let taken = request.headers().get(header::ACCEPT_ENCODING);
    let taken = taken.and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("gzip"));
    let response = next.run(request).await;
    let kind = response.headers().get(header::CONTENT_TYPE);
    let kind = kind.and_then(|v| v.to_str().ok()).unwrap_or_default();
    // A stream of events has to arrive as it is written.
    let text = kind.starts_with("text/") && !kind.starts_with("text/event-stream")
        || ["json", "javascript", "svg"].iter().any(|part| kind.contains(part));
    if !taken || !text || response.headers().contains_key(header::CONTENT_ENCODING) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let packed = async {
        let body = axum::body::to_bytes(body, usize::MAX).await.ok()?;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &body).ok()?;
        gz.finish().ok()
    };
    let Some(packed) = packed.await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .append(header::VARY, HeaderValue::from_static("accept-encoding"));
    Response::from_parts(parts, axum::body::Body::from(packed))
}

/// Features that a setting can switch off, by the paths that belong to them.
fn switched_off(path: &str, off: &[&str]) -> bool {
    off.iter().any(|key| match *key {
        "unified_alerting.enabled" => [
            "/alerting",
            "/api/alertmanager/",
            "/api/prometheus/",
            "/api/ruler/",
            "/api/v1/ngalert",
            "/api/v1/notifications/",
            "/api/v1/provisioning/alert-rules",
            "/api/v1/provisioning/contact-points",
            "/api/v1/provisioning/folder/",
            "/api/v1/provisioning/mute-timings",
            "/api/v1/provisioning/policies",
            "/api/v1/provisioning/templates",
            "/api/v1/rules",
            "/api/convert/",
        ]
        .iter()
        .any(|prefix| path.starts_with(prefix)),
        "public_dashboards.enabled" => path.starts_with("/api/public/") || path.contains("/public-dashboards"),
        "query_history.enabled" => path.starts_with("/api/query-history"),
        "explore.enabled" => path == "/explore" || path.starts_with("/explore/"),
        "profile.enabled" => path == "/profile",
        "snapshots.enabled" => {
            path.starts_with("/api/snapshots")
                || path.starts_with("/api/dashboard/snapshots")
                || path.starts_with("/d/") && path.ends_with("/snapshot")
        }
        _ => false,
    })
}

/// Answers 404 on the paths of features that are switched off.
pub fn switches(router: Router, settings: &Settings) -> Router {
    let off: Vec<&'static str> = settings
        .iter()
        .filter(|(_, value)| value == "false")
        .map(|(key, _)| *key)
        .collect();
    router.layer(axum::middleware::from_fn(move |request: Request, next: Next| {
        let gone = switched_off(request.uri().path(), &off);
        async move {
            if gone {
                Error::new(StatusCode::NOT_FOUND, "This feature is switched off").into_response()
            } else {
                next.run(request).await
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::testing::*;
    use tower::ServiceExt as _;

    #[test]
    fn every_setting_is_on_the_configuration_page() {
        let page = include_str!("../docs/guide/02.CONFIGURATION.md");
        let missing: Vec<&str> = SETTINGS
            .iter()
            .map(|(key, _)| *key)
            .filter(|key| !page.contains(&format!("| `{key}` |")))
            .collect();
        assert!(missing.is_empty(), "not in docs/guide/02.CONFIGURATION.md: {missing:?}");
    }

    #[tokio::test]
    async fn switched_off_features_are_not_found() {
        let status = |pairs: &[(&str, &str)], path: &'static str| {
            let router = Router::new().route("/{*path}", get(|| async { "ok" }));
            let router = switches(router, &from(pairs).unwrap());
            async move {
                let request = axum::http::Request::get(path).body(axum::body::Body::empty()).unwrap();
                router.oneshot(request).await.unwrap().status().as_u16()
            }
        };
        for (key, path) in [
            ("ZENITH_PUBLIC_DASHBOARDS_ENABLED", "/api/public/dashboards/t"),
            (
                "ZENITH_PUBLIC_DASHBOARDS_ENABLED",
                "/api/dashboards/uid/d/public-dashboards",
            ),
            ("ZENITH_QUERY_HISTORY_ENABLED", "/api/query-history"),
            ("ZENITH_EXPLORE_ENABLED", "/explore/metrics"),
            ("ZENITH_PROFILE_ENABLED", "/profile"),
            ("ZENITH_SNAPSHOTS_ENABLED", "/api/snapshots"),
            ("ZENITH_SNAPSHOTS_ENABLED", "/api/dashboard/snapshots"),
        ] {
            assert_eq!(status(&[(key, "false")], path).await, 404, "{path}");
            assert_eq!(status(&[(key, "true")], path).await, 200, "{path}");
            assert_eq!(status(&[(key, "false")], "/api/dashboards/uid/d").await, 200);
        }
    }

    #[tokio::test]
    async fn security_settings_become_response_headers() {
        let names = |pairs: &[(&str, &str)]| {
            let router = Router::new().route("/", get(|| async { "ok" }));
            let router = secure(router, security_headers(&from(pairs).unwrap()));
            async move {
                let request = axum::http::Request::get("/").body(axum::body::Body::empty()).unwrap();
                router.oneshot(request).await.unwrap().headers().clone()
            }
        };
        let plain = names(&[]).await;
        assert_eq!(plain["x-content-type-options"], "nosniff");
        for absent in [
            "x-frame-options",
            "strict-transport-security",
            "content-security-policy",
        ] {
            assert!(!plain.contains_key(absent), "{absent}");
        }
        let strict = names(&[
            ("ZENITH_SECURITY_ALLOW_EMBEDDING", "false"),
            ("ZENITH_SECURITY_X_CONTENT_TYPE_OPTIONS", "false"),
            ("ZENITH_SECURITY_X_XSS_PROTECTION", "true"),
            ("ZENITH_SECURITY_STRICT_TRANSPORT_SECURITY", "true"),
            ("ZENITH_SECURITY_STRICT_TRANSPORT_SECURITY_PRELOAD", "true"),
            ("ZENITH_SECURITY_CONTENT_SECURITY_POLICY", "true"),
            ("ZENITH_SECURITY_CONTENT_SECURITY_POLICY_REPORT_ONLY", "true"),
            (
                "ZENITH_SECURITY_CONTENT_SECURITY_POLICY_REPORT_ONLY_TEMPLATE",
                "default-src 'none'",
            ),
        ])
        .await;
        assert!(!strict.contains_key("x-content-type-options"));
        assert_eq!(strict["x-frame-options"], "deny");
        assert_eq!(strict["x-xss-protection"], "1; mode=block");
        assert_eq!(strict["strict-transport-security"], "max-age=86400; preload");
        assert_eq!(strict["content-security-policy-report-only"], "default-src 'none'");
        assert_eq!(strict.get_all("content-security-policy").iter().count(), 2);
        assert!(from(&[("ZENITH_SECURITY_CONTENT_SECURITY_POLICY_TEMPLATE", "a $NONCE")]).is_err());
    }

    fn from(pairs: &[(&str, &str)]) -> anyhow::Result<Settings> {
        read(|name| pairs.iter().find(|p| p.0 == name).map(|p| p.1.to_owned()))
    }

    async fn configure(pool: &PgPool, pairs: &[(&str, &str)]) {
        store(pool, &from(pairs).unwrap()).await.unwrap();
    }

    #[sqlx::test]
    async fn resource_quotas_hold_for_the_org_and_the_server(pool: PgPool) {
        let source = |uid: &str| json!({ "name": uid, "uid": uid, "type": "testdata" });
        let add = |uid: &'static str| status(&pool, "POST", "/api/datasources", ROOT, source(uid));
        configure(&pool, &[("ZENITH_QUOTA_ORG_DATA_SOURCE", "1")]).await;
        assert_eq!((add("one").await, add("two").await), (200, 403));
        configure(
            &pool,
            &[("ZENITH_QUOTA_GLOBAL_DASHBOARD", "1"), ("ZENITH_QUOTA_GLOBAL_ORG", "1")],
        )
        .await;
        assert_eq!(add("two").await, 200);
        let board = |uid: &str| json!({ "dashboard": { "uid": uid, "title": uid } });
        let save = |uid: &'static str| status(&pool, "POST", "/api/dashboards/db", ROOT, board(uid));
        assert_eq!((save("a").await, save("b").await), (200, 403));
        // Saving what exists is no new dashboard.
        let again = json!({ "dashboard": { "uid": "a", "title": "a2" }, "overwrite": true });
        assert_eq!(status(&pool, "POST", "/api/dashboards/db", ROOT, again).await, 200);
        let org = json!({ "name": "Second" });
        assert_eq!(status(&pool, "POST", "/api/orgs", ROOT, org).await, 403);
    }

    #[test]
    fn settings_come_from_the_environment_and_bad_values_are_refused() {
        let found = from(&[("ZENITH_LOG_LEVEL", "debug"), ("ZENITH_DATABASE_MAX_OPEN_CONN", "4")]).unwrap();
        assert_eq!(value(&found, "log.level"), Some("debug"));
        assert_eq!(value(&found, "database.max_open_conn"), Some("4"));
        assert!(from(&[]).unwrap().is_empty());
        for (name, bad) in [
            ("ZENITH_LOG_LEVEL", "loud"),
            ("ZENITH_DATABASE_MAX_OPEN_CONN", "0"),
            ("ZENITH_QUOTA_ORG_USER", "-2"),
            ("ZENITH_USERS_AUTO_ASSIGN_ORG", "yes"),
            ("ZENITH_USERS_AUTO_ASSIGN_ORG_ROLE", "Owner"),
        ] {
            assert!(from(&[(name, bad)]).is_err(), "{name}={bad}");
        }
        assert!(from(&[("ZENITH_EMAILS_CONTENT_TYPES", "text/html, text/plain")]).is_ok());
        for bad in ["text/html", "text/plain, image/png"] {
            assert!(from(&[("ZENITH_EMAILS_CONTENT_TYPES", bad)]).is_err(), "{bad}");
        }
        assert_eq!(bind_address(|_| None), "127.0.0.1:3000");
        assert_eq!(bind_address(|_| Some("0.0.0.0:80".into())), "0.0.0.0:80");
    }

    #[sqlx::test]
    async fn a_new_person_joins_the_configured_org_with_the_configured_role(pool: PgPool) {
        root(&pool, "POST", "/api/orgs", json!({ "name": "Ops" })).await;
        configure(
            &pool,
            &[
                ("ZENITH_USERS_AUTO_ASSIGN_ORG_ID", "2"),
                ("ZENITH_USERS_AUTO_ASSIGN_ORG_ROLE", "Editor"),
            ],
        )
        .await;
        let me = crate::tests::call(&pool, "GET", "/api/user", USER, None).await.1;
        assert_eq!((&me["orgId"], &me["orgRole"]), (&json!(2), &json!("Editor")));
    }

    #[sqlx::test]
    async fn passwords_are_never_stored_with_the_settings(pool: PgPool) {
        let url = "ZENITH_UNIFIED_ALERTING_STATE_HISTORY_LOKI_REMOTE_URL";
        configure(
            &pool,
            &[
                (url, "http://loki:3100"),
                (
                    "ZENITH_UNIFIED_ALERTING_STATE_HISTORY_LOKI_BASIC_AUTH_PASSWORD",
                    "hunter2",
                ),
                ("ZENITH_METRICS_BASIC_AUTH_PASSWORD", "hunter2"),
            ],
        )
        .await;
        let stored: Vec<String> = sqlx::query_scalar("SELECT value FROM server_setting")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(stored, ["http://loki:3100"]);
        let shown = crate::tests::call(&pool, "GET", "/api/admin/settings", ROOT, None)
            .await
            .1;
        assert!(!shown.to_string().contains("hunter2"), "{shown}");
        assert!(from(&[(url, "http://user:hunter2@loki:3100")]).is_err());
    }

    /// A signed-in page as a viewer sees it: status, where it sends them and the text.
    async fn visit(pool: &PgPool, path: &str) -> (u16, String, String) {
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut claims = crate::sso::tests::claims("user", now + 60);
        claims["email"] = json!("user@example.com");
        let request = axum::http::Request::get(path)
            .header(
                crate::sso::HEADER,
                crate::sso::tests::sign(crate::sso::tests::SECRET, &claims),
            )
            .body(axum::body::Body::empty())
            .unwrap();
        let state = AppState {
            pool: pool.clone(),
            secret: crate::sso::Secret::new(crate::sso::tests::SECRET).unwrap(),
        };
        let response = crate::app(state).oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let to = response.headers().get(header::LOCATION);
        let to = to.and_then(|to| to.to_str().ok()).unwrap_or_default().to_owned();
        let body = axum::body::to_bytes(response.into_body(), 1 << 22).await.unwrap();
        (status, to, String::from_utf8_lossy(&body).into_owned())
    }

    #[sqlx::test]
    async fn the_start_page_theme_and_quick_ranges_can_be_set(pool: PgPool) {
        viewer(&pool).await;
        let (status, _, html) = visit(&pool, "/").await;
        assert_eq!(status, 200);
        assert!(!html.contains("data-default-theme"));
        configure(&pool, &[("ZENITH_USERS_DEFAULT_THEME", "dark")]).await;
        assert!(visit(&pool, "/").await.2.contains("data-default-theme=\"dark\""));
        configure(&pool, &[("ZENITH_USERS_HOME_PAGE", "/explore")]).await;
        let (status, to, _) = visit(&pool, "/").await;
        assert_eq!((status, to.as_str()), (303, "/explore"));

        let ranges = r#"[{"from":"now-2m","to":"now","display":"Two minutes"}]"#;
        configure(&pool, &[("ZENITH_TIME_PICKER_QUICK_RANGES", ranges)]).await;
        let board = json!({ "dashboard": { "uid": "ranges", "title": "Ranges" } });
        root(&pool, "POST", "/api/dashboards/db", board).await;
        let (status, _, html) = visit(&pool, "/d/ranges").await;
        assert_eq!(status, 200);
        assert!(html.contains("Two minutes") && !html.contains("24 hours"), "{html}");

        for (name, bad) in [
            ("ZENITH_USERS_HOME_PAGE", "//evil.example"),
            ("ZENITH_USERS_HOME_PAGE", "/"),
            ("ZENITH_USERS_LAST_SEEN_UPDATE_INTERVAL", "1m"),
            ("ZENITH_TIME_PICKER_QUICK_RANGES", "[]"),
            ("ZENITH_SHORT_LINKS_EXPIRE_TIME", "366"),
        ] {
            assert!(from(&[(name, bad)]).is_err(), "{name}={bad}");
        }
    }

    #[sqlx::test]
    async fn last_seen_is_written_once_per_interval(pool: PgPool) {
        viewer(&pool).await;
        let age = async || -> bool {
            sqlx::query_scalar(
                "SELECT last_seen_at < now() - interval '1 minute' FROM account WHERE email = 'user@example.com'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let back = async || {
            sqlx::query("UPDATE account SET last_seen_at = now() - interval '2 minutes'")
                .execute(&pool)
                .await
                .unwrap();
        };
        configure(&pool, &[("ZENITH_USERS_LAST_SEEN_UPDATE_INTERVAL", "5m")]).await;
        back().await;
        viewer(&pool).await;
        assert!(age().await, "written again within the interval");
        configure(&pool, &[]).await;
        viewer(&pool).await;
        assert!(age().await, "written again within the default interval");
        sqlx::query("UPDATE account SET last_seen_at = now() - interval '16 minutes'")
            .execute(&pool)
            .await
            .unwrap();
        viewer(&pool).await;
        assert!(!age().await);
    }

    #[tokio::test]
    async fn text_is_gzipped_when_asked_for() {
        let send = |pairs: &[(&str, &str)], accept: &'static str| {
            let router = Router::new().route("/", get(|| async { "hello hello hello" }));
            let router = compress(router, &from(pairs).unwrap());
            async move {
                let request = axum::http::Request::get("/")
                    .header(header::ACCEPT_ENCODING, accept)
                    .body(axum::body::Body::empty())
                    .unwrap();
                let response = router.oneshot(request).await.unwrap();
                let coded = response.headers().contains_key(header::CONTENT_ENCODING);
                let body = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
                (coded, body)
            }
        };
        let on = [("ZENITH_SERVER_ENABLE_GZIP", "true")];
        let (coded, body) = send(&on, "br, gzip").await;
        assert!(coded);
        let mut plain = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&body[..]), &mut plain).unwrap();
        assert_eq!(plain, "hello hello hello");
        assert!(!send(&on, "br").await.0);
        assert!(!send(&[], "gzip").await.0);
    }

    #[test]
    fn form_hosts_fill_their_place_in_a_policy() {
        let settings = from(&[
            ("ZENITH_SECURITY_CONTENT_SECURITY_POLICY", "true"),
            (
                "ZENITH_SECURITY_CONTENT_SECURITY_POLICY_TEMPLATE",
                "form-action 'self' $FORM_ACTION_ADDITIONAL_HOSTS",
            ),
            ("ZENITH_SECURITY_FORM_ACTION_ADDITIONAL_HOSTS", "a.test b.test"),
        ])
        .unwrap();
        let headers = security_headers(&settings);
        assert!(
            headers
                .iter()
                .any(|(_, value)| value == "form-action 'self' a.test b.test")
        );
        assert!(from(&[("ZENITH_SECURITY_FORM_ACTION_ADDITIONAL_HOSTS", "a; script-src *")]).is_err());
    }

    #[sqlx::test]
    async fn browser_errors_are_taken_when_enabled_and_limited(pool: PgPool) {
        let body = json!({ "kind": "error", "message": "boom", "page": "/d/x" });
        let send = || status(&pool, "POST", "/api/frontend-log", USER, body.clone());
        assert_eq!(send().await, 404);
        configure(
            &pool,
            &[
                ("ZENITH_LOG_FRONTEND_ENABLED", "true"),
                ("ZENITH_LOG_FRONTEND_LOG_ENDPOINT_REQUESTS_PER_SECOND_LIMIT", "1"),
                ("ZENITH_LOG_FRONTEND_LOG_ENDPOINT_BURST_LIMIT", "2"),
            ],
        )
        .await;
        assert_eq!((send().await, send().await, send().await), (204, 204, 429));
        // The test browser calls itself one, so the filter only has to let it through.
        configure(
            &pool,
            &[
                ("ZENITH_LOG_FRONTEND_ENABLED", "true"),
                ("ZENITH_LOG_FRONTEND_BOT_FILTER_ENABLED", "true"),
            ],
        )
        .await;
        assert!(matches!(send().await, 204 | 429));
    }

    #[sqlx::test]
    async fn a_support_bundle_has_no_secret_and_can_be_encrypted(pool: PgPool) {
        configure(&pool, &[("ZENITH_USERS_AUTO_ASSIGN_ORG_ROLE", "Editor")]).await;
        let (name, plain) = support_bundle(&pool, json!({ "users": 1 })).await.unwrap();
        assert_eq!(name, "zenith-support.json");
        assert!(String::from_utf8(plain).unwrap().contains("auto_assign_org_role"));
        let identity = age::x25519::Identity::generate();
        let key = identity.to_public().to_string();
        configure(&pool, &[("ZENITH_SUPPORT_BUNDLES_PUBLIC_KEYS", &key)]).await;
        let (name, sealed) = support_bundle(&pool, json!({ "users": 1 })).await.unwrap();
        assert_eq!(name, "zenith-support.json.age");
        let opened = age::decrypt(&identity, &sealed).unwrap();
        assert!(String::from_utf8(opened).unwrap().contains("statistics"));
        assert!(from(&[("ZENITH_SUPPORT_BUNDLES_PUBLIC_KEYS", "not-a-key")]).is_err());
    }

    #[sqlx::test]
    async fn auto_assign_can_be_switched_off(pool: PgPool) {
        configure(&pool, &[("ZENITH_USERS_AUTO_ASSIGN_ORG", "false")]).await;
        assert_eq!(status(&pool, "GET", "/api/user", USER, Value::Null).await, 403);
        assert_eq!(status(&pool, "GET", "/api/user", ROOT, Value::Null).await, 200);
    }

    #[sqlx::test]
    async fn default_quotas_apply_until_an_org_has_its_own(pool: PgPool) {
        viewer(&pool).await;
        configure(&pool, &[("ZENITH_QUOTA_ORG_USER", "1")]).await;
        let new = json!({ "email": "new@example.com" });
        assert_eq!(status(&pool, "POST", "/api/admin/users", ROOT, new.clone()).await, 403);
        let listed = root(&pool, "GET", "/api/org/quotas", Value::Null).await;
        let users = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|q| q["target"] == "org_user")
            .unwrap();
        assert_eq!(users["limit"], 1);
        root(&pool, "PUT", "/api/orgs/1/quotas/org_user", json!({ "limit": -1 })).await;
        root(&pool, "POST", "/api/admin/users", new).await;
    }

    #[sqlx::test]
    async fn a_token_lifetime_limit_refuses_longer_and_endless_tokens(pool: PgPool) {
        configure(&pool, &[("ZENITH_SERVICE_ACCOUNTS_TOKEN_EXPIRATION_DAY_LIMIT", "1")]).await;
        let id = root(&pool, "POST", "/api/serviceaccounts", json!({ "name": "bot" })).await["id"].clone();
        let path = format!("/api/serviceaccounts/{id}/tokens");
        for ttl in [0, 86_401] {
            let body = json!({ "name": "t", "secondsToLive": ttl });
            assert_eq!(status(&pool, "POST", &path, ROOT, body).await, 400, "{ttl}");
        }
        root(&pool, "POST", &path, json!({ "name": "t", "secondsToLive": 86_400 })).await;
    }

    #[sqlx::test]
    async fn health_reports_the_database_and_only_a_superadmin_reads_settings(pool: PgPool) {
        let (code, body) = crate::tests::call(&pool, "GET", "/api/health", None, None).await;
        assert_eq!((code, &body["database"]), (200, &json!("ok")));
        configure(&pool, &[("ZENITH_USERS_AUTO_ASSIGN_ORG_ROLE", "Editor")]).await;
        assert_eq!(
            status(&pool, "GET", "/api/admin/settings", USER, Value::Null).await,
            403
        );
        let found = root(&pool, "GET", "/api/admin/settings", Value::Null).await;
        assert_eq!(found, json!({ "users": { "auto_assign_org_role": "Editor" } }));
        configure(&pool, &[]).await;
        assert_eq!(root(&pool, "GET", "/api/admin/settings", Value::Null).await, json!({}));
    }

    #[sqlx::test]
    async fn the_command_line_creates_orgs_and_sets_roles(pool: PgPool) {
        viewer(&pool).await;
        assert_eq!(command(&pool, &["create-org", "Ops"]).await.unwrap(), "Created org 2");
        assert!(command(&pool, &["create-org", "Ops"]).await.is_err());
        command(&pool, &["set-role", "user@example.com", "Admin"])
            .await
            .unwrap();
        command(&pool, &["set-role", "user@example.com", "Editor", "2"])
            .await
            .unwrap();
        let roles: Vec<String> = sqlx::query_scalar(
            "SELECT m.role FROM org_member m JOIN account a ON a.id = m.account_id
             WHERE a.email = 'user@example.com' ORDER BY m.org_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(roles, ["Admin", "Editor"]);
        for args in [
            &["set-role", "user@example.com", "Viewer"][..], // the last Admin of org 1
            &["set-role", "ghost@example.com", "Viewer"],
            &["set-role", "user@example.com", "Owner"],
            &["set-role", "user@example.com", "Viewer", "9"],
            &["nonsense"],
        ] {
            assert!(command(&pool, args).await.is_err(), "{args:?}");
        }
    }
}

#[cfg(test)]
mod read_timeout_tests {
    use axum::body::{Body, to_bytes};

    #[tokio::test]
    async fn a_body_that_stalls_is_given_up() {
        let stalled = Body::from_stream(futures_util::stream::pending::<Result<String, axum::Error>>());
        let short = std::time::Duration::from_millis(20);
        assert!(to_bytes(super::deadline(stalled, short), 100).await.is_err());
        let whole = super::deadline(Body::from("abc"), short);
        assert_eq!(to_bytes(whole, 100).await.unwrap(), "abc");
    }
}
