//! The files, branches, history and resources of a repository, which upstream's save drawer,
//! its file list and its preview read and write.
//! Dependencies: git_sync, the dashboard schema conversion.
//! Main functions: router. Side effects: writes to and deletes from the repository.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use sqlx::PgPool;

use super::{Answer, Kept, VERSION, admin, find, listed, spec_of};
use crate::{
    AppState, apis,
    dashboards::schema_v2,
    error::Error,
    git_sync::{
        Repository, bad, contents, hosts, is_smart, login, put_file, refused, smart, switched_on, sync, token, tree,
    },
    session::Session,
};

const BASE: &str = "/apis/provisioning.grafana.app/v0alpha1/namespaces/{namespace}";
const DASHBOARDS: &str = "dashboard.grafana.app";

pub(super) fn router() -> Router<AppState> {
    let file = || get(read).post(write).put(write).delete(delete);
    Router::new()
        .route(&format!("{BASE}/repositories/{{name}}/files"), get(list))
        .route(&format!("{BASE}/repositories/{{name}}/files/"), get(list))
        .route(&format!("{BASE}/repositories/{{name}}/files/{{*path}}"), file())
        .route(&format!("{BASE}/repositories/{{name}}/refs"), get(refs))
        .route(&format!("{BASE}/repositories/{{name}}/history/{{*path}}"), get(history))
        .route(&format!("{BASE}/repositories/{{name}}/resources"), get(resources))
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Asked {
    r#ref: String,
    message: String,
}

type Named = Path<(String, String)>;
type InFile = Path<(String, String, String)>;

/// What the caller may do with one file, as the folders of Zenith say: 1 to view, 2 to edit. A file
/// that is a dashboard goes by that dashboard, any other one by the folder of its directory.
async fn level(pool: &PgPool, me: &Session, kept: &Kept, found: &Repository, path: &str) -> Result<i32, Error> {
    if me.require_org_admin().is_ok() {
        return Ok(4);
    }
    let directory = path.rsplit_once('/').map_or("", |(above, _)| above);
    let level: i32 = sqlx::query_scalar(
        "SELECT coalesce(
             (SELECT access_level(d.id, d.folder_id, $3, $4) FROM git_sync_dashboard m
              JOIN dashboard d ON d.org_id = $2 AND d.uid = m.uid WHERE m.sync_id = $1 AND m.path = $5 LIMIT 1),
             (SELECT access_level(NULL, f.id, $3, $4) FROM folder f WHERE f.org_id = $2 AND f.uid = coalesce(
                  (SELECT m.uid FROM git_sync_folder m WHERE m.sync_id = $1
                       AND (m.path = $6 OR starts_with($6, m.path || '/')) ORDER BY length(m.path) DESC LIMIT 1),
                  $7)),
             access_level(NULL, NULL, $3, $4))",
    )
    .bind(kept.id)
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(full(found, path)?)
    .bind(directory)
    .bind(&kept.name)
    .fetch_one(pool)
    .await?;
    // A Viewer writes nothing, whatever a list says.
    Ok(if me.require_editor().is_err() {
        level.min(1)
    } else {
        level
    })
}

fn denied() -> Error {
    Error::new(StatusCode::FORBIDDEN, "You may not do that with this file")
}

/// Finds the repository for a caller who has `need` on one of its files. Folder metadata decides
/// which folder dashboards land in, so only an Admin changes it.
async fn open(
    pool: &PgPool,
    me: &Session,
    namespace: &str,
    name: &str,
    branch: &str,
    path: &str,
    need: i32,
) -> Result<(Kept, Repository), Error> {
    apis::within(me, namespace)?;
    let (kept, found) = on(pool, me, name, branch).await?;
    let metadata = path.rsplit('/').next() == Some(tree::METADATA);
    if level(pool, me, &kept, &found, path.trim_end_matches('/')).await? < need
        || need > 1 && metadata && me.require_org_admin().is_err()
    {
        return Err(denied());
    }
    Ok((kept, found))
}

/// The repository set to the branch that is asked for.
async fn on(pool: &PgPool, me: &Session, name: &str, branch: &str) -> Result<(Kept, Repository), Error> {
    let (kept, mut found) = find(pool, me, name).await?;
    if !branch.is_empty() && branch != found.branch {
        if found.branch.is_empty() || !hosts::branch_name(branch) {
            return Err(bad("This repository has no such branch"));
        }
        found.branch = branch.to_owned();
    }
    Ok((kept, found))
}

/// A path of the address as the path in the repository, below the folder that is read.
fn full(found: &Repository, path: &str) -> Result<String, Error> {
    if !hosts::inside(path) {
        return Err(bad("That is not a file name"));
    }
    Ok(match found.path.as_str() {
        "" => path.to_owned(),
        folder => format!("{folder}/{path}"),
    })
}

fn below<'a>(found: &Repository, name: &'a str) -> &'a str {
    name.strip_prefix(&found.path)
        .map_or(name, |rest| rest.trim_start_matches('/'))
}

fn hash(bytes: &[u8]) -> String {
    let mut sum = Sha1::new();
    sum.update(format!("blob {}\0", bytes.len()));
    sum.update(bytes);
    hex::encode(sum.finalize())
}

async fn files_of(pool: &PgPool, found: &Repository) -> Result<std::collections::BTreeMap<String, Vec<u8>>, Error> {
    let limits = switched_on(pool).await?;
    contents(pool, found, &limits).await.map_err(refused)
}

/// The classic dashboard of a file or of a sent body, which may be a resource of either version.
pub(in crate::git_sync) fn classic(body: &Value) -> Value {
    let spec = &body["spec"];
    if body["kind"] != "Dashboard" || !spec.is_object() {
        return body.clone();
    }
    let version = body["apiVersion"].as_str().unwrap_or_default();
    let mut board = if version.contains("/v2") {
        schema_v2::classic(spec.clone())
    } else {
        spec.clone()
    };
    if let Some(name) = body["metadata"]["name"].as_str() {
        board["uid"] = json!(name);
    }
    board
}

async fn wrapped(
    pool: &PgPool,
    me: &Session,
    kept: &Kept,
    found: &Repository,
    path: &str,
    bytes: &[u8],
    action: Option<&str>,
) -> Result<Value, Error> {
    let file: Value = serde_json::from_slice(bytes).map_err(|_| bad("The file is not JSON"))?;
    let board = classic(&file);
    let uid = board["uid"].as_str().unwrap_or_default().to_owned();
    let there: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM dashboard WHERE org_id = $1 AND uid = $2)")
        .bind(me.org_id)
        .bind(&uid)
        .fetch_one(pool)
        .await?;
    let shown = json!({
        "apiVersion": format!("{DASHBOARDS}/v1"), "kind": "Dashboard",
        "metadata": { "name": uid, "namespace": apis::namespace(me.org_id) },
        "spec": board,
    });
    let spec = spec_of(kept, found);
    Ok(json!({
        "apiVersion": VERSION,
        "kind": "ResourceWrapper",
        "path": path,
        "ref": found.branch,
        "hash": hash(bytes),
        "repository": { "name": kept.name, "namespace": apis::namespace(me.org_id),
                        "title": spec["title"], "type": spec["type"] },
        "resource": {
            "type": { "group": DASHBOARDS, "version": "v1", "kind": "Dashboard", "resource": "dashboards" },
            "action": action.unwrap_or(if there { "update" } else { "create" }),
            "file": file,
            "dryRun": shown,
            "upsert": shown,
        },
    }))
}

async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Named,
    Query(asked): Query<Asked>,
) -> Answer {
    apis::within(&me, &namespace)?;
    let (kept, found) = on(&pool, &me, &name, &asked.r#ref).await?;
    let mut items = Vec::new();
    for (file, bytes) in &files_of(&pool, &found).await? {
        let path = below(&found, file);
        if level(&pool, &me, &kept, &found, path).await? > 0 {
            items.push(json!({ "path": path, "size": bytes.len(), "hash": hash(bytes) }));
        }
    }
    Ok(Json(listed("FileList", items)))
}

async fn read(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name, path)): InFile,
    Query(asked): Query<Asked>,
) -> Answer {
    let (kept, found) = open(&pool, &me, &namespace, &name, &asked.r#ref, &path, 1).await?;
    let mut files = files_of(&pool, &found).await?;
    let bytes = files
        .remove(&full(&found, &path)?)
        .ok_or(Error::new(StatusCode::NOT_FOUND, "The repository has no such file"))?;
    // A document of a folder is text, not a resource.
    if path.ends_with(".md") {
        return Ok(Json(json!({
            "apiVersion": VERSION, "kind": "ResourceWrapper", "path": path, "ref": found.branch,
            "hash": hash(&bytes),
            "repository": { "name": kept.name, "namespace": apis::namespace(me.org_id) },
            "resource": { "file": { "content": String::from_utf8_lossy(&bytes) } },
        })));
    }
    Ok(Json(wrapped(&pool, &me, &kept, &found, &path, &bytes, None).await?))
}

/// The branch a change goes to, when the workflows of the repository allow it.
pub(super) fn target<'a>(spec: &Value, read: &str, asked: &'a str) -> Result<Option<&'a str>, Error> {
    let other = Some(asked).filter(|asked| !asked.is_empty() && *asked != read);
    let wanted = if other.is_some() { "branch" } else { "write" };
    let allowed = spec["workflows"]
        .as_array()
        .is_some_and(|all| all.iter().any(|one| one == wanted));
    if !allowed {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "The workflows of this repository do not allow that change",
        ));
    }
    if other.is_some_and(|branch| !hosts::branch_name(branch)) {
        return Err(bad("That is not a branch name"));
    }
    Ok(other)
}

/// Writes or deletes one file, and answers with the address of a pull request when one opened.
async fn change(
    pool: &PgPool,
    found: &Repository,
    spec: &Value,
    path: &str,
    content: Option<&str>,
    asked: &Asked,
) -> Result<Value, Error> {
    let branch = target(spec, &found.branch, &asked.r#ref)?;
    let message = match asked.message.trim() {
        "" if content.is_none() => format!("Delete {path}"),
        "" => format!("Update {path}"),
        message => message.to_owned(),
    };
    let opened = put_file(pool, found, &full(found, path)?, content, &message, branch).await?;
    let mut urls = json!({});
    if let Some(opened) = opened {
        urls["newPullRequestURL"] = json!(opened);
    }
    Ok(urls)
}

/// A change on the branch that is read shows in Grafana at once, as the page expects.
async fn read_again(pool: &PgPool, found: &Repository, asked: &Asked) -> Result<(), Error> {
    if asked.r#ref.is_empty() || asked.r#ref == found.branch {
        let limits = switched_on(pool).await?;
        sync(pool, found, &limits).await?;
    }
    Ok(())
}

/// A folder is a directory with its metadata file.
async fn folder(
    pool: &PgPool,
    me: &Session,
    kept: &Kept,
    found: &Repository,
    directory: &str,
    body: &Value,
    asked: &Asked,
) -> Answer {
    let title = body["title"]
        .as_str()
        .or_else(|| body["spec"]["title"].as_str())
        .filter(|title| !title.is_empty())
        .ok_or(bad("Give the folder a title"))?;
    let uid = tree::derived(&kept.name, directory);
    let shown = tree::resource(&uid, title);
    let spec = spec_of(kept, found);
    let file = format!("{directory}/{}", tree::METADATA);
    let content = format!("{shown:#}\n");
    let urls = change(pool, found, &spec, &file, Some(&content), asked).await?;
    if asked.r#ref.is_empty() || asked.r#ref == found.branch {
        let account = crate::provision::system(pool, me.org_id)
            .await
            .map_err(|_| bad("No account to save with"))?;
        // Its parents first, then itself.
        let files = files_of(pool, found).await?;
        tree::place_in(pool, &account, found, &files, &full(found, &file)?)
            .await
            .map_err(refused)?;
    }
    Ok(Json(json!({
        "apiVersion": VERSION, "kind": "ResourceWrapper", "path": format!("{directory}/"),
        "ref": if asked.r#ref.is_empty() { &found.branch } else { &asked.r#ref },
        "repository": { "name": kept.name, "namespace": apis::namespace(me.org_id),
                        "title": spec["title"], "type": spec["type"] },
        "resource": {
            "type": { "group": "folder.grafana.app", "version": "v1beta1", "kind": "Folder", "resource": "folders" },
            "action": "create", "file": shown, "dryRun": shown, "upsert": shown,
        },
        "urls": urls,
    })))
}

async fn write(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name, path)): InFile,
    Query(asked): Query<Asked>,
    Json(body): Json<Value>,
) -> Answer {
    let (kept, found) = open(&pool, &me, &namespace, &name, "", &path, 2).await?;
    if let Some(directory) = path.strip_suffix('/') {
        return folder(&pool, &me, &kept, &found, directory, &body, &asked).await;
    }
    if !path.ends_with(".json") || classic(&body)["uid"].as_str().is_none_or(str::is_empty) {
        return Err(bad("A dashboard file ends in .json and names its uid"));
    }
    // Reading the file saves the dashboard of that uid, wherever it is now.
    let may: Option<bool> = sqlx::query_scalar(
        "SELECT access_level(id, folder_id, $3, $4) >= 2 FROM dashboard WHERE org_id = $1 AND uid = $2",
    )
    .bind(me.org_id)
    .bind(classic(&body)["uid"].as_str())
    .bind(me.account_id)
    .bind(&me.org_role)
    .fetch_optional(&pool)
    .await?;
    if may == Some(false) {
        return Err(denied());
    }
    let content = format!("{body:#}\n");
    let spec = spec_of(&kept, &found);
    let urls = change(&pool, &found, &spec, &path, Some(&content), &asked).await?;
    read_again(&pool, &found, &asked).await?;
    let mut shown = wrapped(&pool, &me, &kept, &found, &path, content.as_bytes(), None).await?;
    if !asked.r#ref.is_empty() {
        shown["ref"] = json!(asked.r#ref);
    }
    shown["urls"] = urls;
    Ok(Json(shown))
}

async fn delete(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name, path)): InFile,
    Query(asked): Query<Asked>,
) -> Answer {
    let (kept, found) = open(&pool, &me, &namespace, &name, "", &path, 2).await?;
    let bytes = files_of(&pool, &found)
        .await?
        .remove(&full(&found, &path)?)
        .ok_or(Error::new(StatusCode::NOT_FOUND, "The repository has no such file"))?;
    let spec = spec_of(&kept, &found);
    let urls = change(&pool, &found, &spec, &path, None, &asked).await?;
    read_again(&pool, &found, &asked).await?;
    let mut shown = wrapped(&pool, &me, &kept, &found, &path, &bytes, Some("delete")).await?;
    shown["urls"] = urls;
    Ok(Json(shown))
}

/// The branches to read from or write to.
async fn refs(me: Session, State(pool): State<PgPool>, Path((namespace, name)): Named) -> Answer {
    apis::within(&me, &namespace)?;
    me.require_editor()?;
    let (_, found) = find(&pool, &me, &name).await?;
    let names = if found.kind == "local" || found.branch.is_empty() {
        Vec::new()
    } else if is_smart(&found.kind, &found.url) {
        let (url, token) = login(&pool, &found).await.map_err(refused)?;
        let remote = smart::Remote {
            url: &url,
            token: &token,
        };
        remote.branches().await.map_err(refused)?
    } else {
        let token = token(&pool, &found).await.map_err(refused)?;
        hosts::branches(&found.url, &token).await.map_err(refused)?
    };
    let items = names.into_iter().map(|name| json!({ "name": name })).collect();
    Ok(Json(listed("RefList", items)))
}

async fn history(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name, path)): InFile,
    Query(asked): Query<Asked>,
) -> Answer {
    let (_, found) = open(&pool, &me, &namespace, &name, &asked.r#ref, &path, 1).await?;
    let commits = if found.kind == "github" {
        let token = token(&pool, &found).await.map_err(refused)?;
        hosts::history(&found.url, &token, &found.branch, &full(&found, &path)?)
            .await
            .map_err(refused)?
    } else {
        Vec::new()
    };
    let items: Vec<Value> = commits
        .into_iter()
        .map(|[when, who, message]| {
            let when = chrono::DateTime::parse_from_rfc3339(&when).map_or(0, |when| when.timestamp_millis());
            json!({ "ref": found.branch, "message": message, "createdAt": when, "authors": [{ "name": who }] })
        })
        .collect();
    Ok(Json(
        json!({ "apiVersion": VERSION, "kind": "HistoryList", "items": items }),
    ))
}

/// The folders and dashboards the repository made, as the page of the repository lists them. Their
/// paths and hashes are those of the file list, which is how the page tells what is in step.
async fn resources(me: Session, State(pool): State<PgPool>, Path((namespace, name)): Named) -> Answer {
    admin(&me, &namespace)?;
    let (kept, found) = find(&pool, &me, &name).await?;
    // Still listed when the repository cannot be read, only without hashes.
    let files = files_of(&pool, &found).await.unwrap_or_default();
    let rows: Vec<(String, String, String, String, String, String)> = sqlx::query_as(
        "SELECT $2::text, 'dashboards', d.uid, d.title, m.path, coalesce(f.uid, '')
         FROM git_sync_dashboard m JOIN git_sync s ON s.id = m.sync_id
         JOIN dashboard d ON d.org_id = s.org_id AND d.uid = m.uid
         LEFT JOIN folder f ON f.id = d.folder_id WHERE m.sync_id = $1
         UNION ALL
         SELECT 'folder.grafana.app', 'folders', f.uid, f.title, m.path, coalesce(p.uid, '')
         FROM git_sync_folder m JOIN git_sync s ON s.id = m.sync_id
         JOIN folder f ON f.org_id = s.org_id AND f.uid = m.uid
         LEFT JOIN folder p ON p.id = f.parent_id WHERE m.sync_id = $1
         ORDER BY 4",
    )
    .bind(kept.id)
    .bind(DASHBOARDS)
    .fetch_all(&pool)
    .await?;
    let mut items = Vec::new();
    for (group, resource, uid, title, path, folder) in rows {
        // A folder is kept by its path below what is read, a dashboard by its path in the repository.
        let (file, path) = if resource == "folders" {
            (full(&found, &format!("{path}/{}", tree::METADATA))?, path)
        } else {
            let shown = below(&found, &path).to_owned();
            (path, shown)
        };
        let hash = files.get(&file).map(|bytes| hash(bytes)).unwrap_or_default();
        items.push(
            json!({ "group": group, "resource": resource, "name": uid, "title": title,
                           "path": path, "hash": hash, "folder": folder }),
        );
    }
    Ok(Json(listed("ResourceList", items)))
}
