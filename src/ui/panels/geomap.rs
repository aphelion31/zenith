//! Places on a world outline that ships with Zenith, so no tiles are fetched from anyone.
//! The outline is Natural Earth 1:110m land, which is in the public domain.
//! Dependencies: columns, options. Main: `draw`. Side effects: None.

use askama::Template;
use serde_json::Value;

use super::{Panel, columns};
use crate::{
    frame::{Frame, Values},
    ui::options::Options,
};

/// Land in plate carrée: x is longitude, y is latitude upside down.
const LAND: &str = include_str!("../../../static/world-land.path");
const MAX_PLACES: usize = 500;
const MAX_ZOOM: f64 = 20.0;

struct Place {
    name: String,
    lat: f64,
    lon: f64,
    y: f64,
    value: Option<f64>,
    text: String,
    radius: f64,
    level: &'static str,
    words: String,
}

#[derive(Template)]
#[template(path = "panel_geomap.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    land: &'a str,
    view: String,
    places: Vec<Place>,
    cut: bool,
}

/// The middle of a geohash cell, as (latitude, longitude).
fn geohash(hash: &str) -> Option<(f64, f64)> {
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
    (!hash.is_empty()).then(|| ((lat.0 + lat.1) / 2.0, (lon.0 + lon.1) / 2.0))
}

/// The configured column, else the first one with a usual name.
fn column<'a>(frame: &'a Frame, chosen: &Value, usual: &[&str]) -> Option<&'a str> {
    let chosen = chosen.as_str().filter(|c| !c.is_empty());
    frame.fields.iter().map(|f| f.name.as_str()).find(|name| match chosen {
        Some(chosen) => *name == chosen,
        None => usual.iter().any(|u| name.eq_ignore_ascii_case(u)),
    })
}

fn places(panel: &Panel, options: &Options) -> Vec<Place> {
    let layer = &panel.json["options"]["layers"][0];
    let at = |part: &str| &layer["location"][part];
    let mut out = Vec::new();
    for (_, frame) in panel.frames {
        let lat = column(frame, at("latitude"), &["latitude", "lat"]);
        let lon = column(frame, at("longitude"), &["longitude", "lon", "lng"]);
        let hash = column(frame, at("geohash"), &["geohash"]);
        if (lat.is_none() || lon.is_none()) && hash.is_none() {
            continue;
        }
        let is_place = |n: &str| [lat, lon, hash].contains(&Some(n));
        let value = column(frame, &layer["config"]["style"]["size"]["field"], &["value"]).or_else(|| {
            let numbers = |f: &&crate::frame::Field| matches!(f.values, Values::Number(_)) && !is_place(&f.name);
            frame.fields.iter().find(numbers).map(|f| f.name.as_str())
        });
        let name = frame
            .fields
            .iter()
            .find(|f| matches!(f.values, Values::Text(_)) && !is_place(&f.name))
            .map(|f| f.name.as_str());
        for i in 0..columns::length(frame) {
            let spot = match (lat, lon, hash) {
                (Some(lat), Some(lon), _) => columns::number(frame, lat, i).zip(columns::number(frame, lon, i)),
                (_, _, Some(hash)) => geohash(&columns::text(frame, hash, i)),
                _ => None,
            };
            let Some((lat, lon)) = spot.filter(|(a, b)| a.abs() <= 90.0 && b.abs() <= 180.0) else {
                continue;
            };
            let value = value.and_then(|v| columns::number(frame, v, i));
            let (level, words) = value.map(|v| options.level(v)).unwrap_or_default();
            out.push(Place {
                name: name.map(|n| columns::text(frame, n, i)).unwrap_or_default(),
                lat,
                lon,
                y: -lat,
                value,
                text: value.map_or_else(String::new, |v| options.number(v)),
                radius: 0.0,
                level: level.class(),
                words,
            });
            if out.len() > MAX_PLACES {
                return out;
            }
        }
    }
    out
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let mut places = places(panel, &Options::read(panel.json));
    let cut = places.len() > MAX_PLACES;
    places.truncate(MAX_PLACES);
    let view = &panel.json["options"]["view"];
    let zoom = view["zoom"].as_f64().unwrap_or(1.0).clamp(1.0, MAX_ZOOM);
    let width = 360.0 / 2f64.powf(zoom - 1.0);
    let lat = view["lat"].as_f64().unwrap_or(0.0).clamp(-90.0, 90.0);
    let lon = view["lon"].as_f64().unwrap_or(0.0).clamp(-180.0, 180.0);
    let top = places.iter().filter_map(|p| p.value).fold(0.0, f64::max);
    for place in &mut places {
        // Area grows with the value, the smallest mark stays visible.
        let share = place
            .value
            .map_or(0.0, |v| if top > 0.0 { (v / top).max(0.0) } else { 0.0 });
        place.radius = width / 360.0 * (2.0 + 4.0 * share.sqrt());
    }
    View {
        id: panel.id,
        title: panel.title,
        land: LAND,
        view: format!("{} {} {width} {}", lon - width / 2.0, -lat - width / 4.0, width / 2.0),
        places,
        cut,
    }
    .render()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ui::panels::{traces::tests::text, xychart::tests::column};

    #[test]
    fn places_marks_by_coordinates_or_geohash() {
        let (lat, lon) = geohash("qqguw").unwrap();
        assert!((lat + 6.2).abs() < 0.1 && (lon - 106.8).abs() < 0.1, "{lat} {lon}");
        assert!(geohash("a").is_none() && geohash("").is_none());
        let frames = [(
            "A".to_owned(),
            Frame::new(
                "",
                vec![
                    text("city", &["<Jakarta>", "Nowhere"]),
                    column("lat", &[-6.2, 95.0]),
                    column("lon", &[106.8, 0.0]),
                    column("requests", &[40.0, 1.0]),
                ],
            ),
        )];
        let json = json!({ "options": { "view": { "zoom": 2 } } });
        let html = draw(&Panel {
            page: &Default::default(),
            id: "p",
            title: "Map",
            unit: "",
            json: &json,
            series: &[],
            frames: &frames,
            range: (0, 1),
        })
        .unwrap();
        assert_eq!(html.matches("<circle").count(), 1);
        assert!(
            html.contains("cx=\"106.8\" cy=\"6.2\"") && html.contains("viewBox=\"-90 -45 180 90\""),
            "{html}"
        );
        assert!(html.contains("&#60;Jakarta&#62;") && !html.contains("style="));
    }
}
