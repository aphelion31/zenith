//! Git sync: reads dashboard files from the archive a repository host offers over https, on a
//! schedule. One way only, the repository wins.
//! Dependencies: data (sealing, guarded HTTP), dashboards (saving, deleting), provision (the account
//! that saves), server_setting (the `provisioning.*` limits).
//! Main functions: add, remove, sync, run. Side effects: HTTP requests, saves dashboards and
//! deletes those it made whose file is gone.

use std::{
    collections::{BTreeMap, HashMap},
    io::Read as _,
    time::Duration,
};

use axum::extract::{Path, State};
use flate2::read::GzDecoder;
use serde_json::Value;
use sqlx::PgPool;

use crate::{
    dashboards,
    data::{Key, Secrets, http},
    error::Error,
    provision,
    session::Session,
};

const MAX_ARCHIVE: usize = 20 << 20;
const MAX_UNPACKED: u64 = 100 << 20;

/// The `provisioning.*` settings. Zero means no limit for the two counts.
struct Limits {
    enabled: bool,
    repositories: usize,
    file_size: usize,
    files: usize,
    /// Seconds.
    interval: i64,
    /// Address prefixes, none means any address.
    allowed: Vec<String>,
    /// Plain http, which sends the token in cleartext.
    insecure: bool,
    /// `folder`, `folderless` or both.
    targets: String,
    /// For one dashboard.
    timeout: Duration,
}

async fn limits(pool: &PgPool) -> Result<Limits, sqlx::Error> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM server_setting WHERE key LIKE 'provisioning.%'")
            .fetch_all(pool)
            .await?;
    let set: HashMap<String, String> = rows.into_iter().collect();
    let get = |name: &str| set.get(&format!("provisioning.{name}")).map(String::as_str);
    let number = |name: &str, default: usize| get(name).and_then(|v| v.parse().ok()).unwrap_or(default);
    let span = |name: &str| get(name).and_then(crate::alerting::duration);
    Ok(Limits {
        enabled: get("enabled") != Some("false"),
        repositories: number("max_repositories", 10),
        file_size: number("max_file_size", 2 << 20),
        files: number("max_resources_per_repository", 500),
        interval: span("min_sync_interval").unwrap_or(60),
        allowed: get("allowed_git_urls")
            .into_iter()
            .flat_map(|list| list.split(','))
            .map(|prefix| prefix.trim().trim_end_matches('/').to_owned())
            .filter(|prefix| !prefix.is_empty())
            .collect(),
        insecure: get("allow_insecure") == Some("true"),
        targets: get("allowed_targets").unwrap_or("folder|folderless").to_owned(),
        timeout: Duration::from_secs(span("sync_resource_timeout").map_or(60, |s| s as u64)),
    })
}

fn secure(limits: &Limits, url: &str) -> bool {
    // Tests serve their archive over plain http on the loopback address.
    url.starts_with("https://")
        || limits.insecure && url.starts_with("http://")
        || cfg!(test) && url.starts_with("http://127.0.0.1")
}

/// Compared after parsing, so that `..` cannot leave an allowed path.
fn allowed(limits: &Limits, url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let under = |prefix: &String| url.as_str().starts_with(&format!("{prefix}/"));
    limits.allowed.is_empty() || limits.allowed.iter().any(under)
}

async fn switched_on(pool: &PgPool) -> Result<Limits, Error> {
    let limits = limits(pool).await?;
    if !limits.enabled {
        return Err(Error::new(
            axum::http::StatusCode::FORBIDDEN,
            "Reading repositories is switched off on this server",
        ));
    }
    Ok(limits)
}

#[derive(sqlx::FromRow)]
pub struct Repository {
    pub id: i64,
    org_id: i64,
    pub url: String,
    token: Vec<u8>,
    pub path: String,
    pub folder: String,
    pub interval_minutes: i32,
    pub last_run: Option<String>,
    pub last_result: String,
}

pub struct New {
    pub url: String,
    pub token: String,
    pub path: String,
    pub folder: String,
    pub interval_minutes: i32,
}

const COLUMNS: &str = "id, org_id, url, token, path, folder, interval_minutes,
    to_char(last_run AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"') AS last_run, last_result";

fn bad(message: &'static str) -> Error {
    Error::new(axum::http::StatusCode::BAD_REQUEST, message)
}

fn owner(org_id: i64) -> String {
    format!("git-sync:{org_id}")
}

pub async fn list(pool: &PgPool, me: &Session) -> Result<Vec<Repository>, Error> {
    me.require_org_admin()?;
    let sql = format!("SELECT {COLUMNS} FROM git_sync WHERE org_id = $1 ORDER BY id");
    Ok(sqlx::query_as(&sql).bind(me.org_id).fetch_all(pool).await?)
}

pub async fn add(pool: &PgPool, me: &Session, new: New) -> Result<(), Error> {
    me.require_org_admin()?;
    let limits = switched_on(pool).await?;
    if !secure(&limits, &new.url) || new.url.len() > 2000 {
        return Err(bad("Give the https address of a .tar.gz archive of the repository"));
    }
    if !(1..=10_080).contains(&new.interval_minutes) {
        return Err(bad("Read every 1 to 10080 minutes"));
    }
    if !allowed(&limits, &new.url) {
        return Err(bad("This server does not allow that address"));
    }
    let target = if new.folder.is_empty() { "folderless" } else { "folder" };
    if !limits.targets.split(['|', ',']).any(|allowed| allowed.trim() == target) {
        return Err(bad(if target == "folder" {
            "This server does not allow reading into a folder"
        } else {
            "This server asks for a folder to read into"
        }));
    }
    if i64::from(new.interval_minutes) * 60 < limits.interval {
        return Err(bad("This server does not allow reading that often"));
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM git_sync WHERE org_id = $1")
        .bind(me.org_id)
        .fetch_one(pool)
        .await?;
    if limits.repositories > 0 && count as usize >= limits.repositories {
        return Err(bad("This organization already reads as many repositories as allowed"));
    }
    let secrets = Secrets::from([("token".to_owned(), new.token)]);
    let sealed = Key::from_env().seal(&owner(me.org_id), &secrets)?;
    sqlx::query(
        "INSERT INTO git_sync (org_id, url, token, path, folder, interval_minutes) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(me.org_id)
    .bind(new.url)
    .bind(sealed)
    .bind(new.path.trim_matches('/'))
    .bind(new.folder)
    .bind(new.interval_minutes)
    .execute(pool)
    .await?;
    Ok(())
}

async fn one(pool: &PgPool, me: &Session, id: i64) -> Result<Repository, Error> {
    me.require_org_admin()?;
    let sql = format!("SELECT {COLUMNS} FROM git_sync WHERE org_id = $1 AND id = $2");
    sqlx::query_as(&sql)
        .bind(me.org_id)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::new(axum::http::StatusCode::NOT_FOUND, "Repository not found"))
}

/// Dashboards already read stay; they are ordinary dashboards.
pub async fn remove(pool: &PgPool, me: &Session, id: i64) -> Result<(), Error> {
    one(pool, me, id).await?;
    sqlx::query("DELETE FROM git_sync WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn sync_now(pool: &PgPool, me: &Session, id: i64) -> Result<(), Error> {
    let found = one(pool, me, id).await?;
    let limits = switched_on(pool).await?;
    sync(pool, &found, &limits).await?;
    Ok(())
}

async fn download(sync: &Repository) -> Result<Vec<u8>, String> {
    let secrets = Key::from_env()
        .open(&owner(sync.org_id), &sync.token)
        .map_err(|_| "The stored token cannot be read")?;
    let client = http::guarded_client(&sync.url).await?;
    let mut request = client.get(&sync.url);
    if let Some(token) = secrets.get("token").filter(|token| !token.is_empty()) {
        request = request.bearer_auth(token);
    }
    // The address may hold a secret, so errors never repeat it.
    let mut response = request
        .send()
        .await
        .map_err(|_| "The repository host was not reached")?;
    if !response.status().is_success() {
        return Err(format!("The repository host answered {}", response.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "The download broke off")? {
        if body.len() + chunk.len() > MAX_ARCHIVE {
            return Err("The archive is larger than 20 MB".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// An archive over `most` bytes is refused, because files missing from a cut one would count as removed.
fn unpack(archive: &[u8], most: u64) -> Result<Vec<u8>, String> {
    let mut tar = Vec::new();
    GzDecoder::new(archive)
        .take(most + 1)
        .read_to_end(&mut tar)
        .map_err(|_| "That is not a .tar.gz archive")?;
    if tar.len() as u64 > most {
        return Err("The unpacked archive is too large".into());
    }
    Ok(tar)
}

/// The `.json` files below `path` in a `.tar.gz`. Repository hosts put everything in one top
/// folder, which is not part of the path. Only what `git archive` writes is read.
fn files(archive: &[u8], path: &str, limits: &Limits) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let tar = unpack(archive, MAX_UNPACKED)?;
    let text = |bytes: &[u8]| {
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    };
    let mut found = BTreeMap::new();
    let mut at = 0;
    // A long name comes in a pax record before its file.
    let mut long: Option<String> = None;
    while let Some(header) = tar.get(at..at + 512) {
        if header[0] == 0 {
            break;
        }
        let size = usize::from_str_radix(text(&header[124..136]).trim(), 8).map_err(|_| "The archive is damaged")?;
        let body = tar.get(at + 512..at + 512 + size).ok_or("The archive is cut short")?;
        at += 512 + size.div_ceil(512) * 512;
        match header[156] {
            b'x' => {
                long = String::from_utf8_lossy(body)
                    .lines()
                    .find_map(|line| Some(line.split_once(" path=")?.1.to_owned()));
            }
            b'0' | 0 => {
                let name = long.take().unwrap_or_else(|| {
                    let (prefix, name) = (text(&header[345..500]), text(&header[..100]));
                    if prefix.is_empty() {
                        name
                    } else {
                        format!("{prefix}/{name}")
                    }
                });
                let inside = name.split_once('/').map_or(name.as_str(), |(_, rest)| rest);
                let wanted = path.is_empty() || inside.strip_prefix(path).is_some_and(|rest| rest.starts_with('/'));
                if wanted && inside.ends_with(".json") {
                    if (limits.files > 0 && found.len() == limits.files) || size > limits.file_size {
                        return Err("Too many files, or one that is too large".into());
                    }
                    found.insert(inside.to_owned(), body.to_vec());
                }
            }
            _ => long = None,
        }
    }
    Ok(found)
}

/// Saves what differs and says in a sentence what happened.
async fn apply(pool: &PgPool, sync: &Repository, limits: &Limits) -> Result<String, String> {
    if !secure(limits, &sync.url) || !allowed(limits, &sync.url) {
        return Err("This server does not allow that address".into());
    }
    let found = files(&download(sync).await?, &sync.path, limits)?;
    let me = provision::system(pool, sync.org_id)
        .await
        .map_err(|_| "No account to save with")?;
    let (mut saved, mut same, mut problems) = (0, 0, Vec::new());
    // The uids of the files. Unknown while any file cannot be told apart, and then nothing is removed.
    let (mut uids, mut complete) = (Vec::new(), true);
    for (name, bytes) in found {
        let Ok(mut board) = serde_json::from_slice::<Value>(&bytes) else {
            problems.push(format!("{name} is not JSON"));
            complete = false;
            continue;
        };
        // Without a uid every read would make another dashboard.
        let Some(uid) = board["uid"].as_str().filter(|uid| !uid.is_empty()).map(str::to_owned) else {
            problems.push(format!("{name} has no uid"));
            complete = false;
            continue;
        };
        uids.push(uid.clone());
        if let Some(map) = board.as_object_mut() {
            map.remove("id");
            map.remove("version");
        }
        let unchanged: Option<bool> =
            sqlx::query_scalar("SELECT data - 'id' - 'version' = $3 FROM dashboard WHERE org_id = $1 AND uid = $2")
                .bind(sync.org_id)
                .bind(&uid)
                .bind(&board)
                .fetch_optional(pool)
                .await
                .map_err(|_| "The database did not answer")?;
        if unchanged == Some(true) {
            same += 1;
            continue;
        }
        let folder = Some(sync.folder.as_str()).filter(|folder| !folder.is_empty());
        let save = dashboards::provision(me.clone(), pool.clone(), board, folder, None);
        match tokio::time::timeout(limits.timeout, save).await {
            Ok(Ok(())) => saved += 1,
            Ok(Err(error)) => {
                problems.push(format!("{name}: {error}"));
                continue;
            }
            Err(_) => {
                problems.push(format!("{name} took too long"));
                continue;
            }
        }
        // Only a dashboard that was not there before is this repository's to remove.
        if unchanged.is_none() {
            sqlx::query("INSERT INTO git_sync_dashboard (sync_id, uid) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                .bind(sync.id)
                .bind(&uid)
                .execute(pool)
                .await
                .map_err(|_| "The database did not answer")?;
        }
    }
    let removed = if complete {
        prune(pool, &me, sync.id, &uids).await?
    } else {
        0
    };
    let mut result = format!("Saved {saved}, unchanged {same}, removed {removed}");
    for problem in problems.iter().take(5) {
        result = format!("{result}. {problem}");
    }
    Ok(result)
}

/// Deletes the dashboards this repository made and no longer has. They can be restored for 30 days.
async fn prune(pool: &PgPool, me: &Session, id: i64, keep: &[String]) -> Result<usize, String> {
    let database = |_| "The database did not answer".to_owned();
    let gone: Vec<(String, bool)> = sqlx::query_as(
        "SELECT m.uid, d.id IS NOT NULL FROM git_sync_dashboard m
         JOIN git_sync s ON s.id = m.sync_id
         LEFT JOIN dashboard d ON d.org_id = s.org_id AND d.uid = m.uid
         WHERE m.sync_id = $1 AND NOT m.uid = ANY($2)",
    )
    .bind(id)
    .bind(keep)
    .fetch_all(pool)
    .await
    .map_err(database)?;
    let mut removed = 0;
    for (uid, there) in gone {
        if there {
            let delete = dashboards::delete(me.clone(), State(pool.clone()), Path(uid.clone()));
            let _ = delete
                .await
                .map_err(|error| format!("{uid} was not removed: {error}"))?;
            removed += 1;
        }
        sqlx::query("DELETE FROM git_sync_dashboard WHERE sync_id = $1 AND uid = $2")
            .bind(id)
            .bind(uid)
            .execute(pool)
            .await
            .map_err(database)?;
    }
    Ok(removed)
}

/// One read, its outcome kept with the repository.
async fn sync(pool: &PgPool, found: &Repository, limits: &Limits) -> Result<(), sqlx::Error> {
    let result = apply(pool, found, limits).await.unwrap_or_else(|problem| problem);
    sqlx::query(
        "UPDATE git_sync SET last_run = now(), last_result = $2,
             next_run = now() + make_interval(mins => interval_minutes)
         WHERE id = $1",
    )
    .bind(found.id)
    .bind(result)
    .execute(pool)
    .await?;
    Ok(())
}

async fn due(pool: &PgPool) -> Result<(), sqlx::Error> {
    let limits = limits(pool).await?;
    if !limits.enabled {
        return Ok(());
    }
    let sql = format!("SELECT {COLUMNS} FROM git_sync WHERE next_run <= now() ORDER BY next_run LIMIT 20");
    for found in sqlx::query_as::<_, Repository>(&sql).fetch_all(pool).await? {
        sync(pool, &found, &limits).await?;
    }
    Ok(())
}

pub async fn run(pool: PgPool) {
    let mut every = tokio::time::interval(Duration::from_secs(30));
    loop {
        every.tick().await;
        if let Err(error) = due(&pool).await {
            tracing::warn!(%error, "reading repositories");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use sqlx::PgPool;

    use super::*;

    #[sqlx::test]
    async fn plain_http_and_targets_follow_the_settings(pool: PgPool) {
        let me = provision::system(&pool, 1).await.unwrap();
        let new = |url: &str, folder: &str| New {
            url: url.into(),
            token: String::new(),
            path: String::new(),
            folder: folder.into(),
            interval_minutes: 5,
        };
        let set = async |name: &str, value: &str| {
            let pairs = crate::platform::read(|key| (key == name).then(|| value.to_owned())).unwrap();
            crate::platform::store(&pool, &pairs).await.unwrap();
        };
        let plain = "http://git.example.com/a.tar.gz";
        let secure = "https://git.example.com/a.tar.gz";
        assert!(add(&pool, &me, new(plain, "")).await.is_err());
        set("ZENITH_PROVISIONING_ALLOW_INSECURE", "true").await;
        add(&pool, &me, new(plain, "")).await.unwrap();
        // Switched off again, what was added is not read any more.
        set("ZENITH_PROVISIONING_ALLOW_INSECURE", "false").await;
        let id = list(&pool, &me).await.unwrap()[0].id;
        sync_now(&pool, &me, id).await.unwrap();
        let result = list(&pool, &me).await.unwrap()[0].last_result.clone();
        assert_eq!(result, "This server does not allow that address");

        set("ZENITH_PROVISIONING_ALLOWED_TARGETS", "folder").await;
        assert!(add(&pool, &me, new(secure, "")).await.is_err());
        add(&pool, &me, new(secure, "Ops")).await.unwrap();
        set("ZENITH_PROVISIONING_ALLOWED_TARGETS", "folderless").await;
        assert!(add(&pool, &me, new(secure, "Ops")).await.is_err());
        add(&pool, &me, new(secure, "")).await.unwrap();
        assert!(crate::platform::read(|key| key.ends_with("ALLOWED_TARGETS").then(|| "instance".into())).is_err());
    }

    #[test]
    fn an_archive_over_the_limit_is_refused_and_not_cut() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&[0; 1024]).unwrap();
        let archive = gz.finish().unwrap();
        assert_eq!(super::unpack(&archive, 1024).unwrap().len(), 1024);
        assert!(super::unpack(&archive, 512).is_err());
    }
}
