//! Zenith entry point: read the environment, then serve HTTP or run one administration command.

mod access;
mod advisor;
mod alerting;
#[cfg(test)]
mod api_fields;
mod apis;
mod audit;
mod avatar;
mod boot;
mod compat;
mod custom;
mod dashboards;
mod data;
mod error;
mod fonts;
mod frame;
mod frontend_api;
mod git_sync;
mod history;
mod issues;
mod live;
mod logs;
mod obs;
mod orgs;
#[cfg(test)]
mod permission_matrix;
mod platform;
mod plugins;
mod provision;
mod reports;
mod scopes;
mod secure;
mod session;
mod sso;
mod stars;
mod storage;
mod tls;
mod ui;
mod user_storage;
mod webapp;

use anyhow::Context as _;
use axum::{Json, Router, extract::FromRef, routing::get, serve::ListenerExt as _};
use serde_json::{Value, json};
use sqlx::{
    ConnectOptions as _, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use sso::Secret;
use std::{sync::Arc, time::Duration};
use tracing_subscriber::{
    filter::Targets,
    fmt,
    layer::{Layer as _, SubscriberExt as _},
    util::SubscriberInitExt as _,
};

#[derive(Clone, FromRef)]
pub struct AppState {
    pool: PgPool,
    secret: Secret,
}

fn app(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .merge(access::router())
        .merge(avatar::router())
        .merge(advisor::router())
        .merge(boot::router())
        .merge(alerting::router().route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            alerting::provenance::track,
        )))
        .merge(orgs::router())
        .merge(apis::router())
        .merge(dashboards::router())
        .merge(custom::router())
        .merge(ui::router())
        .merge(data::router())
        .merge(platform::router())
        .merge(plugins::router())
        .merge(reports::router())
        .merge(scopes::router())
        .merge(compat::router())
        .merge(user_storage::router())
        .merge(logs::router())
        .merge(stars::router())
        .merge(secure::router())
        .merge(provision::router())
        .merge(git_sync::router())
        .merge(history::router())
        .merge(issues::router())
        .merge(live::router())
        .merge(frontend_api::router())
        .merge(obs::router())
        .merge(webapp::router())
        .layer(axum::middleware::from_fn_with_state(state.clone(), boot::grafana_pages))
        .layer(axum::middleware::from_fn_with_state(state.clone(), access::rights::add))
        .layer(axum::middleware::from_fn(audit::record))
        .layer(axum::middleware::from_fn(data::calling))
        .layer(axum::middleware::from_fn(obs::observe))
        .with_state(state)
}

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
}

async fn shutdown() {
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler installs");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

fn required(name: &'static str) -> anyhow::Result<String> {
    std::env::var(name).with_context(|| format!("{name} is not set"))
}

/// The log, written to the terminal, and also to `paths.logs/zenith.log` when that is set.
fn logging(settings: &platform::Settings) -> anyhow::Result<Box<dyn tracing::Subscriber + Send + Sync>> {
    let get = |key| platform::value(settings, key);
    let level = get("log.console.level").or_else(|| get("log.level"));
    let level = level
        .and_then(|level| level.parse().ok())
        .unwrap_or(tracing::Level::INFO);
    let mut wanted = Targets::new().with_default(level);
    if let Some(named) = get("log.filters").and_then(platform::filters) {
        wanted = wanted.with_targets(named);
    }
    let file = match get("paths.logs") {
        Some(dir) => {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {dir}"))?;
            let path = std::path::Path::new(dir).join("zenith.log");
            let file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
            Some(Arc::new(file))
        }
        None => None,
    };
    let json = get("log.console.format") == Some("json");
    let queries =
        (get("database.instrument_queries") == Some("true")).then(|| obs::Queries.with_filter(obs::statements()));
    let registry = tracing_subscriber::registry().with(queries);
    let colours = file.is_none();
    Ok(if json {
        let copy = file.map(|file| fmt::layer().json().with_ansi(false).with_writer(file));
        let console = fmt::layer().json().with_ansi(colours);
        Box::new(registry.with(console.and_then(copy).with_filter(wanted)))
    } else {
        let copy = file.map(|file| fmt::layer().with_ansi(false).with_writer(file));
        let console = fmt::layer().with_ansi(colours);
        Box::new(registry.with(console.and_then(copy).with_filter(wanted)))
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // Answered from the binary and its files alone: no settings, no database.
    match args.as_slice() {
        ["version" | "--version" | "-v"] => {
            println!("{}", platform::version());
            return Ok(());
        }
        ["plugins"] => {
            println!("{}", boot::plugin_list());
            return Ok(());
        }
        _ => {}
    }
    let env = |name: &str| std::env::var(name).ok();
    let settings = platform::read(env)?;
    logging(&settings)?.init();
    data::configure(&settings);
    let filled = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    // Before anything reads or writes credentials.
    let secret_key = match filled("ZENITH_KEY_PROVIDER") {
        Some(_) => Some(data::unseal_key(&filled).await.map_err(anyhow::Error::msg)?),
        None => None,
    };
    match args.as_slice() {
        [] | ["serve"] => {}
        ["migrate"] => return migrate(&connect(&settings).await?, &settings).await,
        ["create-org", _] | ["set-role", _, _] | ["set-role", _, _, _] => {
            println!("{}", platform::command(&connect(&settings).await?, &args).await?);
            return Ok(());
        }
        ["rotate-data-key"] => {
            // A new secret key under the same key of the key service.
            let current = secret_key.context("ZENITH_KEY_PROVIDER is not set")?;
            let mut random = [0_u8; 32];
            getrandom::fill(&mut random)?;
            let next = hex::encode(random);
            // Wrapped before anything changes, and printed first so that it cannot be lost.
            let wrapped = data::wrapping::wrap(&filled, &next).await.map_err(anyhow::Error::msg)?;
            println!("ZENITH_KEY_WRAPPED={wrapped}");
            let count = data::rotate_key(&connect(&settings).await?, &current, &next).await?;
            println!("Encrypted {count} stored credentials with the new key, now set ZENITH_KEY_WRAPPED to it");
            return Ok(());
        }
        ["rotate-key"] => {
            let current = match secret_key {
                Some(key) => key,
                None => required("ZENITH_SECRET_KEY")?,
            };
            let next = required("ZENITH_NEW_SECRET_KEY")?;
            let count = data::rotate_key(&connect(&settings).await?, &current, &next).await?;
            println!(
                "Encrypted {count} data sources and contact points with the new key, now set ZENITH_SECRET_KEY to it"
            );
            return Ok(());
        }
        _ => anyhow::bail!(platform::USAGE),
    }
    // A certificate that cannot be read stops the start before anything else does.
    let https = tls::acceptor(&settings)?;
    live::relay::configure(&settings, env("ZENITH_LIVE_HA_ENGINE_PASSWORD"));
    let secret = Secret::new(&required("ZENITH_SSO_SECRET")?)?;
    let pool = connect(&settings).await?;
    if let Some(most) = platform::value(&settings, "database.max_idle_conn").and_then(|n| n.parse().ok()) {
        let pool = pool.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                trim_idle(&pool, most).await;
            }
        });
    }
    // `zenith migrate` still applies them when the server is told not to.
    if platform::value(&settings, "database.skip_migrations") != Some("true") {
        migrate(&pool, &settings).await?;
    }
    platform::store(&pool, &settings).await.context("store the settings")?;
    let images = storage::Storage::read(env)?.map(std::sync::Arc::new);
    let router = app(AppState {
        pool: pool.clone(),
        secret: secret.clone(),
    });
    let router = router.merge(storage::router(images.as_deref()));
    let router = match &images {
        // A webhook draws the previews of a pull request into it.
        Some(images) => router.layer(axum::Extension(images.clone())),
        None => router,
    };
    storage::sweep(images.clone());
    let router = platform::switches(router, &settings);
    let router = platform::compress(router, &settings);
    let router = platform::read_timeout(router, &settings);
    let router = platform::secure(router, platform::security_headers(&settings));
    for kind in [
        provision::Kind::DataSources,
        provision::Kind::Dashboards,
        provision::Kind::AccessControl,
        provision::Kind::Alerting,
        provision::Kind::Plugins,
    ] {
        for problem in provision::run(&pool, &secret, kind).await {
            tracing::warn!(%problem, "provisioning");
        }
    }
    let execute = ["unified_alerting.enabled", "unified_alerting.execute_alerts"]
        .iter()
        .all(|key| platform::value(&settings, key) != Some("false"));
    let alerts = execute.then(|| {
        let screenshots = alerting::screenshot::Screenshots::read(&settings, images);
        alerting::start(&pool, screenshots, shutdown())
    });
    tokio::spawn(reports::run(pool.clone()));
    tokio::spawn(issues::run(pool.clone()));
    tokio::spawn(provision::watch(pool.clone(), secret.clone()));
    tokio::spawn(git_sync::run(pool.clone()));
    tokio::spawn(secure::run(pool.clone()));
    access::leaks::start(&pool, &settings);
    let (notes, kept) = (pool.clone(), settings.clone());
    tokio::spawn(async move {
        let mut clock = tokio::time::interval(std::time::Duration::from_secs(600));
        loop {
            clock.tick().await;
            if let Err(error) = dashboards::annotations::cleanup(&notes, &kept).await {
                tracing::warn!(%error, "old annotations were not removed");
            }
            if let Err(error) = history::expire(&notes).await {
                tracing::warn!(%error, "old queries were not removed");
            }
        }
    });
    tokio::spawn(dashboards::trash::run(pool.clone()));
    let every = platform::value(&settings, "advisor.interval");
    if let Some(every) = every.and_then(data::query::duration) {
        tokio::spawn(advisor::schedule(pool.clone(), every));
    }
    obs::start(&settings, &pool, env("ZENITH_METRICS_BIND")).await?;
    audit::start(&settings);
    let bind = platform::bind_address(env);
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!(%bind, "zenith is listening");
    // Webhooks are rate limited by the address they come from.
    let service = router.into_make_service_with_connect_info::<std::net::SocketAddr>();
    match https {
        // `tap_io` is what lets a listener of our own pass on the address of the caller.
        Some(https) => {
            let listener = tls::listen(listener, https)?.tap_io(|_| {});
            axum::serve(listener, service)
                .with_graceful_shutdown(shutdown())
                .await?;
        }
        None => {
            axum::serve(listener, service)
                .with_graceful_shutdown(shutdown())
                .await?;
        }
    }
    if let Some(alerts) = alerts {
        alerts.await?;
    }
    Ok(())
}

async fn connect(settings: &platform::Settings) -> anyhow::Result<PgPool> {
    let mut options: PgConnectOptions = required("ZENITH_DATABASE_URL")?
        .parse()
        .context("ZENITH_DATABASE_URL is not a PostgreSQL URL")?;
    // Statements carry no values, only their placeholders.
    // Left alone otherwise, so sqlx still warns about slow statements.
    if platform::value(settings, "database.log_queries") == Some("true") {
        options = options.log_statements(log::LevelFilter::Info);
    }
    pool_options(settings)
        .connect_with(options)
        .await
        .context("connect to PostgreSQL")
}

fn pool_options(settings: &platform::Settings) -> PgPoolOptions {
    let number = |name: &str| platform::value(settings, name).and_then(|n| n.parse::<u32>().ok());
    let pool = PgPoolOptions::new().max_connections(number("database.max_open_conn").unwrap_or(10));
    match number("database.conn_max_lifetime") {
        Some(seconds) => pool.max_lifetime(Duration::from_secs(seconds.into())),
        None => pool,
    }
}

/// Closes idle connections beyond `most`. sqlx has no such limit of its own.
async fn trim_idle(pool: &PgPool, most: usize) {
    while pool.num_idle() > most {
        let Some(extra) = pool.try_acquire() else { return };
        if let Err(error) = extra.close().await {
            tracing::warn!(%error, "closing an idle database connection");
        }
    }
}

async fn migrate(pool: &PgPool, settings: &platform::Settings) -> anyhow::Result<()> {
    let mut migrator = sqlx::migrate!();
    // An older version has to start on the database a newer one left, or a rollback is impossible.
    migrator.set_ignore_missing(true);
    // A connection of its own, so that the time limit does not stay with the pool.
    let mut connection = pool.acquire().await.context("connect to PostgreSQL")?.detach();
    let wait = platform::value(settings, "database.locking_attempt_timeout_sec").filter(|wait| *wait != "0");
    if let Some(wait) = wait {
        sqlx::query("SELECT set_config('lock_timeout', $1, false)")
            .bind(format!("{wait}s"))
            .execute(&mut connection)
            .await
            .context("limit the wait for the migration lock")?;
    }
    migrator.run(&mut connection).await.context("migrate the database")
}

#[cfg(test)]
mod tests {
    #[test]
    fn database_settings_shape_the_pool() {
        let settings = vec![
            ("database.max_open_conn", "3".to_owned()),
            ("database.conn_max_lifetime", "60".to_owned()),
        ];
        let pool = super::pool_options(&settings);
        assert_eq!(pool.get_max_connections(), 3);
        assert_eq!(pool.get_max_lifetime(), Some(std::time::Duration::from_secs(60)));
        assert_eq!(super::pool_options(&Vec::new()).get_max_connections(), 10);
    }

    #[test]
    fn log_settings_choose_what_reaches_the_log_file() {
        let dir = std::env::temp_dir().join(format!("zenith-logs-{}", std::process::id()));
        let settings = vec![
            ("paths.logs", dir.to_str().unwrap().to_owned()),
            ("log.level", "debug".to_owned()),
            ("log.console.level", "warn".to_owned()),
            ("log.filters", "noisy:error chatty:debug".to_owned()),
        ];
        tracing::subscriber::with_default(super::logging(&settings).unwrap(), || {
            tracing::info!("below the console level");
            tracing::warn!("at the console level");
            tracing::warn!(target: "noisy", "filtered out");
            tracing::debug!(target: "chatty", "filtered in");
        });
        let log = std::fs::read_to_string(dir.join("zenith.log")).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(
            log.contains("at the console level") && log.contains("filtered in"),
            "{log}"
        );
        assert!(
            !log.contains("below the console level") && !log.contains("filtered out"),
            "{log}"
        );
    }

    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt as _;

    /// Sends one request through the full router. `role` signs a ticket for `<role>@example.com`.
    pub async fn call(
        pool: &PgPool,
        method: &str,
        path: &str,
        role: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(role) = role {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let mut claims = sso::tests::claims(role, now + 60);
            claims["email"] = json!(format!("{role}@example.com"));
            req = req.header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
        }
        let body = body.map_or(Body::empty(), |json| Body::from(json.to_string()));
        let state = AppState {
            pool: pool.clone(),
            secret: Secret::new(sso::tests::SECRET).unwrap(),
        };
        let req = req
            .header("content-type", "application/json")
            .header("user-agent", "test-browser/1")
            .body(body)
            .unwrap();
        let res = app(state).oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[sqlx::test]
    async fn the_migrate_command_can_run_again_on_a_current_database(pool: PgPool) {
        super::migrate(&pool, &Vec::new()).await.unwrap();
    }

    #[sqlx::test]
    async fn the_wait_for_the_migration_lock_can_be_limited(pool: PgPool) {
        use sqlx::migrate::Migrate as _;
        let mut other = pool.acquire().await.unwrap();
        other.lock().await.unwrap();
        let settings = vec![("database.locking_attempt_timeout_sec", "1".to_owned())];
        let waited = tokio::time::timeout(Duration::from_secs(10), super::migrate(&pool, &settings)).await;
        assert!(waited.expect("gives up by itself").is_err());
    }

    #[sqlx::test]
    async fn an_older_version_starts_on_a_newer_database(pool: PgPool) {
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (9999, 'from a newer version', true, '', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        super::migrate(&pool, &Vec::new()).await.unwrap();
    }

    #[sqlx::test]
    async fn health_is_public_and_the_api_is_not(pool: PgPool) {
        let (status, body) = call(&pool, "GET", "/health", None, None).await;
        assert_eq!((status, &body["version"]), (200, &json!(env!("CARGO_PKG_VERSION"))));
        let (status, body) = call(&pool, "GET", "/api/user", None, None).await;
        assert_eq!(status, 401);
        assert!(body["message"].is_string());
    }

    #[sqlx::test]
    async fn only_so_many_connections_stay_idle(pool: sqlx::PgPool) {
        let (a, b, c) = (pool.acquire().await, pool.acquire().await, pool.acquire().await);
        drop((a.unwrap(), b.unwrap(), c.unwrap()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(pool.num_idle(), 3);
        super::trim_idle(&pool, 1).await;
        assert_eq!(pool.num_idle(), 1);
    }
}
