//! Map tiles, fetched by the server from the one address an admin set, so the content security
//! policy stays closed and the tile server never sees a viewer. Vector tiles are drawn by
//! `vector` and served here as SVG.
//! Dependencies: platform settings, data::http. Main: `router`. Side effects: outbound requests.

use std::time::Duration;

use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use sqlx::PgPool;

use crate::{AppState, data::http::guarded_client, platform, session::Session};

pub(super) const DEEPEST: u32 = 18;
const MAX_TILE: usize = 512 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
const KINDS: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

pub(in crate::ui) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/geomap/tiles/{z}/{x}/{y}", get(tile))
        .route("/api/geomap/vector/{z}/{x}/{y}", get(drawing))
}

/// The address of one tile, only for a tile the world has.
fn address(template: &str, z: u32, x: u32, y: u32) -> Option<String> {
    (z <= DEEPEST && x < 1 << z && y < 1 << z).then(|| {
        template
            .replace("{z}", &z.to_string())
            .replace("{x}", &x.to_string())
            .replace("{y}", &y.to_string())
    })
}

async fn fetch(url: &str) -> Option<(&'static str, Vec<u8>)> {
    let client = guarded_client(url).await.ok()?;
    let request = client.get(url).header(header::USER_AGENT, "Zenith").timeout(TIMEOUT);
    let mut response = request.send().await.ok()?.error_for_status().ok()?;
    let sent = response.headers().get(header::CONTENT_TYPE)?.to_str().ok()?;
    let kind = KINDS.into_iter().find(|k| sent.starts_with(k))?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_TILE {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some((kind, body))
}

async fn tile(State(pool): State<PgPool>, _: Session, Path((z, x, y)): Path<(u32, u32, u32)>) -> Response {
    let template = platform::stored(&pool, "geomap.tile_url").await.unwrap_or_default();
    let Some(url) = address(&template, z, x, y).filter(|_| !template.is_empty()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match fetch(&url).await {
        Some((kind, body)) => {
            let headers = [
                (header::CONTENT_TYPE, kind),
                (header::CACHE_CONTROL, "private, max-age=86400"),
            ];
            (headers, body).into_response()
        }
        None => StatusCode::BAD_GATEWAY.into_response(),
    }
}

async fn drawing(State(pool): State<PgPool>, _: Session, Path((z, x, y)): Path<(u32, u32, u32)>) -> Response {
    let url = platform::stored(&pool, "geomap.pmtiles_url").await.unwrap_or_default();
    if url.is_empty() || z > DEEPEST || x >= 1 << z || y >= 1 << z {
        return StatusCode::NOT_FOUND.into_response();
    }
    match super::vector::svg(&url, &[(z, x, y)]).await {
        Ok(svg) if svg.is_empty() => StatusCode::NO_CONTENT.into_response(),
        Ok(svg) => {
            let headers = [
                (header::CONTENT_TYPE, "image/svg+xml"),
                (header::CACHE_CONTROL, "private, max-age=86400"),
            ];
            (headers, svg).into_response()
        }
        Err(reason) => {
            tracing::warn!(reason, "the vector basemap could not be read");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tiles_the_world_has_get_an_address() {
        let url = "https://t.example/{z}/{x}/{y}.png";
        assert_eq!(address(url, 2, 3, 0).as_deref(), Some("https://t.example/2/3/0.png"));
        assert_eq!(address(url, 2, 4, 0), None);
        assert_eq!(address(url, 19, 0, 0), None);
    }
}
