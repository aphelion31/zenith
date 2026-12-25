//! The fonts inside the binary, for pictures and PDF files.
//! Dependencies: dejavu, flate2, the packed subset in fonts/. Main functions: sans, japanese.
//! Side effects: None.

use std::{io::Read as _, sync::LazyLock};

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
