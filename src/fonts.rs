//! The fonts for pictures and PDF files: those inside the binary, and those of the folder
//! `ZENITH_FONTS` for further scripts.
//! Dependencies: dejavu, flate2, the packed subset in fonts/. Main functions: sans, japanese,
//! extra. Side effects: reads the fonts folder once.

use std::{io::Read as _, path::Path, sync::LazyLock};

/// Most bytes and folders deep that are read from the fonts folder.
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DEPTH: u8 = 4;

/// Latin, Greek, Cyrillic, symbols and more.
pub fn sans() -> &'static [u8] {
    dejavu::sans::regular()
}

/// Kana and the characters of JIS X 0208 that `sans` lacks, empty if they cannot be unpacked.
pub fn japanese() -> &'static [u8] {
    static FONT: LazyLock<Vec<u8>> = LazyLock::new(|| {
        let mut font = Vec::new();
        let packed: &[u8] = include_bytes!("fonts/mplus1p-jp.ttf.z");
        match flate2::read::ZlibDecoder::new(packed).read_to_end(&mut font) {
            Ok(_) => font,
            Err(_) => Vec::new(),
        }
    });
    &FONT
}

/// The TTF, OTF and TTC files below `folder` in the order of their names. A folder that is not
/// there holds none.
fn read(folder: &Path, depth: u8, left: &mut u64, out: &mut Vec<Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let mut paths: Vec<_> = entries.filter_map(|entry| Some(entry.ok()?.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            if depth > 0 {
                read(&path, depth - 1, left, out);
            }
            continue;
        }
        let kind = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
        if !["ttf", "otf", "ttc"].iter().any(|k| kind.eq_ignore_ascii_case(k)) {
            continue;
        }
        let size = path.metadata().map_or(0, |m| m.len());
        if size > *left {
            tracing::warn!(path = %path.display(), "a font is left out, the folder holds too much");
            continue;
        }
        match std::fs::read(&path) {
            Ok(data) => {
                *left -= size;
                out.push(data);
            }
            Err(error) => tracing::warn!(path = %path.display(), %error, "a font could not be read"),
        }
    }
}

/// The fonts of the folder `ZENITH_FONTS`, none when it is not set.
pub fn extra() -> impl Iterator<Item = &'static [u8]> {
    static FONTS: LazyLock<Vec<Vec<u8>>> = LazyLock::new(|| {
        let mut out = Vec::new();
        if let Some(folder) = std::env::var_os("ZENITH_FONTS") {
            read(Path::new(&folder), MAX_DEPTH, &mut { MAX_BYTES }, &mut out);
        }
        out
    });
    FONTS.iter().map(Vec::as_slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_font_files_are_read_and_a_missing_folder_holds_none() {
        let folder = std::env::temp_dir().join(format!("zenith-fonts-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("more")).unwrap();
        for (name, data) in [("b.TTF", "b"), ("a.otf", "a"), ("note.txt", "n"), ("more/c.ttc", "c")] {
            std::fs::write(folder.join(name), data).unwrap();
        }
        let mut out = Vec::new();
        read(&folder, MAX_DEPTH, &mut { MAX_BYTES }, &mut out);
        assert_eq!(out, [b"a", b"b", b"c"]);
        out.clear();
        read(&folder, 0, &mut 1, &mut out);
        assert_eq!(out, [b"a"]);
        std::fs::remove_dir_all(&folder).unwrap();
        out.clear();
        read(&folder, MAX_DEPTH, &mut { MAX_BYTES }, &mut out);
        assert!(out.is_empty());
    }
}
