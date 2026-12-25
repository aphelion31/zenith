//! Turns a place written as a geohash or a country into coordinates.
//! Main functions: geohash, country, country_row. Side effects: None.

/// Middle of each country: two letter code, three letter code, latitude, longitude, name.
pub(crate) const COUNTRIES: &str = include_str!("../../static/countries.tsv");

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

/// (name, latitude, longitude) of a country by its two or three letter code or its name.
pub(crate) fn country_row(wanted: &str) -> Option<(&'static str, f64, f64)> {
    let wanted = wanted.trim();
    COUNTRIES.lines().find_map(|line| {
        let mut part = line.split('\t');
        let [a2, a3, lat, lon, name] = std::array::from_fn(|_| part.next().unwrap_or_default());
        let found = [a2, a3, name].iter().any(|c| c.eq_ignore_ascii_case(wanted));
        found
            .then(|| Some((name, lat.parse().ok()?, lon.parse().ok()?)))
            .flatten()
    })
}

/// A country by its two or three letter code or its name, as (latitude, longitude).
pub(crate) fn country(wanted: &str) -> Option<(f64, f64)> {
    country_row(wanted).map(|(_, lat, lon)| (lat, lon))
}
