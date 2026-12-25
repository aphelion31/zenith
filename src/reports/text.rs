//! Text in a PDF. What the built-in fonts of every reader can write stays in them when a font was
//! chosen. Everything else is drawn with the fonts of the binary, of which only the used shapes go
//! into the file, with a map back to the characters so that it can be copied. Lines that need
//! shaping, or fonts of the fonts folder, go through `shaped`.
//! Dependencies: skrifa, fonts, shaped. Main functions: Embedded. Side effects: None.

use std::{collections::BTreeMap, io::Write as _};

use flate2::{Compression, write::ZlibEncoder};
use skrifa::{
    FontRef, GlyphId, MetadataProvider as _, Tag,
    instance::{LocationRef, Size},
};

use super::shaped::{Shaped, complex};

/// The names the two embedded fonts have in the page resources.
const NAMES: [&str; 2] = ["F", "G"];
const BASES: [&str; 2] = ["ZNTHAA+DejaVuSans", "ZNTHAB+MPLUS1p"];

struct Face {
    font: FontRef<'static>,
    /// Glyphs written so far, with the character each stands for.
    used: BTreeMap<u16, char>,
}

impl Face {
    fn glyph(&self, c: char) -> Option<u16> {
        let glyph = self.font.charmap().map(c)?;
        u16::try_from(glyph.to_u32()).ok().filter(|glyph| *glyph != 0)
    }

    fn units(&self) -> f32 {
        f32::from(self.font.metrics(Size::unscaled(), LocationRef::default()).units_per_em)
    }

    /// The width of a glyph in thousandths of the text size.
    fn width(&self, glyph: u16) -> f32 {
        let metrics = self.font.glyph_metrics(Size::unscaled(), LocationRef::default());
        metrics.advance_width(GlyphId::from(glyph)).unwrap_or_default() * 1000.0 / self.units()
    }
}

pub(super) struct Embedded {
    faces: Vec<Face>,
    shaped: Shaped,
}

impl Embedded {
    pub(super) fn new() -> Self {
        let faces = [crate::fonts::sans(), crate::fonts::japanese()]
            .into_iter()
            .filter_map(|data| FontRef::new(data).ok())
            .map(|font| Face {
                font,
                used: BTreeMap::new(),
            })
            .collect();
        let mut files = vec![crate::fonts::sans(), crate::fonts::japanese()];
        files.extend(crate::fonts::extra());
        Self {
            faces,
            shaped: Shaped::new(&files),
        }
    }

    /// Whether a line cannot be written one glyph per character with the built-in fonts.
    fn needs_shaping(&self, line: &str) -> bool {
        line.chars().any(|c| {
            complex(c) || !c.is_control() && self.faces.iter().all(|f| f.glyph(c).is_none()) && self.shaped.has(c)
        })
    }

    /// The font and glyph of a character. What neither font has shows as the replacement mark.
    fn glyph(&self, c: char) -> (usize, u16, char) {
        let c = if c.is_control() { ' ' } else { c };
        let find = |c: char| {
            self.faces
                .iter()
                .enumerate()
                .find_map(|(n, face)| Some((n, face.glyph(c)?, c)))
        };
        find(c).or_else(|| find('\u{FFFD}')).unwrap_or((0, 0, c))
    }

    /// The operators that write `line` at `size`, at most `room` points wide.
    pub(super) fn show(&mut self, line: &str, size: u8, room: f32) -> String {
        if self.needs_shaping(line) {
            return self.shaped.show(line, size, room);
        }
        let mut out = String::new();
        let mut run: Option<usize> = None;
        let mut taken = 0.0;
        for c in line.chars() {
            let (n, glyph, c) = self.glyph(c);
            let Some(face) = self.faces.get_mut(n) else { break };
            taken += face.width(glyph) * f32::from(size) / 1000.0;
            if taken > room {
                break;
            }
            face.used.entry(glyph).or_insert(c);
            if run != Some(n) {
                if run.is_some() {
                    out += "> Tj ";
                }
                out += &format!("/{} {size} Tf <", NAMES[n]);
                run = Some(n);
            }
            out += &format!("{glyph:04X}");
        }
        if run.is_some() {
            out += "> Tj";
        }
        out
    }

    /// Writes the fonts that were used into the two objects reserved for them, `at` and `at + 1`,
    /// and returns the resource entries of the further ones.
    pub(super) fn finish(&self, objects: &mut Vec<Vec<u8>>, at: usize) -> String {
        for (n, face) in self.faces.iter().enumerate() {
            if face.used.is_empty() {
                continue;
            }
            let file = subset(&face.font, face.used.keys().copied());
            let file = stream(
                objects,
                &format!("/Length1 {}", file.len()),
                &packed(&file),
                "/FlateDecode",
            );
            let metrics = face.font.metrics(Size::unscaled(), LocationRef::default());
            let scale = |v: f32| (v * 1000.0 / face.units()).round();
            let [left, bottom, right, top] = metrics.bounds.map_or([0.0, -200.0, 1000.0, 900.0], |b| {
                [b.x_min, b.y_min, b.x_max, b.y_max].map(scale)
            });
            let name = BASES[n];
            objects.push(
                format!(
                    "<< /Type /FontDescriptor /FontName /{name} /Flags 4 /FontBBox [{left} {bottom} {right} {top}] \
                     /ItalicAngle 0 /Ascent {} /Descent {} /CapHeight {} /StemV 80 /FontFile2 {file} 0 R >>",
                    scale(metrics.ascent),
                    scale(metrics.descent),
                    scale(metrics.ascent),
                )
                .into_bytes(),
            );
            let descriptor = objects.len();
            let widths: String = face
                .used
                .keys()
                .map(|&glyph| format!("{glyph} [{}] ", face.width(glyph).round()))
                .collect();
            objects.push(
                format!(
                    "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{name} /CIDSystemInfo << /Registry (Adobe) \
                     /Ordering (Identity) /Supplement 0 >> /FontDescriptor {descriptor} 0 R /CIDToGIDMap /Identity \
                     /W [{widths}] >>"
                )
                .into_bytes(),
            );
            let descendant = objects.len();
            let map = stream(objects, "", to_unicode(n, &face.used).as_bytes(), "");
            objects[at - 1 + n] = format!(
                "<< /Type /Font /Subtype /Type0 /BaseFont /{name} /Encoding /Identity-H \
                 /DescendantFonts [{descendant} 0 R] /ToUnicode {map} 0 R >>"
            )
            .into_bytes();
        }
        self.shaped.finish(objects)
    }
}

/// Adds a stream object and returns its number.
pub(super) fn stream(objects: &mut Vec<Vec<u8>>, extra: &str, data: &[u8], filter: &str) -> usize {
    let filter = if filter.is_empty() {
        String::new()
    } else {
        format!("/Filter {filter} ")
    };
    let mut object = format!("<< /Length {} {filter}{extra} >>\nstream\n", data.len()).into_bytes();
    object.extend(data);
    object.extend(b"\nendstream");
    objects.push(object);
    objects.len()
}

fn packed(data: &[u8]) -> Vec<u8> {
    let mut packed = ZlibEncoder::new(Vec::new(), Compression::default());
    // Writing into memory does not fail.
    let _ = packed.write_all(data);
    packed.finish().unwrap_or_default()
}

/// The CMap a reader uses to copy and search the text.
fn to_unicode(face: usize, used: &BTreeMap<u16, char>) -> String {
    let mut map = format!(
        "% face {face}\n/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def \
         /CMapName /Adobe-Identity-UCS def /CMapType 2 def\n1 begincodespacerange <0000> <FFFF> endcodespacerange\n"
    );
    let all: Vec<_> = used.iter().collect();
    for block in all.chunks(100) {
        map += &format!("{} beginbfchar\n", block.len());
        for (glyph, c) in block {
            let units: String = c.encode_utf16(&mut [0; 2]).iter().map(|u| format!("{u:04X}")).collect();
            map += &format!("<{glyph:04X}> <{units}>\n");
        }
        map += "endbfchar\n";
    }
    map + "endcmap CMapName currentdict /CMap defineresource pop end end"
}

fn number(data: &[u8], at: usize, bytes: usize) -> usize {
    data.get(at..at + bytes)
        .unwrap_or_default()
        .iter()
        .fold(0, |n, byte| n << 8 | usize::from(*byte))
}

/// The TrueType file with the outlines of the used glyphs only. Glyph numbers stay as they are,
/// so the text needs no new numbering, and the empty entries pack to almost nothing.
fn subset(font: &FontRef, used: impl Iterator<Item = u16>) -> Vec<u8> {
    let table = |tag: &[u8; 4]| font.table_data(Tag::new(tag)).map(|data| data.as_bytes());
    let (Some(head), Some(maxp), Some(loca), Some(glyf)) =
        (table(b"head"), table(b"maxp"), table(b"loca"), table(b"glyf"))
    else {
        return Vec::new();
    };
    let count = number(maxp, 4, 2);
    let long = number(head, 50, 2) == 1;
    let outline = |glyph: usize| {
        let (start, end) = if long {
            (number(loca, glyph * 4, 4), number(loca, glyph * 4 + 4, 4))
        } else {
            (number(loca, glyph * 2, 2) * 2, number(loca, glyph * 2 + 2, 2) * 2)
        };
        glyf.get(start..end).unwrap_or_default()
    };
    let mut wanted = vec![false; count];
    let mut next: Vec<usize> = std::iter::once(0).chain(used.map(usize::from)).collect();
    while let Some(glyph) = next.pop() {
        if wanted.get(glyph) != Some(&false) {
            continue;
        }
        wanted[glyph] = true;
        let data = outline(glyph);
        // A negative number of contours marks a glyph built from others.
        if data.first().is_none_or(|first| first & 0x80 == 0) {
            continue;
        }
        let mut at = 10;
        loop {
            let flags = number(data, at, 2);
            next.push(number(data, at + 2, 2));
            at += 4 + if flags & 0x1 != 0 { 4 } else { 2 };
            // A scale of one, two or four numbers may follow.
            at += if flags & 0x8 != 0 {
                2
            } else if flags & 0x40 != 0 {
                4
            } else if flags & 0x80 != 0 {
                8
            } else {
                0
            };
            if flags & 0x20 == 0 || at >= data.len() {
                break;
            }
        }
    }
    let mut new_glyf = Vec::new();
    let mut new_loca = Vec::new();
    for (glyph, wanted) in wanted.iter().enumerate() {
        new_loca.extend((new_glyf.len() as u32).to_be_bytes());
        if *wanted {
            new_glyf.extend_from_slice(outline(glyph));
            new_glyf.resize(new_glyf.len().next_multiple_of(4), 0);
        }
    }
    new_loca.extend((new_glyf.len() as u32).to_be_bytes());
    let mut head = head.to_vec();
    if let Some(format) = head.get_mut(50..52) {
        format.copy_from_slice(&[0, 1]);
    }
    // In the order of their names, as the format asks.
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    for tag in [
        b"cvt ", b"fpgm", b"glyf", b"head", b"hhea", b"hmtx", b"loca", b"maxp", b"prep",
    ] {
        let data = match tag {
            b"glyf" => std::mem::take(&mut new_glyf),
            b"loca" => std::mem::take(&mut new_loca),
            b"head" => std::mem::take(&mut head),
            _ => match table(tag) {
                Some(data) => data.to_vec(),
                None => continue,
            },
        };
        tables.push((*tag, data));
    }
    let n = tables.len() as u16;
    let power = 1u16 << n.ilog2();
    let mut out = 0x0001_0000u32.to_be_bytes().to_vec();
    for field in [n, power * 16, n.ilog2() as u16, (n - power) * 16] {
        out.extend(field.to_be_bytes());
    }
    let mut offset = 12 + tables.len() * 16;
    for (tag, data) in &tables {
        out.extend(tag);
        // Readers do not check the sums.
        out.extend(0u32.to_be_bytes());
        out.extend((offset as u32).to_be_bytes());
        out.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in tables {
        out.extend(&data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

/// The character in the encoding of the built-in fonts.
fn win_ansi(c: char) -> Option<u8> {
    match c {
        ' '..='~' | '\u{A0}'..='\u{FF}' => u8::try_from(u32::from(c)).ok(),
        '€' => Some(0x80),
        '…' => Some(0x85),
        '‘' => Some(0x91),
        '’' => Some(0x92),
        '“' => Some(0x93),
        '”' => Some(0x94),
        '•' => Some(0x95),
        '–' => Some(0x96),
        '—' => Some(0x97),
        '™' => Some(0x99),
        _ => None,
    }
}

/// The operator that writes `line` in a built-in font, at most `wide` characters, `None` when such
/// a font cannot write all of it.
pub(super) fn built_in(line: &str, wide: usize) -> Option<String> {
    let mut text = String::new();
    for c in line.chars().take(wide) {
        match win_ansi(c)? {
            byte @ (b'(' | b')' | b'\\') => text.extend(['\\', char::from(byte)]),
            byte @ b' '..=b'~' => text.push(char::from(byte)),
            byte => text += &format!("\\{byte:03o}"),
        }
    }
    Some(format!("({text}) Tj"))
}

/// What a reader copies out of the embedded text of a PDF, one written line per line.
#[cfg(test)]
pub(super) fn shown(pdf: &str) -> String {
    let mut maps = [BTreeMap::new(), BTreeMap::new()];
    for block in pdf.split("% face ").skip(1) {
        let face = usize::from(block.starts_with('1'));
        let block = block.split("endcmap").next().unwrap_or_default();
        for line in block.lines() {
            let hex = |part: &str| u32::from_str_radix(part.trim_matches(['<', '>']), 16).ok();
            if let Some((glyph, c)) = line.split_once(' ')
                && line.starts_with('<')
                && let (Some(glyph), Some(c)) = (hex(glyph), hex(c).and_then(char::from_u32))
            {
                maps[face].insert(glyph, c);
            }
        }
    }
    let mut out = String::new();
    let mut face = 0;
    let tokens: Vec<&str> = pdf.split_ascii_whitespace().collect();
    for (i, token) in tokens.iter().enumerate() {
        let next = tokens.get(i + 1).copied();
        match *token {
            "/F" => face = 0,
            "/G" => face = 1,
            "T*" | "BT" => out.push('\n'),
            // A shaped line says its characters as a whole.
            "/ActualText" => {
                let hex = next.unwrap_or_default().trim_matches(['<', '>']);
                let units = hex
                    .as_bytes()
                    .chunks(4)
                    .skip(1)
                    .filter_map(|unit| u16::from_str_radix(std::str::from_utf8(unit).ok()?, 16).ok());
                out.extend(char::decode_utf16(units).filter_map(Result::ok));
            }
            _ if token.starts_with('<') && next == Some("Tj") => {
                let glyphs = token.trim_matches(['<', '>']).as_bytes().chunks(4);
                for glyph in glyphs {
                    let glyph = std::str::from_utf8(glyph)
                        .ok()
                        .and_then(|g| u32::from_str_radix(g, 16).ok());
                    out.extend(glyph.and_then(|g| maps[face].get(&g)));
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use skrifa::outline::{DrawSettings, pen::PathElement};

    use super::*;

    fn outline(font: &FontRef, glyph: u16) -> Vec<PathElement> {
        let mut path = Vec::new();
        if let Some(found) = font.outline_glyphs().get(GlyphId::from(glyph)) {
            let settings = DrawSettings::unhinted(Size::unscaled(), LocationRef::default());
            assert!(found.draw(settings, &mut path).is_ok());
        }
        path
    }

    #[test]
    fn a_subset_keeps_the_shapes_of_what_was_written() {
        // é is built from other glyphs in DejaVu, which have to come along.
        for (data, written, left_out) in [(crate::fonts::sans(), 'é', 'Z'), (crate::fonts::japanese(), '日', '本')] {
            let font = FontRef::new(data).unwrap();
            let glyph = |c: char| u16::try_from(font.charmap().map(c).unwrap().to_u32()).unwrap();
            let file = subset(&font, [glyph(written)].into_iter());
            assert!(file.len() < data.len() / 2, "{}", file.len());
            let small = FontRef::new(&file).unwrap();
            let shape = outline(&font, glyph(written));
            assert!(!shape.is_empty() && outline(&small, glyph(written)) == shape);
            assert!(outline(&small, glyph(left_out)).is_empty());
        }
    }
}
