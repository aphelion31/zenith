//! Text that needs more than one glyph per character: right to left and joined scripts, and
//! whatever the built-in fonts lack. Lines are reordered, shaped and written with fonts that draw
//! the outlines of the used glyphs only, so any TrueType or CFF file can be used. Each line also
//! carries its characters in their written order, for copying and searching.
//! Dependencies: harfrust, skrifa, unicode-bidi. Main: Shaped. Side effects: None.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
};

use harfrust::{Buffer, Direction, Font, ShapeOptions, ShaperFont};
use skrifa::{
    FontRef, GlyphId, MetadataProvider as _,
    instance::{LocationRef, Size},
    outline::{DrawSettings, OutlinePen},
};
use unicode_bidi::BidiInfo;

/// The glyphs one font can name, as its codes are one byte.
const CODES: usize = 256;

struct Face {
    outlines: FontRef<'static>,
    shaper: Font,
    /// Font units in one em.
    units: f32,
}

/// Where a glyph goes, in thousandths of the text size.
struct Placed {
    code: usize,
    advance: f32,
    x: f32,
    y: f32,
}

#[derive(Default)]
pub(super) struct Shaped {
    faces: Vec<Face>,
    /// Face, glyph and the characters it stands for.
    codes: Vec<(usize, u16, String)>,
    known: HashMap<(usize, u16, String), usize>,
}

/// Characters that are drawn with the one before them.
fn joins(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36F}' | '\u{200C}' | '\u{200D}' | '\u{20E3}' | '\u{FE00}'..='\u{FE0F}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{E0020}'..='\u{E007F}')
}

/// Scripts that are written right to left, or join or reorder their letters.
pub(super) fn complex(c: char) -> bool {
    matches!(c,
        '\u{590}'..='\u{8FF}'
        | '\u{900}'..='\u{DFF}'
        | '\u{E00}'..='\u{FFF}'
        | '\u{1000}'..='\u{109F}'
        | '\u{1100}'..='\u{11FF}'
        | '\u{1780}'..='\u{17FF}'
        | '\u{200C}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{FB1D}'..='\u{FDFF}'
        | '\u{FE70}'..='\u{FEFF}'
        | '\u{10800}'..='\u{10FFF}'
        | '\u{1E800}'..='\u{1EFFF}')
        || joins(c)
}

fn utf16(text: &str) -> String {
    text.encode_utf16().map(|unit| format!("{unit:04X}")).collect()
}

impl Shaped {
    /// `files` in the order they are asked for a character. Collections add each of their fonts.
    pub(super) fn new(files: &[&'static [u8]]) -> Self {
        let mut faces = Vec::new();
        for &data in files {
            for index in 0.. {
                let (Ok(outlines), Some(shaper)) = (FontRef::from_index(data, index), Font::new(data, index)) else {
                    break;
                };
                let units = f32::from(outlines.metrics(Size::unscaled(), LocationRef::default()).units_per_em);
                faces.push(Face {
                    outlines,
                    shaper,
                    units,
                });
            }
        }
        Self {
            faces,
            ..Self::default()
        }
    }

    pub(super) fn has(&self, c: char) -> bool {
        self.faces.iter().any(|face| face.outlines.charmap().map(c).is_some())
    }

    /// The face for a character. Marks and punctuation stay with the face before, so that a word
    /// is shaped as one.
    fn face(&self, c: char, before: Option<usize>) -> usize {
        let has = |n: usize| self.faces[n].outlines.charmap().map(c).is_some();
        match before {
            Some(n) if joins(c) => n,
            Some(n) if !c.is_alphanumeric() && has(n) => n,
            _ => (0..self.faces.len()).find(|&n| has(n)).unwrap_or(0),
        }
    }

    fn code(&mut self, face: usize, glyph: u16, text: &str) -> usize {
        let key = (face, glyph, text.to_owned());
        if let Some(&code) = self.known.get(&key) {
            return code;
        }
        self.codes.push(key.clone());
        self.known.insert(key, self.codes.len() - 1);
        self.codes.len() - 1
    }

    fn width(&self, code: usize) -> f32 {
        let (face, glyph, _) = &self.codes[code];
        let face = &self.faces[*face];
        let metrics = face.outlines.glyph_metrics(Size::unscaled(), LocationRef::default());
        metrics.advance_width(GlyphId::from(*glyph)).unwrap_or_default() * 1000.0 / face.units
    }

    /// The glyphs of a line from left to right.
    fn glyphs(&mut self, line: &str) -> Vec<Placed> {
        let mut out = Vec::new();
        if self.faces.is_empty() {
            return out;
        }
        let bidi = BidiInfo::new(line, None);
        for paragraph in &bidi.paragraphs {
            let (levels, runs) = bidi.visual_runs(paragraph, paragraph.range.clone());
            for run in runs {
                let right = levels[run.start].is_rtl();
                // One run of the reading order, cut where another font is needed.
                let mut parts: Vec<(usize, String)> = Vec::new();
                for c in line[run].chars() {
                    let c = if c.is_control() { ' ' } else { c };
                    let before = parts.last().map(|part| part.0);
                    let face = self.face(c, before);
                    match parts.last_mut() {
                        Some(part) if part.0 == face => part.1.push(c),
                        _ => parts.push((face, c.to_string())),
                    }
                }
                if right {
                    parts.reverse();
                }
                for (face, text) in parts {
                    self.shape(face, &text, right, &mut out);
                }
            }
        }
        out
    }

    fn shape(&mut self, n: usize, text: &str, right: bool, out: &mut Vec<Placed>) {
        let mut buffer = Buffer::new();
        buffer.push_str(text);
        buffer.set_direction(if right {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        buffer.guess_segment_properties();
        let shaper = ShaperFont::new(&self.faces[n].shaper);
        if harfrust::shape(&shaper, &mut buffer, ShapeOptions::new()).is_err() {
            return;
        }
        let glyphs: Vec<_> = buffer
            .glyph_infos()
            .iter()
            .zip(buffer.glyph_positions())
            .map(|(info, at)| (info.glyph_id, info.cluster as usize, *at))
            .collect();
        let mut starts: Vec<usize> = glyphs.iter().map(|g| g.1).collect();
        starts.sort_unstable();
        starts.dedup();
        let scale = 1000.0 / self.faces[n].units;
        let mut said = None;
        for (glyph, cluster, at) in glyphs {
            // The first glyph of a cluster stands for its characters.
            let characters = if said == Some(cluster) {
                "\u{200B}"
            } else {
                let end = starts.iter().find(|&&s| s > cluster).copied().unwrap_or(text.len());
                text.get(cluster..end).unwrap_or_default()
            };
            said = Some(cluster);
            let code = self.code(n, u16::try_from(glyph).unwrap_or(0), characters);
            out.push(Placed {
                code,
                advance: at.x_advance as f32 * scale,
                x: at.x_offset as f32 * scale,
                y: at.y_offset as f32 * scale,
            });
        }
    }

    /// The operators that write `line` at `size`, at most `room` points wide.
    pub(super) fn show(&mut self, line: &str, size: u8, room: f32) -> String {
        let room = room * 1000.0 / f32::from(size);
        let ends: Vec<usize> = line.char_indices().map(|(at, c)| at + c.len_utf8()).collect();
        let wide = |glyphs: &[Placed]| glyphs.iter().map(|g| g.advance).sum::<f32>();
        let mut glyphs = self.glyphs(line);
        let mut kept = line;
        if wide(&glyphs) > room {
            // The longest start of the line that fits, by halving.
            let (mut fits, mut over) = (0, ends.len());
            while over - fits > 1 {
                let middle = fits.midpoint(over);
                if wide(&self.glyphs(&line[..ends[middle - 1]])) > room {
                    over = middle;
                } else {
                    fits = middle;
                }
            }
            kept = if fits == 0 { "" } else { &line[..ends[fits - 1]] };
            glyphs = self.glyphs(kept);
        }
        if glyphs.is_empty() {
            return String::new();
        }
        let mut out = format!("/Span << /ActualText <FEFF{}> >> BDC", utf16(kept));
        let mut font = None;
        let mut rise = 0.0;
        for glyph in glyphs {
            let (n, code) = (glyph.code / CODES, glyph.code % CODES);
            if font != Some(n) {
                let _ = write!(out, " /T{n} {size} Tf");
                font = Some(n);
            }
            let up = glyph.y * f32::from(size) / 1000.0;
            if (up - rise).abs() > 0.001 {
                let _ = write!(out, " {up:.2} Ts");
                rise = up;
            }
            // A positive number in the list moves back to the left.
            let before = -glyph.x;
            let after = self.width(glyph.code) + glyph.x - glyph.advance;
            let _ = write!(out, " [{before:.0} <{code:02X}> {after:.0}] TJ");
        }
        if rise != 0.0 {
            out += " 0 Ts";
        }
        out + " EMC"
    }

    /// Adds the fonts for what was written and returns their entries for the font resources.
    pub(super) fn finish(&self, objects: &mut Vec<Vec<u8>>) -> String {
        let mut entries = String::new();
        let mut procs: BTreeMap<(usize, u16), usize> = BTreeMap::new();
        for (n, codes) in self.codes.chunks(CODES).enumerate() {
            let (mut names, mut links, mut widths, mut map) =
                (String::new(), String::new(), String::new(), String::new());
            for (code, (face, glyph, characters)) in codes.iter().enumerate() {
                let width = self.width(n * CODES + code).round();
                let object = *procs.entry((*face, *glyph)).or_insert_with(|| {
                    let content = self.outline(*face, *glyph, width);
                    super::text::stream(objects, "", content.as_bytes(), "")
                });
                let _ = write!(names, "/c{code} ");
                let _ = write!(links, "/c{code} {object} 0 R ");
                let _ = write!(widths, "{width} ");
                let _ = writeln!(map, "<{code:02X}> <{}>", utf16(characters));
            }
            let lines: Vec<&str> = map.lines().collect();
            let blocks: String = lines
                .chunks(100)
                .map(|block| format!("{} beginbfchar\n{}\nendbfchar\n", block.len(), block.join("\n")))
                .collect();
            let map = format!(
                "/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
                 /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def \
                 /CMapName /Adobe-Identity-UCS def /CMapType 2 def\n1 begincodespacerange <00> <FF> \
                 endcodespacerange\n{blocks}endcmap CMapName currentdict /CMap defineresource pop end end"
            );
            let map = super::text::stream(objects, "", map.as_bytes(), "");
            objects.push(
                format!(
                    "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 0 0] /FontMatrix [0.001 0 0 0.001 0 0] \
                     /CharProcs << {links}>> /Encoding << /Type /Encoding /Differences [0 {names}] >> \
                     /FirstChar 0 /LastChar {} /Widths [{widths}] /Resources << >> /ToUnicode {map} 0 R >>",
                    codes.len() - 1
                )
                .into_bytes(),
            );
            let _ = write!(entries, "/T{n} {} 0 R ", objects.len());
        }
        entries
    }

    /// The drawing of one glyph in thousandths of the text size.
    fn outline(&self, face: usize, glyph: u16, width: f32) -> String {
        let face = &self.faces[face];
        let mut pen = Pen {
            scale: 1000.0 / face.units,
            path: String::new(),
            at: (0.0, 0.0),
        };
        if let Some(found) = face.outlines.outline_glyphs().get(GlyphId::from(glyph)) {
            let settings = DrawSettings::unhinted(Size::unscaled(), LocationRef::default());
            if found.draw(settings, &mut pen).is_err() {
                pen.path.clear();
            }
        }
        if !pen.path.is_empty() {
            pen.path += "f\n";
        }
        // The box is generous, readers only use it to know what to repaint.
        format!("{width} 0 -1000 -1000 3000 2000 d1\n{}", pen.path)
    }
}

struct Pen {
    scale: f32,
    path: String,
    at: (f32, f32),
}

impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.at = (x, y);
        let _ = writeln!(self.path, "{:.0} {:.0} m", x * self.scale, y * self.scale);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.at = (x, y);
        let _ = writeln!(self.path, "{:.0} {:.0} l", x * self.scale, y * self.scale);
    }

    /// PDF has cubic curves only, which draw a quadratic one exactly.
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (from_x, from_y) = self.at;
        let toward = |from: f32, control: f32| from + (control - from) * 2.0 / 3.0;
        self.curve_to(
            toward(from_x, cx),
            toward(from_y, cy),
            toward(x, cx),
            toward(y, cy),
            x,
            y,
        );
    }

    fn curve_to(&mut self, ax: f32, ay: f32, bx: f32, by: f32, x: f32, y: f32) {
        self.at = (x, y);
        let s = self.scale;
        let _ = writeln!(
            self.path,
            "{:.0} {:.0} {:.0} {:.0} {:.0} {:.0} c",
            ax * s,
            ay * s,
            bx * s,
            by * s,
            x * s,
            y * s
        );
    }

    fn close(&mut self) {
        self.path += "h\n";
    }
}

#[cfg(test)]
mod tests {
    use super::{super::text::shown, *};

    fn written(files: &[&'static [u8]], line: &str, room: f32) -> (String, String) {
        let mut shaped = Shaped::new(files);
        let text = shaped.show(line, 10, room);
        let mut objects = Vec::new();
        let entries = shaped.finish(&mut objects);
        assert!(entries.starts_with("/T0 "), "{entries}");
        let fonts: Vec<String> = objects
            .iter()
            .map(|o| String::from_utf8_lossy(o).into_owned())
            .collect();
        (text, fonts.join("\n"))
    }

    #[test]
    fn joined_right_to_left_letters_are_shaped_and_read_back_in_order() {
        let line = "مرحبا بكم";
        let (text, fonts) = written(&[crate::fonts::sans()], line, 500.0);
        assert_eq!(shown(&format!("BT\n{text}\nET")).trim(), line);
        // The first glyph on the left is the last letter of the line.
        let first = &fonts[fonts.find("beginbfchar\n<00> <").unwrap() + 18..];
        assert!(first.starts_with("0645>"), "{}", &first[..20]);
        assert!(
            fonts.contains("/Subtype /Type3") && fonts.contains(" c\n"),
            "no outlines"
        );
        // A letter in the middle of a word does not take its form on its own.
        let font = FontRef::new(crate::fonts::sans()).unwrap();
        let alone = font.charmap().map('ح').unwrap().to_u32() as u16;
        let mut shaped = Shaped::new(&[crate::fonts::sans()]);
        shaped.glyphs(line);
        assert!(shaped.codes.iter().any(|c| c.2 == "ح" && c.1 != alone));
    }

    #[test]
    fn a_character_of_a_later_font_is_drawn_with_it_and_long_lines_are_cut() {
        let files = [crate::fonts::sans(), crate::fonts::japanese()];
        let (text, _) = written(&files, "a 日本語", 500.0);
        assert_eq!(shown(&format!("BT\n{text}\nET")).trim(), "a 日本語");
        let (text, _) = written(&files, "日本語日本語", 30.0);
        assert_eq!(shown(&format!("BT\n{text}\nET")).trim(), "日本語");
        assert_eq!(Shaped::new(&files).show("", 10, 100.0), "");
        assert_eq!(Shaped::new(&[]).show("a", 10, 100.0), "");
    }
}
