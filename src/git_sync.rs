//! Git sync: reads dashboard files from the archive a repository host offers over https, on a
//! schedule. One way only, the repository wins.
//! Dependencies: data (sealing, guarded HTTP), dashboards (saving, deleting), provision (the account
//! that saves), server_setting (the `provisioning.*` limits).
//! Main functions: add, remove, sync, run. Side effects: HTTP requests, saves dashboards and
//! deletes those it made whose file is gone.

mod app;
use crate::data::egress::Outgoing as _;
pub(crate) mod connections;
mod hosts;
mod jobs;
mod preview;
mod provisioning;
mod sign;
mod smart;
mod tree;

use std::{
    collections::{BTreeMap, HashMap},
    io::Read as _,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, Extension, Path, State},
    http::{HeaderMap, StatusCode},
    routing::{delete, get, post},
};
use flate2::read::GzDecoder;
use hmac::{Hmac, Mac as _};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;

use crate::{
    AppState, dashboards,
    data::{Key, Secrets, http},
    error::Error,
    provision,
    session::Session,
    sso::Secret,
    storage::Storage,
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
    /// The kinds of repository that may be added.
    types: String,
    /// For one dashboard.
    connection_types: String,
    /// Whether `resources` lets repositories manage dashboards.
    dashboards: bool,
    timeout: Duration,
}

/// `environment.local_file_system_available`, off keeps repositories away from the server's disk.
async fn has_files(pool: &PgPool) -> bool {
    let setting = crate::platform::stored(pool, "environment.local_file_system_available").await;
    setting.as_deref() != Some("false")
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
        dashboards: get("resources").is_none_or(managed),
        connection_types: get("connection_types")
            .unwrap_or("github|githubOAuth|gitOAuth")
            .to_owned(),
        types: get("repository_types")
            .unwrap_or("git|github|gitlab|bitbucket|local")
            .to_owned(),
        timeout: Duration::from_secs(span("sync_resource_timeout").map_or(60, |s| s as u64)),
    })
}

/// Entries are `group/Kind`, with `:folder` or `:disabled` behind. Dashboards are the only kind
/// Zenith reads from and writes to a repository, so the other entries have nothing to act on.
fn managed(list: &str) -> bool {
    list.split(',').any(|entry| {
        let mut parts = entry.trim().split(':');
        parts.next() == Some("dashboard.grafana.app/Dashboard") && !parts.any(|option| option == "disabled")
    })
}

/// A `git` address ending in `.git` speaks the git protocol, any other one is an archive.
fn is_smart(kind: &str, url: &str) -> bool {
    hosted(kind)
        || kind == "git" && reqwest::Url::parse(url).is_ok_and(|url| url.path().trim_end_matches('/').ends_with(".git"))
}

/// Hosts that are read and written over smart HTTP, and asked for a merge request over their API.
fn hosted(kind: &str) -> bool {
    matches!(kind, "gitlab" | "bitbucket")
}

/// What one setting of the repository's own kind says, such as `tokenUser`.
async fn setting(pool: &PgPool, sync: &Repository, name: &str) -> Result<String, String> {
    let found: Option<String> = sqlx::query_scalar("SELECT spec->$2->>$3 FROM git_sync WHERE id = $1")
        .bind(sync.id)
        .bind(&sync.kind)
        .bind(name)
        .fetch_one(pool)
        .await
        .map_err(|_| "The database did not answer")?;
    Ok(found.unwrap_or_default())
}

/// The address and `user:password` that git itself is asked with.
async fn login(pool: &PgPool, sync: &Repository) -> Result<(String, String), String> {
    let token = token(pool, sync).await?;
    let mut user = setting(pool, sync, "tokenUser").await?;
    if user.is_empty() {
        user = match sync.kind.as_str() {
            "github" => "x-access-token".into(),
            "gitlab" => "oauth2".into(),
            "bitbucket" => "x-token-auth".into(),
            _ => String::new(),
        };
    }
    let token = if token.is_empty() || user.is_empty() || token.contains(':') {
        token
    } else {
        format!("{user}:{token}")
    };
    let mut url = sync.url.trim_end_matches('/').to_owned();
    if (hosted(&sync.kind) || sync.kind == "github") && !url.ends_with(".git") {
        url.push_str(".git");
    }
    Ok((url, token))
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
    /// `git`, `github` or `local`.
    pub kind: String,
    pub branch: String,
}

impl Repository {
    /// Whether files can be written back: an archive address can only be read.
    pub fn writable(&self) -> bool {
        self.kind != "git" || is_smart(&self.kind, &self.url)
    }
}

pub struct New {
    pub url: String,
    pub token: String,
    pub path: String,
    pub folder: String,
    pub interval_minutes: i32,
    /// Empty means `git`.
    pub kind: String,
    /// For `github`, empty means `main`.
    pub branch: String,
}

/// The secret beside the token that signs commits.
const SIGNING_KEY: &str = "signingKey";

const COLUMNS: &str = "id, org_id, url, token, path, folder, interval_minutes,
    to_char(last_run AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"') AS last_run, last_result,
    kind, branch";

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

/// The branch to read, after what every repository must satisfy.
async fn check(pool: &PgPool, me: &Session, limits: &Limits, new: &New) -> Result<String, Error> {
    let kind = match new.kind.as_str() {
        "" => "git",
        kind @ ("git" | "github" | "gitlab" | "bitbucket" | "local") => kind,
        _ => return Err(bad("A repository is git, github, gitlab, bitbucket or local")),
    };
    if !limits.types.split(['|', ',']).any(|allowed| allowed.trim() == kind) {
        return Err(bad("This server does not allow that kind of repository"));
    }
    let branch = match (kind, new.branch.as_str()) {
        ("github" | "gitlab" | "bitbucket", "") => "main",
        ("github" | "gitlab" | "bitbucket", branch) if hosts::branch_name(branch) => branch,
        ("github" | "gitlab" | "bitbucket", _) => return Err(bad("That is not a branch name")),
        ("git", "") if is_smart(kind, &new.url) => "main",
        ("git", branch) if is_smart(kind, &new.url) && hosts::branch_name(branch) => branch,
        ("git", _) if is_smart(kind, &new.url) => return Err(bad("That is not a branch name")),
        _ => "",
    };
    if kind == "local" {
        // A folder of the server is not one org's to choose.
        me.require_admin()?;
        if !has_files(pool).await {
            return Err(bad("This server has no local file system for repositories"));
        }
        if !hosts::inside(new.url.strip_suffix('/').unwrap_or(&new.url)) && hosts::folder(pool, &new.url).await.is_err()
        {
            return Err(bad(
                "Give a folder name below repositories in the provisioning folder, or a permitted path",
            ));
        }
    } else if !secure(limits, &new.url) || new.url.len() > 2000 {
        return Err(bad(
            "Give the https address of the repository ending in .git, or of a .tar.gz archive of it",
        ));
    }
    if kind == "github" && hosts::slug(&new.url).is_none() {
        return Err(bad(
            "Give the address of the repository, like https://github.com/owner/name",
        ));
    }
    if !(1..=10_080).contains(&new.interval_minutes) {
        return Err(bad("Read every 1 to 10080 minutes"));
    }
    if kind != "local" && !allowed(limits, &new.url) {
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
    if new.token.starts_with(connections::REFERENCE) {
        let found = connections::resolve(pool, me.org_id, new.token.clone(), &new.url).await;
        if found.is_err() {
            return Err(bad("There is no connection of that name for this address"));
        }
    }
    Ok(branch.to_owned())
}

pub async fn add(pool: &PgPool, me: &Session, new: New) -> Result<(), Error> {
    me.require_org_admin()?;
    let limits = switched_on(pool).await?;
    let branch = check(pool, me, &limits, &new).await?;
    let kind = if new.kind.is_empty() { "git" } else { new.kind.as_str() };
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
        "INSERT INTO git_sync (org_id, url, token, path, folder, interval_minutes, kind, branch)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(me.org_id)
    .bind(new.url)
    .bind(sealed)
    .bind(new.path.trim_matches('/'))
    .bind(new.folder)
    .bind(new.interval_minutes)
    .bind(kind)
    .bind(branch)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn one(pool: &PgPool, me: &Session, id: i64) -> Result<Repository, Error> {
    me.require_org_admin()?;
    let sql = format!("SELECT {COLUMNS} FROM git_sync WHERE org_id = $1 AND id = $2");
    sqlx::query_as(&sql)
        .bind(me.org_id)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::new(axum::http::StatusCode::NOT_FOUND, "Repository not found"))
}

/// Changes where and how often a repository is read. An empty token keeps the stored one. The
/// address and the kind stay, a different repository is added as one.
pub async fn change(pool: &PgPool, me: &Session, id: i64, mut new: New) -> Result<(), Error> {
    let old = one(pool, me, id).await?;
    let limits = switched_on(pool).await?;
    new.kind = old.kind.clone();
    new.url = old.url.clone();
    let branch = check(pool, me, &limits, &new).await?;
    let sealed = if new.token.is_empty() {
        old.token
    } else {
        Key::from_env().seal(&owner(me.org_id), &Secrets::from([("token".to_owned(), new.token)]))?
    };
    let done = sqlx::query(
        "UPDATE git_sync SET token = $3, path = $4, folder = $5, interval_minutes = $6, branch = $7
         WHERE org_id = $1 AND id = $2 AND NOT bootstrap",
    )
    .bind(me.org_id)
    .bind(id)
    .bind(sealed)
    .bind(new.path.trim_matches('/'))
    .bind(new.folder)
    .bind(new.interval_minutes)
    .bind(branch)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(bad(
            "The repository of the server's own settings cannot be changed here",
        ));
    }
    Ok(())
}

/// Newest first, as `/api/git-sync/{id}/jobs` lists them.
pub async fn jobs(pool: &PgPool, me: &Session, id: i64) -> Result<Value, Error> {
    let Json(found) = jobs::list(me.clone(), State(pool.clone()), Path(id)).await?;
    Ok(found)
}

fn refused(problem: String) -> Error {
    tracing::warn!(%problem, "reading or writing a repository");
    Error::new(
        axum::http::StatusCode::BAD_GATEWAY,
        "The repository was not read or did not take the change",
    )
}

/// The dashboard files as they are in the repository now, on its own branch or on `branch`.
pub async fn file_list(
    pool: &PgPool,
    me: &Session,
    id: i64,
    branch: Option<&str>,
) -> Result<BTreeMap<String, Vec<u8>>, Error> {
    let mut sync = one(pool, me, id).await?;
    if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
        if sync.branch.is_empty() || !hosts::branch_name(branch) {
            return Err(bad("This repository has no such branch"));
        }
        sync.branch = branch.to_owned();
    }
    let limits = switched_on(pool).await?;
    contents(pool, &sync, &limits).await.map_err(refused)
}

const NO_FILE: Error = Error::new(axum::http::StatusCode::NOT_FOUND, "The repository has no such file");

/// Writes new text into a dashboard file the repository already has.
pub async fn write_file(
    pool: &PgPool,
    me: &Session,
    id: i64,
    path: &str,
    content: &str,
    message: &str,
) -> Result<(), Error> {
    let sync = one(pool, me, id).await?;
    if !file_list(pool, me, id, None).await?.contains_key(path) {
        return Err(NO_FILE);
    }
    if !serde_json::from_str::<Value>(content).is_ok_and(|file| file["uid"].is_string()) {
        return Err(bad("A dashboard file is a JSON object with a uid"));
    }
    let message = match message.trim() {
        "" => format!("Update {path}"),
        message => message.to_owned(),
    };
    put_file(pool, &sync, path, Some(content), &message, None).await?;
    Ok(())
}

/// The latest commits of one file as (when, who, message), `None` when the host cannot be asked.
pub async fn history(pool: &PgPool, me: &Session, id: i64, path: &str) -> Result<Option<Vec<[String; 3]>>, Error> {
    let sync = one(pool, me, id).await?;
    if !file_list(pool, me, id, None).await?.contains_key(path) {
        return Err(NO_FILE);
    }
    if sync.kind != "github" {
        return Ok(None);
    }
    let token = token(pool, &sync).await.map_err(refused)?;
    let found = hosts::history(&sync.url, &token, &sync.branch, path)
        .await
        .map_err(refused)?;
    Ok(Some(found))
}

/// The commit author the spec of the repository names, when it names both.
async fn author(pool: &PgPool, id: i64) -> Result<Option<(String, String)>, Error> {
    let found: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT spec->'commit'->>'authorName', spec->'commit'->>'authorEmail' FROM git_sync WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    // These would end the line of a commit early.
    let plain = |text: String| Some(text.replace(['<', '>', '\n', '\r', '\0'], "")).filter(|text| !text.is_empty());
    Ok(found.and_then(|(name, email)| Some((plain(name?)?, plain(email?)?))))
}

/// Puts one file into the repository and returns the address of a pull request, when one opened.
async fn put_file(
    pool: &PgPool,
    sync: &Repository,
    path: &str,
    content: Option<&str>,
    message: &str,
    branch: Option<&str>,
) -> Result<Option<String>, Error> {
    if sync.kind == "git" && !is_smart(&sync.kind, &sync.url) {
        return Err(bad("An archive address cannot be written to"));
    }
    if sync.kind == "local" {
        hosts::write_folder(pool, &sync.url, path, content)
            .await
            .map_err(refused)?;
        return Ok(None);
    }
    let author = author(pool, sync.id).await?;
    let author = author.as_ref().map(|(name, email)| (name.as_str(), email.as_str()));
    let signer = signer(pool, sync).await.map_err(refused)?;
    // GitHub's file API cannot sign with a key of ours, so a signed commit goes over git itself.
    if is_smart(&sync.kind, &sync.url) || signer.is_some() {
        let (url, token) = login(pool, sync).await.map_err(refused)?;
        let remote = smart::Remote {
            url: &url,
            token: &token,
        };
        let commit = smart::Commit {
            path,
            content,
            message,
            author,
            signer: signer
                .as_ref()
                .map(|(key, name, email)| (key, name.as_str(), email.as_str())),
            base: &sync.branch,
            branch,
        };
        // Plain git has no pull requests, a named branch is only pushed.
        smart::push(remote, commit).await.map_err(refused)?;
        return match branch.filter(|branch| sync.kind != "git" && *branch != sync.branch) {
            Some(head) => open_request(pool, sync, head, message).await.map_err(refused),
            None => Ok(None),
        };
    }
    let token = token(pool, sync).await.map_err(refused)?;
    let change = hosts::Change {
        path,
        content,
        message,
        author,
        base: &sync.branch,
        branch,
    };
    hosts::put(&sync.url, &token, change).await.map_err(refused)
}

/// The key a repository signs its commits with, and whose it is.
async fn signer(pool: &PgPool, sync: &Repository) -> Result<Option<(sign::Key, String, String)>, String> {
    let (method, name, email): (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT spec->'commit'->>'signingMethod', spec->'commit'->>'signerName', spec->'commit'->>'signerEmail'
         FROM git_sync WHERE id = $1",
    )
    .bind(sync.id)
    .fetch_one(pool)
    .await
    .map_err(|_| "The database did not answer")?;
    if method.is_none_or(|method| method.is_empty()) {
        return Ok(None);
    }
    let secrets = Key::from_env()
        .open(&owner(sync.org_id), &sync.token)
        .map_err(|_| "The stored key cannot be read")?;
    let key = sign::Key::read(secrets.get(SIGNING_KEY).map_or("", String::as_str))?;
    // These would end the line of a commit early.
    let plain = |text: Option<String>, otherwise: &str| {
        let text = text.unwrap_or_default().replace(['<', '>', '\n', '\r', '\0'], "");
        if text.is_empty() { otherwise.to_owned() } else { text }
    };
    Ok(Some((key, plain(name, "Zenith"), plain(email, "zenith@localhost"))))
}

/// Offers a branch of a hosted repository for merging.
async fn open_request(pool: &PgPool, sync: &Repository, head: &str, title: &str) -> Result<Option<String>, String> {
    if sync.kind == "github" {
        let token = token(pool, sync).await?;
        return hosts::pull_request(&sync.url, &token, head, &sync.branch, title).await;
    }
    let request = hosts::Request {
        address: &sync.url,
        token: &token(pool, sync).await?,
        email: &setting(pool, sync, "email").await?,
        head,
        base: &sync.branch,
        title,
    };
    match sync.kind.as_str() {
        "gitlab" => hosts::merge_request(request).await,
        _ => hosts::bitbucket_request(request).await,
    }
}

/// Dashboards already read stay; they are ordinary dashboards.
pub async fn remove(pool: &PgPool, me: &Session, id: i64) -> Result<(), Error> {
    one(pool, me, id).await?;
    let done = sqlx::query("DELETE FROM git_sync WHERE id = $1 AND NOT bootstrap")
        .bind(id)
        .execute(pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(bad("This repository comes from provisioning.bootstrap_path"));
    }
    Ok(())
}

pub async fn sync_now(pool: &PgPool, me: &Session, id: i64) -> Result<(), Error> {
    let found = one(pool, me, id).await?;
    let limits = switched_on(pool).await?;
    sync(pool, &found, &limits).await?;
    Ok(())
}

async fn token(pool: &PgPool, sync: &Repository) -> Result<String, String> {
    let mut secrets = Key::from_env()
        .open(&owner(sync.org_id), &sync.token)
        .map_err(|_| "The stored token cannot be read")?;
    let typed = secrets.remove("token").unwrap_or_default();
    connections::resolve(pool, sync.org_id, typed, &sync.url).await
}

async fn download(pool: &PgPool, sync: &Repository) -> Result<Vec<u8>, String> {
    let token = token(pool, sync).await?;
    // The address may hold a secret, so errors never repeat it.
    let mut response = if sync.kind == "github" {
        hosts::tarball(&sync.url, &token, &sync.branch).await?
    } else {
        let client = http::guarded_client(&sync.url).await?;
        let mut request = client.get(&sync.url);
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        request
            .send_cleaned()
            .await
            .map_err(|_| "The repository host was not reached")?
    };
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

/// What is read out of a repository: dashboards, and the documents the folder pages show.
fn wanted_file(name: &str) -> bool {
    name.ends_with(".json") || name.ends_with(".md")
}

/// The `.json` and `.md` files below `path` in a `.tar.gz`. Repository hosts put everything in one top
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
                if wanted && wanted_file(inside) {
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

/// The dashboard files of a repository, by their path in it.
async fn contents(pool: &PgPool, sync: &Repository, limits: &Limits) -> Result<BTreeMap<String, Vec<u8>>, String> {
    // Reading and writing both start here, so neither touches a dashboard when it is switched off.
    if !limits.dashboards {
        return Err("This server does not let repositories manage dashboards".into());
    }
    if sync.kind == "local" {
        let mut found = hosts::read_folder(pool, &sync.url, limits.files, limits.file_size).await?;
        if !sync.path.is_empty() {
            found.retain(|name, _| name.strip_prefix(&sync.path).is_some_and(|rest| rest.starts_with('/')));
        }
        return Ok(found);
    }
    if !secure(limits, &sync.url) || !allowed(limits, &sync.url) {
        return Err("This server does not allow that address".into());
    }
    if is_smart(&sync.kind, &sync.url) {
        let (url, token) = login(pool, sync).await?;
        let remote = smart::Remote {
            url: &url,
            token: &token,
        };
        return smart::files(remote, &sync.branch, &sync.path, limits).await;
    }
    files(&download(pool, sync).await?, &sync.path, limits)
}

/// Saves what differs and says in a sentence what happened.
async fn apply(pool: &PgPool, sync: &Repository, limits: &Limits) -> Result<String, String> {
    let found = contents(pool, sync, limits).await?;
    let me = provision::system(pool, sync.org_id)
        .await
        .map_err(|_| "No account to save with")?;
    let (mut saved, mut same, mut problems) = (0, 0, Vec::new());
    // The uids of the files. Unknown while any file cannot be told apart, and then nothing is removed.
    let (mut uids, mut complete) = (Vec::new(), true);
    for (name, bytes) in &found {
        if !name.ends_with(".json") || name.rsplit('/').next() == Some(tree::METADATA) {
            continue;
        }
        let Ok(mut board) = serde_json::from_slice::<Value>(bytes).map(|file| provisioning::files::classic(&file))
        else {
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
        let nested = tree::place_in(pool, &me, sync, &found, name).await?;
        // The same, and in the folder of its directory.
        let unchanged: Option<bool> = sqlx::query_scalar(
            "SELECT d.data - 'id' - 'version' = $3 AND ($4::text IS NULL OR f.uid IS NOT DISTINCT FROM $4)
             FROM dashboard d LEFT JOIN folder f ON f.id = d.folder_id WHERE d.org_id = $1 AND d.uid = $2",
        )
        .bind(sync.org_id)
        .bind(&uid)
        .bind(&board)
        .bind(&nested)
        .fetch_optional(pool)
        .await
        .map_err(|_| "The database did not answer")?;
        if unchanged == Some(true) {
            place(pool, sync, &uid, name).await?;
            same += 1;
            continue;
        }
        let folder = Some(sync.folder.as_str()).filter(|folder| !folder.is_empty());
        // A repository of upstream's page has its folder under its own name.
        let own: Option<String> = sqlx::query_scalar("SELECT name FROM git_sync WHERE id = $1 AND folder <> ''")
            .bind(sync.id)
            .fetch_optional(pool)
            .await
            .map_err(|_| "The database did not answer")?
            .flatten();
        let (folder, own) = match nested {
            Some(uid) => (None, Some(uid)),
            None => (folder, own),
        };
        let save = dashboards::provision(me.clone(), pool.clone(), board, folder, own.as_deref());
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
        place(pool, sync, &uid, name).await?;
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

/// Keeps where in the repository a dashboard it made is.
async fn place(pool: &PgPool, sync: &Repository, uid: &str, name: &str) -> Result<(), String> {
    let path = name.strip_prefix(&sync.path).unwrap_or(name).trim_start_matches('/');
    sqlx::query("UPDATE git_sync_dashboard SET path = $3 WHERE sync_id = $1 AND uid = $2")
        .bind(sync.id)
        .bind(uid)
        .bind(path)
        .execute(pool)
        .await
        .map_err(|_| "The database did not answer")?;
    Ok(())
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
    let job = jobs::start(pool, found.id, "pull").await?;
    run_pull(pool, found, limits, job).await
}

async fn run_pull(pool: &PgPool, found: &Repository, limits: &Limits, job: i64) -> Result<(), sqlx::Error> {
    let done = apply(pool, found, limits).await;
    jobs::finish(pool, job, &done).await?;
    let result = done.unwrap_or_else(|problem| problem);
    sqlx::query(
        "UPDATE git_sync SET last_run = now(), last_result = $2,
             next_run = CASE WHEN spec->'sync'->>'enabled' = 'false' THEN 'infinity'::timestamptz
                 ELSE now() + make_interval(mins => interval_minutes) END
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
        if let Err(error) = bootstrap(&pool).await {
            tracing::warn!(%error, "registering the bootstrap repository");
        }
        if let Err(error) = due(&pool).await {
            tracing::warn!(%error, "reading repositories");
        }
    }
}

/// Keeps the local repository of `provisioning.bootstrap_path` registered in the first org.
/// When the setting is emptied or changed, the old one goes with the dashboards it made.
async fn bootstrap(pool: &PgPool) -> anyhow::Result<()> {
    let path = crate::platform::stored(pool, "provisioning.bootstrap_path").await;
    let old: Option<(i64, i64)> =
        sqlx::query_as("SELECT id, org_id FROM git_sync WHERE bootstrap AND url IS DISTINCT FROM $1")
            .bind(&path)
            .fetch_optional(pool)
            .await?;
    if let Some((id, org_id)) = old {
        let me = provision::system(pool, org_id).await?;
        prune(pool, &me, id, &[]).await.map_err(anyhow::Error::msg)?;
        sqlx::query("DELETE FROM git_sync WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await?;
    }
    let limits = limits(pool).await?;
    let files = has_files(pool).await;
    let local = limits.types.split(['|', ',']).any(|kind| kind.trim() == "local");
    let Some(path) = path.filter(|_| limits.enabled && local && files) else {
        return Ok(());
    };
    let sealed = Key::from_env()
        .seal(&owner(1), &Secrets::from([("token".to_owned(), String::new())]))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    sqlx::query(
        "INSERT INTO git_sync (org_id, url, token, path, folder, interval_minutes, kind, bootstrap)
         SELECT id, $1, $2, '', '', $3, 'local', true FROM org WHERE id = 1 ON CONFLICT DO NOTHING",
    )
    .bind(path)
    .bind(sealed)
    .bind(((limits.interval + 59) / 60).clamp(1, 10_080) as i32)
    .execute(pool)
    .await?;
    Ok(())
}

/// Writes a dashboard into the repository: into its file, or a new one named after its uid.
/// With a branch of its own the change is offered as a pull request.
pub async fn write(pool: &PgPool, me: &Session, id: i64, uid: &str, new: Push) -> Result<Value, Error> {
    let sync = one(pool, me, id).await?;
    let limits = switched_on(pool).await?;
    let plain = is_smart(&sync.kind, &sync.url);
    if sync.kind == "git" && !plain {
        return Err(bad("An archive address cannot be written to"));
    }
    let branch = new.branch.as_deref().filter(|branch| !branch.is_empty());
    if branch.is_some_and(|branch| sync.kind == "local" || !hosts::branch_name(branch)) {
        return Err(bad("That branch cannot be written to"));
    }
    let Json(found) = dashboards::store::one(me.clone(), State(pool.clone()), Path(uid.to_owned())).await?;
    let mut board = found["dashboard"].clone();
    if let Some(map) = board.as_object_mut() {
        map.remove("id");
        map.remove("version");
    }
    let content = format!("{board:#}\n");
    let existing = contents(pool, &sync, &limits).await.map_err(refused)?;
    let of_this = |bytes: &Vec<u8>| serde_json::from_slice::<Value>(bytes).is_ok_and(|file| file["uid"] == uid);
    let path = match existing.iter().find(|(_, bytes)| of_this(bytes)) {
        Some((name, _)) => name.clone(),
        None if !hosts::inside(uid) => return Err(bad("This uid cannot name a file")),
        None if sync.path.is_empty() => format!("{}{uid}.json", new.directory),
        None => format!("{}/{}{uid}.json", sync.path, new.directory),
    };
    let message = match new.message.trim() {
        "" => format!("Update dashboard {uid}"),
        message => message.to_owned(),
    };
    let pull_request = put_file(pool, &sync, &path, Some(&content), &message, branch).await?;
    Ok(json!({ "path": path, "pullRequest": pull_request }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Push {
    message: String,
    branch: Option<String>,
    /// Where a new file goes below what is read, ending in `/`. Only a migration says.
    #[serde(skip)]
    directory: String,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .merge(provisioning::router())
        .route("/api/git-connections", get(connections::list).post(connections::create))
        .route("/api/git-connections/{name}", delete(connections::remove))
        .route("/api/git-connections/{name}/authorize", get(connections::authorize))
        .route("/api/git-sync/{id}/write/{uid}", post(write_back))
        .route("/api/git-sync/{id}/webhook", get(webhook).post(hook))
        .route("/api/git-sync/{id}/jobs", get(jobs::list).post(jobs::create))
}

async fn write_back(
    me: Session,
    State(pool): State<PgPool>,
    Path((id, uid)): Path<(i64, String)>,
    Json(new): Json<Push>,
) -> Result<Json<Value>, Error> {
    Ok(Json(write(&pool, &me, id, &uid, new).await?))
}

/// What the repository host signs its calls with. Derived, so there is nothing more to store.
fn webhook_secret(secret: &Secret, id: i64) -> String {
    hex::encode(secret.tag(format!("git-webhook:{id}").as_bytes()))
}

/// The address the repository host calls, when this server has one it can be told.
async fn webhook_url(pool: &PgPool, id: i64) -> Option<String> {
    let root = match crate::platform::stored(pool, "provisioning.public_root_url").await {
        Some(root) => Some(root),
        None => crate::platform::stored(pool, "server.root_url").await,
    };
    root.map(|root| format!("{}/api/git-sync/{id}/webhook", root.trim_end_matches('/')))
}

/// Registers the webhook of a GitHub repository. Without it the repository is still read on its
/// schedule, so a refusal is only logged.
async fn register_webhook(pool: &PgPool, secret: &Secret, sync: &Repository) {
    // A host elsewhere reaches only an https address.
    let Some(url) = webhook_url(pool, sync.id)
        .await
        .filter(|url| url.starts_with("https://"))
    else {
        return;
    };
    if sync.kind != "github" {
        return;
    }
    let added = async {
        let token = token(pool, sync).await?;
        hosts::add_hook(&sync.url, &token, &url, &webhook_secret(secret, sync.id)).await
    };
    match added.await {
        Ok(hook) => {
            let kept = sqlx::query("UPDATE git_sync SET webhook_id = $2 WHERE id = $1")
                .bind(sync.id)
                .bind(hook)
                .execute(pool)
                .await;
            if let Err(error) = kept {
                tracing::warn!(%error, "keeping a webhook");
            }
        }
        Err(problem) => tracing::warn!(%problem, "registering a webhook"),
    }
}

async fn remove_webhook(pool: &PgPool, sync: &Repository) {
    let hook: Option<i64> = sqlx::query_scalar("SELECT webhook_id FROM git_sync WHERE id = $1")
        .bind(sync.id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .flatten();
    let Some(hook) = hook else {
        return;
    };
    let removed = async { hosts::remove_hook(&sync.url, &token(pool, sync).await?, hook).await };
    if let Err(problem) = removed.await {
        tracing::warn!(%problem, "removing a webhook");
    }
}

/// Where the repository host has to call, and with which secret.
async fn webhook(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, Error> {
    one(&pool, &me, id).await?;
    let url = webhook_url(&pool, id)
        .await
        .unwrap_or_else(|| format!("/api/git-sync/{id}/webhook"));
    Ok(Json(json!({ "url": url, "secret": webhook_secret(&secret, id) })))
}

/// What is left of each caller's allowance, and when that was counted.
static CALLERS: LazyLock<Mutex<HashMap<String, (f64, Instant)>>> = LazyLock::new(Default::default);

pub(crate) fn within(caller: String, per_second: f64) -> bool {
    let mut callers = CALLERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // Forgetting everyone is better than growing without end.
    if callers.len() > 10_000 {
        callers.clear();
    }
    let burst = per_second * 2.0;
    let (left, at) = callers.entry(caller).or_insert((burst, Instant::now()));
    *left = (*left + at.elapsed().as_secs_f64() * per_second).min(burst);
    *at = Instant::now();
    let spend = *left >= 1.0;
    if spend {
        *left -= 1.0;
    }
    spend
}

/// A push told by the repository host, signed as GitHub does. The repository is read right after.
async fn hook(
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
    peer: Option<Extension<ConnectInfo<std::net::SocketAddr>>>,
    Path(id): Path<i64>,
    images: Option<Extension<Arc<Storage>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, Error> {
    let limit = crate::platform::stored(&pool, "provisioning.webhook_rate_limit_rps").await;
    if let Some(limit) = limit.and_then(|n| n.parse::<u32>().ok()).filter(|n| *n > 0) {
        let header = crate::platform::stored(&pool, "provisioning.webhook_trusted_ip_header").await;
        let named = header.and_then(|name| Some(headers.get(name)?.to_str().ok()?.to_owned()));
        let caller = named
            .or_else(|| peer.map(|Extension(ConnectInfo(address))| address.ip().to_string()))
            .unwrap_or_default();
        if !within(caller, f64::from(limit)) {
            return Err(Error::new(StatusCode::TOO_MANY_REQUESTS, "Too many calls"));
        }
    }
    let signed = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("sha256="))
        .and_then(|v| hex::decode(v).ok());
    let wrong = || Error::new(StatusCode::UNAUTHORIZED, "The signature does not match");
    let mut mac = <Hmac<Sha256>>::new_from_slice(webhook_secret(&secret, id).as_bytes()).map_err(|_| wrong())?;
    mac.update(&body);
    mac.verify_slice(&signed.ok_or_else(wrong)?).map_err(|_| wrong())?;
    if headers
        .get("x-github-event")
        .is_some_and(|event| event == "pull_request")
    {
        if let Some(Extension(images)) = images {
            picture(pool, images, id, &body).await?;
        }
        return Ok(StatusCode::ACCEPTED);
    }
    // The scheduler takes what is due, so a burst of pushes is one read.
    sqlx::query("UPDATE git_sync SET next_run = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await?;
    Ok(StatusCode::ACCEPTED)
}

/// Draws a pull request's dashboards after the host has its answer, when the repository asks.
async fn picture(pool: PgPool, images: Arc<Storage>, id: i64, body: &[u8]) -> Result<(), Error> {
    let found: Option<Repository> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM git_sync WHERE id = $1 AND kind = 'github'
             AND spec->'github'->>'generateDashboardPreviews' = 'true'"
    ))
    .bind(id)
    .fetch_optional(&pool)
    .await?;
    let Some(sync) = found else {
        return Ok(());
    };
    let body = serde_json::from_slice(body).unwrap_or(Value::Null);
    let Some((number, head)) = preview::asked(&body, &sync.branch) else {
        return Ok(());
    };
    tokio::spawn(async move {
        let done = async {
            let token = token(&pool, &sync).await?;
            preview::post(&pool, images, &sync, &token, number, &head).await
        };
        if let Err(problem) = done.await {
            tracing::warn!(%problem, "posting previews on a pull request");
        }
    });
    Ok(())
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
            kind: String::new(),
            branch: String::new(),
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

    /// A `.tar.gz` as repository hosts write it, with everything in one top folder.
    fn archive(files: &[(&str, &str)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, content) in files {
            let mut header = [0u8; 512];
            let name = format!("top/{name}");
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[124..135].copy_from_slice(format!("{:011o}", content.len()).as_bytes());
            header[156] = b'0';
            tar.extend_from_slice(&header);
            tar.extend_from_slice(content.as_bytes());
            tar.resize(tar.len().div_ceil(512) * 512, 0);
        }
        tar.resize(tar.len() + 1024, 0);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    #[sqlx::test]
    async fn a_github_repository_is_read_and_written_with_a_pull_request(pool: PgPool) {
        let calls = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = calls.clone();
        let file = archive(&[("boards/a.json", r#"{"uid":"from-hub","title":"Hub"}"#)]);
        let api = Router::new().fallback(move |request: axum::extract::Request| {
            let (seen, file) = (seen.clone(), file.clone());
            async move {
                use axum::response::IntoResponse as _;
                let path = request.uri().path().to_owned();
                seen.lock().unwrap().push(format!("{} {path}", request.method()));
                match path.rsplit_once("/repos/o/r/").map(|(_, rest)| rest) {
                    Some("tarball/main") => axum::response::Redirect::temporary("/blob").into_response(),
                    Some("git/ref/heads/main") => Json(json!({ "object": { "sha": "abc" } })).into_response(),
                    Some("pulls") => Json(json!({ "html_url": "https://hub/pr/1" })).into_response(),
                    Some(rest) if rest.starts_with("contents/") => Json(json!({ "sha": "f1" })).into_response(),
                    Some("git/refs") => Json(json!({})).into_response(),
                    _ if path == "/blob" => file.into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/o/r", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, api).await });
        let me = provision::system(&pool, 1).await.unwrap();
        let new = New {
            url,
            token: "t".into(),
            path: "boards".into(),
            folder: String::new(),
            interval_minutes: 5,
            kind: "github".into(),
            branch: String::new(),
        };
        add(&pool, &me, new).await.unwrap();
        let id = list(&pool, &me).await.unwrap()[0].id;
        sync_now(&pool, &me, id).await.unwrap();
        let result = list(&pool, &me).await.unwrap()[0].last_result.clone();
        assert!(result.starts_with("Saved 1"), "{result}");

        let change = Push {
            message: "Retitle".into(),
            branch: Some("retitle".into()),
            ..Push::default()
        };
        let written = write(&pool, &me, id, "from-hub", change).await.unwrap();
        assert_eq!(
            written,
            json!({ "path": "boards/a.json", "pullRequest": "https://hub/pr/1" })
        );
        let calls = calls.lock().unwrap().join("\n");
        for call in [
            "POST /api/v3/repos/o/r/git/refs",
            "PUT /api/v3/repos/o/r/contents/boards/a.json",
            "POST /api/v3/repos/o/r/pulls",
        ] {
            assert!(calls.contains(call), "{calls}");
        }
    }

    #[sqlx::test]
    async fn a_connection_token_stays_below_its_address(pool: PgPool) {
        use crate::access::testing::*;
        let new = json!({ "name": "hub", "type": "github", "url": "https://github.com/acme", "token": "secret" });
        root(&pool, "POST", "/api/git-connections", new.clone()).await;
        let listed = root(&pool, "GET", "/api/git-connections", Value::Null).await;
        assert_eq!(
            listed,
            json!([{ "name": "hub", "type": "github", "url": "https://github.com/acme" }])
        );
        let resolve = async |url: &str| connections::resolve(&pool, 1, "$connection:hub".into(), url).await;
        assert_eq!(resolve("https://github.com/acme/boards").await, Ok("secret".into()));
        assert!(resolve("https://github.com/acme/../evil/boards").await.is_err());
        assert!(resolve("https://evil.test/acme/boards").await.is_err());

        let me = provision::system(&pool, 1).await.unwrap();
        let repository = New {
            url: "https://github.com/acme/boards".into(),
            token: "$connection:hub".into(),
            path: String::new(),
            folder: String::new(),
            interval_minutes: 5,
            kind: "github".into(),
            branch: String::new(),
        };
        add(&pool, &me, repository).await.unwrap();
        let path = "/api/git-connections/hub";
        assert_eq!(status(&pool, "DELETE", path, ROOT, Value::Null).await, 409);
        let id = list(&pool, &me).await.unwrap()[0].id;
        remove(&pool, &me, id).await.unwrap();
        root(&pool, "DELETE", path, Value::Null).await;

        sqlx::query("INSERT INTO server_setting (key, value) VALUES ('provisioning.connection_types', 'gitOAuth')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(status(&pool, "POST", "/api/git-connections", ROOT, new).await, 400);
    }

    #[test]
    fn resources_decides_whether_dashboards_are_managed() {
        assert!(managed(
            "folder.grafana.app/Folder:folder, dashboard.grafana.app/Dashboard:folder"
        ));
        assert!(!managed("dashboard.grafana.app/Dashboard:folder:disabled"));
        assert!(!managed("playlist.grafana.app/Playlist"));
    }

    /// The smart HTTP side of a bare repository, served by the real `git`.
    async fn git_host(repository: std::path::PathBuf) -> String {
        use axum::{body::Bytes, http::Method, http::Uri};
        let answer = move |method: Method, uri: Uri, body: Bytes| {
            // The request APIs of the hosts that have one of their own.
            let opened = match uri.path() {
                path if path.ends_with("/merge_requests") => Some(r#"{"web_url":"https://lab/mr/1"}"#),
                path if path.ends_with("/pullrequests") => Some(r#"{"links":{"html":{"href":"https://bit/pr/1"}}}"#),
                _ => None,
            };
            if let Some(opened) = opened {
                return std::future::ready(([("content-type", "application/json")], opened.into()));
            }
            let advertise = method == Method::GET;
            let service = match advertise {
                true => uri
                    .query()
                    .unwrap_or_default()
                    .trim_start_matches("service=")
                    .to_owned(),
                false => uri.path().rsplit('/').next().unwrap_or_default().to_owned(),
            };
            let mut command = std::process::Command::new("git");
            command.arg(service.trim_start_matches("git-")).arg("--stateless-rpc");
            if advertise {
                command.arg("--advertise-refs");
            }
            let mut child = command
                .arg(&repository)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&body).unwrap();
            let output = child.wait_with_output().unwrap().stdout;
            let mut reply = Vec::new();
            if advertise {
                let line = format!("# service={service}\n");
                reply = format!("{:04x}{line}0000", line.len() + 4).into_bytes();
            }
            reply.extend(output);
            std::future::ready(([("content-type", "application/octet-stream")], reply))
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/team.git", listener.local_addr().unwrap());
        let app = Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    #[sqlx::test]
    async fn gitlab_and_bitbucket_open_their_own_requests(pool: PgPool) {
        let root = std::env::temp_dir().join(format!("zenith-hosted-{}", std::process::id()));
        let (bare, work) = (root.join("team.git"), root.join("work"));
        std::fs::create_dir_all(&work).unwrap();
        let git = |at: &std::path::Path, args: &[&str]| {
            let done = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                .arg(at)
                .args(args)
                .status()
                .unwrap();
            assert!(done.success(), "{args:?}");
        };
        git(&root, &["init", "--bare", "-b", "main", "team.git"]);
        git(&work, &["init", "-b", "main"]);
        std::fs::write(work.join("one.json"), r#"{"uid":"one","title":"one"}"#).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-m", "boards"]);
        git(&work, &["push", bare.to_str().unwrap(), "main"]);
        // Written as people paste it, without the `.git`.
        let url = git_host(bare.clone()).await.replace("/team.git", "/group/team");

        let me = provision::system(&pool, 1).await.unwrap();
        for (kind, request) in [("gitlab", "https://lab/mr/1"), ("bitbucket", "https://bit/pr/1")] {
            let new = New {
                url: url.clone(),
                token: "t".into(),
                path: String::new(),
                folder: String::new(),
                interval_minutes: 5,
                kind: kind.into(),
                branch: String::new(),
            };
            add(&pool, &me, new).await.unwrap();
            let id = list(&pool, &me).await.unwrap().iter().map(|one| one.id).max().unwrap();
            sync_now(&pool, &me, id).await.unwrap();
            let result = list(&pool, &me).await.unwrap();
            let found = result.iter().find(|one| one.id == id).unwrap();
            assert!(!found.last_result.contains("answered"), "{}", found.last_result);
            let change = Push {
                message: "Offer".into(),
                branch: Some(format!("offer/{kind}")),
                ..Push::default()
            };
            let written = write(&pool, &me, id, "one", change).await.unwrap();
            assert_eq!(written["pullRequest"], request);
            git(&bare, &["rev-parse", "--verify", &format!("offer/{kind}")]);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[sqlx::test]
    async fn a_commit_signed_with_an_ssh_key_is_verified_by_git(pool: PgPool) {
        use crate::tests::call;
        let root = std::env::temp_dir().join(format!("zenith-signed-{}", std::process::id()));
        let (bare, work) = (root.join("team.git"), root.join("work"));
        std::fs::create_dir_all(&work).unwrap();
        let run = |program: &str, at: &std::path::Path, args: &[&str]| {
            let done = std::process::Command::new(program)
                .args(args)
                .current_dir(at)
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        run("git", &root, &["init", "--bare", "-b", "main", "team.git"]);
        run("git", &work, &["init", "-b", "main"]);
        std::fs::write(work.join("one.json"), r#"{"uid":"one","title":"one"}"#).unwrap();
        run("git", &work, &["add", "-A"]);
        run(
            "git",
            &work,
            &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-m", "boards"],
        );
        run("git", &work, &["push", bare.to_str().unwrap(), "main"]);
        run(
            "ssh-keygen",
            &root,
            &["-t", "ed25519", "-N", "", "-C", "test", "-f", "key"],
        );
        let key = std::fs::read_to_string(root.join("key")).unwrap();
        let public = std::fs::read_to_string(root.join("key.pub")).unwrap();
        std::fs::write(root.join("allowed"), format!("bot@example.com {public}")).unwrap();

        let url = git_host(bare.clone()).await;
        let base = "/apis/provisioning.grafana.app/v0alpha1/namespaces/default/repositories";
        let new = json!({
            "metadata": { "name": "signed" },
            "spec": { "title": "Signed", "type": "git", "git": { "url": url, "branch": "main" },
                      "workflows": ["write"], "sync": { "enabled": false, "target": "folderless" },
                      "commit": { "signingMethod": "ssh", "signerName": "Bot", "signerEmail": "bot@example.com" } },
            "secure": { "commitSigningKey": { "create": key } },
        });
        let (status, made) = call(&pool, "POST", base, Some("superadmin"), Some(new)).await;
        assert_eq!(status, 200, "{made}");
        assert!(made["secure"]["commitSigningKey"].is_object(), "{made}");
        assert!(!made.to_string().contains("PRIVATE KEY"), "{made}");
        let save = json!({ "uid": "one", "title": "Signed" });
        let file = format!("{base}/signed/files/one.json");
        let (status, saved) = call(&pool, "PUT", &file, Some("superadmin"), Some(save)).await;
        assert_eq!(status, 200, "{saved}");

        let allowed = format!("gpg.ssh.allowedSignersFile={}", root.join("allowed").display());
        run(
            "git",
            &bare,
            &["-c", "gpg.format=ssh", "-c", &allowed, "verify-commit", "main"],
        );

        // The key is kept sealed, and no reading of the repository gives it back.
        let secret = key.lines().nth(1).unwrap();
        for path in [format!("{base}/signed"), base.to_owned()] {
            let (status, found) = call(&pool, "GET", &path, Some("superadmin"), None).await;
            assert_eq!(status, 200, "{path} {found}");
            let found = found.to_string();
            assert!(
                !found.contains("PRIVATE KEY") && !found.contains(secret),
                "{path} {found}"
            );
        }
        let (Some(sealed), spec): (Option<Vec<u8>>, String) =
            sqlx::query_as("SELECT token, spec::text FROM git_sync WHERE name = 'signed'")
                .fetch_one(&pool)
                .await
                .unwrap()
        else {
            panic!("no secret is kept")
        };
        assert!(!sealed.windows(secret.len()).any(|part| part == secret.as_bytes()));
        assert!(!spec.contains(secret), "{spec}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[sqlx::test]
    async fn any_git_host_is_read_and_written_over_smart_http(pool: PgPool) {
        let root = std::env::temp_dir().join(format!("zenith-smart-{}", std::process::id()));
        let (bare, work) = (root.join("team.git"), root.join("work"));
        std::fs::create_dir_all(work.join("boards")).unwrap();
        let git = |at: &std::path::Path, args: &[&str]| {
            let done = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                .arg(at)
                .args(args)
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8_lossy(&done.stdout).into_owned()
        };
        git(&root, &["init", "--bare", "-b", "main", "team.git"]);
        git(&work, &["init", "-b", "main"]);
        // Two files that differ little, so that the host sends one as a delta of the other.
        let long: String = (0..400).map(|n| format!("panel {n} ")).collect();
        for uid in ["one", "two"] {
            let board = format!(r#"{{"uid":"{uid}","title":"{uid}","description":"{long}"}}"#);
            std::fs::write(work.join(format!("boards/{uid}.json")), board).unwrap();
        }
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-m", "boards"]);
        git(&work, &["push", bare.to_str().unwrap(), "main"]);

        let url = git_host(bare.clone()).await;
        let me = provision::system(&pool, 1).await.unwrap();
        let new = New {
            url,
            token: String::new(),
            path: "boards".into(),
            folder: String::new(),
            interval_minutes: 5,
            kind: String::new(),
            branch: String::new(),
        };
        add(&pool, &me, new).await.unwrap();
        let id = list(&pool, &me).await.unwrap()[0].id;
        sync_now(&pool, &me, id).await.unwrap();
        let result = list(&pool, &me).await.unwrap()[0].last_result.clone();
        assert_eq!(result, "Saved 2, unchanged 0, removed 0");

        sqlx::query("UPDATE dashboard SET data = jsonb_set(data, '{title}', '\"new\"') WHERE uid = 'one'")
            .execute(&pool)
            .await
            .unwrap();
        write(&pool, &me, id, "one", Push::default()).await.unwrap();
        assert!(git(&bare, &["show", "main:boards/one.json"]).contains("\"new\""));
        let branch = Push {
            message: "Side".into(),
            branch: Some("side/change".into()),
            ..Push::default()
        };
        sqlx::query("UPDATE dashboard SET data = jsonb_set(data, '{title}', '\"side\"') WHERE uid = 'two'")
            .execute(&pool)
            .await
            .unwrap();
        write(&pool, &me, id, "two", branch).await.unwrap();
        assert!(git(&bare, &["show", "side/change:boards/two.json"]).contains("\"side\""));
        assert!(!git(&bare, &["show", "main:boards/two.json"]).contains("\"side\""));
        // A branch that is there is added to, by the author the repository names, and loses a file.
        sqlx::query("UPDATE git_sync SET spec = $2 WHERE id = $1")
            .bind(id)
            .bind(json!({ "commit": { "authorName": "Ada", "authorEmail": "ada@example.com" } }))
            .execute(&pool)
            .await
            .unwrap();
        let sync = one(&pool, &me, id).await.unwrap();
        let side = Some("side/change");
        put_file(&pool, &sync, "boards/three.json", Some("{}"), "Add", side)
            .await
            .unwrap();
        put_file(&pool, &sync, "boards/two.json", None, "Drop", side)
            .await
            .unwrap();
        let log = git(&bare, &["log", "--format=%an <%ae> %s", "-2", "side/change"]);
        assert!(
            log.contains("Ada <ada@example.com> Drop") && log.contains("Add"),
            "{log}"
        );
        let files = git(&bare, &["ls-tree", "-r", "--name-only", "side/change"]);
        assert!(
            files.contains("boards/three.json") && !files.contains("boards/two.json"),
            "{files}"
        );
        git(&bare, &["fsck", "--strict"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[sqlx::test]
    async fn an_oauth_connection_is_authorized_by_the_callback(pool: PgPool) {
        use crate::access::testing::*;
        // The token address: it takes the code once, then the refresh token.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let answer = |body: String| {
            let reply = if body.contains("code=the-code") && body.contains("client_secret=hush") {
                json!({ "access_token": "first", "refresh_token": "again", "expires_in": 0 })
            } else if body.contains("refresh_token=again") {
                json!({ "access_token": "second" })
            } else {
                json!({ "error": "bad_verification_code" })
            };
            std::future::ready(Json(reply))
        };
        let app = Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let pairs =
            crate::platform::read(|key| (key == "ZENITH_SERVER_ROOT_URL").then(|| "https://z.test/zenith/".to_owned()));
        crate::platform::store(&pool, &pairs.unwrap()).await.unwrap();

        let new = json!({ "name": "hub", "type": "gitOAuth", "url": "https://git.example.com/acme",
            "clientId": "id", "clientSecret": "hush",
            "authorizeUrl": format!("{host}/authorize"), "tokenUrl": format!("{host}/token") });
        root(&pool, "POST", "/api/git-connections", new).await;
        let repository = "https://git.example.com/acme/boards.git";
        let resolve = async || connections::resolve(&pool, 1, "$connection:hub".into(), repository).await;
        assert!(resolve().await.is_err(), "not authorized yet");

        let secret = Secret::new(crate::sso::tests::SECRET).unwrap();
        let mut me = provision::system(&pool, 1).await.unwrap();
        me.is_admin = true;
        let state = (State(pool.clone()), State(secret.clone()));
        let Json(found) = connections::authorize(me.clone(), state.0, state.1, Path("hub".into()))
            .await
            .unwrap();
        let url = reqwest::Url::parse(found["url"].as_str().unwrap()).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            query["redirect_uri"],
            "https://z.test/zenith/admin/git-connections/oauth-callback"
        );
        let forged = connections::authorized(&pool, &me, &secret, "the-code", "00:hub").await;
        assert!(forged.is_err());
        connections::authorized(&pool, &me, &secret, "the-code", &query["state"])
            .await
            .unwrap();
        // The first token has run out at once, so the next use gets another.
        assert_eq!(resolve().await, Ok("second".into()));
    }

    #[sqlx::test]
    async fn the_bootstrap_folder_is_registered_and_only_permitted_paths_are_read(pool: PgPool) {
        let root = std::env::temp_dir().join(format!("zenith-bootstrap-{}", std::process::id()));
        std::fs::create_dir_all(root.join("mounted")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("mounted/a.json"), r#"{"uid":"mounted","title":"Mounted"}"#).unwrap();
        let set = async |name: &str, path: &str| {
            let pairs = crate::platform::read(|key| (key == name).then(|| path.to_owned())).unwrap();
            crate::platform::store(&pool, &pairs).await.unwrap();
        };
        let mounted = root.join("mounted").to_str().unwrap().to_owned();
        let other = root.join("other").to_str().unwrap().to_owned();
        set("ZENITH_PROVISIONING_BOOTSTRAP_PATH", &mounted).await;
        bootstrap(&pool).await.unwrap();
        bootstrap(&pool).await.unwrap();
        let mut me = provision::system(&pool, 1).await.unwrap();
        me.is_admin = true;
        let found = list(&pool, &me).await.unwrap();
        assert_eq!(found.len(), 1);
        assert!(remove(&pool, &me, found[0].id).await.is_err());
        sync_now(&pool, &me, found[0].id).await.unwrap();
        let boards = async || -> i64 {
            sqlx::query_scalar("SELECT count(*) FROM dashboard WHERE uid = 'mounted'")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        assert_eq!(boards().await, 1);

        // Emptying the setting takes the repository and its dashboards away.
        set("ZENITH_PATHS_PERMITTED_PROVISIONING_PATHS", &other).await;
        bootstrap(&pool).await.unwrap();
        assert!(list(&pool, &me).await.unwrap().is_empty());
        assert_eq!(boards().await, 0);

        assert!(hosts::folder(&pool, &other).await.is_ok());
        assert!(hosts::folder(&pool, &mounted).await.is_err());
        assert!(hosts::folder(&pool, &format!("{other}/../mounted")).await.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[sqlx::test]
    async fn a_local_folder_is_read_and_written_and_a_signed_push_makes_it_due(pool: PgPool) {
        let root = std::env::temp_dir().join(format!("zenith-repos-{}", std::process::id()));
        let folder = root.join("repositories/team");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.json"), r#"{"uid":"on-disk","title":"Disk"}"#).unwrap();
        let settings = crate::platform::read(|name| match name {
            "ZENITH_PATHS_PROVISIONING" => Some(root.to_str().unwrap().to_owned()),
            "ZENITH_PROVISIONING_WEBHOOK_RATE_LIMIT_RPS" => Some("1".to_owned()),
            "ZENITH_PROVISIONING_PUBLIC_ROOT_URL" => Some("https://z.test/".to_owned()),
            "ZENITH_PROVISIONING_WEBHOOK_TRUSTED_IP_HEADER" => Some("x-real-ip".to_owned()),
            _ => None,
        })
        .unwrap();
        crate::platform::store(&pool, &settings).await.unwrap();
        let mut me = provision::system(&pool, 1).await.unwrap();
        let new = || New {
            url: "team".into(),
            token: String::new(),
            path: String::new(),
            folder: String::new(),
            interval_minutes: 5,
            kind: "local".into(),
            branch: String::new(),
        };
        assert!(
            add(&pool, &me, new()).await.is_err(),
            "only a superadmin picks a folder"
        );
        me.is_admin = true;
        let setting =
            "INSERT INTO server_setting (key, value) VALUES ('environment.local_file_system_available', 'false')";
        sqlx::query(setting).execute(&pool).await.unwrap();
        assert!(add(&pool, &me, new()).await.is_err(), "no local file system");
        let back = "DELETE FROM server_setting WHERE key = 'environment.local_file_system_available'";
        sqlx::query(back).execute(&pool).await.unwrap();
        add(&pool, &me, new()).await.unwrap();
        let id = list(&pool, &me).await.unwrap()[0].id;
        sync_now(&pool, &me, id).await.unwrap();
        write(&pool, &me, id, "on-disk", Push::default()).await.unwrap();
        let run = async |body: &'static str| {
            let body = Bytes::from_static(body.as_bytes());
            let done = jobs::create(me.clone(), State(pool.clone()), Path(id), body).await;
            done.map(|Json(job)| job["state"].clone())
                .map_err(|error| error.status())
        };
        assert_eq!(
            run(r#"{"action":"push","uids":["on-disk"]}"#).await,
            Ok("success".into())
        );
        assert_eq!(run(r#"{"action":"push","uids":["gone"]}"#).await, Ok("error".into()));
        assert_eq!(run(r#"{"action":"pull"}"#).await, Ok("success".into()));
        let pairs =
            crate::platform::read(|name| (name == "ZENITH_PROVISIONING_MAX_JOB_BODY_SIZE").then(|| "10".to_owned()));
        let pairs = pairs.unwrap();
        sqlx::query("INSERT INTO server_setting (key, value) VALUES ($1, $2)")
            .bind(pairs[0].0)
            .bind(&pairs[0].1)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(run(r#"{"action":"pull"}"#).await, Err(StatusCode::PAYLOAD_TOO_LARGE));
        let Json(history) = jobs::list(me.clone(), State(pool.clone()), Path(id)).await.unwrap();
        assert_eq!(history.as_array().map(Vec::len), Some(4), "{history}");
        let written = std::fs::read_to_string(folder.join("a.json")).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(written.contains("\"title\": \"Disk\""), "{written}");

        let secret = Secret::new(crate::sso::tests::SECRET).unwrap();
        let Json(told) = webhook(me, State(pool.clone()), State(secret.clone()), Path(id))
            .await
            .unwrap();
        assert_eq!(told["url"], format!("https://z.test/api/git-sync/{id}/webhook"));
        let mut mac = <Hmac<Sha256>>::new_from_slice(told["secret"].as_str().unwrap().as_bytes()).unwrap();
        mac.update(b"{}");
        let good = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let push = async |signature: &str, from: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-hub-signature-256", signature.parse().unwrap());
            headers.insert("x-real-ip", from.parse().unwrap());
            let state = (State(pool.clone()), State(secret.clone()));
            hook(
                state.0,
                state.1,
                None,
                Path(id),
                None,
                headers,
                Bytes::from_static(b"{}"),
            )
            .await
            .unwrap_or_else(|error| error.status())
        };
        assert_eq!(push("sha256=00", "10.0.0.1").await, StatusCode::UNAUTHORIZED);
        assert_eq!(push(&good, "10.0.0.2").await, StatusCode::ACCEPTED);
        let due: bool = sqlx::query_scalar("SELECT next_run <= now() FROM git_sync")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(due);
        assert_eq!(push(&good, "10.0.0.2").await, StatusCode::ACCEPTED);
        assert_eq!(push(&good, "10.0.0.2").await, StatusCode::TOO_MANY_REQUESTS);
    }
}
