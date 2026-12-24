//! Panels as PNG, drawn inside Zenith: the data is laid out as a plain SVG and rasterized with a
//! bundled font. No browser is involved.

use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::{Arc, LazyLock},
};

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use resvg::{tiny_skia, usvg};
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::Semaphore;

use super::{
    chart::{Series, clock, number},
    dashboards::{default_source, panels, queries, series_of, when},
    variables,
};
use crate::{
    AppState, access, dashboards::require_dashboard, data::query::run_queries, error::Error, session::Session,
};

const MAX_SIDE: u32 = 2000;
const MAX_PIXELS: u64 = 16_000_000;
const MAX_PANELS: usize = 20;
/// Renders at once, further ones are told to come back.
static RENDERS: Semaphore = Semaphore::const_new(4);
/// Height of one grid unit of a dashboard, at a width of 24 units of 40 pixels.
const ROW: u32 = 36;
const COLORS: [&str; 6] = ["#2f9e8f", "#e8853a", "#6c7ae0", "#d9536f", "#8fae3b", "#9b6bc4"];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/render/d-solo/{uid}/{slug}", get(solo))
        .route("/render/d/{uid}/{slug}", get(board))
}

struct Theme {
    back: &'static str,
    text: &'static str,
    muted: &'static str,
    grid: &'static str,
}

const LIGHT: Theme = Theme {
    back: "#ffffff",
    text: "#1f2430",
    muted: "#6b7280",
    grid: "#e5e7eb",
};
const DARK: Theme = Theme {
    back: "#161a22",
    text: "#e6e8ee",
    muted: "#9aa1ae",
    grid: "#2c3240",
};

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Lines,
    Bars,
    Values,
}

/// One panel, ready to be laid out.
struct Picture {
    title: String,
    unit: String,
    look: Look,
    series: Vec<Series>,
    /// Said instead of the data.
    error: Option<String>,
}

fn escape(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .fold(String::new(), |mut out, c| {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                c => out.push(c),
            }
            out
        })
}

fn text(out: &mut String, x: f64, y: f64, size: u32, color: &str, anchor: &str, words: &str) {
    let _ = write!(
        out,
        r#"<text x="{x:.1}" y="{y:.1}" font-family="DejaVu Sans" font-size="{size}" fill="{color}" text-anchor="{anchor}">{}</text>"#,
        escape(words)
    );
}

/// The elements of one panel inside the box at (x, y).
fn draw(out: &mut String, picture: &Picture, theme: &Theme, (x, y, w, h): (f64, f64, f64, f64)) {
    let _ = write!(
        out,
        r#"<svg x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" viewBox="0 0 {w:.1} {h:.1}">"#
    );
    let unit = if picture.unit.is_empty() {
        String::new()
    } else {
        format!(" ({})", picture.unit)
    };
    text(
        out,
        12.0,
        22.0,
        15,
        theme.text,
        "start",
        &format!("{}{unit}", picture.title),
    );
    let values: Vec<(i64, f64)> = picture
        .series
        .iter()
        .flat_map(|s| s.points.iter())
        .filter_map(|&(t, v)| v.filter(|v| v.is_finite()).map(|v| (t, v)))
        .collect();
    if let Some(error) = &picture.error {
        text(out, w / 2.0, h / 2.0, 13, theme.muted, "middle", error);
    } else if values.is_empty() {
        text(out, w / 2.0, h / 2.0, 13, theme.muted, "middle", "No data");
    } else if picture.look == Look::Values {
        let shown = picture.series.len().clamp(1, 6);
        let each = (h - 34.0) / shown as f64;
        for (i, series) in picture.series.iter().take(shown).enumerate() {
            let last = series.points.iter().rev().find_map(|p| p.1);
            let size = (each * 0.55).clamp(12.0, 56.0) as u32;
            let middle = 34.0 + each * (i as f64 + 0.5);
            let color = COLORS[i % COLORS.len()];
            let value = last.map_or_else(|| "No data".into(), number);
            text(
                out,
                w / 2.0,
                middle + f64::from(size) / 3.0,
                size,
                color,
                "middle",
                &value,
            );
            if picture.series.len() > 1 {
                text(out, 12.0, middle + 4.0, 11, theme.muted, "start", &series.name);
            }
        }
    } else {
        let (left, top, right) = (64.0, 36.0, 14.0);
        let legend = picture.series.len().min(4) as f64 * 16.0;
        let (width, height) = ((w - left - right).max(1.0), (h - top - 24.0 - legend).max(1.0));
        let mut low = values.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
        let mut high = values.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
        if picture.look == Look::Bars {
            (low, high) = (low.min(0.0), high.max(0.0));
        }
        if low == high {
            (low, high) = (low - 1.0, high + 1.0);
        }
        let first = values.iter().map(|p| p.0).min().unwrap_or_default();
        let last = values.iter().map(|p| p.0).max().unwrap_or_default();
        let across = |t: i64| left + (t - first) as f64 / (last - first).max(1) as f64 * width;
        let up = |v: f64| top + height - (v - low) / (high - low) * height;
        for step in 0..=4 {
            let v = low + (high - low) * f64::from(step) / 4.0;
            let _ = write!(
                out,
                r#"<line x1="{left}" x2="{:.1}" y1="{:.1}" y2="{:.1}" stroke="{}"/>"#,
                left + width,
                up(v),
                up(v),
                theme.grid
            );
            text(out, left - 6.0, up(v) + 4.0, 11, theme.muted, "end", &number(v));
        }
        let dated = first.div_euclid(86_400) != last.div_euclid(86_400);
        let at = top + height + 16.0;
        text(out, left, at, 11, theme.muted, "start", &clock(first, dated));
        text(
            out,
            left + width,
            at,
            11,
            theme.muted,
            "end",
            &format!("{} UTC", clock(last, dated)),
        );
        let count = picture.series.len().max(1) as f64;
        let slots = picture.series.iter().map(|s| s.points.len()).max().unwrap_or(1).max(1) as f64;
        let bar = (width / slots / count * 0.8).clamp(1.0, 40.0);
        for (i, series) in picture.series.iter().enumerate() {
            let color = COLORS[i % COLORS.len()];
            if picture.look == Look::Bars {
                for &(t, v) in &series.points {
                    let Some(v) = v.filter(|v| v.is_finite()) else {
                        continue;
                    };
                    let from = across(t).min(left + width - bar * count) + bar * i as f64;
                    let (a, b) = (up(v), up(0.0));
                    let _ = write!(
                        out,
                        r#"<rect x="{from:.1}" y="{:.1}" width="{bar:.1}" height="{:.1}" fill="{color}"/>"#,
                        a.min(b),
                        (a - b).abs()
                    );
                }
            } else {
                let mut path = String::new();
                let mut drawing = false;
                for &(t, v) in &series.points {
                    match v.filter(|v| v.is_finite()) {
                        Some(v) => {
                            let step = if drawing { 'L' } else { 'M' };
                            let _ = write!(path, "{step}{:.1} {:.1}", across(t), up(v));
                            // A lone point still shows.
                            let _ = write!(path, "l0.1 0");
                            drawing = true;
                        }
                        None => drawing = false,
                    }
                }
                let _ = write!(
                    out,
                    r#"<path d="{path}" fill="none" stroke="{color}" stroke-width="1.8"/>"#
                );
            }
        }
        for (i, series) in picture.series.iter().take(4).enumerate() {
            let line = top + height + 34.0 + i as f64 * 16.0;
            let color = COLORS[i % COLORS.len()];
            let _ = write!(
                out,
                r#"<rect x="{left}" y="{:.1}" width="12" height="4" fill="{color}"/>"#,
                line - 6.0
            );
            text(out, left + 18.0, line, 11, theme.text, "start", &series.name);
        }
    }
    out.push_str("</svg>");
}

fn png(svg: &str, scale: u32) -> Result<Vec<u8>, Error> {
    static FONTS: LazyLock<usvg::FontdbResolver> = LazyLock::new(|| {
        usvg::FontdbResolver::new(|| {
            let mut fonts = usvg::fontdb::Database::new();
            fonts.load_font_source(usvg::fontdb::Source::Binary(Arc::new(dejavu::sans::regular())));
            fonts
        })
    });
    let failed = || Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The image could not be drawn");
    let resolvers = usvg::Resolvers {
        font: &*FONTS,
        ..usvg::Resolvers::default()
    };
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default(), &resolvers).map_err(|_| failed())?;
    let size = tree.size().to_int_size();
    let mut pixels = tiny_skia::Pixmap::new(size.width() * scale, size.height() * scale).ok_or_else(failed)?;
    let zoom = tiny_skia::Transform::from_scale(scale as f32, scale as f32);
    resvg::render(&tree, zoom, &mut pixels.as_mut());
    pixels.encode_png().map_err(|_| failed())
}

/// What to render, from the address of the request.
pub struct Wanted {
    pub width: u32,
    pub height: u32,
    pub scale: u32,
    pub dark: bool,
    /// `from`, `to` and `var-` parameters, as for the page.
    pub pairs: Vec<(String, String)>,
}

impl Wanted {
    fn read(pairs: Vec<(String, String)>, width: u32, height: u32) -> Result<Self, Error> {
        let find = |name: &str| pairs.iter().find(|p| p.0 == name).map(|p| p.1.as_str());
        let bad = Error::new(StatusCode::BAD_REQUEST, "The image size is not allowed");
        let size = |name: &str, default: u32, least: u32, most: u32| match find(name) {
            None => Some(default),
            Some(text) => text.parse().ok().filter(|n| (least..=most).contains(n)),
        };
        let (Some(width), Some(height), Some(scale)) = (
            size("width", width, 100, MAX_SIDE),
            size("height", height, 100, MAX_SIDE),
            size("scale", 1, 1, 3),
        ) else {
            return Err(bad);
        };
        if u64::from(width) * u64::from(height) * u64::from(scale * scale) > MAX_PIXELS {
            return Err(bad);
        }
        let dark = find("theme") == Some("dark");
        Ok(Self {
            width,
            height,
            scale,
            dark,
            pairs,
        })
    }
}

/// Runs a panel's queries with the permissions of the session.
async fn picture(pool: &PgPool, me: &Session, panel: &Value, range: crate::data::query::Range) -> Picture {
    let kind = panel["type"].as_str().unwrap_or("timeseries");
    let mut picture = Picture {
        title: panel["title"].as_str().unwrap_or_default().to_owned(),
        unit: match panel["fieldConfig"]["defaults"]["unit"].as_str().unwrap_or_default() {
            "percent" => "%".into(),
            "none" | "short" => String::new(),
            other => other.into(),
        },
        look: match kind {
            "timeseries" | "graph" => Look::Lines,
            "barchart" => Look::Bars,
            _ => Look::Values,
        },
        series: Vec::new(),
        error: None,
    };
    let frames = async {
        let default = default_source(pool, me.org_id).await?;
        let (queries, hidden) = queries(panel, default.as_deref(), range);
        access::require_sources(pool, me.org_id, me.account_id, &me.org_role, &queries).await?;
        let results = run_queries(pool, me.org_id, queries, range).await?;
        let mut frames = Vec::new();
        for (ref_id, outcome) in results {
            if hidden.contains(&ref_id) {
                continue;
            }
            match outcome {
                Ok(found) => frames.extend(found.into_iter().map(|frame| (ref_id.clone(), frame))),
                Err(_) => return Err(Error::new(StatusCode::BAD_REQUEST, "A query of this panel failed")),
            }
        }
        Ok::<_, Error>(frames)
    };
    match frames.await {
        Ok(frames) => {
            picture.series = series_of(&frames, range.to, picture.look != Look::Values);
            picture.series.truncate(20);
        }
        Err(error) => picture.error = Some(error.to_string()),
    }
    picture
}

/// One panel of a dashboard, or with `None` all of them, as PNG. The session must see the
/// dashboard, as for its page.
pub async fn render(
    pool: &PgPool,
    me: &Session,
    uid: &str,
    panel_id: Option<u64>,
    wanted: &Wanted,
) -> Result<Vec<u8>, Error> {
    require_dashboard(pool, me, uid, 1).await?;
    let board: Value = sqlx::query_scalar("SELECT data FROM dashboard WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(uid)
        .fetch_one(pool)
        .await?;
    let turn = RENDERS
        .try_acquire()
        .map_err(|_| Error::new(StatusCode::TOO_MANY_REQUESTS, "Too many images are being drawn"))?;
    let params: HashMap<String, String> = wanted.pairs.iter().cloned().collect();
    let range = when(&params, &board, chrono::Utc::now().timestamp_millis()).range;
    let vars = variables::resolve(pool, me, &board, &wanted.pairs, range).await?;
    let found: Vec<&Value> = panels(&board)
        .into_iter()
        .filter(|panel| panel["type"] != "row")
        .filter(|panel| panel_id.is_none_or(|id| panel["id"].as_u64() == Some(id)))
        .take(MAX_PANELS)
        .collect();
    if panel_id.is_some() && found.is_empty() {
        return Err(Error::new(StatusCode::NOT_FOUND, "No such panel"));
    }
    let theme = if wanted.dark { &DARK } else { &LIGHT };
    let mut body = String::new();
    let width = f64::from(wanted.width);
    let mut height = f64::from(wanted.height);
    if panel_id.is_some() {
        let picture = picture(pool, me, &vars.apply(found[0]), range).await;
        draw(&mut body, &picture, theme, (0.0, 0.0, width, height));
    } else {
        // The grid of the dashboard, as tall as its panels need.
        let cell = width / 24.0;
        let row = f64::from(ROW);
        let mut bottom: f64 = 100.0;
        for panel in found {
            let at = |key: &str, default: u64| panel["gridPos"][key].as_u64().unwrap_or(default).min(500) as f64;
            let place = (
                at("x", 0) * cell,
                at("y", 0) * row,
                at("w", 12) * cell,
                at("h", 8) * row,
            );
            if (place.1 + place.3) * width > MAX_PIXELS as f64 / f64::from(wanted.scale.pow(2)) {
                return Err(Error::new(
                    StatusCode::BAD_REQUEST,
                    "This dashboard is too large for one image",
                ));
            }
            bottom = bottom.max(place.1 + place.3);
            let picture = picture(pool, me, &vars.apply(panel), range).await;
            draw(&mut body, &picture, theme, place);
        }
        height = bottom;
    }
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}"><rect width="100%" height="100%" fill="{}"/>{body}</svg>"#,
        theme.back
    );
    let scale = wanted.scale;
    // Rasterizing keeps a core busy, so it stays off the threads that answer requests.
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        png(&svg, scale)
    })
    .await
    .map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The image could not be drawn"))?
}

fn image(bytes: Vec<u8>) -> Response {
    (
        [(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")],
        bytes,
    )
        .into_response()
}

async fn solo(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, _)): Path<(String, String)>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, Error> {
    let panel = pairs
        .iter()
        .find(|p| p.0 == "panelId" || p.0 == "viewPanel")
        .and_then(|p| p.1.trim_start_matches("panel-").parse().ok())
        .ok_or(Error::new(StatusCode::BAD_REQUEST, "Name a panel with panelId"))?;
    let wanted = Wanted::read(pairs, 1000, 500)?;
    Ok(image(render(&pool, &me, &uid, Some(panel), &wanted).await?))
}

async fn board(
    me: Session,
    State(pool): State<PgPool>,
    Path((uid, _)): Path<(String, String)>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, Error> {
    let wanted = Wanted::read(pairs, 1200, 800)?;
    Ok(image(render(&pool, &me, &uid, None, &wanted).await?))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use serde_json::json;
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        access::testing::{root, viewer},
        sso,
    };

    async fn fetch(pool: &PgPool, role: &str, path: &str) -> (u16, Vec<u8>) {
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut claims = sso::tests::claims(role, now + 60);
        claims["email"] = json!(format!("{role}@example.com"));
        let ticket = sso::tests::sign(sso::tests::SECRET, &claims);
        let request = Request::get(path)
            .header(sso::HEADER, ticket)
            .body(Body::empty())
            .unwrap();
        let state = AppState {
            pool: pool.clone(),
            secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
        };
        let response = crate::app(state).oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 24).await.unwrap();
        (status, bytes.to_vec())
    }

    fn size(png: &[u8]) -> (u32, u32) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let number = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
        (number(16), number(20))
    }

    #[sqlx::test]
    async fn panels_and_dashboards_render_to_png(pool: PgPool) {
        let source = json!({ "name": "t", "uid": "t", "type": "testdata" });
        root(&pool, "POST", "/api/datasources", source).await;
        let panel = |id: u64, kind: &str, x: u64| {
            json!({ "id": id, "title": "<Load>", "type": kind, "datasource": { "uid": "t" },
                "gridPos": { "x": x, "y": 0, "w": 12, "h": 8 },
                "targets": [{ "refId": "A", "scenarioId": "random_walk" }] })
        };
        let board = json!({ "dashboard": { "uid": "d1", "title": "Board",
            "panels": [panel(1, "timeseries", 0), panel(2, "stat", 12)] } });
        root(&pool, "POST", "/api/dashboards/db", board).await;
        let solo = "/render/d-solo/d1/board?panelId=1&width=400&height=200&scale=2&theme=dark";
        let (status, image) = fetch(&pool, "superadmin", solo).await;
        assert_eq!((status, size(&image)), (200, (800, 400)));
        let (status, image) = fetch(&pool, "superadmin", "/render/d/d1/board?width=960").await;
        assert_eq!((status, size(&image)), (200, (960, 288)));
        for (path, expected) in [
            ("/render/d-solo/d1/board?panelId=9", 404),
            ("/render/d-solo/d1/board", 400),
            ("/render/d-solo/d1/board?panelId=1&width=99999", 400),
            ("/render/d-solo/d1/board?panelId=1&width=2000&height=2000&scale=3", 400),
            ("/render/d-solo/none/board?panelId=1", 404),
        ] {
            assert_eq!(fetch(&pool, "superadmin", path).await.0, expected, "{path}");
        }
        // A viewer of the org sees it, someone of another org does not.
        viewer(&pool).await;
        assert_eq!(fetch(&pool, "user", solo).await.0, 200);
        crate::access::testing::other_org(&pool).await;
        assert_eq!(fetch(&pool, "superadmin", solo).await.0, 404);
    }

    #[test]
    fn text_is_drawn_with_the_bundled_font() {
        let svg = |words: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="40"><text x="4" y="30" font-family="DejaVu Sans" font-size="24">{words}</text></svg>"#
            )
        };
        assert_ne!(png(&svg("Zenith"), 1).unwrap(), png(&svg(""), 1).unwrap());
        assert_eq!(escape("<a & \"b\">\u{1}"), "&lt;a &amp; &quot;b&quot;&gt;");
    }
}
