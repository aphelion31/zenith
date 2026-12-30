//! The vector basemap: a PMTiles version 3 archive of Mapbox Vector Tiles. The server reads only
//! the byte ranges it needs and writes each tile as SVG, which the theme colours. Labels and
//! points of interest are not drawn.
//! Dependencies: data::http, flate2. Main: `svg`. Side effects: outbound requests to the archive.

use crate::data::egress::Outgoing as _;
use std::{
    fmt::Write as _,
    io::Read as _,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::http::{StatusCode, header};
use flate2::read::GzDecoder;
use reqwest::Client;

use crate::data::http::guarded_client;

const TIMEOUT: Duration = Duration::from_secs(10);
/// How long the header and first directory of an archive are kept.
const KEPT: Duration = Duration::from_secs(300);
const HEADER: usize = 127;
/// The header and the root directory are within this many bytes.
const FIRST: u64 = 16 * 1024;
const MAX_DIRECTORY: u64 = 1024 * 1024;
const MAX_UNPACKED_DIRECTORY: usize = 4 * 1024 * 1024;
const MAX_ENTRIES: u64 = 100_000;
const MAX_TILE: u64 = 512 * 1024;
const MAX_UNPACKED_TILE: usize = 2 * 1024 * 1024;
const MAX_FEATURES: usize = 5_000;
/// Points of one tile, and of all tiles of one view.
const MAX_POINTS: usize = 40_000;
const MAX_VIEW_POINTS: usize = 150_000;
/// The side of a drawn tile, whatever extent its layers have.
const UNITS: f64 = 4096.0;
const POLYGON: u64 = 3;
const LINE: u64 = 2;
/// The classes in drawing order, and the geometry each takes.
const CLASSES: [(&str, u64); 7] = [
    ("earth", POLYGON),
    ("green", POLYGON),
    ("water", POLYGON),
    ("waterway", LINE),
    ("building", POLYGON),
    ("road", LINE),
    ("border", LINE),
];

type Read<T> = Result<T, &'static str>;

struct Entry {
    id: u64,
    offset: u64,
    length: u64,
    run: u64,
}

struct Archive {
    root: Vec<Entry>,
    leaves: u64,
    data: u64,
    directories: u8,
    tiles: u8,
    min: u32,
    max: u32,
}

/// An address, when it was read and what was there.
type Cached = (String, Instant, Arc<Archive>);

/// The archive read last.
static CACHE: LazyLock<Mutex<Option<Cached>>> = LazyLock::new(Mutex::default);

/// At most `length` bytes from `offset`. A server that answers with the whole file is refused.
async fn range(client: &Client, url: &str, offset: u64, length: u64) -> Read<Vec<u8>> {
    let end = offset
        .checked_add(length.saturating_sub(1))
        .ok_or("a range is too far")?;
    let request = client
        .get(url)
        .header(header::USER_AGENT, "Zenith")
        .header(header::RANGE, format!("bytes={offset}-{end}"))
        .timeout(TIMEOUT);
    let mut response = request.send_cleaned().await.map_err(|_| "the archive did not answer")?;
    if response.status() != StatusCode::PARTIAL_CONTENT {
        return Err("the server did not answer with a byte range");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "the answer broke off")? {
        if (body.len() + chunk.len()) as u64 > length {
            return Err("the server sent more than was asked for");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A whole part of the archive, no larger than `limit`.
async fn part(client: &Client, url: &str, offset: u64, length: u64, limit: u64) -> Read<Vec<u8>> {
    if length == 0 || length > limit {
        return Err("a part of the archive is too large");
    }
    let body = range(client, url, offset, length).await?;
    if body.len() as u64 == length {
        Ok(body)
    } else {
        Err("the archive is cut short")
    }
}

fn unpack(bytes: &[u8], compression: u8, limit: usize) -> Read<Vec<u8>> {
    let mut out = Vec::new();
    match compression {
        1 => out.extend_from_slice(bytes),
        2 => {
            GzDecoder::new(bytes)
                .take(limit as u64 + 1)
                .read_to_end(&mut out)
                .map_err(|_| "a part could not be unpacked")?;
        }
        _ => return Err("only gzip and uncompressed archives are read"),
    }
    if out.len() > limit {
        return Err("a part unpacks to too much");
    }
    Ok(out)
}

/// A protobuf number, which PMTiles directories use too.
fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

fn directory(mut bytes: &[u8]) -> Option<Vec<Entry>> {
    let count = varint(&mut bytes).filter(|n| *n <= MAX_ENTRIES)?;
    let mut entries = Vec::new();
    let mut id = 0u64;
    for _ in 0..count {
        id = id.checked_add(varint(&mut bytes)?)?;
        entries.push(Entry {
            id,
            offset: 0,
            length: 0,
            run: 0,
        });
    }
    for entry in &mut entries {
        entry.run = varint(&mut bytes)?;
    }
    for entry in &mut entries {
        entry.length = varint(&mut bytes)?;
    }
    let mut next = None;
    for entry in &mut entries {
        // Zero means right after the one before.
        entry.offset = match varint(&mut bytes)? {
            0 => next?,
            written => written - 1,
        };
        next = entry.offset.checked_add(entry.length);
    }
    Some(entries)
}

/// The place of a tile on the Hilbert curves of all zoom levels.
fn tile_id(z: u32, mut x: u64, mut y: u64) -> u64 {
    let side = 1u64 << z;
    let mut id = (side * side - 1) / 3;
    let mut step = side / 2;
    while step > 0 {
        let right = u64::from(x & step > 0);
        let low = u64::from(y & step > 0);
        id += step * step * ((3 * right) ^ low);
        if low == 0 {
            if right == 1 {
                x = side - 1 - x;
                y = side - 1 - y;
            }
            std::mem::swap(&mut x, &mut y);
        }
        step /= 2;
    }
    id
}

async fn open(client: &Client, url: &str) -> Read<Arc<Archive>> {
    if let Ok(cache) = CACHE.lock()
        && let Some((kept, since, archive)) = cache.as_ref()
        && kept == url
        && since.elapsed() < KEPT
    {
        return Ok(archive.clone());
    }
    let first = range(client, url, 0, FIRST).await?;
    if first.len() < HEADER || &first[..7] != b"PMTiles" || first[7] != 3 {
        return Err("this is not a PMTiles version 3 archive");
    }
    let number = |at: usize| u64::from_le_bytes(std::array::from_fn(|i| first[at + i]));
    if first[99] != 1 {
        return Err("the archive does not hold vector tiles");
    }
    let root = usize::try_from(number(8))
        .ok()
        .zip(usize::try_from(number(16)).ok())
        .and_then(|(from, length)| first.get(from..from.checked_add(length)?))
        .ok_or("the first directory is not where it belongs")?;
    let archive = Arc::new(Archive {
        root: directory(&unpack(root, first[97], MAX_UNPACKED_DIRECTORY)?).ok_or("a directory is broken")?,
        leaves: number(40),
        data: number(56),
        directories: first[97],
        tiles: first[98],
        min: u32::from(first[100]),
        max: u32::from(first[101]).min(super::tiles::DEEPEST),
    });
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((url.to_owned(), Instant::now(), archive.clone()));
    }
    Ok(archive)
}

/// The unpacked bytes of one tile, none when the archive has no such tile.
async fn read_tile(client: &Client, url: &str, archive: &Archive, id: u64) -> Read<Option<Vec<u8>>> {
    let mut leaf: Vec<Entry>;
    let mut entries = &archive.root;
    // The specification allows the root and two levels below it.
    for _ in 0..3 {
        let after = entries.partition_point(|e| e.id <= id);
        let Some(entry) = after.checked_sub(1).map(|at| &entries[at]) else {
            return Ok(None);
        };
        let (from, length) = (entry.offset, entry.length);
        if entry.run > 0 {
            if id - entry.id >= entry.run {
                return Ok(None);
            }
            let from = archive.data.checked_add(from).ok_or("a tile is too far")?;
            let packed = part(client, url, from, length, MAX_TILE).await?;
            return unpack(&packed, archive.tiles, MAX_UNPACKED_TILE).map(Some);
        }
        let from = archive.leaves.checked_add(from).ok_or("a directory is too far")?;
        let packed = part(client, url, from, length, MAX_DIRECTORY).await?;
        let unpacked = unpack(&packed, archive.directories, MAX_UNPACKED_DIRECTORY)?;
        leaf = directory(&unpacked).ok_or("a directory is broken")?;
        entries = &leaf;
    }
    Err("the directories are nested too deep")
}

enum Wire<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Fixed,
}

/// The next protobuf field, none at the end or when the message is broken.
fn field<'a>(bytes: &mut &'a [u8]) -> Option<(u64, Wire<'a>)> {
    let key = varint(bytes)?;
    let take = |bytes: &mut &'a [u8], length: usize| {
        let (taken, rest) = bytes.split_at_checked(length)?;
        *bytes = rest;
        Some(taken)
    };
    let value = match key & 7 {
        0 => Wire::Number(varint(bytes)?),
        1 => take(bytes, 8).map(|_| Wire::Fixed)?,
        2 => {
            let length = usize::try_from(varint(bytes)?).ok()?;
            Wire::Bytes(take(bytes, length)?)
        }
        5 => take(bytes, 4).map(|_| Wire::Fixed)?,
        _ => return None,
    };
    Some((key >> 3, value))
}

/// The class of a layer's geometry, for the layer names of the common tile schemas.
fn class(layer: &[u8], shape: u64) -> Option<usize> {
    let name = match layer {
        b"earth" => "earth",
        b"landuse" | b"natural" | b"landcover" | b"park" => "green",
        b"water" if shape == LINE => "waterway",
        b"water" => "water",
        b"waterway" => "waterway",
        b"building" | b"buildings" => "building",
        b"roads" | b"transportation" => "road",
        b"boundaries" | b"boundary" => "border",
        _ => return None,
    };
    CLASSES.iter().position(|c| c.0 == name && c.1 == shape)
}

/// Writes the drawing commands of a feature as path data, spending a point of `left` on each.
fn path(mut commands: &[u8], scale: f64, left: &mut usize, out: &mut String) {
    let (mut x, mut y) = (0i64, 0i64);
    let delta = |v: u64| (v >> 1) as i64 ^ -((v & 1) as i64);
    while let Some(command) = varint(&mut commands) {
        let letter = match command & 7 {
            1 => 'M',
            2 => 'L',
            7 => {
                out.push('Z');
                continue;
            }
            _ => return,
        };
        for _ in 0..command >> 3 {
            let (Some(dx), Some(dy)) = (varint(&mut commands), varint(&mut commands)) else {
                return;
            };
            if *left == 0 {
                return;
            }
            *left -= 1;
            x = x.saturating_add(delta(dx));
            y = y.saturating_add(delta(dy));
            let _ = write!(out, "{letter}{:.0} {:.0}", x as f64 * scale, y as f64 * scale);
        }
    }
}

/// The paths of one tile, one per class. Only numbers and our class names are written.
fn paths(mut tile: &[u8], mut points: usize) -> String {
    let mut drawn: [String; CLASSES.len()] = Default::default();
    let mut features = MAX_FEATURES;
    while let Some((number, value)) = field(&mut tile) {
        let (3, Wire::Bytes(mut layer)) = (number, value) else {
            continue;
        };
        let (mut name, mut extent, mut found) = (&[][..], 4096, Vec::new());
        while let Some(entry) = field(&mut layer) {
            match entry {
                (1, Wire::Bytes(bytes)) => name = bytes,
                (2, Wire::Bytes(bytes)) if found.len() < MAX_FEATURES => found.push(bytes),
                (5, Wire::Number(n)) if n > 0 => extent = n,
                _ => {}
            }
        }
        if class(name, POLYGON).is_none() && class(name, LINE).is_none() {
            continue;
        }
        for mut feature in found {
            if features == 0 {
                break;
            }
            features -= 1;
            let (mut shape, mut commands) = (0, &[][..]);
            while let Some(entry) = field(&mut feature) {
                match entry {
                    (3, Wire::Number(n)) => shape = n,
                    (4, Wire::Bytes(bytes)) => commands = bytes,
                    _ => {}
                }
            }
            if let Some(at) = class(name, shape) {
                path(commands, UNITS / extent as f64, &mut points, &mut drawn[at]);
            }
        }
    }
    let mut out = String::new();
    for ((class, _), d) in CLASSES.iter().zip(drawn) {
        if !d.is_empty() {
            let _ = write!(out, "<path class=\"vt-{class}\" d=\"{d}\"/>");
        }
    }
    out
}

/// One tile of the view as an SVG placed in map units. Past the archive's deepest level the part
/// of the deepest tile is enlarged.
async fn one(client: &Client, url: &str, archive: &Archive, at: (u32, u32, u32), points: usize) -> Read<String> {
    let (z, x, y) = at;
    if z < archive.min {
        return Ok(String::new());
    }
    let shift = z.saturating_sub(archive.max);
    let id = tile_id(z - shift, u64::from(x >> shift), u64::from(y >> shift));
    let Some(tile) = read_tile(client, url, archive, id).await? else {
        return Ok(String::new());
    };
    let size = 360.0 / f64::from(1u32 << z);
    let part = UNITS / f64::from(1u32 << shift);
    let inside = |v: u32| f64::from(v & ((1 << shift) - 1)) * part;
    Ok(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" class=\"vt\" x=\"{}\" y=\"{}\" width=\"{size}\" height=\"{size}\" \
         viewBox=\"{} {} {part} {part}\" preserveAspectRatio=\"none\">{}</svg>",
        f64::from(x) * size - 180.0,
        f64::from(y) * size - 180.0,
        inside(x),
        inside(y),
        paths(&tile, points),
    ))
}

/// The tiles `(z, x, y)` of the archive at `url`, one SVG each.
pub(super) async fn svg(url: &str, tiles: &[(u32, u32, u32)]) -> Read<String> {
    let client = guarded_client(url).await.map_err(|_| "the address is not allowed")?;
    let archive = open(&client, url).await?;
    let points = (MAX_VIEW_POINTS / tiles.len().max(1)).min(MAX_POINTS);
    let drawn = tiles.iter().map(|at| one(&client, url, &archive, *at, points));
    let drawn = futures_util::future::join_all(drawn).await;
    drawn.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use axum::{Router, http::HeaderMap, response::IntoResponse};

    use super::*;

    fn number(out: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn message(out: &mut Vec<u8>, field: u64, bytes: &[u8]) {
        number(out, field << 3 | 2);
        number(out, bytes.len() as u64);
        out.extend_from_slice(bytes);
    }

    /// A layer with one feature.
    fn layer(tile: &mut Vec<u8>, name: &str, shape: u64, commands: &[u64]) {
        let mut geometry = Vec::new();
        commands.iter().for_each(|c| number(&mut geometry, *c));
        let mut feature = vec![3 << 3, shape as u8];
        message(&mut feature, 4, &geometry);
        let mut layer = Vec::new();
        message(&mut layer, 2, &feature);
        message(&mut layer, 1, name.as_bytes());
        number(&mut layer, 5 << 3);
        number(&mut layer, 2048);
        message(tile, 3, &layer);
    }

    /// A square of water, a road and a shop.
    fn tile() -> Vec<u8> {
        let mut tile = Vec::new();
        layer(&mut tile, "roads", LINE, &[9, 0, 0, 10, 20, 40]);
        layer(&mut tile, "water", POLYGON, &[9, 0, 0, 26, 200, 0, 0, 200, 199, 0, 15]);
        layer(&mut tile, "pois", 1, &[9, 2, 2]);
        tile
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        out.write_all(bytes).unwrap();
        out.finish().unwrap()
    }

    /// An archive with one tile at level 0, found through a leaf directory.
    fn archive() -> Vec<u8> {
        let data = gzip(&tile());
        let listed = |run: u64, length: u64| {
            let mut out = Vec::new();
            [1, 0, run, length, 1].iter().for_each(|v| number(&mut out, *v));
            gzip(&out)
        };
        let leaf = listed(1, data.len() as u64);
        let root = listed(0, leaf.len() as u64);
        let mut out = b"PMTiles\x03".to_vec();
        let leaves = HEADER + root.len();
        let start = leaves + leaf.len();
        for value in [HEADER, root.len(), 0, 0, leaves, leaf.len(), start, data.len(), 1, 1, 1] {
            out.extend_from_slice(&(value as u64).to_le_bytes());
        }
        // Clustered, gzip for both, vector tiles, levels 0 to 0.
        out.extend_from_slice(&[1, 2, 2, 1, 0, 0]);
        out.resize(HEADER, 0);
        out.extend([root, leaf, data].concat());
        out
    }

    /// An archive of the levels 0 and 1, its five tiles split between two leaf directories.
    fn levels() -> Vec<u8> {
        let data = gzip(&tile());
        let each = data.len() as u64;
        // Ids from `first` on, one tile each, stored from `offset` on.
        let leaf = |first: u64, count: u64, offset: u64| {
            let mut out = Vec::new();
            let mut put = |v: u64| number(&mut out, v);
            put(count);
            (0..count).for_each(|i| put(if i == 0 { first } else { 1 }));
            (0..count).for_each(|_| put(1));
            (0..count).for_each(|_| put(each));
            (0..count).for_each(|i| put(if i == 0 { offset + 1 } else { 0 }));
            gzip(&out)
        };
        let leaves = [leaf(0, 2, 0), leaf(2, 3, 2 * each)];
        let mut root = Vec::new();
        let lengths = leaves.each_ref().map(|l| l.len() as u64);
        [2, 0, 2, 0, 0, lengths[0], lengths[1], 1, 0]
            .iter()
            .for_each(|v| number(&mut root, *v));
        let root = gzip(&root);
        let listed = leaves.concat();
        let start = HEADER + root.len() + listed.len();
        let mut out = b"PMTiles\x03".to_vec();
        for value in [
            HEADER,
            root.len(),
            0,
            0,
            HEADER + root.len(),
            listed.len(),
            start,
            5 * data.len(),
            5,
            5,
            5,
        ] {
            out.extend_from_slice(&(value as u64).to_le_bytes());
        }
        out.extend_from_slice(&[1, 2, 2, 1, 0, 1]);
        out.resize(HEADER, 0);
        out.extend([root, listed, data.repeat(5)].concat());
        out
    }

    #[tokio::test]
    async fn every_tile_of_two_levels_is_found_in_its_leaf() {
        let url = serve(levels(), true).await;
        let tiles = [(0, 0, 0), (1, 0, 0), (1, 0, 1), (1, 1, 1), (1, 1, 0)];
        let out = svg(&url, &tiles).await.unwrap();
        assert_eq!(out.matches("class=\"vt\"").count(), 5, "{out}");
        assert_eq!(out.matches("vt-water").count(), 5, "{out}");
        assert!(out.contains("x=\"0\" y=\"0\" width=\"180\""), "{out}");
    }

    async fn serve(file: Vec<u8>, ranges: bool) -> String {
        let app = Router::new().fallback(move |headers: HeaderMap| {
            let file = file.clone();
            async move {
                let asked = headers.get("range").and_then(|v| v.to_str().ok());
                let asked = asked.and_then(|v| v.strip_prefix("bytes=")?.split_once('-'));
                match asked.filter(|_| ranges) {
                    Some((from, to)) => {
                        let from: usize = from.parse().unwrap();
                        let to = to.parse::<usize>().unwrap().min(file.len() - 1);
                        (StatusCode::PARTIAL_CONTENT, file[from..=to].to_vec()).into_response()
                    }
                    None => file.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/world.pmtiles", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[test]
    fn tile_numbers_follow_the_curve() {
        let ids = [(0, 0, 0), (1, 0, 0), (1, 0, 1), (1, 1, 1), (1, 1, 0), (2, 0, 0)];
        assert_eq!(ids.map(|(z, x, y)| tile_id(z, x, y)), [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn directories_and_drawings_stay_within_their_limits() {
        let mut huge = Vec::new();
        number(&mut huge, MAX_ENTRIES + 1);
        assert!(directory(&huge).is_none() && directory(&[5]).is_none());
        assert_eq!(unpack(&gzip(&[0; 100]), 2, 99), Err("a part unpacks to too much"));
        assert!(unpack(&[], 4, 99).is_err());
        let drawn = paths(&tile(), 2);
        assert_eq!(drawn.matches(['M', 'L']).count(), 2, "{drawn}");
        assert_eq!(paths(b"\xff\xff", 10), "");
    }

    #[tokio::test]
    async fn an_archive_is_read_by_ranges_and_drawn() {
        let url = serve(archive(), true).await;
        let out = svg(&url, &[(0, 0, 0)]).await.unwrap();
        assert!(out.contains("x=\"-180\" y=\"-180\" width=\"360\""), "{out}");
        // Water under the road, the extent of 2048 doubled, the shop left out.
        assert!(
            out.contains(
                "<path class=\"vt-water\" d=\"M0 0L200 0L200 200L0 200Z\"/>\
                 <path class=\"vt-road\" d=\"M0 0L20 40\"/></svg>"
            ),
            "{out}"
        );
        // Past the deepest level a quarter of the tile is enlarged.
        let out = svg(&url, &[(1, 1, 1)]).await.unwrap();
        assert!(out.contains("viewBox=\"2048 2048 2048 2048\""), "{out}");

        let whole = serve(archive(), false).await;
        assert_eq!(
            svg(&whole, &[(0, 0, 0)]).await,
            Err("the server did not answer with a byte range")
        );
        let other = serve(vec![0; 200], true).await;
        assert!(svg(&other, &[(0, 0, 0)]).await.is_err());
    }
}
