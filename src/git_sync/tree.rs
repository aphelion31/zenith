//! The directories of a repository as folders, named and identified by their `_folder.json`.
//! Dependencies: dashboards::folders, tables folder and git_sync_folder.
//! Main functions: place_in, resource. Side effects: makes and renames folders.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use sqlx::PgPool;

use super::Repository;
use crate::{dashboards::folders, session::Session};

/// The file that says which folder a directory is.
pub(super) const METADATA: &str = "_folder.json";

/// A folder resource as `_folder.json` holds it.
pub(super) fn resource(uid: &str, title: &str) -> Value {
    json!({ "apiVersion": "folder.grafana.app/v1beta1", "kind": "Folder",
            "metadata": { "name": uid }, "spec": { "title": title } })
}

/// The uid of a directory that has no metadata: the same at every read.
pub(super) fn derived(repository: &str, directory: &str) -> String {
    let sum = Sha1::digest(format!("{repository}/{directory}"));
    format!("f{}", &hex::encode(sum)[..31])
}

/// The uid of the folder the file `name` belongs in, when it lies in a directory of a repository
/// of upstream's page. Older repositories keep everything in one folder.
pub(super) async fn place_in(
    pool: &PgPool,
    me: &Session,
    sync: &Repository,
    files: &BTreeMap<String, Vec<u8>>,
    name: &str,
) -> Result<Option<String>, String> {
    let database = |_| "The database did not answer".to_owned();
    let own: Option<String> = sqlx::query_scalar("SELECT name FROM git_sync WHERE id = $1")
        .bind(sync.id)
        .fetch_optional(pool)
        .await
        .map_err(database)?
        .flatten();
    let inside = name.strip_prefix(&sync.path).unwrap_or(name).trim_start_matches('/');
    let (Some(own), Some((directories, _))) = (own, inside.rsplit_once('/')) else {
        return Ok(None);
    };
    let mut parent = None;
    if !sync.folder.is_empty() {
        let root = folders::ensure(me, pool, &sync.folder, Some(&own))
            .await
            .map_err(|error| error.to_string())?;
        parent = Some(root);
    }
    let mut path = String::new();
    for segment in directories.split('/') {
        path = match path.as_str() {
            "" => segment.to_owned(),
            above => format!("{above}/{segment}"),
        };
        let metadata = match sync.path.as_str() {
            "" => format!("{path}/{METADATA}"),
            below => format!("{below}/{path}/{METADATA}"),
        };
        let metadata: Value = files
            .get(&metadata)
            .and_then(|bytes| serde_json::from_slice(bytes).ok())
            .unwrap_or_default();
        let uid = metadata["metadata"]["name"]
            .as_str()
            .filter(|uid| !uid.is_empty() && uid.len() <= 40)
            .map_or_else(|| derived(&own, &path), str::to_owned);
        let title = metadata["spec"]["title"]
            .as_str()
            .filter(|title| !title.is_empty())
            .unwrap_or(segment);
        ensure(pool, me, sync, &uid, title, parent.as_deref(), &path).await?;
        parent = Some(uid);
    }
    Ok(parent)
}

/// Makes the folder of a directory, or renames the one this repository made.
pub(super) async fn ensure(
    pool: &PgPool,
    me: &Session,
    sync: &Repository,
    uid: &str,
    title: &str,
    parent: Option<&str>,
    path: &str,
) -> Result<(), String> {
    let database = |_| "The database did not answer".to_owned();
    let made = sqlx::query(
        "INSERT INTO folder (org_id, uid, title, description, parent_id, created_by, updated_by)
         VALUES ($1, $2, $3, '', (SELECT id FROM folder WHERE org_id = $1 AND uid = $4), $5, $5)
         ON CONFLICT (org_id, uid) DO NOTHING",
    )
    .bind(sync.org_id)
    .bind(uid)
    .bind(title)
    .bind(parent)
    .bind(me.account_id)
    .execute(pool)
    .await
    .map_err(database)?;
    if made.rows_affected() > 0 {
        sqlx::query("INSERT INTO git_sync_folder (sync_id, uid, path) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(sync.id)
            .bind(uid)
            .bind(path)
            .execute(pool)
            .await
            .map_err(database)?;
        return Ok(());
    }
    // A folder of somebody else keeps its name.
    sqlx::query(
        "UPDATE folder SET title = $3, version = version + 1, updated_at = now() WHERE org_id = $1 AND uid = $2
             AND title <> $3 AND EXISTS (SELECT 1 FROM git_sync_folder WHERE sync_id = $4 AND uid = $2)",
    )
    .bind(sync.org_id)
    .bind(uid)
    .bind(title)
    .bind(sync.id)
    .execute(pool)
    .await
    .map_err(database)?;
    Ok(())
}
