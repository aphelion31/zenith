//! What an org puts on its reports: logos, the header and footer of the PDF, themes and the foot
//! of the mail. All of it is typed by people, so it is limited here and escaped where it is shown.
//! Dependencies: data::http (guarded fetches), tables report_setting and report_image.
//! Main functions: settings, set_settings, image, logo, mail_page. Side effects: Database writes
//! and requests for logos that are named by address.

use crate::data::egress::Outgoing as _;
use std::time::Duration;

use axum::{
    Json,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use resvg::tiny_skia;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{error::Error, session::Session};

const MAX_IMAGE: usize = 256 * 1024;
const MAX_IMAGE_SIDE: u32 = 2000;
const MAX_ITEMS: usize = 6;
const OWN: &str = "/api/reports/images/";

#[derive(Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Settings {
    pub pdf_dashboard_title_enabled: bool,
    pub pdf_time_range_enabled: bool,
    pub pdf_header_enabled: bool,
    /// light or dark.
    pub pdf_theme: String,
    /// The theme of the pictures attached to the mail.
    pub embedded_image_theme: String,
    /// helvetica, times or courier.
    pub footer_font_family: String,
    pub footer_items: Vec<FooterItem>,
    pub branding: Branding,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            pdf_dashboard_title_enabled: true,
            pdf_time_range_enabled: true,
            pdf_header_enabled: false,
            pdf_theme: String::new(),
            embedded_image_theme: String::new(),
            footer_font_family: String::new(),
            footer_items: Vec::new(),
            branding: Branding::default(),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct FooterItem {
    /// text, pageNumber or date.
    #[serde(rename = "type")]
    pub kind: String,
    pub value: String,
    pub color: String,
    pub font_size: String,
    pub font_style: String,
    pub font_weight: String,
}

impl FooterItem {
    pub(super) fn size(&self) -> u8 {
        self.font_size.parse().unwrap_or(8)
    }

    /// `#rrggbb` as numbers.
    pub(super) fn rgb(&self) -> Option<[u8; 3]> {
        let hex = self.color.strip_prefix('#').filter(|hex| hex.len() == 6)?;
        let mut color = [0; 3];
        hex::decode_to_slice(hex, &mut color).ok()?;
        Some(color)
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Branding {
    pub report_logo_url: String,
    pub email_logo_url: String,
    /// default, sent-by or none.
    pub email_footer_mode: String,
    pub email_footer_text: String,
    pub email_footer_link: String,
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn web(address: &str) -> bool {
    address.starts_with("https://") || address.starts_with("http://")
}

fn check(settings: &Settings) -> Result<(), Error> {
    let theme = |t: &str| matches!(t, "" | "light" | "dark");
    if !theme(&settings.pdf_theme) || !theme(&settings.embedded_image_theme) {
        return Err(bad("A theme is light or dark"));
    }
    let font = settings.footer_font_family.to_ascii_lowercase();
    if !matches!(font.as_str(), "" | "helvetica" | "times" | "courier") {
        return Err(bad("The footer font is helvetica, times or courier"));
    }
    if settings.footer_items.len() > MAX_ITEMS {
        return Err(bad("A footer holds at most 6 items"));
    }
    for item in &settings.footer_items {
        let fine = matches!(item.kind.as_str(), "text" | "pageNumber" | "date")
            && item.value.chars().count() <= 200
            && (item.color.is_empty() || item.rgb().is_some())
            && (item.font_size.is_empty() || item.font_size.parse().is_ok_and(|n: u8| (6..=16).contains(&n)))
            && matches!(item.font_style.as_str(), "" | "normal" | "italic")
            && matches!(item.font_weight.as_str(), "" | "normal" | "bold");
        if !fine {
            return Err(bad(
                "A footer item is text, pageNumber or date, at most 200 characters, a #rrggbb colour and a size of 6 to 16",
            ));
        }
    }
    let branding = &settings.branding;
    if !matches!(branding.email_footer_mode.as_str(), "" | "default" | "sent-by" | "none") {
        return Err(bad("The mail footer is default, sent-by or none"));
    }
    let link = &branding.email_footer_link;
    if branding.email_footer_text.chars().count() > 200 || link.len() > 500 {
        return Err(bad("The mail footer is too long"));
    }
    if !(link.is_empty() || web(link) || link.starts_with("mailto:")) {
        return Err(bad("The footer link starts with https://, http:// or mailto:"));
    }
    Ok(())
}

const WRONG_IMAGE: &str = "A logo is a PNG, JPEG or SVG file of at most 256 KB and 2000 by 2000 pixels";
/// Larger pictures are drawn smaller, a logo is shown a few centimetres wide.
const LOGO_SIDE: f32 = 600.0;

/// What was given as a PNG the PDF and the mail can take. The bytes decide what it is. A JPEG or
/// an SVG is drawn to pixels here, so nothing that an SVG can carry is kept.
fn to_png(data: Vec<u8>) -> Result<Vec<u8>, Error> {
    let wrong = || bad(WRONG_IMAGE);
    if data.len() > MAX_IMAGE {
        return Err(wrong());
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        // The size is read from the header before anything is unpacked.
        let side = |at: usize| {
            data.get(at..at + 4)
                .and_then(|b| b.try_into().ok())
                .map(u32::from_be_bytes)
        };
        let fits = |side: Option<u32>| side.is_some_and(|s| (1..=MAX_IMAGE_SIDE).contains(&s));
        if !fits(side(16)) || !fits(side(20)) {
            return Err(wrong());
        }
        tiny_skia::Pixmap::decode_png(&data).map_err(|_| wrong())?;
        return Ok(data);
    }
    let drawn = if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        jpeg(&data)
    } else {
        svg(&data)
    };
    drawn.and_then(|map| map.encode_png().ok()).ok_or_else(wrong)
}

fn jpeg(data: &[u8]) -> Option<tiny_skia::Pixmap> {
    use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};

    let side = MAX_IMAGE_SIDE as usize;
    let options = DecoderOptions::default()
        .set_max_width(side)
        .set_max_height(side)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), options);
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    // Opaque, so the colours need no multiplying by the alpha.
    let size = tiny_skia::IntSize::from_wh(info.width.into(), info.height.into())?;
    let full = tiny_skia::Pixmap::from_vec(pixels, size)?;
    let zoom = (LOGO_SIDE / f32::from(info.width.max(info.height))).min(1.0);
    let mut small = tiny_skia::Pixmap::new(
        (f32::from(info.width) * zoom).ceil() as u32,
        (f32::from(info.height) * zoom).ceil() as u32,
    )?;
    let paint = tiny_skia::PixmapPaint::default();
    let zoom = tiny_skia::Transform::from_scale(zoom, zoom);
    small.draw_pixmap(0, 0, full.as_ref(), &paint, zoom, None);
    Some(small)
}

/// Drawn by the renderer of the dashboard pictures, which reads no file and no address.
fn svg(data: &[u8]) -> Option<tiny_skia::Pixmap> {
    let text = std::str::from_utf8(data)
        .ok()?
        .trim_start_matches('\u{FEFF}')
        .trim_start();
    // Entities can grow a small file without end.
    if !text.starts_with('<') || text.contains("<!ENTITY") {
        return None;
    }
    let tree = crate::ui::parse_svg(text).ok()?;
    let size = tree.size();
    let zoom = (LOGO_SIDE / size.width().max(size.height())).min(1.0);
    let width = (size.width() * zoom).ceil() as u32;
    let mut map = tiny_skia::Pixmap::new(width, (size.height() * zoom).ceil() as u32)?;
    let zoom = tiny_skia::Transform::from_scale(zoom, zoom);
    resvg::render(&tree, zoom, &mut map.as_mut());
    Some(map)
}

/// `to_png` away from the threads that answer requests.
async fn converted(data: Vec<u8>) -> Result<Vec<u8>, Error> {
    tokio::task::spawn_blocking(move || to_png(data))
        .await
        .map_err(|_| bad(WRONG_IMAGE))?
}

/// Stores an uploaded logo and returns the address to keep in the settings.
async fn keep(pool: &PgPool, org_id: i64, name: &str, address: String) -> Result<String, Error> {
    // The type a data address declares is not read, the bytes say what it is.
    let upload = address
        .strip_prefix("data:image/")
        .and_then(|rest| rest.split_once(";base64,"));
    if let Some((_, packed)) = upload {
        let data = STANDARD
            .decode(packed)
            .map_err(|_| bad("The logo is not valid base64"))?;
        let data = converted(data).await?;
        sqlx::query(
            "INSERT INTO report_image (org_id, name, data) VALUES ($1, $2, $3)
             ON CONFLICT (org_id, name) DO UPDATE SET data = excluded.data",
        )
        .bind(org_id)
        .bind(name)
        .bind(data)
        .execute(pool)
        .await?;
        return Ok(format!("{OWN}{name}"));
    }
    if address.strip_prefix(OWN) == Some(name) {
        return Ok(address);
    }
    if !(address.is_empty() || (web(&address) && address.len() <= 2000)) {
        return Err(bad(
            "Upload a logo file, or give an address that starts with https:// or http://",
        ));
    }
    sqlx::query("DELETE FROM report_image WHERE org_id = $1 AND name = $2")
        .bind(org_id)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(address)
}

async fn stored_image(pool: &PgPool, org_id: i64, name: &str) -> Result<Option<Vec<u8>>, Error> {
    let found = sqlx::query_scalar("SELECT data FROM report_image WHERE org_id = $1 AND name = $2")
        .bind(org_id)
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(found)
}

async fn fetch(address: &str) -> Result<Vec<u8>, String> {
    let client = crate::data::http::guarded_client(address).await?;
    let request = client.get(address).timeout(Duration::from_secs(10));
    let mut answer = request.send_cleaned().await.map_err(|_| "no answer")?;
    if !answer.status().is_success() {
        return Err(format!("answered {}", answer.status()));
    }
    let mut data = Vec::new();
    while let Some(chunk) = answer.chunk().await.map_err(|_| "cut off")? {
        data.extend_from_slice(&chunk);
        if data.len() > MAX_IMAGE {
            return Err("too large".into());
        }
    }
    Ok(data)
}

/// The PNG behind a logo setting. A logo that cannot be had is left out, the report still goes.
pub(super) async fn logo(pool: &PgPool, org_id: i64, address: &str) -> Result<Option<Vec<u8>>, Error> {
    if let Some(name) = address.strip_prefix(OWN) {
        return stored_image(pool, org_id, name).await;
    }
    if address.is_empty() {
        return Ok(None);
    }
    let data = match fetch(address).await {
        Ok(data) => converted(data).await.ok(),
        Err(_) => None,
    };
    if data.is_none() {
        tracing::warn!("a report logo could not be fetched as a picture");
    }
    Ok(data)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Adds the footer to the plain text, and returns the page of the mail when there is a logo or a
/// link to show. The page refers to the logo as `cid:alert`, the one picture a mail carries.
pub(super) fn mail_page(branding: &Branding, body: &mut String, logo: bool) -> String {
    let mode = branding.email_footer_mode.as_str();
    let link = if mode == "sent-by" {
        branding.email_footer_link.as_str()
    } else {
        ""
    };
    let text = match mode {
        "none" => "",
        "sent-by" if !branding.email_footer_text.is_empty() => &branding.email_footer_text,
        _ => "Sent by Zenith",
    };
    let message = body.clone();
    for line in [text, link] {
        if !line.is_empty() {
            *body += &format!("\n{line}");
        }
    }
    if !logo && link.is_empty() {
        return String::new();
    }
    let mut page = String::new();
    if logo {
        page += r#"<p><img src="cid:alert" alt="" height="40"></p>"#;
    }
    page += &format!(r#"<div style="white-space: pre-wrap">{}</div>"#, escape(&message));
    if link.is_empty() {
        page += &format!("<p>{}</p>", escape(text));
    } else {
        page += &format!(r#"<p><a href="{}">{}</a></p>"#, escape(link), escape(text));
    }
    page
}

pub(super) async fn stored(pool: &PgPool, org_id: i64) -> Result<Settings, Error> {
    let found: Option<sqlx::types::Json<Settings>> =
        sqlx::query_scalar("SELECT settings FROM report_setting WHERE org_id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await?;
    Ok(found.map(|found| found.0).unwrap_or_default())
}

pub(crate) async fn settings(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let mut settings = json!(stored(&pool, me.org_id).await?);
    let by: Option<i64> = sqlx::query_scalar("SELECT updated_by FROM report_setting WHERE org_id = $1")
        .bind(me.org_id)
        .fetch_optional(&pool)
        .await?;
    // An org has one set of them, so its own number names it.
    settings["id"] = json!(me.org_id);
    settings["orgId"] = json!(me.org_id);
    settings["userId"] = json!(by.unwrap_or(0));
    Ok(Json(settings))
}

pub(crate) async fn set_settings(
    me: Session,
    State(pool): State<PgPool>,
    Json(mut new): Json<Settings>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    check(&new)?;
    let branding = &mut new.branding;
    for (name, address) in [
        ("report-logo", &mut branding.report_logo_url),
        ("email-logo", &mut branding.email_logo_url),
    ] {
        *address = keep(&pool, me.org_id, name, std::mem::take(address)).await?;
    }
    sqlx::query(
        "INSERT INTO report_setting (org_id, settings, updated_by) VALUES ($1, $2, $3)
         ON CONFLICT (org_id) DO UPDATE SET settings = excluded.settings, updated_by = excluded.updated_by",
    )
    .bind(me.org_id)
    .bind(sqlx::types::Json(&new))
    .bind(me.account_id)
    .execute(&pool)
    .await?;
    Ok(Json(json!({ "message": "Report settings saved" })))
}

pub(crate) async fn image(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Response, Error> {
    me.require_org_admin()?;
    let data = stored_image(&pool, me.org_id, &name)
        .await?
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Image not found"))?;
    let headers = [
        (header::CONTENT_TYPE, "image/png"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((headers, data).into_response())
}
