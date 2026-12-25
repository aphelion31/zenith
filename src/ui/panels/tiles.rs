//! Map tiles, fetched by the server from the one address an admin set, so the content security
//! policy stays closed and the tile server never sees a viewer. Vector tiles are drawn by
//! `vector` and served here as SVG.
//! An admin sets the default base layer and whether a panel may choose its own. The address of
//! a panel's own layer is signed by the server, and must be a public host.
//! Dependencies: platform settings, data::http. Main: `router`, `base`. Side effects: outbound requests.

use std::{collections::HashMap, sync::LazyLock, time::Duration};

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use reqwest::Url;
use ring::{hmac, rand::SecureRandom as _};
use serde_json::Value;
use sqlx::PgPool;

use crate::{
    AppState,
    data::http::{guarded_client, public_client},
    platform,
    session::Session,
};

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

/// What is drawn under the layers of a map, without the outline that ships with Zenith.
#[derive(Debug, PartialEq)]
pub(super) enum Base {
    /// Images, by an address with `{z}`, `{x}` and `{y}`.
    Tiles { template: String, credit: String },
    /// A PMTiles archive.
    Vector { url: String, credit: String },
}

const OSM: &str = "https://tile.openstreetmap.org/{z}/{x}/{y}.png";

fn templated(url: &str) -> bool {
    let web = url.starts_with("http://") || url.starts_with("https://");
    web && ["{z}", "{x}", "{y}"].iter().all(|part| url.contains(part))
}

/// A base layer as a panel or `geomap.default_baselayer_config` writes it, none for a type that
/// is not drawn.
fn layer(layer: &Value) -> Option<Base> {
    let text = |key: &str| layer["config"][key].as_str().unwrap_or_default().to_owned();
    match layer["type"].as_str()? {
        "xyz" => Some(text("url"))
            .filter(|url| templated(url))
            .map(|template| Base::Tiles {
                template,
                credit: text("attribution"),
            }),
        "osm-standard" => Some(Base::Tiles {
            template: OSM.into(),
            credit: "© OpenStreetMap contributors".into(),
        }),
        "protomaps" => Some(text("url")).filter(|url| !url.is_empty()).map(|url| Base::Vector {
            url,
            credit: text("attribution"),
        }),
        _ => None,
    }
}

/// Whether `geomap.default_baselayer_config` can be drawn.
pub fn baselayer(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|found| layer(&found).is_some())
}

async fn set(pool: &PgPool, key: &str) -> Option<String> {
    platform::stored(pool, key).await.filter(|v| !v.is_empty())
}

/// The server's base layer: the configured one, else the vector archive, else the image tiles.
async fn server(pool: &PgPool) -> Option<Base> {
    let configured = set(pool, "geomap.default_baselayer_config").await;
    if let Some(found) = configured.and_then(|text| layer(&serde_json::from_str(&text).ok()?)) {
        return Some(found);
    }
    let credit = set(pool, "geomap.tile_attribution").await.unwrap_or_default();
    match set(pool, "geomap.pmtiles_url").await {
        Some(url) => Some(Base::Vector { url, credit }),
        None => {
            let template = set(pool, "geomap.tile_url").await?;
            Some(Base::Tiles { template, credit })
        }
    }
}

/// The base layer of a panel that asks for `wanted`, and the query its tiles need when the
/// layer is the panel's own.
pub(super) async fn base(pool: &PgPool, wanted: &Value) -> (Option<Base>, String) {
    let allowed = set(pool, "geomap.enable_custom_baselayers").await.as_deref() != Some("false");
    // A panel's own vector archive is not read, only the server's.
    match layer(wanted).filter(|_| allowed) {
        Some(Base::Tiles { template, credit }) => {
            let query = signed(&template);
            (Some(Base::Tiles { template, credit }), query)
        }
        _ => (server(pool).await, String::new()),
    }
}

/// The key that signs the addresses of panels' own layers. Every replica has the same one.
static KEY: LazyLock<hmac::Key> = LazyLock::new(|| {
    let mut secret = std::env::var("ZENITH_SECRET_KEY").unwrap_or_default().into_bytes();
    if secret.is_empty() {
        secret = vec![0; 32];
        // A key that could not be made at random must not sign anything.
        ring::rand::SystemRandom::new()
            .fill(&mut secret)
            .expect("the system has random numbers");
    }
    let root = hmac::Key::new(hmac::HMAC_SHA256, &secret);
    hmac::Key::new(hmac::HMAC_SHA256, hmac::sign(&root, b"geomap tiles").as_ref())
});

fn signed(template: &str) -> String {
    let mut url = Url::parse("http://query.invalid/").expect("a fixed address");
    let sign = hex::encode(hmac::sign(&KEY, template.as_bytes()));
    url.query_pairs_mut()
        .append_pair("from", template)
        .append_pair("sign", &sign);
    format!("?{}", url.query().unwrap_or_default())
}

/// The address a tile request reads and whether a panel chose it. None when there is none, or
/// the signature is wrong, or panels may no longer choose.
async fn template(pool: &PgPool, query: &HashMap<String, String>) -> Option<(String, bool)> {
    let Some(from) = query.get("from") else {
        return match server(pool).await? {
            Base::Tiles { template, .. } => Some((template, false)),
            Base::Vector { .. } => None,
        };
    };
    let sign = hex::decode(query.get("sign")?).ok()?;
    hmac::verify(&KEY, from.as_bytes(), &sign).ok()?;
    let allowed = set(pool, "geomap.enable_custom_baselayers").await.as_deref() != Some("false");
    allowed.then(|| (from.clone(), true))
}

async fn fetch(url: &str, public: bool) -> Option<(&'static str, Vec<u8>)> {
    let client = if public {
        public_client(url).await
    } else {
        guarded_client(url).await
    };
    let client = client.ok()?;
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

async fn tile(
    State(pool): State<PgPool>,
    _: Session,
    Path((z, x, y)): Path<(u32, u32, u32)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let found = template(&pool, &query).await;
    let Some((url, public)) = found.and_then(|(t, public)| Some((address(&t, z, x, y)?, public))) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match fetch(&url, public).await {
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
    let Some(Base::Vector { url, .. }) = server(&pool).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if z > DEEPEST || x >= 1 << z || y >= 1 << z {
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
    use serde_json::json;

    use super::*;

    async fn store(pool: &PgPool, key: &str, value: &str) {
        sqlx::query("INSERT INTO server_setting VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2")
            .bind(key)
            .bind(value)
            .execute(pool)
            .await
            .unwrap();
    }

    fn pairs(query: &str) -> HashMap<String, String> {
        let url = Url::parse(&format!("http://a.invalid/{query}")).unwrap();
        url.query_pairs().into_owned().collect()
    }

    #[sqlx::test]
    async fn an_admin_sets_the_default_base_layer_and_whether_panels_choose(pool: PgPool) {
        let own = json!({ "type": "xyz", "config": { "url": "https://own.example/{z}/{x}/{y}.png?k=a&b=1" } });
        let default = json!({ "type": "default" });
        assert_eq!(base(&pool, &default).await, (None, String::new()));

        let set = r#"{"type":"xyz","config":{"url":"https://all.example/{z}/{x}/{y}.png","attribution":"All"}}"#;
        assert!(baselayer(set) && !baselayer("{}") && !baselayer(r#"{"type":"xyz"}"#));
        store(&pool, "geomap.tile_url", "https://plain.example/{z}/{x}/{y}.png").await;
        store(&pool, "geomap.default_baselayer_config", set).await;
        let configured = Some(Base::Tiles {
            template: "https://all.example/{z}/{x}/{y}.png".into(),
            credit: "All".into(),
        });
        assert_eq!(base(&pool, &default).await, (configured, String::new()));
        assert_eq!(
            template(&pool, &HashMap::new()).await,
            Some(("https://all.example/{z}/{x}/{y}.png".into(), false))
        );

        let (found, query) = base(&pool, &own).await;
        assert!(matches!(found, Some(Base::Tiles { ref template, .. }) if template.contains("own.example")));
        let asked = pairs(&query);
        let chosen = template(&pool, &asked).await;
        assert_eq!(
            chosen,
            Some(("https://own.example/{z}/{x}/{y}.png?k=a&b=1".into(), true))
        );
        let mut forged = asked.clone();
        forged.insert("from".into(), "https://other.example/{z}/{x}/{y}".into());
        assert_eq!(template(&pool, &forged).await, None);

        store(&pool, "geomap.enable_custom_baselayers", "false").await;
        let (found, query) = base(&pool, &own).await;
        assert!(matches!(found, Some(Base::Tiles { ref template, .. }) if template.contains("all.example")));
        assert!(query.is_empty());
        assert_eq!(template(&pool, &asked).await, None);
    }

    #[test]
    fn only_tiles_the_world_has_get_an_address() {
        let url = "https://t.example/{z}/{x}/{y}.png";
        assert_eq!(address(url, 2, 3, 0).as_deref(), Some("https://t.example/2/3/0.png"));
        assert_eq!(address(url, 2, 4, 0), None);
        assert_eq!(address(url, 19, 0, 0), None);
    }
}
