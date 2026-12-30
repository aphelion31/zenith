//! File provisioning: data sources, dashboards, alerting, roles and plugin settings from YAML files in `paths.provisioning`.
//! It creates and updates what it created itself and never overwrites anything else. It deletes what
//! a file lists for deletion, and what it made itself when `prune` or a dashboard provider says so.

use std::path::{Path, PathBuf};

use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppState, access, alerting, dashboards, data, session::Session, sso::Secret};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/admin/provisioning/datasources/reload", post(reload_datasources))
        .route("/api/admin/provisioning/dashboards/reload", post(reload_dashboards))
        .route("/api/admin/provisioning/alerting/reload", post(reload_alerting))
        .route("/api/admin/provisioning/access-control/reload", post(reload_access))
        .route("/api/admin/provisioning/plugins/reload", post(reload_plugins))
}

#[derive(Clone, Copy)]
pub enum Kind {
    DataSources,
    Dashboards,
    Alerting,
    AccessControl,
    Plugins,
}

impl Kind {
    fn folder(self) -> &'static str {
        match self {
            Self::DataSources => "datasources",
            Self::Dashboards => "dashboards",
            Self::Alerting => "alerting",
            Self::AccessControl => "access-control",
            Self::Plugins => "plugins",
        }
    }
}

/// Applies the files of one kind and returns what could not be applied.
pub async fn run(pool: &PgPool, secret: &Secret, kind: Kind) -> Vec<String> {
    let root: Option<String> =
        match sqlx::query_scalar("SELECT value FROM server_setting WHERE key = 'paths.provisioning'")
            .fetch_optional(pool)
            .await
        {
            Ok(root) => root,
            Err(error) => return vec![error.to_string()],
        };
    let Some(root) = root.map(PathBuf::from) else {
        return Vec::new();
    };
    let mut problems = Vec::new();
    // The data sources that some file still lists.
    let mut listed = Vec::new();
    for file in files(&root.join(kind.folder()), &["yaml", "yml"]) {
        let parsed = std::fs::read_to_string(&file)
            .map_err(anyhow::Error::from)
            .and_then(|text| Ok(serde_yaml_ng::from_str::<Value>(&text)?))
            .and_then(|mut parsed| {
                expand(&mut parsed, &|name| std::env::var(name).ok())?;
                Ok(parsed)
            });
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                problems.push(format!("{}: {error}", file.display()));
                continue;
            }
        };
        // Mute timings come before the policies that name them.
        let lists: &[&str] = match kind {
            Kind::DataSources => &["deleteDatasources", "datasources"],
            Kind::Dashboards => &["providers"],
            // What is listed for deletion goes first, so that a file can replace it.
            Kind::Alerting => &[
                "deleteRules",
                "resetPolicies",
                "deleteContactPoints",
                "deleteMuteTimes",
                "deleteTemplates",
                "deleteInhibitionRules",
                "inhibitionRules",
                "muteTimes",
                "templates",
                "contactPoints",
                "policies",
                "groups",
            ],
            // Teams name roles, so the roles come first.
            Kind::AccessControl => &["roles", "teams"],
            Kind::Plugins => &["apps"],
        };
        for list in lists {
            for entry in parsed[list].as_array().into_iter().flatten() {
                // `resetPolicies` lists the organizations themselves.
                let org_id = entry["orgId"].as_i64().or(entry.as_i64()).unwrap_or(1);
                let done = match (kind, *list) {
                    (Kind::DataSources, "deleteDatasources") => delete_source(pool, org_id, entry).await,
                    (Kind::DataSources, _) => {
                        let prune = parsed["prune"] == true;
                        listed.push(format!("{org_id}/{}", entry["uid"].as_str().unwrap_or_default()));
                        data_source(pool, secret, org_id, prune, entry).await
                    }
                    (Kind::Dashboards, _) => {
                        provider(pool, secret, org_id, &root, entry, &mut problems).await;
                        Ok(())
                    }
                    (Kind::Alerting, "deleteRules") => delete(pool, org_id, "rule", &entry["uid"]).await,
                    (Kind::Alerting, "resetPolicies") => delete(pool, org_id, "policy", &Value::Null).await,
                    (Kind::Alerting, "deleteContactPoints") => delete(pool, org_id, "contact", &entry["uid"]).await,
                    (Kind::Alerting, "deleteMuteTimes") => delete(pool, org_id, "mute", &entry["name"]).await,
                    (Kind::Alerting, "deleteTemplates") => delete(pool, org_id, "template", &entry["name"]).await,
                    (Kind::Alerting, "deleteInhibitionRules") => {
                        delete(pool, org_id, "inhibition", &entry["name"]).await
                    }
                    (Kind::Alerting, "inhibitionRules") => inhibition(pool, secret, org_id, entry).await,
                    (Kind::Alerting, "templates") => template(pool, secret, org_id, entry).await,
                    (Kind::Alerting, "muteTimes") => mute_timing(pool, secret, org_id, entry).await,
                    (Kind::Alerting, "contactPoints") => contact_point(pool, secret, org_id, entry).await,
                    (Kind::Alerting, "policies") => policy(pool, secret, org_id, entry).await,
                    (Kind::Alerting, _) => rule_group(pool, secret, org_id, entry).await,
                    (Kind::AccessControl, "roles") => role(pool, secret, org_id, entry).await,
                    (Kind::AccessControl, _) => team_roles(pool, org_id, entry).await,
                    (Kind::Plugins, _) => {
                        let policy = crate::plugins::policy();
                        crate::plugins::catalog::provision(pool, &policy, entry).await
                    }
                };
                if let Err(error) = done {
                    problems.push(format!("{}: {error}", file.display()));
                }
            }
        }
    }
    // A file that cannot be read must not remove what it lists.
    let readable = std::fs::read_dir(root.join(kind.folder())).is_ok();
    if matches!(kind, Kind::DataSources)
        && readable
        && problems.is_empty()
        && let Err(error) = prune_sources(pool, &listed).await
    {
        problems.push(error.to_string());
    }
    problems
}

async fn prune_sources(pool: &PgPool, listed: &[String]) -> sqlx::Result<()> {
    sqlx::query(
        "WITH gone AS (DELETE FROM provisioned
             WHERE kind = 'datasources' AND prune AND NOT (org_id || '/' || uid = ANY($1))
             RETURNING org_id, uid)
         DELETE FROM data_source d USING gone WHERE d.org_id = gone.org_id AND d.uid = gone.uid",
    )
    .bind(listed)
    .execute(pool)
    .await?;
    Ok(())
}

async fn delete_source(pool: &PgPool, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let name = entry["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("a data source to delete needs a name"))?;
    sqlx::query(
        "WITH gone AS (DELETE FROM data_source WHERE org_id = $1 AND name = $2 RETURNING uid)
         DELETE FROM provisioned WHERE org_id = $1 AND kind = 'datasources' AND uid IN (SELECT uid FROM gone)",
    )
    .bind(org_id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(())
}

/// Replaces `$NAME`, `${NAME}` and `$__env{NAME}` in every string with the environment variable.
/// A bare `$name` in lower case is left alone, alert templates use `$labels` and `$value`. `$$` is `$`.
fn expand(value: &mut Value, env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<()> {
    match value {
        Value::Array(items) => items.iter_mut().try_for_each(|item| expand(item, env)),
        Value::Object(map) => map.values_mut().try_for_each(|item| expand(item, env)),
        Value::String(text) if text.contains('$') => {
            *text = expand_text(text, env)?;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn expand_text(text: &str, env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
            continue;
        }
        let braced = rest.strip_prefix("__env{").or_else(|| rest.strip_prefix('{'));
        let (name, after) = match braced.and_then(|inner| inner.split_once('}')) {
            Some(found) => found,
            None => {
                let end = rest
                    .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
                    .unwrap_or(rest.len());
                let bare = &rest[..end];
                let ends_cleanly = !rest[end..].starts_with(|c: char| c.is_alphanumeric());
                if !ends_cleanly || !bare.starts_with(|c: char| c.is_ascii_uppercase()) {
                    out.push('$');
                    continue;
                }
                (bare, &rest[end..])
            }
        };
        out.push_str(&env(name).ok_or_else(|| anyhow::anyhow!("environment variable {name} is not set"))?);
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

/// The files directly in `folder` with one of the extensions, in name order.
fn files(folder: &Path, extensions: &[&str]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extensions.contains(&extension))
        })
        .collect();
    found.sort();
    found
}

/// The account that provisioned objects belong to. It is disabled, so nothing can sign in as it.
pub(crate) async fn system(pool: &PgPool, org_id: i64) -> anyhow::Result<Session> {
    let mut tx = pool.begin().await?;
    let account_id: i64 = sqlx::query_scalar(
        "INSERT INTO account (email, name, is_admin, current_org_id, is_service, is_disabled)
         SELECT 'provisioning-' || id, 'Provisioning', false, id, true, true FROM org WHERE id = $1
         ON CONFLICT (email) DO UPDATE SET name = excluded.name RETURNING id",
    )
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| anyhow::anyhow!("org {org_id} does not exist"))?;
    sqlx::query("INSERT INTO org_member (org_id, account_id, role) VALUES ($1, $2, 'Viewer') ON CONFLICT DO NOTHING")
        .bind(org_id)
        .bind(account_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Session {
        account_id,
        email: format!("provisioning-{org_id}"),
        name: "Provisioning".into(),
        is_admin: false,
        org_id,
        org_role: "Admin".into(),
    })
}

/// Whether the definition has to be written. Refuses objects that provisioning did not create.
async fn due(pool: &PgPool, kind: Kind, org_id: i64, uid: &str, tag: &[u8]) -> anyhow::Result<bool> {
    let exists = match kind {
        Kind::DataSources => "SELECT EXISTS (SELECT 1 FROM data_source WHERE org_id = $1 AND uid = $2)",
        Kind::Dashboards => "SELECT EXISTS (SELECT 1 FROM dashboard WHERE org_id = $1 AND uid = $2)",
        Kind::AccessControl => "SELECT EXISTS (SELECT 1 FROM role WHERE uid = $2 AND (org_id = $1 OR org_id IS NULL))",
        // What a file says about a plugin is always written, so it is never asked for.
        Kind::Plugins => "SELECT EXISTS (SELECT 1 FROM plugin_setting WHERE org_id = $1 AND plugin_id = $2)",
        Kind::Alerting => match uid.split_once(':') {
            Some(("group", _)) => {
                "SELECT EXISTS (SELECT 1 FROM alert_rule WHERE org_id = $1 AND 'group:' || folder_uid || '/' || rule_group = $2)"
            }
            Some(("rule", _)) => "SELECT EXISTS (SELECT 1 FROM alert_rule WHERE org_id = $1 AND 'rule:' || uid = $2)",
            Some(("contact", _)) => {
                "SELECT EXISTS (SELECT 1 FROM contact_point WHERE org_id = $1 AND 'contact:' || uid = $2)"
            }
            Some(("mute", _)) => "SELECT EXISTS (SELECT 1 FROM mute_timing WHERE org_id = $1 AND 'mute:' || name = $2)",
            Some(("inhibition", _)) => {
                "SELECT EXISTS (SELECT 1 FROM inhibition_rule WHERE org_id = $1 AND 'inhibition:' || name = $2)"
            }
            Some(("template", _)) => {
                "SELECT EXISTS (SELECT 1 FROM notification_template WHERE org_id = $1 AND 'template:' || name = $2)"
            }
            _ => "SELECT EXISTS (SELECT 1 FROM notification_policy WHERE org_id = $1 AND $2 = 'policy')",
        },
    };
    let exists: bool = sqlx::query_scalar(exists)
        .bind(org_id)
        .bind(uid)
        .fetch_one(pool)
        .await?;
    let applied: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT tag FROM provisioned WHERE org_id = $1 AND kind = $2 AND uid = $3")
            .bind(org_id)
            .bind(kind.folder())
            .bind(uid)
            .fetch_optional(pool)
            .await?;
    match applied {
        None if exists => anyhow::bail!("{uid} exists and was not created by provisioning, left alone"),
        Some(applied) => Ok(!exists || applied != tag),
        None => Ok(true),
    }
}

async fn record(pool: &PgPool, kind: Kind, org_id: i64, uid: &str, tag: &[u8]) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO provisioned (org_id, kind, uid, tag) VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id, kind, uid) DO UPDATE SET tag = excluded.tag",
    )
    .bind(org_id)
    .bind(kind.folder())
    .bind(uid)
    .bind(tag)
    .execute(pool)
    .await?;
    Ok(())
}

async fn data_source(pool: &PgPool, secret: &Secret, org_id: i64, prune: bool, entry: &Value) -> anyhow::Result<()> {
    let uid = entry["uid"]
        .as_str()
        .filter(|uid| !uid.is_empty())
        .ok_or_else(|| anyhow::anyhow!("every data source needs a uid"))?;
    // Keyed, because the definition may hold passwords.
    let tag = secret.tag(entry.to_string().as_bytes());
    if due(pool, Kind::DataSources, org_id, uid, &tag).await? {
        let me = system(pool, org_id).await?;
        data::provision(me, pool.clone(), uid, entry.clone()).await?;
        record(pool, Kind::DataSources, org_id, uid, &tag).await?;
    }
    sqlx::query("UPDATE provisioned SET prune = $3 WHERE org_id = $1 AND kind = 'datasources' AND uid = $2")
        .bind(org_id)
        .bind(uid)
        .bind(prune)
        .execute(pool)
        .await?;
    Ok(())
}

/// One dashboard provider: every JSON file under `options.path`, into one folder, or into folders
/// named as the directories with `foldersFromFilesStructure`.
async fn provider(pool: &PgPool, secret: &Secret, org_id: i64, root: &Path, entry: &Value, problems: &mut Vec<String>) {
    let Some(path) = entry["options"]["path"].as_str() else {
        problems.push("a dashboard provider needs options.path".into());
        return;
    };
    let by_directory = entry["options"]["foldersFromFilesStructure"] == true;
    if by_directory && (entry["folder"].is_string() || entry["folderUid"].is_string()) {
        problems.push("foldersFromFilesStructure goes without folder and folderUid".into());
        return;
    }
    // A relative path starts at the provisioning folder, an absolute one replaces it.
    let path = root.join(path);
    let mut found = Vec::new();
    // A directory that is not there, an unmounted one for example, removes nothing.
    if let Err(error) = walk(&path, 0, &mut found) {
        if error.kind() != std::io::ErrorKind::NotFound {
            problems.push(format!("{}: {error}", path.display()));
        }
        return;
    }
    found.sort();
    let before = problems.len();
    let mut uids = Vec::new();
    for file in found {
        let placed = async {
            let (folder, folder_uid) = if by_directory {
                (None, directories(pool, org_id, &path, &file).await?)
            } else {
                let text = |key: &str| entry[key].as_str().filter(|text| !text.is_empty());
                (text("folder"), text("folderUid").map(str::to_owned))
            };
            dashboard(pool, secret, org_id, entry, (folder, folder_uid.as_deref()), &file).await
        };
        match placed.await {
            Ok(uid) => uids.push(uid),
            Err(error) => problems.push(format!("{}: {error}", file.display())),
        }
    }
    if entry["disableDeletion"] != true && problems.len() == before {
        let name = entry["name"].as_str().unwrap_or_default();
        if let Err(error) = prune_dashboards(pool, org_id, name, &uids).await {
            problems.push(error.to_string());
        }
    }
}

/// The folders named as the directories between `root` and the file, one inside the other, made
/// when missing. The uid of the innermost, nothing for a file directly in `root`.
async fn directories(pool: &PgPool, org_id: i64, root: &Path, file: &Path) -> anyhow::Result<Option<String>> {
    let mut parent: Option<String> = None;
    let below = file.parent().and_then(|folder| folder.strip_prefix(root).ok());
    for name in below.into_iter().flat_map(Path::components) {
        let me = system(pool, org_id).await?;
        let name = name.as_os_str().to_string_lossy();
        parent = Some(dashboards::ensure_folder_under(&me, pool, &name, None, parent.as_deref()).await?);
    }
    Ok(parent)
}

/// Deletes the dashboards of a provider whose files are gone. They go to the trash.
async fn prune_dashboards(pool: &PgPool, org_id: i64, provider: &str, kept: &[String]) -> anyhow::Result<()> {
    let gone: Vec<String> = sqlx::query_scalar(
        "SELECT uid FROM provisioned
         WHERE org_id = $1 AND kind = 'dashboards' AND provider = $2 AND provider <> '' AND NOT (uid = ANY($3))",
    )
    .bind(org_id)
    .bind(provider)
    .bind(kept)
    .fetch_all(pool)
    .await?;
    for uid in gone {
        let me = system(pool, org_id).await?;
        dashboards::provision_removal(me, pool.clone(), &uid).await?;
        sqlx::query("DELETE FROM provisioned WHERE org_id = $1 AND kind = 'dashboards' AND uid = $2")
            .bind(org_id)
            .bind(uid)
            .execute(pool)
            .await?;
    }
    Ok(())
}

fn walk(folder: &Path, depth: usize, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        // The depth limit ends a loop of links.
        if path.is_dir() {
            if depth < 8 {
                walk(&path, depth + 1, found)?;
            }
        } else if path.extension().is_some_and(|extension| extension == "json") {
            found.push(path);
        }
    }
    Ok(())
}

/// How often the dashboard files are read again: the shortest interval a provider asks for.
fn interval(root: &Path) -> std::time::Duration {
    let seconds = files(&root.join(Kind::Dashboards.folder()), &["yaml", "yml"])
        .iter()
        .filter_map(|file| serde_yaml_ng::from_str::<Value>(&std::fs::read_to_string(file).ok()?).ok())
        .flat_map(|parsed| parsed["providers"].as_array().cloned().unwrap_or_default())
        .filter_map(|provider| provider["updateIntervalSeconds"].as_u64())
        .min()
        .unwrap_or(10);
    std::time::Duration::from_secs(seconds.max(1))
}

/// Keeps the dashboards in step with their files.
pub async fn watch(pool: PgPool, secret: Secret) {
    let mut reported = Vec::new();
    loop {
        let root: Option<String> =
            sqlx::query_scalar("SELECT value FROM server_setting WHERE key = 'paths.provisioning'")
                .fetch_optional(&pool)
                .await
                .unwrap_or_default();
        let Some(root) = root else { return };
        tokio::time::sleep(interval(Path::new(&root))).await;
        let problems = run(&pool, &secret, Kind::Dashboards).await;
        if problems != reported {
            for problem in &problems {
                tracing::warn!(%problem, "provisioning");
            }
            reported = problems;
        }
    }
}

/// Writes one dashboard when its file changed, and returns its uid.
async fn dashboard(
    pool: &PgPool,
    secret: &Secret,
    org_id: i64,
    entry: &Value,
    (folder, folder_uid): (Option<&str>, Option<&str>),
    file: &Path,
) -> anyhow::Result<String> {
    let mut data: Value = serde_json::from_str(&std::fs::read_to_string(file)?)?;
    let uid = data["uid"]
        .as_str()
        .filter(|uid| !uid.is_empty())
        .ok_or_else(|| anyhow::anyhow!("every dashboard needs a uid"))?
        .to_owned();
    let tag = secret.tag(json!([folder, folder_uid, data]).to_string().as_bytes());
    if due(pool, Kind::Dashboards, org_id, &uid, &tag).await? {
        let me = system(pool, org_id).await?;
        if let Some(map) = data.as_object_mut() {
            map.remove("id");
        }
        dashboards::provision(me, pool.clone(), data, folder, folder_uid).await?;
        record(pool, Kind::Dashboards, org_id, &uid, &tag).await?;
        sqlx::query("UPDATE provisioned SET source = $3 WHERE org_id = $1 AND kind = 'dashboards' AND uid = $2")
            .bind(org_id)
            .bind(&uid)
            .bind(file.file_name().map(|name| name.to_string_lossy()))
            .execute(pool)
            .await?;
    }
    sqlx::query(
        "UPDATE provisioned SET provider = $3, locked = $4 WHERE org_id = $1 AND kind = 'dashboards' AND uid = $2",
    )
    .bind(org_id)
    .bind(&uid)
    .bind(entry["name"].as_str().unwrap_or_default())
    .bind(entry["allowUiUpdates"] != true)
    .execute(pool)
    .await?;
    Ok(uid)
}

async fn mute_timing(pool: &PgPool, secret: &Secret, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let name = entry["name"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("a mute timing needs a name"))?;
    let key = format!("mute:{name}");
    let tag = secret.tag(entry.to_string().as_bytes());
    if due(pool, Kind::Alerting, org_id, &key, &tag).await? {
        let exists = sqlx::query("SELECT 1 FROM mute_timing WHERE org_id = $1 AND name = $2")
            .bind(org_id)
            .bind(name)
            .fetch_optional(pool)
            .await?
            .is_some();
        let me = system(pool, org_id).await?;
        alerting::provision_mute_timing(me, pool.clone(), name, exists, entry.clone()).await?;
        alerting::provenance::mark(pool, org_id, "mute", &[name.to_owned()], "file", "").await?;
        record(pool, Kind::Alerting, org_id, &key, &tag).await?;
    }
    Ok(())
}

/// A contact point is a name with receivers, each stored under its own uid. Credentials are
/// sealed as those sent to the API are.
async fn contact_point(pool: &PgPool, secret: &Secret, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let name = entry["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("a contact point needs a name"))?;
    let receivers = entry["receivers"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("contact point {name} needs receivers"))?;
    for receiver in receivers {
        let uid = match &receiver["uid"] {
            Value::String(uid) if !uid.is_empty() => uid.clone(),
            Value::Number(uid) => uid.to_string(),
            _ => anyhow::bail!("every receiver of {name} needs a uid"),
        };
        let key = format!("contact:{uid}");
        let tag = secret.tag(json!([name, receiver]).to_string().as_bytes());
        if !due(pool, Kind::Alerting, org_id, &key, &tag).await? {
            continue;
        }
        let mut point = receiver.clone();
        point["uid"] = json!(uid);
        point["name"] = json!(name);
        if point["settings"].is_null() {
            point["settings"] = json!({});
        }
        let me = system(pool, org_id).await?;
        alerting::provision_contact_point(me, pool.clone(), &uid, point).await?;
        alerting::provenance::mark(pool, org_id, "contact", std::slice::from_ref(&uid), "file", "").await?;
        record(pool, Kind::Alerting, org_id, &key, &tag).await?;
    }
    Ok(())
}

async fn policy(pool: &PgPool, secret: &Secret, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let tag = secret.tag(entry.to_string().as_bytes());
    if due(pool, Kind::Alerting, org_id, "policy", &tag).await? {
        let me = system(pool, org_id).await?;
        alerting::provision_policy(me, pool.clone(), entry.clone()).await?;
        alerting::provenance::mark(pool, org_id, "policy", &[String::new()], "file", "").await?;
        record(pool, Kind::Alerting, org_id, "policy", &tag).await?;
    }
    Ok(())
}

async fn template(pool: &PgPool, secret: &Secret, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let (Some(name), Some(body)) = (entry["name"].as_str(), entry["template"].as_str()) else {
        anyhow::bail!("a template needs a name and a template");
    };
    let key = format!("template:{name}");
    let tag = secret.tag(entry.to_string().as_bytes());
    if due(pool, Kind::Alerting, org_id, &key, &tag).await? {
        let me = system(pool, org_id).await?;
        alerting::provision_template(me, pool.clone(), name, body).await?;
        alerting::provenance::mark(pool, org_id, "template", &[name.to_owned()], "file", "").await?;
        record(pool, Kind::Alerting, org_id, &key, &tag).await?;
    }
    Ok(())
}

async fn inhibition(pool: &PgPool, secret: &Secret, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let name = entry["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("an inhibition rule needs a name"))?;
    let key = format!("inhibition:{name}");
    let tag = secret.tag(entry.to_string().as_bytes());
    if due(pool, Kind::Alerting, org_id, &key, &tag).await? {
        alerting::inhibitions::provision(pool, org_id, name, entry).await?;
        record(pool, Kind::Alerting, org_id, &key, &tag).await?;
    }
    Ok(())
}

/// Removes what a file lists for deletion, whoever made it. What is gone already is no problem.
async fn delete(pool: &PgPool, org_id: i64, kind: &str, key: &Value) -> anyhow::Result<()> {
    let key = match key {
        Value::Number(key) => key.to_string(),
        key => key.as_str().unwrap_or_default().to_owned(),
    };
    anyhow::ensure!(
        kind == "policy" || !key.is_empty(),
        "a {kind} to delete needs its uid or name"
    );
    let me = system(pool, org_id).await?;
    alerting::provision_removal(me, pool.clone(), kind, &key).await?;
    let record = if kind == "policy" {
        "policy".to_owned()
    } else {
        format!("{kind}:{key}")
    };
    sqlx::query("DELETE FROM provisioned WHERE org_id = $1 AND kind = 'alerting' AND uid = $2")
        .bind(org_id)
        .bind(record)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM alert_provenance WHERE org_id = $1 AND kind = $2 AND key = $3")
        .bind(org_id)
        .bind(kind)
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

/// A group is written as a whole, so every rule in it, stored or in the file, has to be ours.
async fn rule_group(pool: &PgPool, secret: &Secret, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let text = |key: &str| entry[key].as_str().filter(|value| !value.is_empty());
    let (Some(folder), Some(name)) = (text("folder"), text("name")) else {
        anyhow::bail!("a rule group needs a folder and a name");
    };
    let rules = entry["rules"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("a rule group needs rules"))?;
    let me = system(pool, org_id).await?;
    let folder_uid = dashboards::ensure_folder(&me, pool, folder, entry["folderUid"].as_str()).await?;
    let key = format!("group:{folder_uid}/{name}");
    let tag = secret.tag(entry.to_string().as_bytes());
    if !due(pool, Kind::Alerting, org_id, &key, &tag).await? {
        return Ok(());
    }
    let mut uids = Vec::new();
    for rule in rules {
        let uid = rule["uid"]
            .as_str()
            .filter(|uid| !uid.is_empty())
            .ok_or_else(|| anyhow::anyhow!("every alert rule needs a uid"))?;
        // Fails for a rule of this uid that somebody else made.
        due(pool, Kind::Alerting, org_id, &format!("rule:{uid}"), &tag).await?;
        uids.push(uid);
    }
    let strangers: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM alert_rule r WHERE r.org_id = $1 AND r.folder_uid = $2 AND r.rule_group = $3
         AND NOT EXISTS (SELECT 1 FROM provisioned p
             WHERE p.org_id = $1 AND p.kind = 'alerting' AND p.uid = 'rule:' || r.uid))",
    )
    .bind(org_id)
    .bind(&folder_uid)
    .bind(name)
    .fetch_one(pool)
    .await?;
    anyhow::ensure!(!strangers, "group {name} holds rules made by hand, left alone");
    let interval = seconds(&entry["interval"]).ok_or_else(|| anyhow::anyhow!("interval is like 60, 30s or 5m"))?;
    let mut rules = rules.clone();
    for rule in &mut rules {
        for (name, note) in [("dashboardUid", "__dashboardUid__"), ("panelId", "__panelId__")] {
            let value = match &rule[name] {
                Value::String(text) if !text.is_empty() => text.clone(),
                Value::Number(number) => number.to_string(),
                _ => continue,
            };
            rule["annotations"][note] = json!(value);
        }
    }
    let group = json!({ "interval": interval, "rules": rules });
    alerting::provision_group(me, pool.clone(), folder_uid, name.to_owned(), group).await?;
    let made: Vec<String> = uids.iter().map(|uid| (*uid).to_owned()).collect();
    alerting::provenance::mark(pool, org_id, "rule", &made, "file", "").await?;
    for uid in uids {
        record(pool, Kind::Alerting, org_id, &format!("rule:{uid}"), &tag).await?;
    }
    record(pool, Kind::Alerting, org_id, &key, &tag).await?;
    Ok(())
}

/// One custom role. `state: absent` removes a role that a file made before.
async fn role(pool: &PgPool, secret: &Secret, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let uid = entry["uid"]
        .as_str()
        .filter(|uid| !uid.is_empty())
        .ok_or_else(|| anyhow::anyhow!("every role needs a uid"))?;
    let tag = secret.tag(entry.to_string().as_bytes());
    let wanted = due(pool, Kind::AccessControl, org_id, uid, &tag).await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM role WHERE uid = $1)")
        .bind(uid)
        .fetch_one(pool)
        .await?;
    let absent = entry["state"] == "absent";
    if !(wanted || absent && exists) {
        return Ok(());
    }
    let mut me = system(pool, org_id).await?;
    // Only the operator writes these files, so they may make global roles.
    me.is_admin = true;
    access::roles::provision(me, pool.clone(), uid, entry.clone(), absent, exists).await?;
    record(pool, Kind::AccessControl, org_id, uid, &tag).await?;
    Ok(())
}

/// The roles a file gives to a team, or takes from it with `state: absent`.
async fn team_roles(pool: &PgPool, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let name = entry["name"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("a team needs a name"))?;
    for role in entry["roles"].as_array().into_iter().flatten() {
        let uid = role["uid"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("name each role of a team by its uid"))?;
        access::roles::provision_team(pool, org_id, name, uid, role["state"] != "absent").await?;
    }
    Ok(())
}

/// Seconds, written as a number or with a unit.
fn seconds(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    let text = value.as_str()?;
    let (number, unit) = text.split_at(text.len().checked_sub(1)?);
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return None,
    };
    number.parse::<i64>().ok()?.checked_mul(scale)
}

async fn reload(me: Session, pool: PgPool, secret: Secret, kind: Kind) -> (StatusCode, Json<Value>) {
    if me.require_admin().is_err() {
        let message = json!({ "message": "Only a superadmin can do this" });
        return (StatusCode::FORBIDDEN, Json(message));
    }
    let problems = run(&pool, &secret, kind).await;
    if problems.is_empty() {
        return (StatusCode::OK, Json(json!({ "message": "Provisioning applied" })));
    }
    let reply = json!({ "message": "Some definitions were not applied", "problems": problems });
    (StatusCode::BAD_REQUEST, Json(reply))
}

async fn reload_datasources(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
) -> (StatusCode, Json<Value>) {
    reload(me, pool, secret, Kind::DataSources).await
}

async fn reload_alerting(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
) -> (StatusCode, Json<Value>) {
    reload(me, pool, secret, Kind::Alerting).await
}

async fn reload_access(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
) -> (StatusCode, Json<Value>) {
    reload(me, pool, secret, Kind::AccessControl).await
}

async fn reload_plugins(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
) -> (StatusCode, Json<Value>) {
    reload(me, pool, secret, Kind::Plugins).await
}

async fn reload_dashboards(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
) -> (StatusCode, Json<Value>) {
    reload(me, pool, secret, Kind::Dashboards).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access::testing::*, platform};

    const SOURCES: &str = "/api/admin/provisioning/datasources/reload";
    const BOARDS: &str = "/api/admin/provisioning/dashboards/reload";

    /// A fresh provisioning folder, named in the settings.
    async fn folder(pool: &PgPool, name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("zenith-{name}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("datasources")).unwrap();
        std::fs::create_dir_all(root.join("dashboards")).unwrap();
        std::fs::create_dir_all(root.join("json")).unwrap();
        std::fs::create_dir_all(root.join("alerting")).unwrap();
        let path = root.to_str().unwrap().to_owned();
        let settings = platform::read(|name| (name == "ZENITH_PATHS_PROVISIONING").then(|| path.clone())).unwrap();
        platform::store(pool, &settings).await.unwrap();
        root
    }

    fn sources(root: &Path, url: &str) {
        let yaml = format!(
            "apiVersion: 1\ndatasources:\n  - name: Metrics\n    uid: metrics\n    type: prometheus\n    \
             url: {url}\n    secureJsonData:\n      httpHeaderValue1: hidden\n"
        );
        std::fs::write(root.join("datasources/main.yaml"), yaml).unwrap();
    }

    #[sqlx::test]
    async fn the_monitoring_kit_of_the_repository_applies(pool: PgPool) {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/monitoring").to_owned();
        let settings = platform::read(|name| (name == "ZENITH_PATHS_PROVISIONING").then(|| path.clone())).unwrap();
        platform::store(&pool, &settings).await.unwrap();
        let secret = Secret::new(crate::sso::tests::SECRET).unwrap();
        for kind in [Kind::DataSources, Kind::Dashboards, Kind::Alerting] {
            assert_eq!(run(&pool, &secret, kind).await, Vec::<String>::new());
        }
        let board = root(&pool, "GET", "/api/dashboards/uid/zenith-server", Value::Null).await;
        assert_eq!(board["meta"]["folderTitle"], "Zenith");
        let group = "/api/v1/provisioning/folder/zenith-health/rule-groups/zenith-server";
        let rules = root(&pool, "GET", group, Value::Null).await;
        assert_eq!(rules["rules"].as_array().unwrap().len(), 3, "{rules}");
    }

    #[sqlx::test]
    async fn roles_of_files_are_applied_given_to_teams_and_removed(pool: PgPool) {
        let root_dir = folder(&pool, "access").await;
        std::fs::create_dir_all(root_dir.join("access-control")).unwrap();
        let path = "/api/admin/provisioning/access-control/reload";
        root(&pool, "POST", "/api/teams", json!({ "name": "ops" })).await;
        let write = |state: &str| {
            let file = json!({
                "roles": [{ "uid": "reader", "name": "reader", "global": true, "state": state,
                    "permissions": [{ "action": "teams:read", "scope": "teams:*" }] }],
                "teams": if state == "absent" { json!([]) } else {
                    json!([{ "name": "ops", "roles": [{ "uid": "reader" }] }])
                },
            });
            std::fs::write(root_dir.join("access-control/a.yaml"), file.to_string()).unwrap();
        };
        write("present");
        assert_eq!(status(&pool, "POST", path, USER, Value::Null).await, 403);
        root(&pool, "POST", path, Value::Null).await;
        root(&pool, "POST", path, Value::Null).await;
        let role = "/api/access-control/roles/reader";
        assert_eq!(root(&pool, "GET", role, Value::Null).await["global"], true);
        let held = root(&pool, "GET", &format!("{role}/assignments"), Value::Null).await;
        assert_eq!(held["teams"].as_array().map(Vec::len), Some(1), "{held}");
        write("absent");
        root(&pool, "POST", path, Value::Null).await;
        assert_eq!(status(&pool, "GET", role, ROOT, Value::Null).await, 404);
    }

    #[sqlx::test]
    async fn data_sources_are_applied_once_updated_on_change_and_never_removed(pool: PgPool) {
        let root_dir = folder(&pool, "sources").await;
        sources(&root_dir, "http://one.example");
        assert_eq!(status(&pool, "POST", SOURCES, USER, Value::Null).await, 403);
        let one = "/api/datasources/uid/metrics";
        for _ in 0..2 {
            root(&pool, "POST", SOURCES, Value::Null).await;
        }
        let found = root(&pool, "GET", one, Value::Null).await;
        assert_eq!(
            (&found["url"], &found["version"]),
            (&json!("http://one.example"), &json!(1))
        );
        assert_eq!(found["secureJsonFields"]["httpHeaderValue1"], true);
        sources(&root_dir, "http://two.example");
        root(&pool, "POST", SOURCES, Value::Null).await;
        assert_eq!(root(&pool, "GET", one, Value::Null).await["url"], "http://two.example");
        std::fs::remove_file(root_dir.join("datasources/main.yaml")).unwrap();
        root(&pool, "POST", SOURCES, Value::Null).await;
        assert_eq!(status(&pool, "GET", one, ROOT, Value::Null).await, 200);
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn an_object_made_by_hand_is_left_alone(pool: PgPool) {
        let root_dir = folder(&pool, "owned").await;
        sources(&root_dir, "http://file.example");
        let mine = json!({ "name": "Mine", "uid": "metrics", "type": "prometheus", "url": "http://hand.example" });
        root(&pool, "POST", "/api/datasources", mine).await;
        let (code, reply) = crate::tests::call(&pool, "POST", SOURCES, ROOT, None).await;
        assert_eq!(
            (code, reply["problems"].as_array().map(Vec::len)),
            (400, Some(1)),
            "{reply}"
        );
        let kept = root(&pool, "GET", "/api/datasources/uid/metrics", Value::Null).await;
        assert_eq!(kept["url"], "http://hand.example");
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn dashboards_are_loaded_into_their_folder(pool: PgPool) {
        let root_dir = folder(&pool, "boards").await;
        let provider = "apiVersion: 1\nproviders:\n  - name: ops\n    folder: Operations\n    \
                        options:\n      path: json\n";
        std::fs::write(root_dir.join("dashboards/ops.yaml"), provider).unwrap();
        let board = |title: &str| {
            let data = json!({ "id": 99, "uid": "load", "title": title, "panels": [] });
            std::fs::write(root_dir.join("json/load.json"), data.to_string()).unwrap();
        };
        board("Load");
        assert_eq!(status(&pool, "POST", BOARDS, USER, Value::Null).await, 403);
        for _ in 0..2 {
            root(&pool, "POST", BOARDS, Value::Null).await;
        }
        let path = "/api/dashboards/uid/load";
        let found = root(&pool, "GET", path, Value::Null).await;
        assert_eq!(found["dashboard"]["version"], 1);
        assert_eq!(found["meta"]["folderTitle"], "Operations");
        board("Load average");
        root(&pool, "POST", BOARDS, Value::Null).await;
        let found = root(&pool, "GET", path, Value::Null).await;
        assert_eq!(
            (&found["dashboard"]["title"], &found["dashboard"]["version"]),
            (&json!("Load average"), &json!(2))
        );
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn credentials_move_to_a_new_key(pool: PgPool) {
        let body = json!({ "name": "M", "uid": "m", "type": "prometheus", "url": "http://m.example",
            "secureJsonData": { "password": "hidden" } });
        root(&pool, "POST", "/api/datasources", body).await;
        let point = json!({ "name": "hook", "type": "webhook",
            "settings": { "url": "https://hook.example", "password": "hidden" } });
        let made = status(&pool, "POST", "/api/v1/provisioning/contact-points", ROOT, point).await;
        assert!(made < 300, "{made}");
        let old = "test-key-test-key-test-key-test-key";
        let new = "next-key-next-key-next-key-next-key";
        assert!(data::rotate_key(&pool, new, old).await.is_err(), "wrong current key");
        assert!(data::rotate_key(&pool, old, "short").await.is_err());
        assert_eq!(data::rotate_key(&pool, old, new).await.unwrap(), 2);
        assert!(data::rotate_key(&pool, old, new).await.is_err());
        assert_eq!(data::rotate_key(&pool, new, old).await.unwrap(), 2);
        let found = root(&pool, "GET", "/api/datasources/uid/m", Value::Null).await;
        assert_eq!(found["secureJsonFields"]["password"], true);
    }

    #[test]
    fn environment_variables_are_expanded_but_templates_are_not() {
        let env = |name: &str| (name == "TOKEN").then(|| "s3cret".to_owned());
        for (input, output) in [
            ("$TOKEN", "s3cret"),
            ("a-${TOKEN}-b", "a-s3cret-b"),
            ("$__env{TOKEN}", "s3cret"),
            (
                "{{ $labels.instance }} is {{ $value }}",
                "{{ $labels.instance }} is {{ $value }}",
            ),
            ("cost $$5 and $", "cost $5 and $"),
        ] {
            assert_eq!(expand_text(input, &env).unwrap(), output, "{input}");
        }
        assert!(expand_text("$MISSING", &env).is_err());
        assert!(expand_text("${missing}", &env).is_err());
    }

    #[sqlx::test]
    async fn contact_points_are_applied_with_sealed_credentials(pool: PgPool) {
        let root_dir = folder(&pool, "contacts").await;
        let path = "/api/admin/provisioning/alerting/reload";
        let write = |user: &str| {
            // `$HOME` stands for the secret, every test machine has it.
            let yaml = format!(
                "apiVersion: 1\ncontactPoints:\n  - name: ops\n    receivers:\n      - uid: hook\n        \
                 type: webhook\n        settings:\n          url: http://hook.example\n          \
                 username: {user}\n          password: $HOME\npolicies:\n  - receiver: ops\n"
            );
            std::fs::write(root_dir.join("alerting/c.yaml"), yaml).unwrap();
        };
        write("u");
        root(&pool, "POST", path, Value::Null).await;
        root(&pool, "POST", path, Value::Null).await;
        let points = "/api/v1/provisioning/contact-points";
        let found = root(&pool, "GET", points, Value::Null).await;
        assert_eq!(found.as_array().map(Vec::len), Some(1), "{found}");
        assert_eq!(
            (
                &found[0]["name"],
                &found[0]["settings"]["password"],
                &found[0]["provenance"]
            ),
            (&json!("ops"), &json!("[REDACTED]"), &json!("file"))
        );
        let plain: Value = sqlx::query_scalar("SELECT settings FROM contact_point")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(!plain.to_string().contains("password"), "{plain}");
        write("v");
        root(&pool, "POST", path, Value::Null).await;
        let found = root(&pool, "GET", points, Value::Null).await;
        assert_eq!(found[0]["settings"]["username"], "v");

        // One made by hand under the same uid stays.
        sqlx::query("DELETE FROM provisioned").execute(&pool).await.unwrap();
        write("w");
        let (code, reply) = crate::tests::call(&pool, "POST", path, ROOT, None).await;
        assert_eq!(code, 400, "{reply}");
        let found = root(&pool, "GET", points, Value::Null).await;
        assert_eq!(found[0]["settings"]["username"], "v");
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn alerting_files_apply_and_leave_hand_made_rules_alone(pool: PgPool) {
        let root_dir = folder(&pool, "alerting").await;
        let path = "/api/admin/provisioning/alerting/reload";
        let write = |title: &str| {
            let file = json!({
                "apiVersion": 1,
                "muteTimes": [{ "name": "nights", "time_intervals": [{ "times":
                    [{ "start_time": "00:00", "end_time": "06:00" }] }] }],
                "policies": [{ "receiver": "default", "mute_time_intervals": [] }],
                "groups": [{ "folder": "Alerts", "folderUid": "alerts", "name": "cpu", "interval": "1m",
                    "rules": [{ "uid": "r1", "title": title, "condition": "A", "for": "1m",
                        "keepFiringFor": "3m", "missing_series_evals_to_resolve": 4,
                        "dashboardUid": "d1", "panelId": 7,
                        "data": [{ "refId": "A", "datasourceUid": "__expr__",
                            "model": { "type": "math", "expression": "1 > 0" } }] }] }],
            });
            std::fs::write(root_dir.join("alerting/a.yaml"), file.to_string()).unwrap();
        };
        write("High CPU");
        assert_eq!(status(&pool, "POST", path, USER, Value::Null).await, 403);
        root(&pool, "POST", path, Value::Null).await;
        root(&pool, "POST", path, Value::Null).await;
        let group = "/api/v1/provisioning/folder/alerts/rule-groups/cpu";
        let found = root(&pool, "GET", group, Value::Null).await;
        assert_eq!(
            (&found["rules"][0]["title"], &found["interval"]),
            (&json!("High CPU"), &json!(60))
        );
        assert_eq!(found["rules"][0]["keep_firing_for"], "3m");
        assert_eq!(found["rules"][0]["missingSeriesEvalsToResolve"], 4);
        assert_eq!(found["rules"][0]["annotations"]["__panelId__"], "7");
        let file = root(
            &pool,
            "GET",
            "/api/v1/provisioning/alert-rules/export?format=json",
            Value::Null,
        )
        .await;
        let rule = &file["groups"][0]["rules"][0];
        assert_eq!(
            (&rule["dashboardUid"], &rule["panelId"], &rule["keepFiringFor"]),
            (&json!("d1"), &json!(7), &json!("3m"))
        );
        assert_eq!(
            root(&pool, "GET", "/api/v1/provisioning/mute-timings/nights", Value::Null).await["name"],
            "nights"
        );
        let found = root(&pool, "GET", "/api/v1/provisioning/mute-timings/nights", Value::Null).await;
        assert_eq!(found["provenance"], "file");
        assert_eq!(
            root(&pool, "GET", group, Value::Null).await["rules"][0]["provenance"],
            "file"
        );
        write("Very high CPU");
        root(&pool, "POST", path, Value::Null).await;
        assert_eq!(
            root(&pool, "GET", group, Value::Null).await["rules"][0]["title"],
            "Very high CPU"
        );

        // Somebody adds a rule to the group: the file no longer overwrites it.
        let mut hand = root(&pool, "GET", group, Value::Null).await;
        let mut extra = hand["rules"][0].clone();
        extra["uid"] = json!("by-hand");
        extra["title"] = json!("Mine");
        hand["rules"].as_array_mut().unwrap().push(extra);
        root(&pool, "PUT", group, hand).await;
        write("Again");
        assert_eq!(status(&pool, "POST", path, ROOT, Value::Null).await, 400);
        assert_eq!(
            root(&pool, "GET", group, Value::Null).await["rules"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn templates_are_applied_and_listed_resources_are_deleted(pool: PgPool) {
        let root_dir = folder(&pool, "deletes").await;
        let path = "/api/admin/provisioning/alerting/reload";
        let write = |file: Value| std::fs::write(root_dir.join("alerting/a.yaml"), file.to_string()).unwrap();
        write(json!({
            "templates": [{ "name": "short", "template": "{{ define \"short\" }}down{{ end }}" }],
            "muteTimes": [{ "name": "nights", "time_intervals": [{ "weekdays": ["sunday"] }] }],
            "contactPoints": [{ "name": "ops", "receivers": [
                { "uid": "hook", "type": "webhook", "settings": { "url": "http://hook.test" } }] }],
        }));
        root(&pool, "POST", path, Value::Null).await;
        let template = "/api/v1/provisioning/templates/short";
        root(&pool, "GET", template, Value::Null).await;
        write(json!({
            "deleteContactPoints": [{ "uid": "hook" }],
            "deleteMuteTimes": [{ "name": "nights" }],
            "deleteTemplates": [{ "name": "short" }],
            "deleteRules": [{ "uid": "never-there" }],
            "resetPolicies": [1],
        }));
        // Twice: what is gone already is not a problem.
        for _ in 0..2 {
            root(&pool, "POST", path, Value::Null).await;
        }
        assert_eq!(status(&pool, "GET", template, ROOT, Value::Null).await, 404);
        let left: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM contact_point) + (SELECT count(*) FROM mute_timing)
                  + (SELECT count(*) FROM provisioned) + (SELECT count(*) FROM alert_provenance)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(left, 0);
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn data_sources_are_deleted_when_listed_and_pruned_when_dropped(pool: PgPool) {
        let root_dir = folder(&pool, "pruned").await;
        let write = |file: Value| std::fs::write(root_dir.join("datasources/a.yaml"), file.to_string()).unwrap();
        let source = |uid: &str| json!({ "name": uid, "uid": uid, "type": "prometheus", "url": "http://m.example" });
        let hand = json!({ "name": "hand", "uid": "hand", "type": "prometheus", "url": "http://h.example" });
        root(&pool, "POST", "/api/datasources", hand).await;
        write(json!({ "prune": true, "datasources": [source("one"), source("two")] }));
        root(&pool, "POST", SOURCES, Value::Null).await;
        write(json!({ "prune": true, "datasources": [source("one")] }));
        root(&pool, "POST", SOURCES, Value::Null).await;
        let code = |uid: &'static str| format!("/api/datasources/uid/{uid}");
        assert_eq!(status(&pool, "GET", &code("two"), ROOT, Value::Null).await, 404);
        root(&pool, "GET", &code("one"), Value::Null).await;
        // A broken file prunes nothing.
        std::fs::write(root_dir.join("datasources/a.yaml"), "datasources: [").unwrap();
        assert_eq!(status(&pool, "POST", SOURCES, ROOT, Value::Null).await, 400);
        root(&pool, "GET", &code("one"), Value::Null).await;
        write(json!({ "deleteDatasources": [{ "name": "hand" }] }));
        root(&pool, "POST", SOURCES, Value::Null).await;
        for uid in ["one", "hand"] {
            assert_eq!(status(&pool, "GET", &code(uid), ROOT, Value::Null).await, 404, "{uid}");
        }
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn dashboard_providers_lock_delete_and_follow_directories(pool: PgPool) {
        let root_dir = folder(&pool, "providers").await;
        std::fs::create_dir_all(root_dir.join("json/Servers")).unwrap();
        let file = root_dir.join("json/Servers/load.json");
        let data = json!({ "uid": "load", "title": "Load", "panels": [] });
        std::fs::write(&file, data.to_string()).unwrap();
        let provide = |extra: Value| {
            let mut provider = json!({ "name": "ops", "updateIntervalSeconds": 30,
                "options": { "path": "json", "foldersFromFilesStructure": true } });
            provider
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let yaml = json!({ "providers": [provider] }).to_string();
            std::fs::write(root_dir.join("dashboards/ops.yaml"), yaml).unwrap();
        };
        provide(json!({}));
        assert_eq!(interval(&root_dir).as_secs(), 30);
        root(&pool, "POST", BOARDS, Value::Null).await;
        let path = "/api/dashboards/uid/load";
        assert_eq!(
            root(&pool, "GET", path, Value::Null).await["meta"]["folderTitle"],
            "Servers"
        );
        let save = json!({ "dashboard": { "uid": "load", "title": "Mine" }, "overwrite": true });
        assert_eq!(
            status(&pool, "POST", "/api/dashboards/db", ROOT, save.clone()).await,
            400
        );
        assert_eq!(status(&pool, "DELETE", path, ROOT, Value::Null).await, 400);
        provide(json!({ "allowUiUpdates": true, "disableDeletion": true }));
        root(&pool, "POST", BOARDS, Value::Null).await;
        root(&pool, "POST", "/api/dashboards/db", save).await;
        std::fs::remove_file(&file).unwrap();
        root(&pool, "POST", BOARDS, Value::Null).await;
        root(&pool, "GET", path, Value::Null).await;
        provide(json!({}));
        root(&pool, "POST", BOARDS, Value::Null).await;
        assert_eq!(status(&pool, "GET", path, ROOT, Value::Null).await, 404);

        std::fs::create_dir_all(root_dir.join("json/Servers/Linux")).unwrap();
        let data = json!({ "uid": "deep", "title": "Deep", "panels": [] });
        std::fs::write(root_dir.join("json/Servers/Linux/deep.json"), data.to_string()).unwrap();
        root(&pool, "POST", BOARDS, Value::Null).await;
        let found: (String, String) = sqlx::query_as(
            "SELECT f.title, p.title FROM dashboard d JOIN folder f ON f.id = d.folder_id
             JOIN folder p ON p.id = f.parent_id WHERE d.uid = 'deep'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(found, ("Linux".into(), "Servers".into()));
        std::fs::remove_dir_all(root_dir).unwrap();
    }
}
