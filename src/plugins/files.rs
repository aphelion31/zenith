//! The files of installed plugins, read out of their ZIP as they are asked for.
//! Dependencies: zip, the `plugin` table. Main functions: serve.
//! Side effects: keeps up to `CACHED` bytes of archives in memory, never an unpacked file.

use std::{
    io::{Cursor, Read as _},
    sync::Arc,
};

use axum::{
    Extension,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse as _, Response},
};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tokio::sync::Mutex;

use super::{Policy, package};
use crate::{error::Error, session::Session};

/// The archives of all plugins held at once.
const CACHED: usize = 100 << 20;

struct Held {
    id: String,
    sha: Vec<u8>,
    archive: Arc<Vec<u8>>,
}

/// Loading is done under the lock, so a page asking for many files reads the archive once.
static CACHE: Mutex<Vec<Held>> = Mutex::const_new(Vec::new());

/// The archive whose hash is `sha`, checked against it when it is read.
async fn archive(pool: &PgPool, id: &str, sha: &[u8]) -> Result<Arc<Vec<u8>>, Error> {
    let mut cache = CACHE.lock().await;
    if let Some(held) = cache.iter().find(|held| held.id == id && held.sha == sha) {
        return Ok(held.archive.clone());
    }
    cache.retain(|held| held.id != id);
    let bytes: Vec<u8> = sqlx::query_scalar("SELECT archive FROM plugin WHERE id = $1 AND sha256 = $2")
        .bind(id)
        .bind(sha)
        .fetch_optional(pool)
        .await?
        .ok_or_else(missing)?;
    if Sha256::digest(&bytes).as_slice() != sha {
        return Err(Error::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The stored plugin does not match its hash",
        ));
    }
    let mut total: usize = cache.iter().map(|held| held.archive.len()).sum();
    while total + bytes.len() > CACHED && !cache.is_empty() {
        total -= cache.remove(0).archive.len();
    }
    let archive = Arc::new(bytes);
    cache.push(Held {
        id: id.to_owned(),
        sha: sha.to_vec(),
        archive: archive.clone(),
    });
    Ok(archive)
}

fn missing() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Not found")
}

/// One file of the archive, by its path below the plugin's folder.
fn unpack(bytes: &[u8], name: &str) -> Option<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let root = match zip.index_for_name("plugin.json") {
        Some(_) => String::new(),
        None => {
            let folder = zip.file_names().next()?.split_once('/')?.0;
            format!("{folder}/")
        }
    };
    let file = zip.by_name(&format!("{root}{name}")).ok()?;
    if file.is_dir() {
        return None;
    }
    let mut content = Vec::new();
    file.take(package::FILE + 1).read_to_end(&mut content).ok()?;
    (content.len() as u64 <= package::FILE).then_some(content)
}

pub(super) async fn serve(
    _me: Session,
    State(pool): State<PgPool>,
    Extension(policy): Extension<Arc<Policy>>,
    Path((id, file)): Path<(String, String)>,
    asked: HeaderMap,
) -> Result<Response, Error> {
    file_of(&pool, &policy, &id, &file, &asked).await
}

pub(super) async fn file_of(
    pool: &PgPool,
    policy: &Policy,
    id: &str,
    file: &str,
    asked: &HeaderMap,
) -> Result<Response, Error> {
    if !policy.enabled || !package::inside(file) {
        return Err(missing());
    }
    let (sha, signature): (Vec<u8>, String) = sqlx::query_as("SELECT sha256, signature FROM plugin WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(missing)?;
    if !policy.allows(id, &signature) {
        return Err(missing());
    }
    let tag = format!("\"{}\"", hex::encode(&sha));
    if asked.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(tag.as_str()) {
        return Ok(StatusCode::NOT_MODIFIED.into_response());
    }
    let bytes = archive(pool, id, &sha).await?;
    let name = file.to_owned();
    let content = tokio::task::spawn_blocking(move || unpack(&bytes, &name))
        .await
        .ok()
        .flatten()
        .ok_or_else(missing)?;
    let kind = crate::webapp::kind(std::path::Path::new(file));
    let headers = [
        (header::CONTENT_TYPE, kind.to_owned()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        (header::CACHE_CONTROL, "private, no-cache".to_owned()),
        (header::ETAG, tag),
    ];
    let mut response = (headers, content).into_response();
    // A page of a plugin's own is downloaded, and neither it nor a drawing may run anything.
    if kind.starts_with("text/html") || kind == "image/svg+xml" {
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            "sandbox; default-src 'none'; style-src 'unsafe-inline'"
                .parse()
                .expect("a header"),
        );
        if kind.starts_with("text/html") {
            headers.insert(header::CONTENT_DISPOSITION, "attachment".parse().expect("a header"));
        }
    }
    Ok(response)
}
