//! The PDF of a report, written by hand: drawn dashboards, the numbers as text, then the header
//! and footer of the org on every page. The numbers use the embedded fonts, header and footer the
//! chosen built-in font as far as it can write them.
//! Dependencies: flate2, tiny_skia. Main functions: pdf. Side effects: None.

use std::io::Write as _;

use axum::http::StatusCode;
use flate2::{Compression, write::ZlibEncoder};
use resvg::tiny_skia;

use super::{
    Table,
    branding::Settings,
    text::{Embedded, built_in},
};
use crate::error::Error;

const PAGE_LINES: usize = 60;

/// One dashboard of a report.
pub(super) struct Part {
    pub pictures: Vec<Vec<u8>>,
    pub tables: Vec<Table>,
    /// The variables the data was read with, to print.
    pub variables: Option<String>,
    /// The time range of the data, for the page header.
    pub range: String,
}

pub(super) struct Look<'a> {
    pub landscape: bool,
    pub settings: &'a Settings,
    /// A PNG shown at the top of each page.
    pub logo: Option<&'a [u8]>,
}

/// A picture as PDF takes it: width, height and the compressed RGB pixels, laid over `back`.
fn pixels(png: &[u8], back: [u8; 3]) -> Result<(u32, u32, Vec<u8>), Error> {
    let failed = || Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The PDF could not be drawn");
    let map = tiny_skia::Pixmap::decode_png(png).map_err(|_| failed())?;
    let mut packed = ZlibEncoder::new(Vec::new(), Compression::default());
    for pixel in map.data().as_chunks::<4>().0 {
        // The colours are already multiplied by the alpha.
        let clear = u16::from(255 - pixel[3]);
        let mixed = [0, 1, 2].map(|i| pixel[i].saturating_add((u16::from(back[i]) * clear / 255) as u8));
        packed.write_all(&mixed).map_err(|_| failed())?;
    }
    Ok((map.width(), map.height(), packed.finish().map_err(|_| failed())?))
}

fn rgb(color: [u8; 3]) -> String {
    let [r, g, b] = color.map(|c| f32::from(c) / 255.0);
    format!("{r:.3} {g:.3} {b:.3} rg")
}

/// Adds a picture and returns its object number with its size.
fn image(objects: &mut Vec<Vec<u8>>, png: &[u8], back: [u8; 3]) -> Result<(usize, f64, f64), Error> {
    let (w, h, data) = pixels(png, back)?;
    let mut object = format!(
        "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB \
         /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
        data.len()
    )
    .into_bytes();
    object.extend(data);
    object.extend(b"\nendstream");
    objects.push(object);
    Ok((objects.len(), f64::from(w), f64::from(h)))
}

struct Page {
    content: String,
    /// The pictures the content names, as resources.
    images: String,
    /// The part it belongs to.
    part: usize,
}

/// The parts one after the other: each dashboard drawn over as many pages as it needs, then its
/// numbers.
pub(super) fn pdf(title: &str, parts: &[Part], look: &Look) -> Result<Vec<u8>, Error> {
    let settings = look.settings;
    let (width, height) = if look.landscape { (842, 595) } else { (595, 842) };
    let dark = settings.pdf_theme == "dark";
    let (back, ink): ([u8; 3], [u8; 3]) = if dark {
        ([26, 27, 31], [235, 235, 238])
    } else {
        ([255, 255, 255], [0, 0, 0])
    };
    let family = match settings.footer_font_family.to_ascii_lowercase().as_str() {
        "times" => ["Times-Roman", "Times-Bold", "Times-Italic", "Times-BoldItalic"],
        "courier" => ["Courier", "Courier-Bold", "Courier-Oblique", "Courier-BoldOblique"],
        _ => [
            "Helvetica",
            "Helvetica-Bold",
            "Helvetica-Oblique",
            "Helvetica-BoldOblique",
        ],
    };
    // Objects: 1 catalog, 2 page list, 3 and 4 the embedded fonts, 5 to 8 those of the footer,
    // 9 the font resources of all pages, known only once everything is written.
    let mut objects: Vec<Vec<u8>> = vec![b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(), Vec::new()];
    objects.resize(4, b"null".to_vec());
    for font in family {
        let font = format!("<< /Type /Font /Subtype /Type1 /BaseFont /{font} /Encoding /WinAnsiEncoding >>");
        objects.push(font.into_bytes());
    }
    objects.push(Vec::new());
    let mut embedded = Embedded::new();
    let logo = match look.logo {
        Some(png) => Some(image(&mut objects, png, back)?),
        None => None,
    };
    let top = if logo.is_some() || settings.pdf_header_enabled {
        52.0
    } else {
        24.0
    };
    let bottom = if settings.footer_items.is_empty() { 24.0 } else { 40.0 };
    let usable = f64::from(height) - top - bottom;
    let per_page = if look.landscape { PAGE_LINES * 2 / 3 } else { PAGE_LINES };
    let per_page = per_page.min(((usable - 6.0) / 11.0) as usize);
    let inner = f64::from(width) - 48.0;
    let mut pages = Vec::new();
    for (n, part) in parts.iter().enumerate() {
        for png in &part.pictures {
            let (id, w, h) = image(&mut objects, png, back)?;
            // As wide as the page inside its margins. A tall one continues on the next page.
            let tall = inner * h / w;
            for slice in 0..(tall / usable).ceil() as usize {
                let y = f64::from(height) - top - tall + slice as f64 * usable;
                pages.push(Page {
                    content: format!(
                        "q 24 {bottom} {inner} {usable} re W n {inner} 0 0 {tall:.2} 24 {y:.2} cm /P Do Q"
                    ),
                    images: format!("/P {id} 0 R"),
                    part: n,
                });
            }
        }
        let mut lines = Vec::new();
        if n == 0 {
            lines.push(title.to_owned());
        }
        lines.extend(part.variables.clone());
        for table in part.tables.iter().filter(|table| table.in_pdf) {
            lines.extend([String::new(), table.title.clone(), table.head.join(" | ")]);
            lines.extend(table.rows.iter().map(|row| row.join(" | ")));
        }
        for lines in lines.chunks(per_page) {
            let text: String = lines
                .iter()
                .map(|line| format!("T* {}\n", embedded.show(line, 7, inner as f32 - 12.0)))
                .collect();
            let y = f64::from(height) - top - 6.0;
            pages.push(Page {
                content: format!("BT 11 TL {} 36 {y} Td\n{text}ET", rgb(ink)),
                images: String::new(),
                part: n,
            });
        }
    }
    let total = pages.len();
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let mut kids = Vec::new();
    for (number, page) in pages.into_iter().enumerate() {
        let mut content = String::new();
        if dark {
            content = format!("q {} 0 0 {width} {height} re f Q\n", rgb(back));
        }
        content += &page.content;
        let mut images = page.images;
        let mut x = 24.0;
        if let Some((id, w, h)) = logo {
            let shown = (20.0 * w / h).min(160.0);
            let tall = shown * h / w;
            let y = f64::from(height) - 44.0;
            content += &format!("\nq {shown:.2} 0 0 {tall:.2} 24 {y} cm /L Do Q");
            images += &format!(" /L {id} 0 R");
            x += shown + 10.0;
        }
        if settings.pdf_header_enabled {
            let mut header = title.to_owned();
            if settings.pdf_time_range_enabled {
                header = format!("{header}   {}", parts[page.part].range);
            }
            let room = f64::from(width) - 24.0 - x;
            let written = match built_in(&header, (room / 6.0) as usize) {
                Some(shown) => format!("/B 10 Tf {shown}"),
                None => embedded.show(&header, 10, room as f32),
            };
            content += &format!("\nBT {} {x:.2} {} Td {written} ET", rgb(ink), height - 36);
        }
        let slot = inner / settings.footer_items.len().max(1) as f64;
        for (i, item) in settings.footer_items.iter().enumerate() {
            let text = match item.kind.as_str() {
                "pageNumber" => format!("Page {} of {total}", number + 1),
                "date" => today.clone(),
                _ => item.value.clone(),
            };
            let font = match (item.font_weight == "bold", item.font_style == "italic") {
                (false, false) => "A",
                (true, false) => "B",
                (false, true) => "I",
                (true, true) => "J",
            };
            let size = item.size();
            let color = item.rgb().unwrap_or(ink);
            let written = match built_in(&text, (slot / (f64::from(size) * 0.6)) as usize) {
                Some(shown) => format!("/{font} {size} Tf {shown}"),
                None => embedded.show(&text, size, slot as f32 - 4.0),
            };
            content += &format!("\nBT {} {:.2} 20 Td {written} ET", rgb(color), 24.0 + i as f64 * slot);
        }
        let id = objects.len() + 1;
        kids.push(format!("{id} 0 R"));
        let head = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << \
             /Font 9 0 R /XObject << {images} >> >> \
             /Contents {} 0 R >>",
            id + 1
        );
        objects.push(head.into_bytes());
        let stream = format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len());
        objects.push(stream.into_bytes());
    }
    let further = embedded.finish(&mut objects, 3);
    objects[8] = format!("<< /F 3 0 R /G 4 0 R /A 5 0 R /B 6 0 R /I 7 0 R /J 8 0 R {further}>>").into_bytes();
    let count = kids.len();
    objects[1] = format!("<< /Type /Pages /Kids [{}] /Count {count} >>", kids.join(" ")).into_bytes();
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).into_bytes());
        out.extend(object);
        out.extend(b"\nendobj\n");
    }
    let start = out.len();
    let mut tail = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    tail.extend(offsets.iter().map(|offset| format!("{offset:010} 00000 n \n")));
    tail += &format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n",
        objects.len() + 1
    );
    out.extend(tail.into_bytes());
    Ok(out)
}
