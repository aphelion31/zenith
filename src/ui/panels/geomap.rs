//! Places on a world outline that ships with Zenith, so no tiles are fetched from anyone.
//! The outline is Natural Earth 1:110m land, which is in the public domain.
//! Dependencies: columns, options. Main: `draw`. Side effects: None.

use crate::data::places::{country, geohash};
use askama::Template;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    Panel,
    canvas_style::colour,
    columns, geolayers,
    geomap_style::{Line, Mark, arrows, is, line, mark, num, symbol},
    standard_look::look,
    tiles::{self, Base},
    vector,
};
use crate::{
    frame::{Frame, Values},
    ui::{options::Options, table::image_source},
};

/// Land in plate carrée: x is longitude, y is latitude upside down.
const LAND: &str = include_str!("../../../static/world-land.path");
/// Middle of each country: two letter code, three letter code, latitude, longitude, name.
/// From Natural Earth 1:110m, which is in the public domain. It leaves out the smallest ones, so
/// those were added by hand.
const MAX_LAYERS: usize = 8;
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
    /// Which layer it belongs to, and that layer's name.
    style: usize,
    layer: String,
    /// Drawn as a soft spot, for a heatmap layer.
    spot: bool,
    /// An uploaded picture drawn in place of the mark.
    picture: Option<String>,
    link: Option<(String, String, bool)>,
    mark: Mark,
    /// Whether its name shows under the pointer.
    tip: bool,
    /// The layer's own opacity.
    faded: Option<f64>,
}

#[derive(Template)]
#[template(path = "panel_geomap.html")]
struct View<'a> {
    id: &'a str,
    title: &'a str,
    land: &'a str,
    view: String,
    places: Vec<Place>,
    /// (style, name) of each layer, when there is more than one.
    layers: Vec<(usize, String)>,
    cut: bool,
    /// Rows without a position.
    lost: usize,
    routes: Vec<Line>,
    notes: Vec<String>,
    /// The script adds its zoom buttons.
    zoom: bool,
    /// How many kilometres the saved view is wide at its middle.
    wide: Option<u32>,
    /// The wheel zooms, two clicks measure.
    wheel: bool,
    measure: bool,
    /// The middle and zoom of the saved view, for those who ask to see them.
    debug: Option<String>,
    /// The dashboard variable the view's bounds can be put in.
    variable: Option<&'a str>,
    /// Moves together with the other maps that share their view.
    shared: bool,
    /// The world continues east and west of itself.
    repeat: bool,
    /// Without a basemap address the outline that ships with Zenith is drawn.
    mercator: bool,
    tiles: Vec<Tile>,
    /// Where the script asks for more tiles as the view moves.
    tile_base: &'a str,
    tile_query: &'a str,
    tile_night: &'a str,
    /// The vector basemap of the saved view, made by `vector`, and where the script asks for more.
    basemap: &'a str,
    vector_base: &'a str,
    night: String,
    night_fill: Option<String>,
    /// Where the sun stands overhead, when its layer asks.
    sun: Option<(f64, f64, f64)>,
    /// The paths of the GeoJSON layers and of the network links.
    shapes: Vec<Line>,
    links: Vec<Line>,
    tile_opacity: f64,
    photos: Vec<geolayers::Photo>,
    areas: Vec<geolayers::Area>,
    credit: &'a str,
}

struct Tile {
    href: String,
    x: f64,
    y: f64,
    size: f64,
}

const MAX_TILES: usize = 32;

/// Web Mercator in the same units as the longitude, which web tiles are drawn in.
fn mercator(lat: f64) -> f64 {
    let lat = lat.clamp(-85.0511, 85.0511).to_radians();
    (std::f64::consts::FRAC_PI_4 + lat / 2.0).tan().ln().to_degrees()
}

/// The tiles `(z, x, y)` under the box at `left`, `top` that is `width` wide and half as high.
fn grid(zoom: f64, left: f64, top: f64, width: f64) -> Vec<(u32, u32, u32)> {
    // About four tiles across.
    let z = (zoom.round() as u32 + 1).min(tiles::DEEPEST);
    let count = 1u32 << z;
    let size = 360.0 / f64::from(count);
    let at = |v: f64| ((v + 180.0) / size).floor().clamp(0.0, f64::from(count - 1)) as u32;
    // A view that ends on the edge of a tile does not show the next one.
    let last = |v: f64| (((v + 180.0) / size).ceil() - 1.0).clamp(0.0, f64::from(count - 1)) as u32;
    let rows = at(top)..=last(top + width / 2.0);
    let columns = at(left)..=last(left + width);
    rows.flat_map(|row| columns.clone().map(move |column| (z, column, row)))
        .take(MAX_TILES)
        .collect()
}

fn images(base: &str, query: &str, zoom: f64, left: f64, top: f64, width: f64) -> Vec<Tile> {
    grid(zoom, left, top, width)
        .into_iter()
        .map(|(z, column, row)| {
            let size = 360.0 / f64::from(1u32 << z);
            Tile {
                href: format!("{base}/{z}/{column}/{row}{query}"),
                x: f64::from(column) * size - 180.0,
                y: f64::from(row) * size - 180.0,
                size,
            }
        })
        .collect()
}

/// The saved view: its zoom, its width in degrees and its middle as (latitude, longitude).
fn saved(panel: &Value) -> (f64, f64, f64, f64) {
    saved_view(&panel["options"]["view"])
}

fn saved_view(view: &Value) -> (f64, f64, f64, f64) {
    let zoom = num(&view["zoom"]).unwrap_or(1.0).clamp(1.0, MAX_ZOOM);
    let width = 360.0 / 2f64.powf(zoom - 1.0);
    let lat = num(&view["lat"]).unwrap_or(0.0).clamp(-90.0, 90.0);
    let lon = num(&view["lon"]).unwrap_or(0.0).clamp(-180.0, 180.0);
    (zoom, width, lat, lon)
}

/// The named places a view can be centred on: (id, latitude, longitude, zoom).
const PRESETS: &[(&str, f64, f64, f64)] = &[
    ("zero", 0.0, 0.0, 1.0),
    ("north-america", 40.0, -100.0, 4.0),
    ("south-america", -20.0, -60.0, 3.0),
    ("europe", 46.0, 14.0, 4.0),
    ("africa", 0.0, 30.0, 3.0),
    ("west-asia", 26.0, 53.0, 4.0),
    ("s-asia", 19.5, 80.0, 4.0),
    ("se-asia", 10.0, 106.0, 4.0),
    ("e-asia", 33.0, 120.0, 4.0),
    ("australia", -25.0, 135.0, 4.0),
    ("oceania", -10.0, -140.0, 3.0),
];

/// The view that is drawn, as `saved` with the named places, the fit to the data and the zoom
/// limits applied.
fn framed(view: &Value, places: &[Place]) -> (f64, f64, f64, f64) {
    let (mut zoom, _, mut lat, mut lon) = saved_view(view);
    let id = view["id"].as_str().unwrap_or_default();
    if let Some(preset) = PRESETS.iter().find(|p| p.0 == id) {
        (lat, lon) = (preset.1, preset.2);
        zoom = num(&view["zoom"]).unwrap_or(preset.3);
    } else if id == "fit" {
        let wanted = view["layer"].as_str().unwrap_or_default();
        let all = !is(&view["allLayers"], false);
        let mut chosen: Vec<&Place> = places.iter().filter(|p| all || p.layer == wanted).collect();
        if !all && is(&view["lastOnly"], true) {
            chosen.drain(..chosen.len().saturating_sub(1));
        }
        if !chosen.is_empty() {
            let span = |of: fn(&Place) -> f64| {
                let found = chosen.iter().map(|p| of(p));
                found.fold((f64::MAX, f64::MIN), |s, v| (s.0.min(v), s.1.max(v)))
            };
            let (west, east) = span(|p| p.lon);
            let (south, north) = span(|p| p.lat);
            (lat, lon) = ((south + north) / 2.0, (west + east) / 2.0);
            let padding = num(&view["padding"]).unwrap_or(5.0).max(0.0);
            let needed = (east - west).max((north - south) * 2.0) * (1.0 + padding / 100.0);
            let most = num(&view["zoom"]).or_else(|| num(&view["maxZoom"])).unwrap_or(15.0);
            zoom = ((360.0 / needed.max(1e-6)).log2() + 1.0).min(most);
        }
    }
    let low = num(&view["minZoom"]).filter(|z| *z > 0.0).unwrap_or(1.0);
    let high = num(&view["maxZoom"]).filter(|z| *z > 0.0).unwrap_or(MAX_ZOOM);
    let zoom = zoom.min(high).max(low).clamp(1.0, MAX_ZOOM);
    (zoom, 360.0 / 2f64.powf(zoom - 1.0), lat, lon)
}

/// What the panel's choice and the server's settings put under the layers of a map, none for the
/// built-in outline.
pub(in crate::ui) async fn basemap(pool: &PgPool, root: &str, panel: &Value) -> Option<Value> {
    let (found, query, night) = tiles::base(pool, &panel["options"]["basemap"]).await;
    let (url, credit) = match found? {
        Base::Tiles { credit, .. } => {
            let base = format!("{root}/api/geomap/tiles");
            return Some(json!({ "base": base, "query": query, "night": night, "credit": credit }));
        }
        Base::Vector { url, credit } => (url, credit),
    };
    let (zoom, width, lat, lon) = saved(panel);
    // Half the tiles across of an image map, a drawing is sharp at any size.
    let view = grid(zoom - 1.0, lon - width / 2.0, -mercator(lat) - width / 4.0, width);
    Some(match vector::svg(&url, &view).await {
        Ok(svg) => json!({ "vector": format!("{root}/api/geomap/vector"), "svg": svg, "credit": credit }),
        Err(reason) => {
            tracing::warn!(reason, "the vector basemap could not be read");
            json!({ "failed": true })
        }
    })
}

/// The paths of the lines and areas a layer's column of well-known text holds.
fn outlines(panel: &Panel, layer: &Value, project: &dyn Fn(f64) -> f64) -> Vec<String> {
    let mut out = Vec::new();
    let query = layer["filterData"]["options"].as_str();
    for (_, frame) in panel.frames.iter().filter(|f| query.is_none_or(|q| q == f.0)) {
        let Some(name) = column(frame, &layer["location"]["wkt"], &["wkt", "geometry"]) else {
            continue;
        };
        for row in 0..columns::length(frame).min(MAX_PLACES) {
            let text = columns::text(frame, name, row);
            if point(&text).is_some() {
                continue;
            }
            if let Some(shape) = crate::data::places::shape(&text) {
                let (path, _) = geolayers::shapes(&shape, project);
                out.extend(Some(path).filter(|p| !p.is_empty()));
            }
        }
    }
    out
}

/// The position of a `POINT(lon lat)` text.
fn point(text: &str) -> Option<(f64, f64)> {
    let inside = text
        .trim()
        .strip_prefix("POINT")?
        .trim()
        .strip_prefix('(')?
        .strip_suffix(')')?;
    let mut parts = inside.split_whitespace().map(str::parse::<f64>);
    let (lon, lat) = (parts.next()?.ok()?, parts.next()?.ok()?);
    Some((lat, lon))
}

/// The configured column, else the first one with a usual name.
fn column<'a>(frame: &'a Frame, chosen: &Value, usual: &[&str]) -> Option<&'a str> {
    let chosen = chosen.as_str().filter(|c| !c.is_empty());
    frame.fields.iter().map(|f| f.name.as_str()).find(|name| match chosen {
        Some(chosen) => *name == chosen,
        None => usual.iter().any(|u| name.eq_ignore_ascii_case(u)),
    })
}

/// Adds the places of one layer and returns how many rows had no position on the map.
fn places(
    panel: &Panel,
    options: &Options,
    layer: &Value,
    style: usize,
    out: &mut Vec<Place>,
    (project, unit): (&dyn Fn(f64) -> f64, f64),
) -> usize {
    let mut lost = 0;
    let mode = layer["location"]["mode"].as_str().unwrap_or("auto");
    // A chosen way of placing reads only its own columns, `auto` looks for any.
    let at = |part: &str| &layer["location"][part];
    let reads = |way: &str| mode == "auto" || mode == way;
    let label = layer["name"].as_str().unwrap_or_default();
    // A layer may show only the answer of one query.
    let query = layer["filterData"]["options"].as_str();
    for (_, frame) in panel.frames.iter().filter(|f| query.is_none_or(|q| q == f.0)) {
        let lat = column(frame, at("latitude"), &["latitude", "lat"]).filter(|_| reads("coords"));
        let lon = column(frame, at("longitude"), &["longitude", "lon", "lng"]).filter(|_| reads("coords"));
        let hash = column(frame, at("geohash"), &["geohash"]).filter(|_| reads("geohash"));
        let code = column(frame, at("lookup"), &["country", "country_code"]).filter(|_| reads("lookup"));
        let wkt = column(frame, at("wkt"), &["wkt", "geometry"]).filter(|_| mode != "coords");
        // A column named for shapes wins over the coordinates that are only guessed.
        let named = layer["location"]["wkt"].is_string();
        if (lat.is_none() || lon.is_none()) && hash.is_none() && code.is_none() && wkt.is_none() {
            continue;
        }
        let is_place = |n: &str| [lat, lon, hash, code, wkt].contains(&Some(n));
        let value = column(frame, &layer["config"]["style"]["size"]["field"], &["value"]).or_else(|| {
            let numbers = |f: &&crate::frame::Field| matches!(f.values, Values::Number(_)) && !is_place(&f.name);
            frame.fields.iter().find(numbers).map(|f| f.name.as_str())
        });
        let name = frame
            .fields
            .iter()
            .find(|f| matches!(f.values, Values::Text(_)) && !is_place(&f.name))
            .map(|f| f.name.as_str())
            .or(code);
        for i in 0..columns::length(frame) {
            let spot = match (lat, lon, hash) {
                (Some(lat), Some(lon), _) => columns::number(frame, lat, i).zip(columns::number(frame, lon, i)),
                (_, _, Some(hash)) => geohash(&columns::text(frame, hash, i)),
                _ => code.and_then(|code| {
                    let list = crate::data::places::listed(&layer["location"]["gazetteer"]).ok()?;
                    list.find(&columns::text(frame, code, i)).map(|place| place.at)
                }),
            };
            let shaped = wkt.and_then(|w| point(&columns::text(frame, w, i)));
            let spot = if named { shaped.or(spot) } else { spot.or(shaped) };
            // A line or an area is drawn by `outlines`, it has no mark and is not lost.
            if spot.is_none() && wkt.is_some_and(|w| crate::data::places::shape(&columns::text(frame, w, i)).is_some())
            {
                continue;
            }
            let Some((lat, lon)) = spot.filter(|(a, b)| a.abs() <= 90.0 && b.abs() <= 180.0) else {
                lost += 1;
                continue;
            };
            let value_field = value;
            let value = value.and_then(|v| columns::number(frame, v, i));
            let measured = value_field.unwrap_or_default();
            let dressed = look(panel, options, measured, value, out.len());
            let y = project(lat);
            let config = &layer["config"];
            let mut mark = mark(panel, frame, i, options, &config["style"], (lon, y), unit);
            if layer["type"] == "heatmap" {
                // The weight of a row sets how strong its spot is, radius and blur how wide.
                let weight = &config["weight"];
                let strength = match weight["field"].as_str().and_then(|f| columns::number(frame, f, i)) {
                    Some(v) => {
                        let low = num(&weight["min"]).unwrap_or(0.0);
                        let high = num(&weight["max"]).unwrap_or(1.0);
                        (v / high.max(f64::MIN_POSITIVE)).max(low).min(1.0)
                    }
                    None => num(&weight["fixed"]).unwrap_or(1.0),
                };
                if !weight.is_null() {
                    mark.opacity = Some((0.6 * strength).clamp(0.0, 1.0));
                }
                if num(&config["radius"]).is_some() || num(&config["blur"]).is_some() {
                    let px = num(&config["radius"]).unwrap_or(5.0) + num(&config["blur"]).unwrap_or(15.0);
                    mark.radius = Some(px.clamp(0.0, 200.0) * unit);
                }
            }
            if layer["type"] == "last-point-tracker" {
                let icon = config["icon"].as_str().unwrap_or_default();
                mark.path = symbol(icon, lon, y, mark.radius.unwrap_or(6.0 * unit)).unwrap_or_default();
                mark.picture = Some(icon)
                    .filter(|path| path.starts_with("/files/"))
                    .and_then(|path| image_source(path, panel.page.root.as_deref()));
            }
            let mut shown = name.map(|n| columns::text(frame, n, i)).unwrap_or_default();
            if let Some(title) = &dressed.title {
                shown = format!("{shown} {title}").trim_start().to_owned();
            }
            out.push(Place {
                name: shown,
                link: dressed.link,
                lat,
                lon,
                y,
                value,
                text: value
                    .map(|v| {
                        let mapped = options.map(Some(&v.to_string()));
                        mapped.map_or_else(|| options.number(v), |m| m.0)
                    })
                    .or_else(|| options.map(None).map(|m| m.0))
                    .or_else(|| options.no_value.clone())
                    .unwrap_or_default(),
                radius: 0.0,
                level: dressed.class,
                words: dressed.words,
                style,
                layer: label.to_owned(),
                spot: layer["type"] == "heatmap",
                picture: mark.picture.clone(),
                tip: !is(&layer["tooltip"], false) && panel.json["options"]["tooltip"]["mode"] != "none",
                faded: num(&layer["opacity"]).map(|o| o.clamp(0.0, 1.0)),
                mark,
            });
            if out.len() > MAX_PLACES {
                return lost;
            }
        }
    }
    lost
}

pub fn draw(panel: &Panel) -> askama::Result<String> {
    let options = Options::read(panel.json).with(panel.frames, panel.page.root.as_deref());
    let mut found = Vec::new();
    let mut layers = Vec::new();
    let mut lost = 0;
    let mut legend_asked = false;
    let mut routes = Vec::new();
    let mut notes = Vec::new();
    let chosen = panel.json["options"]["layers"].as_array();
    let chosen = chosen
        .filter(|l| !l.is_empty())
        .map_or(&[Value::Null][..], Vec::as_slice);
    let base = panel.json["__tiles"]["base"].as_str();
    let query = panel.json["__tiles"]["query"].as_str().unwrap_or_default();
    let vector_base = panel.json["__tiles"]["vector"].as_str();
    if let Some(kind) = panel.json["options"]["basemap"]["type"].as_str()
        && kind != "default"
        && !matches!(
            tiles::layer(&panel.json["options"]["basemap"]),
            Some(Base::Tiles { .. })
        )
    {
        notes.push(format!(
            "Base layer {kind} is not available, the server's default is drawn."
        ));
    }
    let web = base.is_some() || vector_base.is_some();
    if panel.json["__tiles"]["failed"] == true {
        notes.push("The vector basemap could not be read. The server log says why.".into());
    }
    let project = |lat: f64| if web { -mercator(lat) } else { -lat };
    let (_, width, _, _) = saved(panel.json);
    let unit = width / 600.0;
    let mut night = String::new();
    let mut shapes = Vec::new();
    let mut links = Vec::new();
    let mut night_fill = None;
    let mut sun = None;
    let mut photos = Vec::new();
    let mut areas = Vec::new();
    for (i, layer) in chosen.iter().take(MAX_LAYERS).enumerate() {
        match layer["type"].as_str().unwrap_or_default() {
            // The night at the end of the range.
            "dayNight" | "night" => {
                let config = &layer["config"];
                if is(&config["show"], false) {
                    continue;
                }
                let at = match config["show"].as_str() {
                    Some("from") => panel.range.0,
                    _ => panel.range.1,
                };
                night = geolayers::night(at, project);
                night_fill = config["nightColor"].as_str().and_then(colour);
                if is(&config["sun"], true) {
                    let (lat, lon) = geolayers::sun(at);
                    sun = Some((lon, project(lat), 6.0 * unit));
                }
                continue;
            }
            "geojson" => {
                let src = layer["config"]["src"].as_str().unwrap_or_default();
                // Fetched by the server before drawing, or written into the panel.
                let document = match &layer["config"]["geojson"] {
                    Value::Null => &panel.json["__geojson"][src],
                    written => written,
                };
                let config = &layer["config"];
                let ruled = config["rules"].as_array().is_some_and(|r| !r.is_empty());
                // Rules style each feature apart.
                let parts = match document["features"].as_array() {
                    Some(features) if ruled => features.iter().take(MAX_PLACES).collect(),
                    _ => vec![document],
                };
                let mut whole = true;
                let mut drawn = false;
                for part in parts {
                    let (path, fitted) = geolayers::shapes(part, project);
                    whole &= fitted;
                    if !path.is_empty() {
                        drawn = true;
                        shapes.push(line(path, "shape", geolayers::ruled(part, config)));
                    }
                }
                if !drawn {
                    notes.push(
                        "A GeoJSON layer could not be read. It takes an http or https address of a public host.".into(),
                    );
                }
                if !whole {
                    notes.push("Only the first 20000 points of a GeoJSON layer are drawn.".into());
                }
                continue;
            }
            "dynamic-geojson" => {
                let src = layer["config"]["src"].as_str().unwrap_or_default();
                let column = layer["config"]["idField"]
                    .as_str()
                    .filter(|c| !c.is_empty())
                    .unwrap_or("id");
                let config = &layer["config"];
                let document = match &config["geojson"] {
                    Value::Null => &panel.json["__geojson"][src],
                    written => written,
                };
                areas = geolayers::areas(panel, document, column, &options, project, config);
                if areas.is_empty() {
                    notes.push(
                        "A GeoJSON layer could not be read. It takes an http or https address of a public host.".into(),
                    );
                }
                continue;
            }
            "photos" => {
                let column = layer["config"]["src"]
                    .as_str()
                    .filter(|c| !c.is_empty())
                    .unwrap_or("src");
                photos = geolayers::photos(panel, column, project, &layer["config"], unit);
                continue;
            }
            "network" => {
                let config = &layer["config"];
                let edges = &config["edgeStyle"];
                let (d, segments) = geolayers::links(panel, project);
                let mut drawn = line(d, "route", edges);
                let way = num(&config["arrow"]).unwrap_or(0.0);
                let size = num(&edges["size"]["fixed"]).unwrap_or(5.0).clamp(1.0, 50.0) * 1.5 * unit;
                drawn.arrows = arrows(segments.into_iter(), way, size);
                links.push(drawn);
            }
            // The map under the layers is the server's, whatever the panel names.
            "basemap" | "default" | "carto" | "xyz" | "osm-standard" | "esri-xyz" | "protomaps" => continue,
            _ => {}
        }
        let before = found.len();
        lost += places(panel, &options, layer, i % 4, &mut found, (&project, unit));
        if layer["location"]["mode"] != "coords" {
            let style = &layer["config"]["style"];
            shapes.extend(
                outlines(panel, layer, &project)
                    .into_iter()
                    .map(|d| line(d, "shape", style)),
            );
        }
        // Only where it was last.
        if layer["type"] == "last-point-tracker" && found.len() > before + 1 {
            found.drain(before..found.len() - 1);
        }
        match layer["type"].as_str().unwrap_or("markers") {
            "markers" | "heatmap" | "network" | "last-point-tracker" => {}
            "route" => {
                let path: Vec<String> = found[before..]
                    .iter()
                    .take(MAX_PLACES)
                    .map(|p| format!("{} {}", p.lon, p.y))
                    .collect();
                let config = &layer["config"];
                let style = &config["style"];
                let mut drawn = line(format!("M{}", path.join(" L")), &format!("route s{}", i % 4), style);
                let way = num(&config["arrow"]).unwrap_or(0.0);
                let size = num(&style["size"]["fixed"]).unwrap_or(5.0).clamp(1.0, 50.0) * 1.5 * unit;
                let spots: Vec<(f64, f64)> = found[before..].iter().take(MAX_PLACES).map(|p| (p.lon, p.y)).collect();
                drawn.arrows = arrows(spots.windows(2).map(|w| [w[0], w[1]]), way, size);
                routes.push(drawn);
            }
            other => notes.push(format!("Layer type {other} is not available, it is drawn as markers.")),
        }
        let legend = &layer["config"]["showLegend"];
        legend_asked |= is(legend, true);
        if !is(legend, false) {
            layers.push((
                i % 4,
                layer["name"]
                    .as_str()
                    .filter(|n| !n.is_empty())
                    .map_or_else(|| format!("Layer {}", i + 1), str::to_owned),
            ));
        }
    }
    if layers.len() < 2 && !legend_asked {
        layers.clear();
    }
    let mut places = found;
    let cut = places.len() > MAX_PLACES;
    places.truncate(MAX_PLACES);
    let view = &panel.json["options"]["view"];
    let (zoom, width, lat, lon) = framed(view, &places);
    let top = places.iter().filter_map(|p| p.value).fold(0.0, f64::max);
    for place in &mut places {
        // Area grows with the value, the smallest mark stays visible.
        let share = place
            .value
            .map_or(0.0, |v| if top > 0.0 { (v / top).max(0.0) } else { 0.0 });
        let size = if place.spot { 4.0 } else { 1.0 };
        place.radius = place
            .mark
            .radius
            .unwrap_or(size * width / 360.0 * (2.0 + 4.0 * share.sqrt()));
        place.mark.opacity = place.mark.opacity.or(place.faded);
    }
    let middle = project(lat);
    let (left, top) = (lon - width / 2.0, middle - width / 4.0);
    View {
        tiles: base
            // A layer of one's own may have no tiles above or below some zoom.
            .filter(|_| num(&panel.json["options"]["basemap"]["config"]["minZoom"]).is_none_or(|z| zoom >= z))
            .map_or_else(Vec::new, |base| {
                let most = num(&panel.json["options"]["basemap"]["config"]["maxZoom"]).filter(|z| *z >= 1.0);
                images(base, query, most.map_or(zoom, |z| zoom.min(z)), left, top, width)
            }),
        wheel: panel.json["options"]["controls"]["mouseWheelZoom"] != false,
        measure: panel.json["options"]["controls"]["showMeasure"] == true,
        debug: (panel.json["options"]["controls"]["showDebug"] == true)
            .then(|| format!("Middle {lat:.4}, {lon:.4}. Zoom {zoom:.2}.")),
        variable: (view["dashboardVariable"] == true)
            .then(|| view["dashboardVariableName"].as_str())
            .flatten()
            .filter(|n| !n.is_empty()),
        repeat: view["noRepeat"] != true,
        shared: view["shared"] == true,
        tile_base: base.unwrap_or_default(),
        tile_query: query,
        tile_night: panel.json["__tiles"]["night"].as_str().unwrap_or_default(),
        mercator: web,
        basemap: panel.json["__tiles"]["svg"].as_str().unwrap_or_default(),
        vector_base: vector_base.unwrap_or_default(),
        zoom: panel.json["options"]["controls"]["showZoom"] != false,
        wide: (panel.json["options"]["controls"]["showScale"] == true)
            .then(|| (width * 111.32 * lat.to_radians().cos()).round().max(1.0) as u32),
        night,
        night_fill,
        sun,
        tile_opacity: num(&panel.json["options"]["basemap"]["opacity"]).map_or(1.0, |o| o.clamp(0.0, 1.0)),
        shapes,
        links,
        photos,
        areas,
        credit: panel.json["__tiles"]["credit"]
            .as_str()
            .filter(|_| panel.json["options"]["controls"]["showAttribution"] != false)
            .unwrap_or_default(),
        id: panel.id,
        title: panel.title,
        land: LAND,
        view: format!("{left} {top} {width} {}", width / 2.0),
        places,
        layers,
        cut,
        lost,
        routes,
        notes,
    }
    .render()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::data::places::COUNTRIES;
    use crate::ui::panels::{traces::tests::text, xychart::tests::column};

    #[test]
    fn tiles_cover_the_view_and_no_more_than_the_world() {
        assert!(mercator(0.0).abs() < 1e-9 && (mercator(85.0511) - 180.0).abs() < 0.01);
        let found = images("/z/api/geomap/tiles", "", 1.0, -180.0, -90.0, 360.0);
        assert_eq!(found.len(), 8);
        assert_eq!(found[0].href, "/z/api/geomap/tiles/2/0/1");
    }

    #[test]
    fn a_vector_basemap_takes_the_place_of_the_outline() {
        let drawing = "<svg class=\"vt\"></svg>";
        let page = |found: Value| {
            let json = json!({ "options": { "layers": [{ "type": "protomaps" }] }, "__tiles": found });
            draw(&Panel {
                page: &Default::default(),
                id: "p",
                title: "Map",
                unit: "",
                json: &json,
                series: &[],
                frames: &[],
                range: (0, 1),
            })
            .unwrap()
        };
        let html = page(json!({ "vector": "/z/api/geomap/vector", "svg": drawing, "credit": "OSM" }));
        for part in [
            "data-vector=\"/z/api/geomap/vector\"",
            "data-mercator",
            drawing,
            "Map: OSM.",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains("class=\"land\""), "{html}");
        let html = page(json!({ "failed": true }));
        assert!(
            html.contains("class=\"land\"") && html.contains("could not be read"),
            "{html}"
        );
        assert!(!html.contains("Layer type"), "{html}");
    }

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
        assert_eq!(country("idn"), country("Indonesia"));
        assert!(country("ID").is_some() && country("SG").is_some() && country("zz").is_none());
        let mut codes: Vec<&str> = COUNTRIES.lines().filter_map(|line| line.split('\t').next()).collect();
        codes.dedup();
        assert_eq!(codes.len(), COUNTRIES.lines().count());
        assert!(COUNTRIES.lines().all(|line| line.split('\t').count() == 5));
        let frames = [(
            "A".to_owned(),
            Frame::new("", vec![text("country", &["ID", "zz"]), column("n", &[1.0, 2.0])]),
        )];
        let json = json!({ "options": { "layers": [{ "name": "Sales" }, { "name": "Other", "filterData": { "options": "B" } }] } });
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
            html.contains("s0\"") && html.contains("Sales") && html.contains("<td>ID</td>"),
            "{html}"
        );
        assert!(html.contains("Not on the map: 1"), "{html}");
        let json = json!({ "options": { "layers": [{ "type": "route" }, { "type": "heatmap" }, { "type": "fog" }] } });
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
        for part in ["class=\"route", "spot", "Layer type fog", "data-zoom"] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
    }

    #[test]
    fn map_controls_reach_the_page() {
        let json = json!({ "options": { "controls": { "showMeasure": true, "showDebug": true, "mouseWheelZoom": false },
            "view": { "dashboardVariable": true, "dashboardVariableName": "area" } } });
        let html = crate::ui::panels::xychart::tests::drawn(draw, json["options"].clone(), vec![]);
        for part in ["data-measure", "Zoom 1.00", "data-view-variable=\"area\""] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(!html.contains("data-wheel"), "{html}");
    }
}
