//! Data sources: per-org connection settings, their encrypted credentials and the health check.

pub mod alertmanager;
mod arrow;
mod aws_auth;
pub(crate) mod cache;
mod cloud;
mod dataplane;
pub(crate) mod egress;
pub(crate) mod wrapping;
pub(crate) use cloud::sigv4 as aws_signature;
mod builtin;
pub(crate) mod correlations;
mod elastic;
mod expr;
mod flight;
mod grpc;
pub(crate) mod http;
mod influx;
pub(crate) mod lbac;
#[cfg(test)]
mod lbac_tests;
mod lookup;
pub(crate) mod matchers;
mod parca;
pub(crate) mod places;
mod proxy;
pub(crate) use proxy::escapes;
mod pyroscope;
pub mod query;
pub(crate) mod reducers;
pub mod remote_write;
pub mod ruler;
mod shards;
mod sigv4;
mod socks;
mod sql;
mod sqlexpr;
mod testdata;
pub(crate) use testdata::{sim_channel, sim_rows};
mod traces;
pub mod transform;
mod tsdb;

use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead as _, AeadCore as _, KeyInit as _, OsRng, Payload},
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use crate::{AppState, access, alerting::contact_points, error::Error, platform, session::Session};

const NONCE_BYTES: usize = 12;
const MIN_KEY_BYTES: usize = 32;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/datasources", get(list).post(create))
        .route("/api/datasources/uid/{uid}", get(by_uid).put(update).delete(remove_uid))
        .route("/api/datasources/uid/{uid}/health", get(health))
        .route("/api/datasources/name/{name}", get(by_name).delete(remove_name))
        .route("/api/datasources/id/{name}", get(id_by_name))
        .route("/api/ds/query", post(query::handle))
        .merge(alertmanager::router())
        .merge(proxy::router())
        .merge(cache::router())
        .merge(lbac::router())
        .merge(correlations::router())
        .layer(Extension(Key::from_env()))
}

/// Encrypts stored credentials. `owner` is bound into the ciphertext, so a blob moved to another
/// row does not open. Data sources use `org_id:uid`, other areas must add their own prefix.
#[derive(Clone)]
pub struct Key(Aes256Gcm);

/// The secret key a key service opened at start, see `wrapping`.
static UNWRAPPED: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Opens the wrapped secret key if `ZENITH_KEY_PROVIDER` names a key service, and returns the key
/// in use either way.
pub async fn unseal_key(env: &wrapping::Env<'_>) -> Result<String, String> {
    match wrapping::unwrap(env).await? {
        Some(key) => Ok(UNWRAPPED.get_or_init(|| key).clone()),
        None => env("ZENITH_SECRET_KEY").ok_or_else(|| "ZENITH_SECRET_KEY is not set".into()),
    }
}

impl Key {
    /// Refuses to start without a key. Losing or changing it makes stored credentials unreadable.
    pub(crate) fn from_env() -> Self {
        let value = if cfg!(test) {
            "test-key-test-key-test-key-test-key".to_owned()
        } else if let Some(key) = UNWRAPPED.get() {
            key.clone()
        } else {
            std::env::var("ZENITH_SECRET_KEY").unwrap_or_default()
        };
        Self::new(&value).unwrap_or_else(|| panic!("ZENITH_SECRET_KEY must be set to at least {MIN_KEY_BYTES} bytes"))
    }

    fn new(value: &str) -> Option<Self> {
        (value.len() >= MIN_KEY_BYTES).then(|| Self(Aes256Gcm::new(&Sha256::digest(value.as_bytes()))))
    }

    pub(crate) fn seal(&self, owner: &str, secrets: &Secrets) -> Result<Vec<u8>, Error> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let plain = json!(secrets).to_string();
        let sealed = self
            .0
            .encrypt(
                &nonce,
                Payload {
                    msg: plain.as_bytes(),
                    aad: owner.as_bytes(),
                },
            )
            .map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "Cannot encrypt credentials"))?;
        Ok([nonce.as_slice(), &sealed].concat())
    }

    pub(crate) fn open(&self, owner: &str, stored: &[u8]) -> Result<Secrets, Error> {
        let broken = || {
            Error::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Stored credentials cannot be read with this ZENITH_SECRET_KEY",
            )
        };
        let (nonce, sealed) = stored.split_at_checked(NONCE_BYTES).ok_or_else(broken)?;
        let payload = Payload {
            msg: sealed,
            aad: owner.as_bytes(),
        };
        let plain = self
            .0
            .decrypt(Nonce::from_slice(nonce), payload)
            .map_err(|_| broken())?;
        serde_json::from_slice(&plain).map_err(|_| broken())
    }
}

/// What the operator may change about queries and outbound requests.
#[derive(Clone)]
pub(crate) struct Limits {
    pub timeout: Duration,
    pub dial_timeout: Duration,
    pub keep_alive: Duration,
    pub response_bytes: usize,
    pub rows: usize,
    pub concurrent_queries: usize,
    pub user_agent: String,
    pub log_requests: bool,
    pub expressions: bool,
    /// Bytes one math operation between two queries may produce, 0 for no bound.
    pub math_memory: usize,
    /// The SOCKS proxy that data sources may ask for.
    pub socks: Option<socks::Server>,
    /// Whether HTTP data sources may sign with AWS Signature Version 4, and whether that is logged.
    pub sigv4: bool,
    pub sigv4_log: bool,
    /// `host:port` pairs, the only ones the data source proxy passes requests to. Empty for all.
    pub proxy_whitelist: String,
    /// Hosts no request goes to, and what is taken off each request. Empty for none.
    pub deny_hosts: String,
    pub drop_headers: String,
    pub drop_cookies: String,
    pub series: usize,
    pub send_user_header: bool,
    pub forward_user_agent: bool,
    /// Ways a CloudWatch data source may sign in. All but `keys` use the server's own identity.
    pub aws_providers: String,
    pub aws_assume_role: bool,
    pub aws_external_id: String,
    pub aws_session_seconds: usize,
    pub aws_list_metrics_pages: usize,
    pub google_machine_identity: bool,
    /// Lets a data source sign its requests in to Azure.
    pub azure_auth: bool,
    pub azure_cloud: String,
    pub azure_clouds: String,
    pub azure_managed_identity: bool,
    pub azure_managed_identity_client: String,
    pub azure_workload_identity: bool,
    pub azure_workload_tenant: String,
    pub azure_workload_client: String,
    pub azure_workload_token_file: String,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            dial_timeout: Duration::from_secs(5),
            keep_alive: Duration::from_secs(30),
            response_bytes: 16 << 20,
            rows: 10_000,
            concurrent_queries: 10,
            user_agent: "Zenith".into(),
            log_requests: false,
            expressions: true,
            math_memory: 1 << 30,
            socks: None,
            sigv4: false,
            sigv4_log: false,
            proxy_whitelist: String::new(),
            deny_hosts: String::new(),
            drop_headers: String::new(),
            drop_cookies: String::new(),
            series: usize::MAX,
            send_user_header: false,
            forward_user_agent: false,
            aws_providers: "keys".into(),
            aws_assume_role: true,
            aws_external_id: String::new(),
            aws_session_seconds: 900,
            aws_list_metrics_pages: 500,
            google_machine_identity: false,
            azure_auth: false,
            azure_cloud: String::new(),
            azure_clouds: String::new(),
            azure_managed_identity: false,
            azure_managed_identity_client: String::new(),
            azure_workload_identity: false,
            azure_workload_tenant: String::new(),
            azure_workload_client: String::new(),
            azure_workload_token_file: String::new(),
        }
    }
}

impl Limits {
    fn from(settings: &platform::Settings) -> Self {
        let text = |key| platform::value(settings, key);
        let number = |key| text(key).and_then(|v| v.parse::<usize>().ok());
        let seconds = |key, or| number(key).map_or(or, |n| Duration::from_secs(n as u64));
        let base = Self::default();
        Self {
            timeout: seconds("dataproxy.timeout", base.timeout),
            dial_timeout: seconds("dataproxy.dialTimeout", base.dial_timeout),
            keep_alive: seconds("dataproxy.keep_alive_seconds", base.keep_alive),
            response_bytes: number("dataproxy.response_limit").unwrap_or(base.response_bytes),
            rows: number("dataproxy.row_limit").unwrap_or(base.rows),
            // The smaller of the two settings that bound it.
            concurrent_queries: [
                number("datasources.concurrent_query_count"),
                number("query.concurrent_query_limit"),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(base.concurrent_queries),
            series: number("dataproxy.series_limit").unwrap_or(base.series),
            send_user_header: text("dataproxy.send_user_header") == Some("true"),
            forward_user_agent: text("dataproxy.forward_user_agent") == Some("true"),
            user_agent: text("dataproxy.user_agent").map_or(base.user_agent, str::to_owned),
            log_requests: text("dataproxy.logging") == Some("true"),
            expressions: text("expressions.enabled") != Some("false"),
            math_memory: number("expressions.math_expression_memory_limit").unwrap_or(base.math_memory),
            sigv4: text("auth.sigv4_auth_enabled") == Some("true"),
            sigv4_log: text("auth.sigv4_verbose_logging") == Some("true"),
            deny_hosts: text("security.egress.host_deny_list").unwrap_or_default().to_owned(),
            drop_headers: text("security.egress.header_drop_list").unwrap_or_default().to_owned(),
            drop_cookies: text("security.egress.cookie_drop_list").unwrap_or_default().to_owned(),
            proxy_whitelist: text("security.data_source_proxy_whitelist")
                .unwrap_or_default()
                .to_owned(),
            socks: (text("secure_socks_datasource_proxy.enabled") == Some("true")).then(|| {
                let own = |name: &str| {
                    let key = format!("secure_socks_datasource_proxy.{name}");
                    platform::value(settings, &key).map(str::to_owned)
                };
                socks::Server {
                    address: own("proxy_address").unwrap_or_default(),
                    insecure: own("allow_insecure").is_some_and(|v| v == "true"),
                    root_ca: own("root_ca_cert"),
                    certificate: own("client_cert"),
                    key: own("client_key"),
                    server_name: own("server_name"),
                }
            }),
            azure_auth: text("auth.azure_auth_enabled") == Some("true"),
            azure_cloud: text("azure.cloud").unwrap_or_default().to_owned(),
            azure_clouds: text("azure.clouds_config").unwrap_or_default().to_owned(),
            azure_managed_identity: text("azure.managed_identity_enabled") == Some("true"),
            azure_managed_identity_client: text("azure.managed_identity_client_id").unwrap_or_default().to_owned(),
            azure_workload_identity: text("azure.workload_identity_enabled") == Some("true"),
            azure_workload_tenant: text("azure.workload_identity_tenant_id").unwrap_or_default().to_owned(),
            azure_workload_client: text("azure.workload_identity_client_id").unwrap_or_default().to_owned(),
            azure_workload_token_file: text("azure.workload_identity_token_file")
                .unwrap_or_default()
                .to_owned(),
            google_machine_identity: text("google.machine_identity_enabled") == Some("true"),
            aws_list_metrics_pages: number("aws.list_metrics_page_limit").unwrap_or(base.aws_list_metrics_pages),
            aws_providers: text("aws.allowed_auth_providers").map_or(base.aws_providers, str::to_owned),
            aws_assume_role: text("aws.assume_role_enabled") != Some("false"),
            aws_external_id: text("aws.external_id").unwrap_or_default().to_owned(),
            aws_session_seconds: text("aws.session_duration")
                .and_then(crate::alerting::duration)
                .map_or(base.aws_session_seconds, |seconds| seconds as usize),
        }
    }
}

static LIMITS: OnceLock<Limits> = OnceLock::new();

#[cfg(test)]
tokio::task_local! {
    /// Lets one test run under other limits than the rest.
    static TEST_LIMITS: Limits;
}

/// Called once at startup.
pub fn configure(settings: &platform::Settings) {
    let _ = LIMITS.set(Limits::from(settings));
}

pub(crate) fn limits() -> Limits {
    #[cfg(test)]
    if let Ok(limits) = TEST_LIMITS.try_with(Clone::clone) {
        return limits;
    }
    LIMITS.get().cloned().unwrap_or_default()
}

/// Who a request is made for, for the servers that the operator lets know it.
#[derive(Clone, Default)]
pub(crate) struct Caller {
    /// Filled once the session of the request is known.
    pub login: Arc<OnceLock<String>>,
    /// Whose teams decide what a data source with label rules answers.
    pub account: Arc<OnceLock<i64>>,
    /// The server itself asks, see `unattended`.
    pub server: bool,
    pub agent: Option<String>,
}

tokio::task_local! {
    static CALLER: Caller;
}

/// Every request has a caller, so no route has to remember to say who asks.
pub async fn calling(request: Request, next: Next) -> Response {
    let agent = request.headers().get(header::USER_AGENT).and_then(|v| v.to_str().ok());
    let caller = Caller {
        login: Arc::default(),
        account: Arc::default(),
        server: false,
        agent: agent.map(str::to_owned),
    };
    CALLER.scope(caller, next.run(request)).await
}

/// Runs the work of an alert rule, a recording rule or a scheduled report. No person asks, so data
/// sources with label rules are read in full, as upstream does. Only those two schedulers call this:
/// what a person saves for them to run is checked by `lbac::require_unlimited`.
pub(crate) fn unattended<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let server = Caller {
        server: true,
        ..Caller::default()
    };
    CALLER.scope(server, work)
}

/// Called by the session extractor.
pub(crate) fn signed_in(login: &str, account: i64) {
    let _ = CALLER.try_with(|caller| {
        let _ = caller.account.set(account);
        caller.login.set(login.to_owned())
    });
}

pub(crate) fn caller() -> Caller {
    CALLER.try_with(Clone::clone).unwrap_or_default()
}

/// A spawned query runs for the caller, and under the limits, of its request.
pub(crate) fn inherit<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let work = CALLER.scope(caller(), work);
    #[cfg(test)]
    return TEST_LIMITS.scope(limits(), work);
    #[cfg(not(test))]
    work
}

pub(crate) type Secrets = BTreeMap<String, String>;

#[derive(Clone, Default, sqlx::FromRow)]
pub struct DataSource {
    id: i64,
    org_id: i64,
    uid: String,
    name: String,
    kind: String,
    access: String,
    url: String,
    db_user: String,
    db_name: String,
    basic_auth: bool,
    basic_auth_user: String,
    with_credentials: bool,
    is_default: bool,
    json_data: Value,
    secrets: Vec<u8>,
    version: i32,
    /// Label rules per team, see `lbac`.
    label_rules: Value,
    /// The rules that limit the person who asks. `None` until someone was looked up, so a source
    /// with rules that was loaded any other way answers nothing.
    #[sqlx(skip)]
    selectors: Option<Vec<String>>,
}

#[cfg(test)]
impl DataSource {
    /// A source that was never stored, for what only reads its settings.
    fn with_settings(kind: &str, json_data: Value) -> Self {
        Self {
            id: 0,
            org_id: 1,
            uid: "u".into(),
            name: "n".into(),
            kind: kind.into(),
            access: "proxy".into(),
            url: String::new(),
            db_user: String::new(),
            db_name: String::new(),
            basic_auth: false,
            basic_auth_user: String::new(),
            with_credentials: false,
            is_default: false,
            json_data,
            secrets: Vec::new(),
            version: 1,
            label_rules: Value::Null,
            selectors: None,
        }
    }
}

impl DataSource {
    fn owner(&self) -> String {
        format!("{}:{}", self.org_id, self.uid)
    }

    /// The API shape. Secret values never leave, only the names of the ones that are set.
    fn view(&self, key: &Key) -> Result<Value, Error> {
        let secrets = key.open(&self.owner(), &self.secrets)?;
        let set: BTreeMap<&String, bool> = secrets
            .keys()
            .filter(|name| !name.ends_with(crate::secure::MARK))
            .map(|name| (name, true))
            .collect();
        Ok(json!({
            "id": self.id,
            "uid": self.uid,
            "orgId": self.org_id,
            "name": self.name,
            "type": self.kind,
            "typeName": self.kind,
            "typeLogoUrl": "",
            "access": self.access,
            "url": self.url,
            "user": self.db_user,
            "database": self.db_name,
            "basicAuth": self.basic_auth,
            "basicAuthUser": self.basic_auth_user,
            "withCredentials": self.with_credentials,
            "isDefault": self.is_default,
            "jsonData": self.json_data,
            "secureJsonFields": set,
            "version": self.version,
            "readOnly": false,
        }))
    }
}

/// Both the create and the update body.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Settings {
    uid: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    access: String,
    url: String,
    user: String,
    database: String,
    basic_auth: bool,
    basic_auth_user: String,
    with_credentials: bool,
    is_default: bool,
    json_data: Option<serde_json::Map<String, Value>>,
    secure_json_data: Secrets,
    version: Option<i32>,
}

/// The rule groups a Prometheus or Loki source evaluates itself, for someone who may query it.
pub async fn ruler_groups(pool: &PgPool, me: &crate::session::Session, uid: &str) -> Result<serde_json::Value, Error> {
    let source = find_uid(pool, me.org_id, uid).await?;
    let asked = [serde_json::json!({ "datasource": uid })];
    crate::access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &asked).await?;
    let path = match source.kind.as_str() {
        "prometheus" => "api/v1/rules",
        "loki" => "prometheus/api/v1/rules",
        _ => return Err(bad("Rules are read from a Prometheus or Loki data source")),
    };
    let secrets = Key::from_env().open(&source.owner(), &source.secrets)?;
    let listed = async {
        let (client, base) = http::client(&source).await?;
        http::json(&source, &secrets, client.get(format!("{base}/{path}"))).await
    };
    let mut listed = listed.await.map_err(|error| {
        tracing::warn!(source = %source.uid, error, "the rules of a data source were not read");
        Error::new(StatusCode::BAD_GATEWAY, "The data source did not list its rules")
    })?;
    Ok(listed["data"]["groups"].take())
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn not_found() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Data source not found")
}

fn valid_id(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn check(new: &mut Settings) -> Result<(), Error> {
    new.name = new.name.trim().to_owned();
    new.url = new.url.trim().to_owned();
    if new.name.is_empty() || new.name.chars().count() > 190 {
        return Err(bad("Data source name must be 1 to 190 characters"));
    }
    if !valid_id(&new.kind, 64) {
        return Err(bad("Data source type is not valid"));
    }
    if new.access.is_empty() {
        new.access = "proxy".into();
    }
    if !new.url.is_empty() {
        http::check_url(&new.url).map_err(bad)?;
    }
    Ok(())
}

/// `jsonData.teamHttpHeaders` is where label rules are kept elsewhere. Zenith keeps them apart, so
/// writing them there, by the API or a provisioning file, is refused rather than silently ignored.
fn guard_rules(new: &Settings, old: Option<&Value>) -> Result<(), Error> {
    let written = new.json_data.as_ref().and_then(|data| data.get("teamHttpHeaders"));
    if written.is_none_or(|written| old.and_then(|old| old.get("teamHttpHeaders")) == Some(written)) {
        return Ok(());
    }
    Err(Error::new(
        StatusCode::FORBIDDEN,
        "Label rules are not part of jsonData, set them at /api/datasources/uid/{uid}/lbac/teams",
    ))
}

fn conflict(error: sqlx::Error) -> Error {
    match &error {
        sqlx::Error::Database(db) if db.is_unique_violation() => Error::new(
            StatusCode::CONFLICT,
            "A data source with this name or uid already exists",
        ),
        _ => error.into(),
    }
}

async fn find_uid(pool: &PgPool, org_id: i64, uid: &str) -> Result<DataSource, Error> {
    let mut found: DataSource = sqlx::query_as("SELECT * FROM data_source WHERE org_id = $1 AND uid = $2")
        .bind(org_id)
        .bind(uid)
        .fetch_optional(pool)
        .await?
        .ok_or_else(not_found)?;
    lbac::resolve(pool, &mut found).await?;
    Ok(found)
}

async fn find_name(pool: &PgPool, org_id: i64, name: &str) -> Result<DataSource, Error> {
    let mut found: DataSource = sqlx::query_as("SELECT * FROM data_source WHERE org_id = $1 AND name = $2")
        .bind(org_id)
        .bind(name)
        .fetch_optional(pool)
        .await?
        .ok_or_else(not_found)?;
    lbac::resolve(pool, &mut found).await?;
    Ok(found)
}

pub(crate) async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
) -> Result<Json<Value>, Error> {
    let rows: Vec<DataSource> = sqlx::query_as("SELECT * FROM data_source WHERE org_id = $1 ORDER BY name")
        .bind(me.org_id)
        .fetch_all(&pool)
        .await?;
    let mut views = Vec::new();
    for row in &rows {
        if need(&pool, &me, row, 1).await.is_ok() {
            views.push(row.view(&key)?);
        }
    }
    crate::boot::type_logos(&mut views);
    Ok(Json(Value::Array(views)))
}

pub(crate) async fn by_uid(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let row = find_uid(&pool, me.org_id, &uid).await?;
    need(&pool, &me, &row, 1).await?;
    Ok(Json(row.view(&key)?))
}

async fn by_name(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
    Path(name): Path<String>,
) -> Result<Json<Value>, Error> {
    let row = find_name(&pool, me.org_id, &name).await?;
    need(&pool, &me, &row, 1).await?;
    Ok(Json(row.view(&key)?))
}

async fn id_by_name(me: Session, State(pool): State<PgPool>, Path(name): Path<String>) -> Result<Json<Value>, Error> {
    let row = find_name(&pool, me.org_id, &name).await?;
    need(&pool, &me, &row, 1).await?;
    Ok(Json(json!({ "id": row.id })))
}

/// Data sources that the session may not use do not exist for it, ones it may not change are
/// refused.
async fn need(pool: &PgPool, me: &Session, row: &DataSource, level: i32) -> Result<(), Error> {
    let held = access::source_level(pool, me, &row.uid).await?.unwrap_or(0);
    if held < 1 {
        return Err(not_found());
    }
    if held < level {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "Your permission on this data source is too low",
        ));
    }
    Ok(())
}

fn saved(row: &DataSource, key: &Key, message: &str) -> Result<Json<Value>, Error> {
    Ok(Json(
        json!({ "id": row.id, "name": row.name, "message": message, "datasource": row.view(key)? }),
    ))
}

pub(crate) async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
    Json(mut new): Json<Settings>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    check(&mut new)?;
    guard_rules(&new, None)?;
    if new.uid.is_empty() {
        new.uid = hex::encode(&Aes256Gcm::generate_nonce(&mut OsRng)[..8]);
    }
    if !valid_id(&new.uid, 40) || new.uid == "__expr__" || new.uid == "-100" {
        return Err(bad("Data source uid must be 1 to 40 letters, digits, - or _"));
    }
    new.secure_json_data.retain(|_, value| !value.is_empty());
    crate::secure::refer(&pool, &me, &Secrets::new(), &mut new.secure_json_data).await?;
    let secrets = key.seal(&format!("{}:{}", me.org_id, new.uid), &new.secure_json_data)?;
    let mut tx = pool.begin().await?;
    // datasources.datasource_limit, per org.
    let full: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM server_setting WHERE key = 'datasources.datasource_limit'
         AND value::bigint <= (SELECT count(*) FROM data_source WHERE org_id = $1))",
    )
    .bind(me.org_id)
    .fetch_one(&mut *tx)
    .await?;
    if full {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "This org has its full number of data sources",
        ));
    }
    if new.is_default {
        sqlx::query("UPDATE data_source SET is_default = false WHERE org_id = $1")
            .bind(me.org_id)
            .execute(&mut *tx)
            .await?;
    }
    let row: DataSource = sqlx::query_as(
        "INSERT INTO data_source (org_id, uid, name, kind, access, url, db_user, db_name, basic_auth,
             basic_auth_user, with_credentials, is_default, json_data, secrets)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) RETURNING *",
    )
    .bind(me.org_id)
    .bind(&new.uid)
    .bind(&new.name)
    .bind(&new.kind)
    .bind(&new.access)
    .bind(&new.url)
    .bind(&new.user)
    .bind(&new.database)
    .bind(new.basic_auth)
    .bind(&new.basic_auth_user)
    .bind(new.with_credentials)
    .bind(new.is_default)
    .bind(Value::Object(new.json_data.unwrap_or_default()))
    .bind(secrets)
    .fetch_one(&mut *tx)
    .await
    .map_err(conflict)?;
    tx.commit().await?;
    saved(&row, &key, "Data source added")
}

pub(crate) async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
    Path(uid): Path<String>,
    Json(mut new): Json<Settings>,
) -> Result<Json<Value>, Error> {
    let old = find_uid(&pool, me.org_id, &uid).await?;
    need(&pool, &me, &old, 2).await?;
    check(&mut new)?;
    guard_rules(&new, Some(&old.json_data))?;
    if new.kind != old.kind && lbac::ruled(&old) {
        return Err(bad("Remove the label rules before changing the type"));
    }
    if new.version.is_some_and(|version| version != old.version) {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "Data source was changed by someone else",
        ));
    }
    // Stored credentials stay with the server they were entered for: otherwise an editor who does
    // not know a password could point the data source at their own server and receive it.
    // A type that keeps another address in `jsonData` must compare it here too.
    // Settings left out stay as they are.
    let readdressed = new.json_data.as_ref().is_some_and(|data| {
        let addresses = ["universeDomain", "tokenUri"];
        addresses
            .iter()
            .any(|name| data.get(*name).unwrap_or(&Value::Null) != &old.json_data[*name])
    });
    let moved = new.url != old.url || new.kind != old.kind || readdressed;
    let mut secrets = key.open(&old.owner(), &old.secrets)?;
    let own = |name: &&String| !name.ends_with(crate::secure::MARK);
    if moved
        && secrets
            .keys()
            .filter(own)
            .any(|name| !new.secure_json_data.contains_key(name))
    {
        return Err(bad("Enter the credentials again when the address changes"));
    }
    let stored = secrets.clone();
    new.secure_json_data.retain(|name, _| own(&name));
    secrets.append(&mut new.secure_json_data);
    secrets.retain(|_, value| !value.is_empty());
    crate::secure::refer(&pool, &me, &stored, &mut secrets).await?;
    let secrets = key.seal(&old.owner(), &secrets)?;
    let mut tx = pool.begin().await?;
    if new.is_default {
        sqlx::query("UPDATE data_source SET is_default = false WHERE org_id = $1")
            .bind(me.org_id)
            .execute(&mut *tx)
            .await?;
    }
    let row: DataSource = sqlx::query_as(
        "UPDATE data_source SET name = $3, kind = $4, access = $5, url = $6, db_user = $7, db_name = $8,
             basic_auth = $9, basic_auth_user = $10, with_credentials = $11, is_default = $12,
             json_data = $13, secrets = $14, version = version + 1
         WHERE org_id = $1 AND id = $2 AND version = $15 RETURNING *",
    )
    .bind(me.org_id)
    .bind(old.id)
    .bind(&new.name)
    .bind(&new.kind)
    .bind(&new.access)
    .bind(&new.url)
    .bind(&new.user)
    .bind(&new.database)
    .bind(new.basic_auth)
    .bind(&new.basic_auth_user)
    .bind(new.with_credentials)
    .bind(new.is_default)
    .bind(new.json_data.map_or(old.json_data, Value::Object))
    .bind(secrets)
    .bind(old.version)
    .fetch_optional(&mut *tx)
    .await
    .map_err(conflict)?
    .ok_or(Error::new(
        StatusCode::CONFLICT,
        "Data source was changed by someone else",
    ))?;
    tx.commit().await?;
    saved(&row, &key, "Data source updated")
}

async fn remove(pool: &PgPool, row: DataSource) -> Result<Json<Value>, Error> {
    sqlx::query("DELETE FROM data_source WHERE org_id = $1 AND id = $2")
        .bind(row.org_id)
        .bind(row.id)
        .execute(pool)
        .await?;
    Ok(Json(json!({ "message": "Data source deleted", "id": row.id })))
}

pub(crate) async fn remove_uid(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let row = find_uid(&pool, me.org_id, &uid).await?;
    need(&pool, &me, &row, 2).await?;
    remove(&pool, row).await
}

async fn remove_name(me: Session, State(pool): State<PgPool>, Path(name): Path<String>) -> Result<Json<Value>, Error> {
    let row = find_name(&pool, me.org_id, &name).await?;
    need(&pool, &me, &row, 2).await?;
    remove(&pool, row).await
}

/// Asks the server behind a data source whether it answers. The inner error says why it did not.
pub(crate) async fn check_health(
    pool: &PgPool,
    key: &Key,
    me: &Session,
    uid: &str,
) -> Result<Result<(), String>, Error> {
    let row = find_uid(pool, me.org_id, uid).await?;
    need(pool, me, &row, 1).await?;
    let secrets = key.open(&row.owner(), &row.secrets)?;
    Ok(query::health(&row, &secrets).await)
}

async fn health(
    me: Session,
    State(pool): State<PgPool>,
    Extension(key): Extension<Key>,
    Path(uid): Path<String>,
) -> Result<Response, Error> {
    let (status, state, message) = match check_health(&pool, &key, &me, &uid).await? {
        Ok(()) => (StatusCode::OK, "OK", "Connected, the data source answered".to_owned()),
        Err(message) => (StatusCode::BAD_REQUEST, "ERROR", message),
    };
    Ok((status, Json(json!({ "status": state, "message": message }))).into_response())
}

/// Creates the data source `uid` or replaces its settings, for file provisioning.
pub async fn provision(me: Session, pool: PgPool, uid: &str, entry: Value) -> anyhow::Result<()> {
    let mut new: Settings = serde_json::from_value(entry)?;
    new.version = None;
    let key = Extension(Key::from_env());
    let _ = match find_uid(&pool, me.org_id, uid).await {
        Ok(_) => update(me, State(pool), key, Path(uid.to_owned()), Json(new)).await?,
        Err(_) => create(me, State(pool), key, Json(new)).await?,
    };
    Ok(())
}

/// Encrypts every stored credential again with another key, all or nothing.
pub async fn rotate_key(pool: &PgPool, current: &str, next: &str) -> anyhow::Result<usize> {
    let short = || anyhow::anyhow!("A key has at least {MIN_KEY_BYTES} bytes");
    let (current, next) = (Key::new(current).ok_or_else(short)?, Key::new(next).ok_or_else(short)?);
    let mut tx = pool.begin().await?;
    let rows: Vec<DataSource> = sqlx::query_as("SELECT * FROM data_source FOR UPDATE")
        .fetch_all(&mut *tx)
        .await?;
    for row in &rows {
        let sealed = next.seal(&row.owner(), &current.open(&row.owner(), &row.secrets)?)?;
        sqlx::query("UPDATE data_source SET secrets = $2 WHERE id = $1")
            .bind(row.id)
            .bind(sealed)
            .execute(&mut *tx)
            .await?;
    }
    let points: Vec<(i64, i64, String, Vec<u8>)> =
        sqlx::query_as("SELECT id, org_id, uid, secrets FROM contact_point FOR UPDATE")
            .fetch_all(&mut *tx)
            .await?;
    for (id, org_id, uid, secrets) in &points {
        let owner = contact_points::owner(*org_id, uid);
        let sealed = next.seal(&owner, &current.open(&owner, secrets)?)?;
        sqlx::query("UPDATE contact_point SET secrets = $2 WHERE id = $1")
            .bind(id)
            .bind(sealed)
            .execute(&mut *tx)
            .await?;
    }
    let values = crate::secure::rotate(&mut tx, &current, &next).await?;
    let git = crate::git_sync::connections::rotate(&mut tx, &current, &next).await?;
    // Kept settings hold credentials sealed with the old key. They go, and the trigger of the
    // updates above keeps one new copy of each org's settings at commit.
    sqlx::query("DELETE FROM alert_configuration_history")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows.len() + points.len() + values + git)
}

/// A panel action sent with a data source's credentials, for someone who may query it.
pub(crate) async fn act(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    method: reqwest::Method,
    path: &str,
    headers: &reqwest::header::HeaderMap,
    body: Vec<u8>,
) -> Result<reqwest::StatusCode, String> {
    let may: Option<bool> = sqlx::query_scalar(
        "SELECT resource_level(org_id, 'datasources', id, $3, $4) >= 1 FROM data_source
         WHERE org_id = $1 AND uid = $2",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(pool)
    .await
    .map_err(|_| "The data source was not read")?;
    if may != Some(true) {
        return Err("Data source not found".into());
    }
    let source = find_uid(pool, me.org_id, uid)
        .await
        .map_err(|error| error.to_string())?;
    let secrets = Key::from_env()
        .open(&source.owner(), &source.secrets)
        .map_err(|error| error.to_string())?;
    let (status, _, _) = http::forward(&source, &secrets, method, path, headers, body).await?;
    Ok(status)
}

/// GET below a data source's URL, for variable options. The caller has checked the org.
pub async fn lookup(pool: &PgPool, org_id: i64, uid: &str, path: &str) -> Result<Value, String> {
    let text = |error: Error| error.to_string();
    let source = find_uid(pool, org_id, uid).await.map_err(text)?;
    let secrets = Key::from_env().open(&source.owner(), &source.secrets).map_err(text)?;
    let headers = reqwest::header::HeaderMap::new();
    let (status, _, body) = http::forward(&source, &secrets, reqwest::Method::GET, path, &headers, Vec::new()).await?;
    if !status.is_success() {
        return Err(format!("Data source answered {status}"));
    }
    serde_json::from_slice(&body).map_err(|_| "Data source did not answer with JSON".into())
}

#[cfg(test)]
mod tests;
