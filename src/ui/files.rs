//! Uploaded images and other files. Org Admins upload and delete them, members of the org read
//! them at `/files/{uid}`. What a file is comes from its bytes, never from its name, SVG is
//! cleaned unless a setting says otherwise, and nothing served here can run.
//! Dependencies: platform settings, roxmltree. Main: `router`, `offered`. Side effects: database.

use std::fmt::Write as _;

use askama::Template;
use axum::{
    Extension, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{AppState, error::Error, platform, session::Session};

const MAX_FILE: usize = 1024 * 1024;
/// The file and the multipart lines around it.
const MAX_BODY: usize = MAX_FILE + 4096;
/// Elements a cleaned SVG may hold.
const ELEMENTS: [&str; 22] = [
    "svg",
    "g",
    "path",
    "rect",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "text",
    "tspan",
    "defs",
    "linearGradient",
    "radialGradient",
    "stop",
    "clipPath",
    "mask",
    "pattern",
    "title",
    "desc",
    "symbol",
    "use",
];
const ATTRIBUTES: [&str; 46] = [
    "d",
    "x",
    "y",
    "x1",
    "y1",
    "x2",
    "y2",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "fx",
    "fy",
    "dx",
    "dy",
    "width",
    "height",
    "viewBox",
    "preserveAspectRatio",
    "fill",
    "fill-opacity",
    "fill-rule",
    "stroke",
    "stroke-width",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-dasharray",
    "stroke-opacity",
    "opacity",
    "transform",
    "points",
    "offset",
    "stop-color",
    "stop-opacity",
    "id",
    "gradientUnits",
    "gradientTransform",
    "patternUnits",
    "clip-path",
    "clip-rule",
    "mask",
    "href",
    "font-size",
    "font-family",
    "text-anchor",
];

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/files", get(list).post(upload).layer(DefaultBodyLimit::max(MAX_BODY)))
        .route("/files/{uid}", get(read))
        .route("/files/{uid}/delete", post(remove))
}

/// Writes an SVG again with only the elements and attributes that draw, none when it is not one.
fn cleaned(source: &str) -> Option<String> {
    // Document types, and so entities, are refused by the parser.
    let document = roxmltree::Document::parse(source).ok()?;
    let root = document.root_element();
    if root.tag_name().name() != "svg" {
        return None;
    }
    let mut out = String::new();
    element(root, 0, &mut out);
    Some(out)
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Whether an attribute stays inside the file.
fn inside(name: &str, value: &str) -> bool {
    let local = match name {
        "href" => value.starts_with('#'),
        _ => !value.contains('\\'),
    };
    let lower = value.to_ascii_lowercase();
    local
        && lower
            .match_indices("url(")
            .all(|(at, _)| lower[at + 4..].starts_with('#'))
}

fn element(node: roxmltree::Node, depth: usize, out: &mut String) {
    let tag = node.tag_name();
    let ours = matches!(tag.namespace(), None | Some("http://www.w3.org/2000/svg"));
    if depth > 32 || !ours || !ELEMENTS.contains(&tag.name()) {
        return;
    }
    let _ = write!(out, "<{}", tag.name());
    if depth == 0 {
        out.push_str(" xmlns=\"http://www.w3.org/2000/svg\"");
    }
    let mut written = Vec::new();
    for attribute in node.attributes() {
        let name = attribute.name();
        // `xlink:href` and `href` are both written as `href`, once.
        if ATTRIBUTES.contains(&name) && inside(name, attribute.value()) && !written.contains(&name) {
            written.push(name);
            let _ = write!(out, " {name}=\"{}\"", escaped(attribute.value()));
        }
    }
    out.push('>');
    for child in node.children() {
        if child.is_element() {
            element(child, depth + 1, out);
        } else if let Some(text) = child.text().filter(|_| child.is_text()) {
            out.push_str(&escaped(text));
        }
    }
    let _ = write!(out, "</{}>", tag.name());
}

/// What the bytes are, with what is kept of them. None for anything else, such as HTML.
fn checked(bytes: &[u8], any_svg: bool) -> Option<(&'static str, Vec<u8>)> {
    let magic: [(&[u8], &str); 5] = [
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF87a", "image/gif"),
        (b"GIF89a", "image/gif"),
        (b"%PDF-", "application/pdf"),
    ];
    if let Some((_, kind)) = magic.iter().find(|m| bytes.starts_with(m.0)) {
        return Some((kind, bytes.to_vec()));
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some(("image/webp", bytes.to_vec()));
    }
    let text = std::str::from_utf8(bytes).ok().filter(|t| !t.contains('\0'))?;
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if text.starts_with('<') {
        let clean = cleaned(text)?;
        let kept = if any_svg { bytes.to_vec() } else { clean.into_bytes() };
        return Some(("image/svg+xml", kept));
    }
    let json = serde_json::from_str::<serde_json::Value>(text).is_ok_and(|v| v.is_object() || v.is_array());
    let kind = if json {
        "application/json"
    } else {
        "text/plain; charset=utf-8"
    };
    Some((kind, bytes.to_vec()))
}

/// The name and bytes of the one file of a `multipart/form-data` body.
fn part<'a>(kind: &str, body: &'a [u8]) -> Option<(String, &'a [u8])> {
    let boundary = kind.strip_prefix("multipart/form-data")?.split_once("boundary=")?.1;
    let boundary = boundary.split(';').next()?.trim_matches('"');
    let find = |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).position(|w| w == needle);
    let rest = body.strip_prefix(format!("--{boundary}\r\n").as_bytes())?;
    let head_end = find(rest, b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&rest[..head_end]);
    let name = head.split_once("filename=\"")?.1.split('"').next()?;
    let content = &rest[head_end + 4..];
    let end = find(content, format!("\r\n--{boundary}").as_bytes())?;
    // Only the last piece of a path, as words to show.
    let name = name.rsplit(['/', '\\']).next()?;
    let name: String = name.chars().filter(|c| !c.is_control()).take(120).collect();
    Some((name, &content[..end]))
}

struct Item {
    uid: String,
    name: String,
    kind: String,
    size: i32,
}

#[derive(Template)]
#[template(path = "files.html")]
struct List {
    shell: Shell,
    files: Vec<Item>,
    can_write: bool,
}

async fn stored(pool: &PgPool, org_id: i64) -> Result<Vec<Item>, sqlx::Error> {
    let rows: Vec<(String, String, String, i32)> = sqlx::query_as(
        "SELECT uid, name, mime_type, octet_length(contents) FROM file WHERE org_id = $1
         ORDER BY name, uid LIMIT 500",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(uid, name, kind, size)| Item { uid, name, kind, size })
        .collect())
}

/// The pictures of the org with the addresses a panel takes, for the panel editor.
pub(super) async fn offered(pool: &PgPool, org_id: i64) -> String {
    let files = stored(pool, org_id).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "the files could not be listed");
        Vec::new()
    });
    let items: String = files
        .iter()
        .filter(|f| f.kind.starts_with("image/"))
        .map(|f| format!("<li>{}: <code>/files/{}</code></li>", escaped(&f.name), escaped(&f.uid)))
        .collect();
    if items.is_empty() {
        return String::new();
    }
    format!("<details><summary>Uploaded pictures</summary><ul>{items}</ul></details>")
}

async fn list(Extension(base): Extension<Base>, State(pool): State<PgPool>, me: Result<Session, Error>) -> Response {
    let (shell, me) = match open(&base, &pool, me, "sources").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    match stored(&pool, me.org_id).await {
        Ok(files) => {
            let can_write = me.require_org_admin().is_ok();
            page(
                StatusCode::OK,
                &List {
                    shell,
                    files,
                    can_write,
                },
            )
        }
        Err(error) => problem(base, Error::from(error).status()),
    }
}

async fn upload(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Session,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Redirect, Error> {
    me.require_org_admin()?;
    let refused = |why: &'static str| Error::new(StatusCode::BAD_REQUEST, why);
    let kind = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let (name, bytes) = part(kind.unwrap_or_default(), &body).ok_or_else(|| refused("No file was sent"))?;
    if bytes.is_empty() || bytes.len() > MAX_FILE {
        return Err(refused("A file holds between 1 byte and 1 MiB"));
    }
    let any_svg = platform::stored(&pool, "storage.allow_unsanitized_svg_upload").await;
    let (mime, kept) = checked(bytes, any_svg.as_deref() == Some("true"))
        .ok_or_else(|| refused("This is not an image, PDF, JSON or text file"))?;
    let sum = hex::encode(Sha256::digest(&kept));
    let uid = &sum[..32];
    let mut tx = pool.begin().await?;
    let added = sqlx::query(
        "INSERT INTO file (org_id, uid, name, mime_type, contents) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (org_id, uid) DO NOTHING",
    )
    .bind(me.org_id)
    .bind(uid)
    .bind(&name)
    .bind(mime)
    .bind(&kept)
    .execute(&mut *tx)
    .await?;
    if added.rows_affected() > 0 {
        for (key, value) in [("sha256", sum.as_str()), ("uploaded_by", me.email.as_str())] {
            sqlx::query("INSERT INTO file_meta (org_id, uid, key, value) VALUES ($1, $2, $3, $4)")
                .bind(me.org_id)
                .bind(uid)
                .bind(key)
                .bind(value)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(Redirect::to(&base.url("/files")))
}

async fn remove(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Session,
    Path(uid): Path<String>,
) -> Result<Redirect, Error> {
    me.require_org_admin()?;
    sqlx::query("DELETE FROM file WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(&uid)
        .execute(&pool)
        .await?;
    Ok(Redirect::to(&base.url("/files")))
}

async fn read(State(pool): State<PgPool>, me: Session, Path(uid): Path<String>) -> Result<Response, Error> {
    let found: Option<(String, Vec<u8>)> =
        sqlx::query_as("SELECT mime_type, contents FROM file WHERE org_id = $1 AND uid = $2")
            .bind(me.org_id)
            .bind(&uid)
            .fetch_optional(&pool)
            .await?;
    let (kind, contents) = found.ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "File not found"))?;
    let how = if kind.starts_with("image/") {
        "inline"
    } else {
        "attachment"
    };
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CONTENT_DISPOSITION, how.to_owned()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        // Nothing in the file may run or load, also when it is opened by itself.
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; sandbox".to_owned(),
        ),
        (header::CACHE_CONTROL, "private, max-age=86400".to_owned()),
    ];
    Ok((headers, contents).into_response())
}

#[cfg(test)]
mod tests;
