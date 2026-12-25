//! Turns a place written as a geohash, a well-known name or code, or a shape text into
//! coordinates, and measures shapes. A shape is a GeoJSON geometry.
//! Main functions: geohash, country, listed, shape, centre, length, area. Side effects: None.

use serde_json::{Value, json};

/// Middle of each country: two letter code, three letter code, latitude, longitude, name.
pub(crate) const COUNTRIES: &str = include_str!("../../static/countries.tsv");
/// Middle of each state and territory: code, name, latitude, longitude.
const STATES: &str = include_str!("../../static/usa-states.tsv");
/// Latitude, longitude, then the columns of `AIRPORT`. From Natural Earth, in the public domain.
const AIRPORTS: &str = include_str!("../../static/airports.tsv");
const AIRPORT: [&str; 8] = [
    "type",
    "name",
    "abbrev",
    "location",
    "gps_code",
    "iata_code",
    "wikipedia",
    "natlscale",
];

/// Radius of the earth in metres, as map libraries measure with.
const EARTH: f64 = 6_371_008.8;

/// The middle of a geohash cell, as (latitude, longitude).
pub(crate) fn geohash(hash: &str) -> Option<(f64, f64)> {
    let (mut lat, mut lon) = ((-90.0, 90.0), (-180.0, 180.0));
    let mut even = true;
    for c in hash.chars().take(12) {
        let bits = "0123456789bcdefghjkmnpqrstuvwxyz".find(c.to_ascii_lowercase())?;
        for shift in (0..5).rev() {
            let range: &mut (f64, f64) = if even { &mut lon } else { &mut lat };
            let middle = (range.0 + range.1) / 2.0;
            if bits >> shift & 1 == 1 {
                range.0 = middle;
            } else {
                range.1 = middle;
            }
            even = !even;
        }
    }
    (!hash.is_empty()).then_some(((lat.0 + lat.1) / 2.0, (lon.0 + lon.1) / 2.0))
}

/// The lists a place can be looked up in.
#[derive(Clone, Copy)]
pub(crate) enum Listed {
    Countries,
    States,
    Airports,
}

/// The list a path names, countries when it names none.
pub(crate) fn listed(path: &Value) -> Result<Listed, String> {
    let path = path.as_str().unwrap_or_default();
    match path.rsplit('/').next().unwrap_or_default() {
        "" | "countries.json" => Ok(Listed::Countries),
        "usa-states.json" => Ok(Listed::States),
        "airports.geojson" => Ok(Listed::Airports),
        _ => Err(format!("Zenith has no list of places '{path}'")),
    }
}

/// A row of a list: where it is, and its columns.
pub(crate) struct Place {
    pub(crate) at: (f64, f64),
    pub(crate) cells: Vec<Value>,
}

impl Listed {
    /// The columns a lookup adds.
    pub(crate) fn columns(self) -> Vec<&'static str> {
        match self {
            Self::Countries | Self::States => vec!["id", "name", "lng", "lat"],
            Self::Airports => std::iter::once("geometry").chain(AIRPORT).collect(),
        }
    }

    /// A place by any of its codes, countries and states by their name too.
    pub(crate) fn find(self, wanted: &str) -> Option<Place> {
        let wanted = wanted.trim();
        if wanted.is_empty() {
            return None;
        }
        // Columns: the keys, then latitude, longitude, code and name.
        let (list, keys, [lat, lon, code, name]): (&str, &[usize], [usize; 4]) = match self {
            Self::Countries => (COUNTRIES, &[0, 1, 4], [2, 3, 0, 4]),
            Self::States => (STATES, &[0, 1], [2, 3, 0, 1]),
            Self::Airports => (AIRPORTS, &[6, 7], [0, 1, 7, 3]),
        };
        let row: Vec<&str> = list
            .lines()
            .map(|line| line.split('\t').collect::<Vec<_>>())
            .find(|row| {
                let mut own = keys.iter().filter_map(|key| row.get(*key));
                own.any(|key| key.eq_ignore_ascii_case(wanted))
            })?;
        let at = (row.get(lat)?.parse().ok()?, row.get(lon)?.parse().ok()?);
        let cells = match self {
            Self::Countries | Self::States => {
                vec![json!(row.get(code)?), json!(row.get(name)?), json!(at.1), json!(at.0)]
            }
            Self::Airports => {
                let own = row[2..].iter().zip(AIRPORT).map(|(cell, name)| match name {
                    _ if cell.is_empty() => Value::Null,
                    "natlscale" => json!(cell.parse::<f64>().ok()),
                    _ => json!(cell),
                });
                std::iter::once(json!(written(&point(at)))).chain(own).collect()
            }
        };
        Some(Place { at, cells })
    }
}

/// A country by its two or three letter code or its name, as (latitude, longitude).
#[cfg(test)]
pub(crate) fn country(wanted: &str) -> Option<(f64, f64)> {
    Listed::Countries.find(wanted).map(|place| place.at)
}

pub(crate) fn point((lat, lon): (f64, f64)) -> Value {
    json!({ "type": "Point", "coordinates": [lon, lat] })
}

/// A line through places given as (latitude, longitude).
pub(crate) fn line(through: impl IntoIterator<Item = (f64, f64)>) -> Value {
    let points: Vec<Value> = through.into_iter().map(|(lat, lon)| json!([lon, lat])).collect();
    json!({ "type": "LineString", "coordinates": points })
}

/// The well-known text of a point or a line, empty for other shapes.
pub(crate) fn written(shape: &Value) -> String {
    let one = |at: &Value| spot(at).map_or_else(String::new, |(lon, lat)| format!("{lon} {lat}"));
    let of = &shape["coordinates"];
    match shape["type"].as_str() {
        Some("Point") => format!("POINT ({})", one(of)),
        Some("LineString") => format!("LINESTRING ({})", each(of).map(one).collect::<Vec<_>>().join(", ")),
        _ => String::new(),
    }
}

/// The parts of a list, cut at the commas outside parentheses.
fn parts(text: &str) -> Vec<&str> {
    let (mut found, mut from, mut deep) = (Vec::new(), 0, 0i32);
    for (at, c) in text.char_indices() {
        match c {
            '(' => deep += 1,
            ')' => deep -= 1,
            ',' if deep == 0 => {
                found.push(text[from..at].trim());
                from = at + 1;
            }
            _ => {}
        }
    }
    found.push(text[from..].trim());
    found
}

fn within(text: &str) -> Option<&str> {
    text.trim().strip_prefix('(')?.strip_suffix(')')
}

/// `lon lat`, with or without parentheses around it. Height and measure are left out.
fn position(text: &str) -> Option<Value> {
    let text = within(text).unwrap_or(text);
    let mut parts = text
        .split_whitespace()
        .map(|n| n.parse::<f64>().ok().filter(|n| n.is_finite()));
    Some(json!([parts.next()??, parts.next()??]))
}

/// Positions, or lists of them as many levels deep.
fn positions(inner: &str, deep: u8) -> Option<Value> {
    parts(inner)
        .into_iter()
        .map(|part| match deep {
            0 => position(part),
            _ => positions(within(part)?, deep - 1),
        })
        .collect()
}

/// A shape written as well-known text, such as `LINESTRING (1 2, 3 4)`.
pub(crate) fn shape(text: &str) -> Option<Value> {
    let text = text.trim();
    let (name, rest) = text.split_at(text.find('(')?);
    if !name.trim().eq_ignore_ascii_case("GEOMETRYCOLLECTION") {
        return single(name, rest);
    }
    // No collection inside another one, so that a text cannot nest without end.
    let shapes: Option<Vec<Value>> = parts(within(rest)?)
        .into_iter()
        .map(|part| {
            let (name, rest) = part.split_at(part.find('(')?);
            single(name, rest)
        })
        .collect();
    Some(json!({ "type": "GeometryCollection", "geometries": shapes? }))
}

fn single(name: &str, rest: &str) -> Option<Value> {
    let (kind, deep) = match name.split_whitespace().next()?.to_ascii_uppercase().as_str() {
        "POINT" => return Some(json!({ "type": "Point", "coordinates": position(rest)? })),
        "MULTIPOINT" => ("MultiPoint", 0),
        "LINESTRING" => ("LineString", 0),
        "MULTILINESTRING" => ("MultiLineString", 1),
        "POLYGON" => ("Polygon", 1),
        "MULTIPOLYGON" => ("MultiPolygon", 2),
        _ => return None,
    };
    Some(json!({ "type": kind, "coordinates": positions(within(rest)?, deep)? }))
}

fn each(list: &Value) -> impl Iterator<Item = &Value> {
    list.as_array().into_iter().flatten()
}

/// (longitude, latitude) of a position.
fn spot(at: &Value) -> Option<(f64, f64)> {
    Some((at[0].as_f64()?, at[1].as_f64()?))
}

fn spots(shape: &Value, found: &mut Vec<(f64, f64)>) {
    match spot(shape) {
        Some(at) => found.push(at),
        None => each(shape).for_each(|part| spots(part, found)),
    }
}

/// The middle of the box around a shape as a map draws it, as (latitude, longitude).
pub(crate) fn centre(shape: &Value) -> Option<(f64, f64)> {
    let mut all = Vec::new();
    spots(&shape["coordinates"], &mut all);
    each(&shape["geometries"]).for_each(|part| spots(&part["coordinates"], &mut all));
    let (first, rest) = all.split_first()?;
    if rest.is_empty() {
        return Some((first.1, first.0));
    }
    let (mut low, mut high) = (*first, *first);
    for at in rest {
        low = (low.0.min(at.0), low.1.min(at.1));
        high = (high.0.max(at.0), high.1.max(at.1));
    }
    // The map is stretched towards the poles, so its middle is not the middle of the degrees.
    let up = |lat: f64| lat.clamp(-85.051_129, 85.051_129).to_radians().tan().asinh();
    let middle = f64::midpoint(up(low.1), up(high.1)).sinh().atan().to_degrees();
    Some((middle, f64::midpoint(low.0, high.0)))
}

/// Pairs of neighbours along a list of positions, in radians.
fn steps(line: &Value) -> impl Iterator<Item = ((f64, f64), (f64, f64))> {
    let radians = |at: &Value| spot(at).map(|(lon, lat)| (lon.to_radians(), lat.to_radians()));
    each(line)
        .zip(each(line).skip(1))
        .filter_map(move |(a, b)| radians(a).zip(radians(b)))
}

fn along(line: &Value) -> f64 {
    let step = |(from, to): ((f64, f64), (f64, f64))| {
        let (up, across) = (((to.1 - from.1) / 2.0).sin(), ((to.0 - from.0) / 2.0).sin());
        let a = up * up + across * across * from.1.cos() * to.1.cos();
        2.0 * EARTH * a.sqrt().atan2((1.0 - a).max(0.0).sqrt())
    };
    steps(line).map(step).sum()
}

/// Metres along the lines of a shape, or around it when it is an area.
pub(crate) fn length(shape: &Value) -> f64 {
    let of = &shape["coordinates"];
    match shape["type"].as_str() {
        Some("LineString") => along(of),
        Some("MultiLineString" | "Polygon") => each(of).map(along).sum(),
        Some("MultiPolygon") => each(of).flat_map(each).map(along).sum(),
        Some("GeometryCollection") => each(&shape["geometries"]).map(length).sum(),
        _ => 0.0,
    }
}

/// Square metres a shape covers, without its holes. Points and lines cover nothing.
pub(crate) fn area(shape: &Value) -> f64 {
    let ring = |ring: &Value| {
        let step = |(from, to): ((f64, f64), (f64, f64))| (to.0 - from.0) * (2.0 + from.1.sin() + to.1.sin());
        (steps(ring).map(step).sum::<f64>() * EARTH * EARTH / 2.0).abs()
    };
    let polygon = |rings: &Value| {
        let mut rings = each(rings).map(ring);
        rings.next().unwrap_or_default() - rings.sum::<f64>()
    };
    let of = &shape["coordinates"];
    match shape["type"].as_str() {
        Some("Polygon") => polygon(of),
        Some("MultiPolygon") => each(of).map(polygon).sum(),
        Some("GeometryCollection") => each(&shape["geometries"]).map(area).sum(),
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_are_read_written_and_measured() {
        let square = shape("POLYGON ((0 0, 1 0, 1 1, 0 1, 0 0), (0 0, 0.5 0, 0.5 0.5, 0 0.5, 0 0))").unwrap();
        // A degree is about 111.2 km at the equator.
        let (around, covered) = (length(&square) / 1000.0, area(&square) / 1e6);
        assert!((around - 667.0).abs() < 1.0, "{around}");
        assert!((covered - 12364.0 * 0.75).abs() < 5.0, "{covered}");
        assert!((centre(&square).unwrap().0 - 0.5).abs() < 0.001);

        for text in ["POINT (1.5 2)", "LINESTRING (1 2, 3 4)"] {
            assert_eq!(written(&shape(text).unwrap()), text);
        }
        let both = shape("GEOMETRYCOLLECTION (POINT (0 0), LINESTRING Z (0 0 5, 0 1 5))").unwrap();
        assert!((length(&both) / 1000.0 - 111.2).abs() < 0.1 && area(&both) == 0.0);
        assert_eq!(
            shape("MULTIPOINT ((1 2), 3 4)").unwrap()["coordinates"],
            json!([[1.0, 2.0], [3.0, 4.0]])
        );
        for bad in [
            "",
            "up",
            "POINT EMPTY",
            "POINT (a b)",
            "LINESTRING (1 2",
            "CIRCLE (1 2)",
            "f(1, 2)",
        ] {
            assert!(shape(bad).is_none(), "{bad}");
        }
        assert!(shape(&"GEOMETRYCOLLECTION (".repeat(50_000)).is_none());
    }

    #[test]
    fn places_are_found_by_code_and_name() {
        assert_eq!(country("idn"), country("Indonesia"));
        let texas = Listed::States.find("tx").unwrap();
        assert_eq!(texas.cells[1], "Texas");
        let airport = Listed::Airports.find("CGK").unwrap();
        assert!(airport.at.0 < -6.0 && airport.cells[5] == "WIII", "{:?}", airport.cells);
        assert!(Listed::Airports.find("").is_none());
        for list in [Listed::Countries, Listed::States, Listed::Airports] {
            let known = list
                .find(if matches!(list, Listed::Airports) { "WIII" } else { "AL" })
                .unwrap();
            assert_eq!(known.cells.len(), list.columns().len());
        }
        assert!(listed(&json!("https://example.com/own.json")).is_err());
    }
}
