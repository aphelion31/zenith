//! The map layers that are not marks of the data: the night side, GeoJSON shapes, the links of a
//! network and photos.
//! Dependencies: columns, data::http. Main: `night`, `shapes`, `links`, `photos`, `fetch`.
//! Side effects: `fetch` asks the addresses the panel names, public hosts only.

use crate::data::egress::Outgoing as _;
use std::{collections::HashMap, fmt::Write as _, time::Duration};

use serde_json::{Map, Value};

use super::{
    Panel,
    canvas_style::colour,
    columns,
    geomap_style::{is, num},
};
use crate::{
    data::http::public_client,
    frame::Values,
    ui::{options::Options, table::image_source},
};

const MAX_POINTS: usize = 20_000;
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_FILES: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(10);

/// The side of the Earth away from the sun at `at` (Unix milliseconds), as a path.
pub(super) fn night(at: i64, project: impl Fn(f64) -> f64) -> String {
    let days = at.div_euclid(86_400_000) as f64;
    let hours = at.rem_euclid(86_400_000) as f64 / 3_600_000.0;
    // Good to about a degree, which is less than the line is wide.
    let turn = (days + 10.0).rem_euclid(365.2422) / 365.2422;
    let tilt: f64 = -23.44 * (turn * std::f64::consts::TAU).cos();
    // At the equinox the edge runs along meridians, which a tiny tilt draws just the same.
    let tilt = if tilt.abs() < 0.1 { 0.1 } else { tilt }.to_radians();
    let noon = -15.0 * (hours - 12.0);
    // The pole away from the sun is dark.
    let pole = if tilt > 0.0 { -90.0 } else { 90.0 };
    let mut path = format!("M-180 {}", project(pole));
    for lon in (-180..=180).step_by(3) {
        let hour = (f64::from(lon) - noon).to_radians();
        let lat = (-hour.cos() / tilt.tan()).atan().to_degrees();
        let _ = write!(path, " L{lon} {:.3}", project(lat));
    }
    let _ = write!(path, " L180 {} Z", project(pole));
    path
}

fn point(value: &Value, project: &impl Fn(f64) -> f64) -> Option<(f64, f64)> {
    let lon = value[0].as_f64().filter(|v| v.abs() <= 360.0)?;
    let lat = value[1].as_f64().filter(|v| v.abs() <= 90.0)?;
    Some((lon, project(lat)))
}

fn line(list: &Value, close: bool, project: &impl Fn(f64) -> f64, left: &mut usize, out: &mut String) {
    let mut letter = 'M';
    for at in list.as_array().into_iter().flatten() {
        if *left == 0 {
            return;
        }
        if let Some((x, y)) = point(at, project) {
            let _ = write!(out, "{letter}{x} {y:.4}");
            letter = 'L';
            *left -= 1;
        }
    }
    if close && letter == 'L' {
        out.push('Z');
    }
}

/// Adds one GeoJSON object to the path. A place becomes a dot.
fn geometry(shape: &Value, depth: usize, project: &impl Fn(f64) -> f64, left: &mut usize, out: &mut String) {
    if depth > 6 || *left == 0 {
        return;
    }
    let inside = &shape["coordinates"];
    let each = |v: &Value| v.as_array().cloned().unwrap_or_default();
    match shape["type"].as_str().unwrap_or_default() {
        "FeatureCollection" => each(&shape["features"])
            .iter()
            .for_each(|f| geometry(f, depth + 1, project, left, out)),
        "Feature" => geometry(&shape["geometry"], depth + 1, project, left, out),
        "GeometryCollection" => each(&shape["geometries"])
            .iter()
            .for_each(|g| geometry(g, depth + 1, project, left, out)),
        "Point" => {
            if let Some((x, y)) = point(inside, project) {
                let _ = write!(out, "M{x} {y:.4}h0.0001");
                *left -= 1;
            }
        }
        "MultiPoint" => each(inside).iter().for_each(|p| {
            geometry(
                &serde_json::json!({ "type": "Point", "coordinates": p }),
                depth + 1,
                project,
                left,
                out,
            )
        }),
        "LineString" => line(inside, false, project, left, out),
        "MultiLineString" => each(inside).iter().for_each(|l| line(l, false, project, left, out)),
        "Polygon" => each(inside).iter().for_each(|l| line(l, true, project, left, out)),
        "MultiPolygon" => each(inside)
            .iter()
            .flat_map(each)
            .for_each(|l| line(&l, true, project, left, out)),
        _ => {}
    }
}

/// The path of a GeoJSON document, and whether all of it fitted.
pub(super) fn shapes(document: &Value, project: impl Fn(f64) -> f64) -> (String, bool) {
    let mut left = MAX_POINTS;
    let mut out = String::new();
    geometry(document, 0, &project, &mut left, &mut out);
    (out, left > 0)
}

/// The style of the first rule the feature's properties satisfy, else that of the layer.
pub(super) fn ruled<'a>(feature: &Value, config: &'a Value) -> &'a Value {
    let matches = |check: &Value| {
        let found = &feature["properties"][check["property"].as_str().unwrap_or_default()];
        let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
        let operation = check["operation"].as_str().unwrap_or("eq");
        match (num(found), num(&check["value"])) {
            _ if found.is_null() => false,
            (Some(a), Some(b)) => match operation {
                "eq" => a == b,
                "neq" => a != b,
                "lt" => a < b,
                "lte" => a <= b,
                "gt" => a > b,
                "gte" => a >= b,
                _ => false,
            },
            _ => match operation {
                "eq" => text(found) == text(&check["value"]),
                "neq" => text(found) != text(&check["value"]),
                _ => false,
            },
        }
    };
    let rules = config["rules"].as_array().into_iter().flatten();
    let found = rules.into_iter().find(|r| matches(&r["check"]));
    found.map_or(&config["style"], |r| &r["style"])
}

/// One GeoJSON feature that the data speaks about, or not.
pub(super) struct Area {
    pub path: String,
    pub level: &'static str,
    pub title: String,
    /// A colour of the layer's own, over that of the value.
    pub fill: Option<String>,
    pub opacity: Option<f64>,
}

/// The features of a GeoJSON document, each coloured by the value of the row whose `column`
/// holds its id. A feature without a row stays plain.
pub(super) fn areas(
    panel: &Panel,
    document: &Value,
    column: &str,
    options: &Options,
    project: impl Fn(f64) -> f64,
    config: &Value,
) -> Vec<Area> {
    let mut values = HashMap::new();
    for (_, frame) in panel
        .frames
        .iter()
        .filter(|(_, f)| f.fields.iter().any(|c| c.name == column))
    {
        let number = frame
            .fields
            .iter()
            .find(|f| f.name != column && matches!(f.values, Values::Number(_)));
        let Some(number) = number else { continue };
        for row in 0..columns::length(frame).min(MAX_POINTS) {
            if let Some(value) = columns::number(frame, &number.name, row) {
                values.insert(columns::text(frame, column, row), value);
            }
        }
    }
    let mut left = MAX_POINTS;
    let mut out = Vec::new();
    for feature in document["features"].as_array().into_iter().flatten() {
        let id = match &feature["id"] {
            Value::String(id) => id.clone(),
            Value::Number(id) => id.to_string(),
            _ => String::new(),
        };
        let mut path = String::new();
        geometry(feature, 0, &project, &mut left, &mut path);
        if path.is_empty() {
            continue;
        }
        let value = values.get(&id);
        let (level, words) = value.map(|v| options.level(*v)).unwrap_or_default();
        let title = value.map_or_else(|| id.clone(), |v| format!("{id}: {} {words}", options.number(*v)));
        // Features with a row take the data style, the others the plain one.
        let style = &config[if value.is_some() { "dataStyle" } else { "style" }];
        out.push(Area {
            fill: style["color"]["fixed"].as_str().and_then(colour),
            opacity: num(&style["opacity"]).map(|o| o.clamp(0.0, 1.0)),
            path,
            level: level.class(),
            title,
        });
    }
    out
}

/// Lines between the nodes a result names in `source` and `target`. Nodes are the rows of the
/// other results, found by `id` and placed by their latitude and longitude.
pub(super) fn links(panel: &Panel, project: impl Fn(f64) -> f64) -> (String, Vec<[(f64, f64); 2]>) {
    let has = |frame: &crate::frame::Frame, name: &str| frame.fields.iter().any(|f| f.name == name);
    let mut nodes = HashMap::new();
    for (_, frame) in panel.frames.iter().filter(|(_, f)| has(f, "id")) {
        let lat = ["latitude", "lat"].into_iter().find(|n| has(frame, n));
        let lon = ["longitude", "lon", "lng"].into_iter().find(|n| has(frame, n));
        let (Some(lat), Some(lon)) = (lat, lon) else { continue };
        for row in 0..columns::length(frame).min(MAX_POINTS) {
            if let Some((lat, lon)) = columns::number(frame, lat, row).zip(columns::number(frame, lon, row)) {
                nodes.insert(columns::text(frame, "id", row), (lon, project(lat)));
            }
        }
    }
    let mut out = String::new();
    let mut segments = Vec::new();
    let edges = panel
        .frames
        .iter()
        .filter(|(_, f)| has(f, "source") && has(f, "target"));
    for (_, frame) in edges {
        for row in 0..columns::length(frame).min(MAX_POINTS / 10) {
            let end = |name| nodes.get(&columns::text(frame, name, row));
            if let (Some(a), Some(b)) = (end("source"), end("target")) {
                let _ = write!(out, "M{} {:.4}L{} {:.4}", a.0, a.1, b.0, b.1);
                segments.push([*a, *b]);
            }
        }
    }
    (out, segments)
}

/// The point the sun stands over at `at`, as (latitude, longitude).
pub(super) fn sun(at: i64) -> (f64, f64) {
    let days = at.div_euclid(86_400_000) as f64;
    let hours = at.rem_euclid(86_400_000) as f64 / 3_600_000.0;
    let turn = (days + 10.0).rem_euclid(365.2422) / 365.2422;
    let lat = -23.44 * (turn * std::f64::consts::TAU).cos();
    (lat, -15.0 * (hours - 12.0))
}

pub(super) struct Photo {
    pub href: String,
    /// The top left corner and side of the picture.
    pub x: f64,
    pub y: f64,
    pub side: f64,
    pub round: bool,
    pub crop: bool,
    pub shadow: bool,
    /// The sheet behind a folio picture.
    pub sheet: bool,
    pub border: f64,
    pub color: String,
}

/// The pictures of the rows, from the column `src` names. Only those the page may load.
pub(super) fn photos(
    panel: &Panel,
    column: &str,
    project: impl Fn(f64) -> f64,
    config: &Value,
    unit: f64,
) -> Vec<Photo> {
    let kind = config["kind"].as_str().unwrap_or("square");
    let side = num(&config["radius"]).map_or(10.0, |r| r.clamp(1.0, 100.0) * 2.0 * unit);
    // An anchored picture stands on its place, the others are centred on it.
    let lift = if kind == "anchored" { side } else { side / 2.0 };
    let border = num(&config["border"]).unwrap_or(0.0).clamp(0.0, 10.0);
    let color = config["color"].as_str().and_then(colour);
    let mut out = Vec::new();
    for (_, frame) in panel.frames {
        let find = |names: &[&str]| frame.fields.iter().find(|f| names.contains(&f.name.as_str()));
        let (Some(lat), Some(lon)) = (find(&["latitude", "lat"]), find(&["longitude", "lon", "lng"])) else {
            continue;
        };
        for row in 0..columns::length(frame) {
            let source = columns::text(frame, column, row);
            let at = columns::number(frame, &lat.name, row).zip(columns::number(frame, &lon.name, row));
            if let (Some(href), Some((lat, lon))) = (image_source(&source, panel.page.root.as_deref()), at) {
                out.push(Photo {
                    href,
                    x: lon - side / 2.0,
                    y: project(lat) - lift,
                    side,
                    round: kind == "circle",
                    crop: is(&config["crop"], true),
                    shadow: is(&config["shadow"], true),
                    sheet: kind == "folio",
                    border,
                    color: color.clone().unwrap_or_else(|| "#ffffff".into()),
                });
            }
            if out.len() == 100 {
                return out;
            }
        }
    }
    out
}

async fn document(url: &str) -> Option<Value> {
    let client = public_client(url).await.ok()?;
    let mut response = client
        .get(url)
        .timeout(TIMEOUT)
        .send_cleaned()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

/// The GeoJSON documents the layers name by address, by that address. One that could not be read is
/// null.
pub(in crate::ui) async fn fetch(panel: &Value) -> Value {
    let mut found = Map::new();
    for layer in panel["options"]["layers"].as_array().into_iter().flatten() {
        let Some(url) = layer["config"]["src"].as_str() else {
            continue;
        };
        if matches!(layer["type"].as_str(), Some("geojson" | "dynamic-geojson"))
            && url.starts_with("http")
            && found.len() < MAX_FILES
            && !found.contains_key(url)
        {
            found.insert(url.to_owned(), document(url).await.unwrap_or_default());
        }
    }
    Value::Object(found)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_night_is_on_the_far_side_from_the_sun() {
        // 21 June at noon UTC: the south pole is dark, the edge at Greenwich is near 67 south.
        let path = night(1_782_043_200_000, |lat| -lat);
        assert!(path.starts_with("M-180 90") && path.ends_with("L180 90 Z"), "{path}");
        let greenwich = path.split(" L0 ").nth(1).unwrap().split(' ').next().unwrap();
        assert!((greenwich.parse::<f64>().unwrap() - 66.5).abs() < 1.5, "{greenwich}");
    }

    #[test]
    fn features_take_the_value_of_the_row_with_their_id() {
        use crate::ui::panels::{traces::tests::text, xychart::tests::column};
        let frames = [(
            "A".to_owned(),
            crate::frame::Frame::new("", vec![text("code", &["ID"]), column("users", &[5.0])]),
        )];
        let panel = json!({});
        let panel = Panel {
            page: &Default::default(),
            id: "p",
            title: "",
            unit: "",
            json: &panel,
            series: &[],
            frames: &frames,
            range: (0, 0),
        };
        let square = |id: &str| {
            json!({ "type": "Feature", "id": id,
                "geometry": { "type": "Polygon", "coordinates": [[[0, 0], [1, 0], [1, 1]]] } })
        };
        let document = json!({ "features": [square("ID"), square("SG")] });
        let found = areas(
            &panel,
            &document,
            "code",
            &Options::read(&json!({})),
            |lat| -lat,
            &json!({}),
        );
        assert_eq!(found[0].title.trim(), "ID: 5");
        assert_eq!(found[1].title, "SG");
    }

    #[test]
    fn geojson_becomes_one_path() {
        let document = json!({ "type": "FeatureCollection", "features": [
            { "type": "Feature", "geometry": { "type": "Polygon", "coordinates": [[[0, 0], [10, 0], [0, 10]]] } },
            { "type": "Feature", "geometry": { "type": "Point", "coordinates": [5, 5] } }] });
        let (path, whole) = shapes(&document, |lat| -lat);
        assert!(whole);
        assert_eq!(path, "M0 -0.0000L10 -0.0000L0 -10.0000ZM5 -5.0000h0.0001");
    }
}
