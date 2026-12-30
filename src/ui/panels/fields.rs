//! The editor boxes of the panel kinds that live in this folder, and writing them back.
//! Dependencies: askama (templates/panel_fields.html). Main: `form`, `apply`. Side effects: None.

use std::collections::HashMap;

use askama::Template;
use serde_json::{Value, json};

enum Input {
    Flag(bool),
    Text,
    Number,
    /// A number that may have a sign and decimals.
    Decimal,
    /// Several words, separated by commas.
    List,
    /// Written as JSON. What does not parse is kept as text, so nothing typed is lost.
    Json,
    /// A whole number that may have a sign.
    Signed,
    /// A list of objects, one row of boxes each: (path in the object, label, what it holds).
    Rows(&'static [(&'static str, &'static str, Cell)]),
    /// (stored value, label). The first is the default.
    Choice(&'static [(&'static str, &'static str)]),
}

#[derive(Clone, Copy)]
enum Cell {
    Text,
    Decimal,
}

/// Rows offered and read at most, and how many empty ones follow the stored ones.
const MOST_ROWS: usize = 20;
const SPARE_ROWS: usize = 2;

/// (path below `options`, or from the panel when it starts with `fieldConfig.`, label, input).
type Spec = (&'static str, &'static str, Input);

const FIELD_MIN_MAX: Spec = (
    "fieldConfig.defaults.fieldMinMax",
    "Each field spans its own lowest and highest",
    Input::Flag(false),
);

/// How a scatter plot draws, where panels keep it for one field or all.
const SCATTER: &[Spec] = &[
    (
        "fieldConfig.defaults.color.seriesBy",
        "Colour of a series follows its",
        Input::Choice(&[
            ("last", "Latest value"),
            ("min", "Lowest value"),
            ("max", "Highest value"),
        ]),
    ),
    ("fieldConfig.defaults.noValue", "Text for no value", Input::Text),
    (
        "fieldConfig.defaults.custom.pointSize.min",
        "Smallest point",
        Input::Number,
    ),
    (
        "fieldConfig.defaults.custom.pointSize.max",
        "Largest point",
        Input::Number,
    ),
    (
        "fieldConfig.defaults.custom.pointStrokeWidth",
        "Point outline width",
        Input::Number,
    ),
    (
        "fieldConfig.defaults.custom.fillOpacity",
        "Point fill opacity, 0 to 100",
        Input::Number,
    ),
    (
        "fieldConfig.defaults.custom.lineStyle.dash",
        "Dash and gap lengths, in pixels",
        Input::Json,
    ),
    (
        "fieldConfig.defaults.custom.scaleDistribution.type",
        "Scale",
        Input::Choice(&[
            ("linear", "Linear"),
            ("log", "Logarithmic"),
            ("symlog", "Symmetric logarithmic"),
        ]),
    ),
    (
        "fieldConfig.defaults.custom.scaleDistribution.log",
        "Base of the logarithm",
        Input::Number,
    ),
    (
        "fieldConfig.defaults.custom.scaleDistribution.linearThreshold",
        "Linear around zero, up to",
        Input::Decimal,
    ),
];

/// How a column of a manual pair is picked.
const MATCHERS: &[(&str, &str)] = &[
    ("", "By its name"),
    ("byRegexp", "By a regular expression"),
    ("byType", "By its type"),
];

fn specs(kind: &str) -> &'static [Spec] {
    match kind {
        "alertlist" => &[
            (
                "viewMode",
                "Show",
                Input::Choice(&[("list", "Rules"), ("stat", "Number of alerts")]),
            ),
            ("maxItems", "Most rules shown", Input::Number),
            (
                "showInactiveAlerts",
                "Also rules that are not firing",
                Input::Flag(false),
            ),
            (
                "sortOrder",
                "Order",
                Input::Choice(&[
                    ("1", "Name, A to Z"),
                    ("2", "Name, Z to A"),
                    ("3", "Most urgent first"),
                    ("4", "Oldest alert first"),
                    ("5", "Newest alert first"),
                ]),
            ),
            ("alertName", "Rule name contains", Input::Text),
            (
                "alertInstanceLabelFilter",
                "Alert labels, such as {team=\"db\"}",
                Input::Text,
            ),
            ("folder.uid", "Folder uid", Input::Text),
            ("datasource", "Data source name or uid", Input::Text),
            (
                "statColorMode",
                "Colour of the number",
                Input::Choice(&[
                    ("value", "The number"),
                    ("background", "The number and its box"),
                    ("none", "No colour"),
                ]),
            ),
            (
                "statThresholds.steps",
                "Threshold of the number",
                Input::Rows(&[("value", "From", Cell::Decimal), ("color", "Colour", Cell::Text)]),
            ),
            (
                "statValueMappings",
                "Value mappings of the number, as JSON",
                Input::Json,
            ),
            ("dashboardAlerts", "Only alerts of this dashboard", Input::Flag(false)),
            (
                "groupMode",
                "Grouping",
                Input::Choice(&[("default", "By rule"), ("custom", "By labels")]),
            ),
            ("groupBy", "Labels to group by", Input::List),
            ("stateFilter.firing", "Firing", Input::Flag(true)),
            ("stateFilter.pending", "Pending", Input::Flag(true)),
            ("stateFilter.recovering", "Recovering", Input::Flag(false)),
            ("stateFilter.noData", "No data", Input::Flag(false)),
            ("stateFilter.error", "Error", Input::Flag(true)),
            ("stateFilter.normal", "Normal", Input::Flag(false)),
        ],
        "annolist" => &[
            ("limit", "Most annotations shown", Input::Number),
            ("tags", "Tags", Input::List),
            ("onlyFromThisDashboard", "Only from this dashboard", Input::Flag(false)),
            ("onlyInTimeRange", "Only in the time range", Input::Flag(false)),
            ("showUser", "Show who wrote it", Input::Flag(true)),
            ("showTime", "Show the time", Input::Flag(true)),
            ("showTags", "Show tags", Input::Flag(true)),
            ("navigateToPanel", "Link opens the panel alone", Input::Flag(true)),
            (
                "navigateBefore",
                "Link shows this long before, such as 10m",
                Input::Text,
            ),
            ("navigateAfter", "Link shows this long after", Input::Text),
        ],
        "dashlist" => &[
            ("showStarred", "Starred dashboards", Input::Flag(true)),
            ("showSearch", "Search results", Input::Flag(false)),
            ("showRecentlyViewed", "Recently viewed", Input::Flag(false)),
            ("showHeadings", "Headings", Input::Flag(true)),
            ("showFolderNames", "Folder names", Input::Flag(true)),
            ("maxItems", "Most dashboards shown", Input::Number),
            ("query", "Search for a title", Input::Text),
            ("tags", "Search tags", Input::List),
            ("folderUID", "Search in folder uid", Input::Text),
            ("folderId", "Search in folder id, the older way", Input::Signed),
            ("keepTime", "Links keep the time range", Input::Flag(false)),
            ("includeVars", "Links keep variables", Input::Flag(false)),
        ],
        "news" => &[
            ("showImage", "Show pictures", Input::Flag(true)),
            ("feedUrl", "Feed address, RSS or Atom", Input::Text),
        ],
        "logstable" => &[
            (
                "fieldConfig.defaults.filterable",
                "Offer to show only one value",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.fieldMinMax",
                "Each column has its own scale",
                Input::Flag(false),
            ),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
            ("showControls", "Offer the lines as a file", Input::Flag(false)),
            ("permalinkedLogId", "Id of the line to mark", Input::Text),
            ("logDetailsWidth", "Width of the labels column in pixels", Input::Number),
            ("showCopyLogLink", "Link to each line", Input::Flag(true)),
            (
                "hoverOverflow",
                "Show a cut line in full under the pointer",
                Input::Flag(false),
            ),
            (
                "sortOrder",
                "Order",
                Input::Choice(&[("Descending", "Newest first"), ("Ascending", "Oldest first")]),
            ),
            ("displayedFields", "Labels shown as columns", Input::List),
            ("wrapText", "Wrap long lines", Input::Flag(false)),
            ("enableLogDetails", "Show all labels of a line", Input::Flag(true)),
            ("allowDownload", "Offer the lines as a file", Input::Flag(false)),
        ],
        "debug" => &[
            ("counters.render", "Count renders", Input::Flag(true)),
            ("counters.dataChanged", "Count changes of data", Input::Flag(true)),
            ("counters.schemaChanged", "Count changes of columns", Input::Flag(true)),
            (
                "mode",
                "Show",
                Input::Choice(&[
                    ("render", "Results"),
                    ("State", "Panel JSON"),
                    ("ThrowError", "A test error"),
                ]),
            ),
        ],
        "live" => &[
            ("publish", "Offer to send a message", Input::Flag(false)),
            (
                "channel.scope",
                "Channel kind",
                Input::Choice(&[("stream", "Stream"), ("dashboard", "Dashboard changes")]),
            ),
            ("channel.namespace", "Stream name", Input::Text),
            ("channel.path", "Dashboard uid", Input::Text),
            (
                "display",
                "Messages as",
                Input::Choice(&[
                    ("raw", "One line each"),
                    ("json", "Indented JSON"),
                    ("none", "Count only"),
                ]),
            ),
        ],
        "status-history" => &[
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            (
                "showValue",
                "Text in cells",
                Input::Choice(&[("auto", "Shown"), ("never", "Hidden")]),
            ),
            ("rowHeight", "Box height, 0.1 to 1", Input::Decimal),
            ("colWidth", "Box width, 0.1 to 1", Input::Decimal),
            ("lineWidth", "Outline width", Input::Number),
            ("fillOpacity", "Fill strength, 10 to 100", Input::Number),
            ("perPage", "Series per page", Input::Number),
            (
                "fieldConfig.defaults.custom.fillOpacity",
                "Fill strength, 10 to 100",
                Input::Number,
            ),
            ("fieldConfig.defaults.custom.lineWidth", "Outline width", Input::Number),
        ],
        "trend" => &[("xField", "Column along the bottom", Input::Text)],
        "xychart" => &[
            (
                "mapping",
                "Series",
                Input::Choice(&[("auto", "Every number column"), ("manual", "The pairs below")]),
            ),
            (
                "series",
                "Pair",
                Input::Rows(&[
                    ("x.matcher.options", "Column along the bottom", Cell::Text),
                    ("y.matcher.options", "Column up", Cell::Text),
                    ("size.matcher.options", "Column that sizes the points", Cell::Text),
                ]),
            ),
            (
                "series.0.x.matcher.id",
                "Column along the bottom is picked",
                Input::Choice(MATCHERS),
            ),
            ("series.0.y.matcher.id", "Column up is picked", Input::Choice(MATCHERS)),
            (
                "series.0.size.matcher.id",
                "Size column is picked",
                Input::Choice(MATCHERS),
            ),
            (
                "series.0.color.matcher.id",
                "Colour column is picked",
                Input::Choice(MATCHERS),
            ),
            (
                "series.0.color.matcher.options",
                "Column that colours the points",
                Input::Text,
            ),
            ("series.0.name.fixed", "Name of the pair", Input::Text),
            (
                "series.0.frame.matcher.id",
                "Frame is picked",
                Input::Choice(&[
                    ("", "Every frame"),
                    ("byIndex", "By its place, from 0"),
                    ("byRefId", "By its query"),
                ]),
            ),
            ("series.0.frame.matcher.options", "Frame place or query", Input::Text),
            ("xField", "Column along the bottom", Input::Text),
            (
                "show",
                "Draw",
                Input::Choice(&[("points", "Points"), ("lines", "Lines"), ("points+lines", "Both")]),
            ),
            ("pointSize.fixed", "Point size", Input::Number),
            ("sizeField", "Column that sizes the points", Input::Text),
            ("pointSize.min", "Smallest point", Input::Number),
            ("pointSize.max", "Largest point", Input::Number),
            (
                "pointShape",
                "Point shape",
                Input::Choice(&[
                    ("", "One per series"),
                    ("circle", "Circle"),
                    ("square", "Square"),
                    ("triangle", "Triangle"),
                    ("diamond", "Diamond"),
                ]),
            ),
            (
                "lineStyle.fill",
                "Line style",
                Input::Choice(&[
                    ("", "One per series"),
                    ("solid", "Solid"),
                    ("dash", "Dashed"),
                    ("dot", "Dotted"),
                    ("accessible", "A pattern per series, for colour blindness"),
                ]),
            ),
            ("lineWidth", "Line width, 1 to 6", Input::Number),
        ],
        "candlestick" => &[
            (
                "colors.flat",
                "Colour of a period that ends where it started",
                Input::Text,
            ),
            (
                "mode",
                "Show",
                Input::Choice(&[
                    ("candles+volume", "Prices and volume"),
                    ("candles", "Prices"),
                    ("volume", "Volume"),
                ]),
            ),
            (
                "candleStyle",
                "Style",
                Input::Choice(&[("candles", "Candles"), ("ohlcbars", "Bars with ticks")]),
            ),
            (
                "colorStrategy",
                "Rose or fell compared with",
                Input::Choice(&[("open-close", "The open"), ("close-close", "The close before")]),
            ),
            ("fields.open", "Open column", Input::Text),
            ("fields.high", "High column", Input::Text),
            ("fields.low", "Low column", Input::Text),
            ("fields.close", "Close column", Input::Text),
            ("fields.volume", "Volume column", Input::Text),
            (
                "colors.up",
                "Colour when rose",
                Input::Choice(&[
                    ("", "Green"),
                    ("blue", "Blue"),
                    ("purple", "Purple"),
                    ("orange", "Orange"),
                    ("red", "Red"),
                ]),
            ),
            (
                "colors.down",
                "Colour when fell",
                Input::Choice(&[
                    ("", "Red"),
                    ("orange", "Orange"),
                    ("purple", "Purple"),
                    ("blue", "Blue"),
                    ("green", "Green"),
                ]),
            ),
            (
                "includeAllFields",
                "Draw the other number columns as lines",
                Input::Flag(false),
            ),
        ],
        "geomap" => &[
            ("controls.showAttribution", "Credit the map", Input::Flag(true)),
            ("view.shared", "Move with the other shared maps", Input::Flag(false)),
            ("controls.mouseWheelZoom", "The wheel zooms", Input::Flag(true)),
            ("controls.showMeasure", "Measure between two clicks", Input::Flag(false)),
            ("controls.showDebug", "Say the middle and zoom", Input::Flag(false)),
            (
                "view.dashboardVariable",
                "Put the view in a variable",
                Input::Flag(false),
            ),
            ("view.dashboardVariableName", "That variable", Input::Text),
            ("view.noRepeat", "Show the world only once", Input::Flag(false)),
            (
                "basemap.type",
                "Base layer",
                Input::Choice(&[
                    ("default", "The server's"),
                    ("xyz", "Tiles from an address"),
                    ("osm-standard", "OpenStreetMap"),
                    ("carto", "CARTO"),
                    ("esri-xyz", "ArcGIS"),
                ]),
            ),
            (
                "basemap.config.url",
                "Tile address with {z}, {x} and {y}, for your own tiles or ArcGIS server",
                Input::Text,
            ),
            ("basemap.config.attribution", "Credit of those tiles", Input::Text),
            ("basemap.config.minZoom", "No tiles below this zoom", Input::Decimal),
            ("basemap.config.maxZoom", "Deepest zoom of those tiles", Input::Decimal),
            (
                "basemap.config.server",
                "ArcGIS map",
                Input::Choice(&[
                    ("streets", "Streets"),
                    ("world-imagery", "Imagery"),
                    ("world-physical", "Physical"),
                    ("topo", "Topographic"),
                    ("usa-topo", "USA topographic"),
                    ("ocean", "Ocean"),
                    ("custom", "The address above"),
                ]),
            ),
            (
                "basemap.config.theme",
                "CARTO colours",
                Input::Choice(&[("auto", "As the page"), ("light", "Light"), ("dark", "Dark")]),
            ),
            ("basemap.config.showLabels", "CARTO labels", Input::Flag(true)),
            (
                "layers",
                "Layer",
                Input::Rows(&[
                    (
                        "type",
                        "Kind: markers, route, heatmap, geojson, dynamic-geojson, last-point-tracker, dayNight, network or photos",
                        Cell::Text,
                    ),
                    ("name", "Name", Cell::Text),
                    ("filterData.options", "Query", Cell::Text),
                    ("config.src", "GeoJSON address, or the column of the photos", Cell::Text),
                    ("config.idField", "Column that names the GeoJSON features", Cell::Text),
                    ("config.rules.0.check.property", "Rule: feature property", Cell::Text),
                    (
                        "config.rules.0.check.operation",
                        "Rule: eq, neq, lt, lte, gt or gte",
                        Cell::Text,
                    ),
                    ("config.rules.0.check.value", "Rule: compared with", Cell::Text),
                    ("config.rules.0.style.color.fixed", "Rule: colour", Cell::Text),
                    (
                        "config.dataStyle.color.fixed",
                        "Colour of features with data",
                        Cell::Text,
                    ),
                    (
                        "config.style.symbol.fixed",
                        "Marker picture, such as /files/ and its id",
                        Cell::Text,
                    ),
                    (
                        "location.mode",
                        "Places are read from: auto, coords, geohash or lookup",
                        Cell::Text,
                    ),
                    ("location.latitude", "Latitude column", Cell::Text),
                    ("location.longitude", "Longitude column", Cell::Text),
                    ("location.geohash", "Geohash column", Cell::Text),
                    ("location.lookup", "Country column", Cell::Text),
                    ("location.wkt", "WKT column", Cell::Text),
                    (
                        "location.gazetteer",
                        "List of places: countries.json, usa-states.json or airports.geojson",
                        Cell::Text,
                    ),
                    ("opacity", "Layer opacity, 0 to 1", Cell::Decimal),
                    ("tooltip", "Names under the pointer, true or false", Cell::Text),
                    ("config.showLegend", "In the legend, true or false", Cell::Text),
                    ("config.style.color.fixed", "Colour", Cell::Text),
                    ("config.style.color.field", "Column that colours", Cell::Text),
                    ("config.style.opacity", "Opacity, 0 to 1", Cell::Decimal),
                    ("config.style.lineWidth", "Line width", Cell::Decimal),
                    ("config.style.size.fixed", "Size in pixels", Cell::Decimal),
                    ("config.style.size.field", "Column that sizes", Cell::Text),
                    ("config.style.size.min", "Smallest size", Cell::Decimal),
                    ("config.style.size.max", "Largest size", Cell::Decimal),
                    (
                        "config.style.symbolAlign.horizontal",
                        "Mark stands: left, center or right",
                        Cell::Text,
                    ),
                    (
                        "config.style.symbolAlign.vertical",
                        "Mark stands: top, center or bottom",
                        Cell::Text,
                    ),
                    ("config.style.text.fixed", "Words at the mark", Cell::Text),
                    ("config.style.text.field", "Column of those words", Cell::Text),
                    ("config.style.textConfig.fontSize", "Word size", Cell::Decimal),
                    ("config.style.textConfig.offsetX", "Words moved right", Cell::Decimal),
                    ("config.style.textConfig.offsetY", "Words moved down", Cell::Decimal),
                    (
                        "config.style.textConfig.textAlign",
                        "Words align: left, center or right",
                        Cell::Text,
                    ),
                    (
                        "config.style.textConfig.textBaseline",
                        "Words sit: top, middle or bottom",
                        Cell::Text,
                    ),
                    ("config.style.rotation.fixed", "Turn in degrees", Cell::Decimal),
                    ("config.style.rotation.field", "Column that turns", Cell::Text),
                    ("config.style.rotation.min", "Smallest turn", Cell::Decimal),
                    ("config.style.rotation.max", "Largest turn", Cell::Decimal),
                    ("config.style.rotation.mode", "Turn: mod or clamped", Cell::Text),
                    ("config.weight.fixed", "Heat weight, 0 to 1", Cell::Decimal),
                    ("config.weight.field", "Column that weighs", Cell::Text),
                    ("config.weight.min", "Least weight", Cell::Decimal),
                    ("config.weight.max", "Full weight at", Cell::Decimal),
                    ("config.radius", "Heat radius or photo size", Cell::Decimal),
                    ("config.blur", "Heat blur", Cell::Decimal),
                    ("config.arrow", "Arrows: 0, 1, -1 or 2 for both", Cell::Decimal),
                    ("config.edgeStyle.color.fixed", "Link colour", Cell::Text),
                    ("config.edgeStyle.opacity", "Link opacity", Cell::Decimal),
                    ("config.edgeStyle.lineWidth", "Link width", Cell::Decimal),
                    ("config.edgeStyle.size.fixed", "Link arrow size", Cell::Decimal),
                    (
                        "config.icon",
                        "Tracker picture: square, triangle, star, plane or an uploaded file",
                        Cell::Text,
                    ),
                    ("config.show", "Night at: from or to, false hides it", Cell::Text),
                    ("config.nightColor", "Night colour", Cell::Text),
                    ("config.sun", "Draw the sun, true or false", Cell::Text),
                    (
                        "config.kind",
                        "Photo shape: square, circle, anchored or folio",
                        Cell::Text,
                    ),
                    ("config.crop", "Crop photos, true or false", Cell::Text),
                    ("config.shadow", "Photo shadow, true or false", Cell::Text),
                    ("config.border", "Photo border width", Cell::Decimal),
                    ("config.color", "Photo border colour", Cell::Text),
                ]),
            ),
            ("controls.showZoom", "Zoom buttons", Input::Flag(true)),
            ("controls.showScale", "Say how wide the view is", Input::Flag(false)),
            ("view.lat", "Latitude in the middle", Input::Decimal),
            ("view.lon", "Longitude in the middle", Input::Decimal),
            ("view.zoom", "Zoom, 1 shows the world", Input::Decimal),
            (
                "view.id",
                "The view starts at",
                Input::Choice(&[
                    ("coords", "The latitude and longitude above"),
                    ("fit", "Fit to the data"),
                    ("zero", "Zero, zero"),
                    ("north-america", "North America"),
                    ("south-america", "South America"),
                    ("europe", "Europe"),
                    ("africa", "Africa"),
                    ("west-asia", "West Asia"),
                    ("s-asia", "South Asia"),
                    ("se-asia", "South-East Asia"),
                    ("e-asia", "East Asia"),
                    ("australia", "Australia"),
                    ("oceania", "Oceania"),
                ]),
            ),
            ("view.allLayers", "Fit all layers", Input::Flag(true)),
            ("view.layer", "Else fit this layer", Input::Text),
            ("view.lastOnly", "Fit only its last place", Input::Flag(false)),
            ("view.padding", "Room around the data, in percent", Input::Decimal),
            ("view.minZoom", "Least zoom", Input::Decimal),
            ("view.maxZoom", "Most zoom", Input::Decimal),
            ("basemap.opacity", "Base layer opacity, 0 to 1", Input::Decimal),
            (
                "tooltip.mode",
                "Under the pointer",
                Input::Choice(&[("details", "The place and its value"), ("none", "Nothing")]),
            ),
        ],
        "timeseries" => &[
            FIELD_MIN_MAX,
            (
                "fieldConfig.defaults.custom.transform",
                "Values are drawn",
                Input::Choice(&[
                    ("", "As they are"),
                    ("negative-Y", "Below zero"),
                    ("constant", "The first value, held"),
                ]),
            ),
            (
                "legend.enableFacetedFilter",
                "Filter by label under the chart",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.pointSize",
                "Point size, 1 to 40",
                Input::Number,
            ),
            (
                "fieldConfig.defaults.custom.gradientMode",
                "Fill shading",
                Input::Choice(&[
                    ("none", "Even"),
                    ("opacity", "Fades out"),
                    ("hue", "Fades out in the hue"),
                    ("scheme", "Threshold colours"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.barAlignment",
                "Bars sit",
                Input::Choice(&[
                    ("0", "Around the time"),
                    ("-1", "Before the time"),
                    ("1", "After the time"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.lineStyle.fill",
                "Line style",
                Input::Choice(&[
                    ("", "One per series"),
                    ("solid", "Solid"),
                    ("dash", "Dashed"),
                    ("dot", "Dotted"),
                    ("accessible", "A pattern per series, for colour blindness"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.scaleDistribution.log",
                "Base of the logarithm",
                Input::Number,
            ),
            (
                "fieldConfig.defaults.custom.scaleDistribution.linearThreshold",
                "Linear around zero up to",
                Input::Decimal,
            ),
            (
                "fieldConfig.defaults.color.seriesBy",
                "Colour of a series follows its",
                Input::Choice(&[
                    ("last", "Latest value"),
                    ("min", "Lowest value"),
                    ("max", "Highest value"),
                ]),
            ),
            ("fieldConfig.defaults.custom.lineColor", "Line colour", Input::Text),
            ("fieldConfig.defaults.custom.fillColor", "Fill colour", Input::Text),
            ("fieldConfig.defaults.custom.pointColor", "Point colour", Input::Text),
            (
                "fieldConfig.defaults.custom.pointSymbol",
                "Point shape",
                Input::Choice(&[
                    ("", "One per series"),
                    ("circle", "Circle"),
                    ("square", "Square"),
                    ("triangle", "Triangle"),
                    ("diamond", "Diamond"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.lineStyle.dash",
                "Dash and gap lengths",
                Input::Json,
            ),
            (
                "fieldConfig.defaults.custom.showValues",
                "Values at the points",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.barMaxWidth",
                "Widest bar, in pixels",
                Input::Number,
            ),
            (
                "fieldConfig.defaults.custom.barWidthFactor",
                "Bar width, 0.1 to 1",
                Input::Decimal,
            ),
            (
                "fieldConfig.defaults.custom.stacking.group",
                "Stacking group",
                Input::Text,
            ),
            (
                "fieldConfig.defaults.custom.fillBelowTo",
                "Fill down to the field",
                Input::Text,
            ),
            (
                "fieldConfig.defaults.custom.insertNulls",
                "Break the line past a gap of milliseconds",
                Input::Number,
            ),
            (
                "fieldConfig.defaults.custom.drawStyle",
                "Draw as",
                Input::Choice(&[("line", "Lines"), ("bars", "Bars"), ("points", "Points")]),
            ),
            (
                "fieldConfig.defaults.custom.lineInterpolation",
                "Line shape",
                Input::Choice(&[
                    ("linear", "Straight"),
                    ("smooth", "Smooth"),
                    ("stepBefore", "Step before"),
                    ("stepAfter", "Step after"),
                ]),
            ),
            ("fieldConfig.defaults.custom.lineWidth", "Line width", Input::Number),
            (
                "fieldConfig.defaults.custom.fillOpacity",
                "Fill, 0 to 100",
                Input::Number,
            ),
            (
                "fieldConfig.defaults.custom.showPoints",
                "Points",
                Input::Choice(&[("auto", "When there is room"), ("always", "Always"), ("never", "Never")]),
            ),
            (
                "fieldConfig.defaults.custom.spanNulls",
                "Join over missing values",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.stacking.mode",
                "Stacking",
                Input::Choice(&[("none", "Off"), ("normal", "Added up"), ("percent", "Share of 100")]),
            ),
            (
                "fieldConfig.defaults.custom.scaleDistribution.type",
                "Scale",
                Input::Choice(&[
                    ("linear", "Linear"),
                    ("log", "Logarithmic"),
                    ("symlog", "Logarithmic with negatives"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.thresholdsStyle.mode",
                "Thresholds",
                Input::Choice(&[
                    ("off", "Not drawn"),
                    ("line", "Lines"),
                    ("area", "Areas"),
                    ("line+area", "Lines and areas"),
                ]),
            ),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "barchart" => &[
            (
                "fieldConfig.defaults.custom.scaleDistribution.type",
                "Scale",
                Input::Choice(&[
                    ("linear", "Linear"),
                    ("log", "Logarithmic"),
                    ("symlog", "Logarithmic with negatives"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.thresholdsStyle.mode",
                "Thresholds",
                Input::Choice(&[
                    ("off", "Not drawn"),
                    ("line", "Lines"),
                    ("area", "Areas"),
                    ("line+area", "Lines and areas"),
                ]),
            ),
            (
                "fieldConfig.defaults.fieldMinMax",
                "Each field has its own lowest and highest",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.transform",
                "Values are drawn",
                Input::Choice(&[
                    ("", "As they are"),
                    ("negative-Y", "Below zero"),
                    ("constant", "The first value, held"),
                ]),
            ),
            (
                "fullHighlight",
                "Mark the whole slot under the pointer",
                Input::Flag(false),
            ),
            (
                "legend.enableFacetedFilter",
                "Filter by label under the chart",
                Input::Flag(false),
            ),
            ("barRadius", "Roundness of bars, 0 to 0.5", Input::Decimal),
            ("xTickLabelMaxLength", "Longest name under a bar", Input::Number),
            ("xTickLabelSpacing", "Room between names, in pixels", Input::Number),
            (
                "orientation",
                "Direction",
                Input::Choice(&[("auto", "Upright"), ("horizontal", "Lying down")]),
            ),
            ("xField", "Column along the bottom", Input::Text),
            ("colorByField", "Column that colours the bars", Input::Text),
            ("groupWidth", "Group width, 0.1 to 1", Input::Decimal),
            ("barWidth", "Bar width, 0.05 to 1", Input::Decimal),
            (
                "xTickLabelRotation",
                "Turn of the bottom labels, -90 to 90",
                Input::Signed,
            ),
            (
                "fieldConfig.defaults.custom.fillOpacity",
                "Fill, 0 to 100",
                Input::Number,
            ),
            ("fieldConfig.defaults.custom.lineWidth", "Outline width", Input::Number),
            (
                "stacking",
                "Stacking",
                Input::Choice(&[("none", "Off"), ("normal", "Added up"), ("percent", "Share of 100")]),
            ),
            (
                "showValue",
                "Values written on the drawing",
                Input::Choice(&[("auto", "When there is room"), ("always", "Always"), ("never", "Never")]),
            ),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
            (
                "fieldConfig.defaults.custom.gradientMode",
                "Fill fades",
                Input::Choice(&[("none", "No"), ("opacity", "Yes"), ("hue", "Towards a lighter tone")]),
            ),
            ("text.valueSize", "Value size in pixels", Input::Number),
        ],
        "stat" => &[
            (
                "percentChangeColorMode",
                "Colour of the change",
                Input::Choice(&[
                    ("standard", "Up is good"),
                    ("inverted", "Up is bad"),
                    ("same_as_value", "As the value"),
                ]),
            ),
            ("wideLayout", "Name beside the value", Input::Flag(false)),
            (
                "reduceOptions.calcs.0",
                "Value shown",
                Input::Choice(&[
                    ("lastNotNull", "Latest"),
                    ("last", "Latest, even when missing"),
                    ("first", "First"),
                    ("min", "Lowest"),
                    ("max", "Highest"),
                    ("mean", "Mean"),
                    ("median", "Median"),
                    ("sum", "Sum"),
                    ("count", "Count"),
                    ("range", "Range"),
                    ("diff", "Change"),
                    ("diffperc", "Change in percent"),
                    ("delta", "Increase"),
                    ("step", "Smallest step"),
                    ("logmin", "Lowest above zero"),
                    ("variance", "Variance"),
                    ("stdDev", "Standard deviation"),
                    ("p90", "p90"),
                    ("p95", "p95"),
                    ("p99", "p99"),
                    ("countAll", "Count with gaps"),
                    ("changeCount", "Changes"),
                    ("distinctCount", "Distinct values"),
                    ("allIsNull", "All missing"),
                    ("allIsZero", "All zero"),
                ]),
            ),
            (
                "graphMode",
                "Trend line",
                Input::Choice(&[("area", "Shown"), ("none", "Off")]),
            ),
            (
                "colorMode",
                "Colour",
                Input::Choice(&[
                    ("value", "The value"),
                    ("background", "The background"),
                    ("none", "None"),
                ]),
            ),
            (
                "justifyMode",
                "Alignment",
                Input::Choice(&[("auto", "Start"), ("center", "Centre")]),
            ),
            (
                "orientation",
                "Direction",
                Input::Choice(&[
                    ("auto", "Automatic"),
                    ("horizontal", "One above the other"),
                    ("vertical", "Side by side"),
                ]),
            ),
            (
                "textMode",
                "Text",
                Input::Choice(&[
                    ("auto", "Name and value"),
                    ("value", "Value"),
                    ("name", "Name"),
                    ("none", "Nothing"),
                ]),
            ),
            ("showPercentChange", "Show the change in percent", Input::Flag(false)),
            ("text.percentSize", "Change size in pixels", Input::Number),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "gauge" => &[
            ("sparkline", "Trend line", Input::Flag(false)),
            (
                "textMode",
                "Text",
                Input::Choice(&[
                    ("auto", "Name and value"),
                    ("value", "Value"),
                    ("name", "Name"),
                    ("none", "Nothing"),
                ]),
            ),
            (
                "shape",
                "Style",
                Input::Choice(&[("gauge", "Half ring"), ("circle", "Whole ring")]),
            ),
            ("effects.barGlow", "Glow around the bar", Input::Flag(false)),
            ("effects.centerGlow", "Glow in the middle", Input::Flag(false)),
            (
                "barShape",
                "Ends",
                Input::Choice(&[("flat", "Flat"), ("rounded", "Round")]),
            ),
            ("barWidthFactor", "Thickness, 0.1 to 1", Input::Decimal),
            (
                "endpointMarker",
                "Mark at the value",
                Input::Choice(&[("none", "None"), ("point", "Point")]),
            ),
            ("neutral", "Fill starts at", Input::Decimal),
            ("segmentCount", "Pieces", Input::Number),
            ("segmentSpacing", "Gap between pieces, 0 to 1", Input::Decimal),
            (
                "sizing",
                "Size",
                Input::Choice(&[("auto", "Fits the page"), ("manual", "The sizes below")]),
            ),
            ("minVizWidth", "Narrowest meter in pixels", Input::Number),
            ("minVizHeight", "Lowest meter in pixels", Input::Number),
            ("maxVizHeight", "Tallest meter in pixels", Input::Number),
            (
                "reduceOptions.calcs.0",
                "Value shown",
                Input::Choice(&[
                    ("lastNotNull", "Latest"),
                    ("last", "Latest, even when missing"),
                    ("first", "First"),
                    ("min", "Lowest"),
                    ("max", "Highest"),
                    ("mean", "Mean"),
                    ("median", "Median"),
                    ("sum", "Sum"),
                    ("count", "Count"),
                    ("range", "Range"),
                    ("diff", "Change"),
                    ("diffperc", "Change in percent"),
                    ("delta", "Increase"),
                    ("step", "Smallest step"),
                    ("logmin", "Lowest above zero"),
                    ("variance", "Variance"),
                    ("stdDev", "Standard deviation"),
                    ("p90", "p90"),
                    ("p95", "p95"),
                    ("p99", "p99"),
                    ("countAll", "Count with gaps"),
                    ("changeCount", "Changes"),
                    ("distinctCount", "Distinct values"),
                    ("allIsNull", "All missing"),
                    ("allIsZero", "All zero"),
                ]),
            ),
            (
                "orientation",
                "Direction",
                Input::Choice(&[
                    ("auto", "Automatic"),
                    ("horizontal", "One above the other"),
                    ("vertical", "Side by side"),
                ]),
            ),
            ("showThresholdMarkers", "Show threshold bands", Input::Flag(true)),
            ("showThresholdLabels", "Write threshold values", Input::Flag(false)),
            (
                "effects.gradient",
                "Shade from threshold to threshold",
                Input::Flag(false),
            ),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "bargauge" => &[
            (
                "textMode",
                "Text",
                Input::Choice(&[
                    ("auto", "Name and value"),
                    ("value", "Value"),
                    ("name", "Name"),
                    ("none", "Nothing"),
                ]),
            ),
            (
                "sizing",
                "Size",
                Input::Choice(&[("manual", "The sizes below"), ("auto", "Fits the page")]),
            ),
            ("minVizWidth", "Narrowest meter in pixels", Input::Number),
            ("minVizHeight", "Lowest meter in pixels", Input::Number),
            ("maxVizHeight", "Tallest meter in pixels", Input::Number),
            (
                "valueMode",
                "Value written",
                Input::Choice(&[("color", "In its colour"), ("text", "Plain"), ("hidden", "Hidden")]),
            ),
            (
                "reduceOptions.calcs.0",
                "Value shown",
                Input::Choice(&[
                    ("lastNotNull", "Latest"),
                    ("last", "Latest, even when missing"),
                    ("first", "First"),
                    ("min", "Lowest"),
                    ("max", "Highest"),
                    ("mean", "Mean"),
                    ("median", "Median"),
                    ("sum", "Sum"),
                    ("count", "Count"),
                    ("range", "Range"),
                    ("diff", "Change"),
                    ("diffperc", "Change in percent"),
                    ("delta", "Increase"),
                    ("step", "Smallest step"),
                    ("logmin", "Lowest above zero"),
                    ("variance", "Variance"),
                    ("stdDev", "Standard deviation"),
                    ("p90", "p90"),
                    ("p95", "p95"),
                    ("p99", "p99"),
                    ("countAll", "Count with gaps"),
                    ("changeCount", "Changes"),
                    ("distinctCount", "Distinct values"),
                    ("allIsNull", "All missing"),
                    ("allIsZero", "All zero"),
                ]),
            ),
            (
                "orientation",
                "Direction",
                Input::Choice(&[
                    ("auto", "Automatic"),
                    ("horizontal", "One above the other"),
                    ("vertical", "Side by side"),
                ]),
            ),
            (
                "displayMode",
                "Bar",
                Input::Choice(&[("basic", "Solid"), ("lcd", "Cells"), ("gradient", "Shaded")]),
            ),
            ("showUnfilled", "Show the unfilled part", Input::Flag(true)),
            (
                "namePlacement",
                "Name",
                Input::Choice(&[
                    ("auto", "Under or above"),
                    ("top", "Above"),
                    ("left", "Left"),
                    ("hidden", "Hidden"),
                ]),
            ),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "piechart" => &[
            ("legend.values", "Legend values: value, percent", Input::List),
            (
                "reduceOptions.calcs.0",
                "Value shown",
                Input::Choice(&[
                    ("lastNotNull", "Latest"),
                    ("last", "Latest, even when missing"),
                    ("first", "First"),
                    ("min", "Lowest"),
                    ("max", "Highest"),
                    ("mean", "Mean"),
                    ("median", "Median"),
                    ("sum", "Sum"),
                    ("count", "Count"),
                    ("range", "Range"),
                    ("diff", "Change"),
                    ("diffperc", "Change in percent"),
                    ("delta", "Increase"),
                    ("step", "Smallest step"),
                    ("logmin", "Lowest above zero"),
                    ("variance", "Variance"),
                    ("stdDev", "Standard deviation"),
                    ("p90", "p90"),
                    ("p95", "p95"),
                    ("p99", "p99"),
                    ("countAll", "Count with gaps"),
                    ("changeCount", "Changes"),
                    ("distinctCount", "Distinct values"),
                    ("allIsNull", "All missing"),
                    ("allIsZero", "All zero"),
                ]),
            ),
            ("pieType", "Shape", Input::Choice(&[("pie", "Pie"), ("donut", "Donut")])),
            (
                "fieldConfig.defaults.custom.hideFrom.viz",
                "Keep out of the drawing",
                Input::Flag(false),
            ),
            (
                "sort",
                "Order of the slices",
                Input::Choice(&[
                    ("desc", "Largest first"),
                    ("asc", "Smallest first"),
                    ("none", "As queried"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.hideFrom.legend",
                "Keep out of the legend",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.hideFrom.tooltip",
                "Hide on hover",
                Input::Flag(false),
            ),
            ("displayLabels", "Words on slices: name, value, percent", Input::List),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "table" => &[
            (
                "fieldConfig.defaults.custom.displayMode",
                "Cells, older form",
                Input::Text,
            ),
            ("showRowNumbers", "Number the rows", Input::Flag(false)),
            ("zebraStriping", "Shade every other row", Input::Flag(false)),
            ("showTypeIcons", "Sign of the type in the header", Input::Flag(false)),
            (
                "showColumnsSidebar",
                "List the columns to show or hide",
                Input::Flag(false),
            ),
            ("pageSize", "Rows on a page", Input::Number),
            ("maxRowHeight", "Tallest row in pixels", Input::Number),
            (
                "fieldConfig.defaults.filterable",
                "Offer to show only one value",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.fieldMinMax",
                "Each column has its own scale",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.hideFrom.viz",
                "Keep out of the table",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.hideHeader",
                "Hide the column name",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.hideable",
                "Columns can be hidden",
                Input::Flag(true),
            ),
            (
                "fieldConfig.defaults.custom.sortable",
                "Columns can be sorted",
                Input::Flag(true),
            ),
            (
                "fieldConfig.defaults.custom.minWidth",
                "Least column width in pixels",
                Input::Number,
            ),
            (
                "fieldConfig.defaults.custom.wrapText",
                "Wrap long values",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.wrapHeaderText",
                "Wrap long column names",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.tooltip.field",
                "Column shown when pointing at a cell",
                Input::Text,
            ),
            (
                "fieldConfig.defaults.custom.tooltip.placement",
                "Side of that note",
                Input::Choice(&[
                    ("auto", "Automatic"),
                    ("top", "Above"),
                    ("right", "Right"),
                    ("bottom", "Below"),
                    ("left", "Left"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.mode",
                "Cell style",
                Input::Choice(&[
                    ("gradient", "Gradient"),
                    ("basic", "Plain"),
                    ("lcd", "Segments, for bars"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.applyToRow",
                "Colour the whole row",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.valueDisplayMode",
                "Value beside a bar",
                Input::Choice(&[("color", "Coloured"), ("text", "Plain"), ("hidden", "Hidden")]),
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.hideValue",
                "Sparkline without the value",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.lineWidth",
                "Sparkline width",
                Input::Decimal,
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.fillOpacity",
                "Sparkline fill, 0 to 100",
                Input::Number,
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.alt",
                "Picture description",
                Input::Text,
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.title",
                "Picture title",
                Input::Text,
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.syntaxHighlighting",
                "Highlight JSON",
                Input::Flag(true),
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.dynamicHeight",
                "Rows grow with Markdown",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.inspect",
                "Open a cell value in a window",
                Input::Flag(false),
            ),
            ("enablePagination", "Pages", Input::Flag(false)),
            (
                "fieldConfig.defaults.custom.styleField",
                "Column whose JSON styles the cells",
                Input::Text,
            ),
            ("frameIndex", "Result shown first, from 0", Input::Number),
            ("sortBy.0.displayName", "Sorted by column", Input::Text),
            ("sortBy.0.desc", "Sorted downwards", Input::Flag(false)),
            ("footer.countRows", "Footer counts rows", Input::Flag(false)),
            ("frozenColumns.left", "Columns that stay in place", Input::Number),
            (
                "fieldConfig.defaults.custom.width",
                "Column width in pixels",
                Input::Number,
            ),
            (
                "fieldConfig.defaults.custom.align",
                "Alignment",
                Input::Choice(&[
                    ("auto", "Automatic"),
                    ("left", "Left"),
                    ("center", "Centre"),
                    ("right", "Right"),
                ]),
            ),
            (
                "fieldConfig.defaults.custom.footer.reducers",
                "Column footer values",
                Input::List,
            ),
            ("showHeader", "Show the header", Input::Flag(true)),
            (
                "fieldConfig.defaults.custom.filterable",
                "Filter boxes",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.cellOptions.type",
                "Cells",
                Input::Choice(&[
                    ("auto", "Text"),
                    ("color-text", "Coloured text"),
                    ("sparkline", "Trend line"),
                    ("data-links", "Data links"),
                    ("image", "Picture"),
                    ("pill", "Labels in a row"),
                    ("markdown", "Markdown"),
                    ("color-background", "Coloured background"),
                    ("gauge", "Bar"),
                    ("json-view", "JSON"),
                    ("actions", "Action buttons"),
                    ("geo", "Geometry as text"),
                ]),
            ),
            (
                "cellHeight",
                "Row height",
                Input::Choice(&[("sm", "Small"), ("md", "Medium"), ("lg", "Large")]),
            ),
            ("footer.show", "Footer", Input::Flag(false)),
            ("footer.reducer", "Footer values, such as sum, mean", Input::List),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
        ],
        "histogram" => &[
            ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
            ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
            (
                "fieldConfig.defaults.custom.scaleDistribution.type",
                "Scale",
                Input::Choice(&[
                    ("linear", "Linear"),
                    ("log", "Logarithmic"),
                    ("symlog", "Logarithmic with negatives"),
                ]),
            ),
            ("combine", "Count all series together", Input::Flag(false)),
            (
                "fieldConfig.defaults.custom.stacking.mode",
                "Series",
                Input::Choice(&[("none", "Side by side"), ("normal", "Added up")]),
            ),
            (
                "fieldConfig.defaults.custom.fillOpacity",
                "Fill, 0 to 100",
                Input::Number,
            ),
            ("bucketSize", "Step size", Input::Decimal),
            ("bucketOffset", "Steps start at", Input::Decimal),
            ("bucketCount", "Number of steps", Input::Number),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("fieldConfig.defaults.custom.lineWidth", "Outline width", Input::Number),
            (
                "fieldConfig.defaults.custom.gradientMode",
                "Fill fades",
                Input::Choice(&[("none", "No"), ("opacity", "Yes"), ("hue", "Towards a lighter tone")]),
            ),
            ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
            (
                "fieldConfig.defaults.fieldMinMax",
                "Each field has its own lowest and highest",
                Input::Flag(false),
            ),
        ],
        "heatmap" => &[
            (
                "color.mode",
                "Colour of cells",
                Input::Choice(&[("scheme", "A hue"), ("opacity", "One colour")]),
            ),
            ("color.fill", "Colour of one colour cells", Input::Text),
            (
                "color.scale",
                "Strength grows",
                Input::Choice(&[("exponential", "Along the curve"), ("linear", "Evenly")]),
            ),
            ("color.steps", "Number of strengths, 2 to 16", Input::Number),
            ("color.min", "Faintest at", Input::Decimal),
            ("color.max", "Strongest at", Input::Decimal),
            (
                "calculation.xBuckets.mode",
                "Columns are set by",
                Input::Choice(&[("size", "Size"), ("count", "Number")]),
            ),
            ("calculation.xBuckets.value", "Size or number of columns", Input::Text),
            (
                "calculation.yBuckets.mode",
                "Value steps are set by",
                Input::Choice(&[("size", "Size"), ("count", "Number")]),
            ),
            (
                "calculation.yBuckets.scale.linearThreshold",
                "Linear around zero up to",
                Input::Decimal,
            ),
            (
                "rowsFrame.layout",
                "Row names sit",
                Input::Choice(&[
                    ("auto", "Automatic"),
                    ("le", "At the top"),
                    ("unknown", "In the middle"),
                    ("ge", "At the bottom"),
                ]),
            ),
            ("rowsFrame.value", "Name of the cell values", Input::Text),
            ("rowsFrame.yBucketScale.log", "Base of the row heights", Input::Number),
            (
                "rowsFrame.yBucketScale.linearThreshold",
                "Row heights linear around zero up to",
                Input::Decimal,
            ),
            (
                "yAxis.axisPlacement",
                "Axis",
                Input::Choice(&[("left", "Left"), ("right", "Right"), ("hidden", "Hidden")]),
            ),
            ("yAxis.axisLabel", "Axis label", Input::Text),
            ("yAxis.unit", "Unit of the axis", Input::Text),
            ("yAxis.decimals", "Decimals on the axis", Input::Number),
            ("yAxis.min", "Lowest value of the axis", Input::Decimal),
            ("yAxis.max", "Highest value of the axis", Input::Decimal),
            ("yAxis.reverse", "Turn the axis around", Input::Flag(false)),
            (
                "legend.placement",
                "Scale sits",
                Input::Choice(&[("bottom", "Below"), ("right", "Right")]),
            ),
            ("legend.width", "Width of the scale, in pixels", Input::Number),
            (
                "fieldConfig.defaults.custom.hideFrom.viz",
                "Hide in the drawing",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.hideFrom.legend",
                "Hide in the legend",
                Input::Flag(false),
            ),
            (
                "fieldConfig.defaults.custom.hideFrom.tooltip",
                "Hide on hover",
                Input::Flag(false),
            ),
            ("cellValues.unit", "Unit of the values in the cells", Input::Text),
            ("cellValues.decimals", "Decimals in the cells", Input::Number),
            ("exemplars.color", "Colour of the exemplar marks", Input::Text),
            ("cellRadius", "Roundness of cells", Input::Number),
            ("color.exponent", "Curve of the colours, 1 is even", Input::Decimal),
            ("tooltip.maxWidth", "Widest tooltip, in pixels", Input::Number),
            ("tooltip.maxHeight", "Tallest tooltip, in pixels", Input::Number),
            (
                "tooltip.yHistogram",
                "Draw the column in the tooltip",
                Input::Flag(false),
            ),
            ("yAxis.axisWidth", "Width of the names, in pixels", Input::Number),
            (
                "rowsFrame.yBucketScale.type",
                "Row heights by bucket",
                Input::Choice(&[
                    ("", "Even"),
                    ("linear", "By range"),
                    ("log", "By range, logarithmic"),
                    ("symlog", "Logarithmic with negatives"),
                ]),
            ),
            ("calculation.yBuckets.value", "Size of a value step", Input::Text),
            (
                "calculation.yBuckets.scale.type",
                "Value steps",
                Input::Choice(&[
                    ("linear", "Even"),
                    ("log", "Logarithmic"),
                    ("symlog", "Logarithmic with negatives"),
                ]),
            ),
            ("calculation.yBuckets.scale.log", "Base of the logarithm", Input::Number),
            ("color.reverse", "Reverse the colours", Input::Flag(false)),
            ("filterValues.le", "Hide values at or below", Input::Decimal),
            ("filterValues.ge", "Hide values at or above", Input::Decimal),
            (
                "cellGap",
                "Gap between cells",
                Input::Choice(&[("1", "Thin"), ("0", "None"), ("2", "Medium"), ("4", "Wide")]),
            ),
            ("legend.show", "Show the scale", Input::Flag(true)),
            (
                "tooltip.mode",
                "Values on hover",
                Input::Choice(&[("single", "Shown"), ("none", "Off")]),
            ),
            ("calculate", "Count readings by value", Input::Flag(false)),
            (
                "color.scheme",
                "Hue",
                Input::Choice(&[
                    ("", "Plum"),
                    ("Blues", "Teal"),
                    ("Greens", "Green"),
                    ("Oranges", "Amber"),
                    ("Reds", "Red"),
                    ("Greys", "Grey"),
                ]),
            ),
        ],
        "state-timeline" => &[
            ("perPage", "Series per page", Input::Number),
            ("spanNulls", "Join over missing values", Input::Flag(false)),
            ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
            ("rowHeight", "Box height, 0.1 to 1", Input::Decimal),
            (
                "alignValue",
                "Words sit",
                Input::Choice(&[("left", "Left"), ("center", "Centre"), ("right", "Right")]),
            ),
            (
                "fieldConfig.defaults.custom.fillOpacity",
                "Fill strength, 20 to 100",
                Input::Number,
            ),
            ("fieldConfig.defaults.custom.lineWidth", "Outline width", Input::Number),
            ("mergeValues", "Join equal states", Input::Flag(true)),
            (
                "insertNulls",
                "Longest silence a state lasts, in milliseconds",
                Input::Number,
            ),
            (
                "showValue",
                "Values written on the drawing",
                Input::Choice(&[("auto", "When there is room"), ("always", "Always"), ("never", "Never")]),
            ),
        ],
        "logs" => &[
            ("showControls", "Offer the lines as a file", Input::Flag(false)),
            (
                "showLogContextToggle",
                "Offer the lines around a line",
                Input::Flag(false),
            ),
            ("noInteractions", "Turn off searching and filtering", Input::Flag(false)),
            (
                "showLogAttributes",
                "Attributes on OpenTelemetry lines",
                Input::Flag(true),
            ),
            ("enableLogDetails", "Show all labels of a line", Input::Flag(true)),
            ("showCommonLabels", "Write shared labels once", Input::Flag(false)),
            (
                "detailsMode",
                "Labels of a line open",
                Input::Choice(&[("inline", "Under it"), ("sidebar", "At the side")]),
            ),
            (
                "syntaxHighlighting",
                "Highlight numbers, words in quotes and names",
                Input::Flag(false),
            ),
            ("showFieldSelector", "Choose the fields shown", Input::Flag(false)),
            ("displayedFields", "Fields shown in place of the line", Input::List),
            ("unwrappedColumns", "Line the fields up in columns", Input::Flag(false)),
            (
                "enableInfiniteScrolling",
                "Load older lines while scrolling",
                Input::Flag(false),
            ),
            (
                "timestampResolution",
                "Times",
                Input::Choice(&[("ms", "To the millisecond"), ("ns", "To the nanosecond")]),
            ),
            ("showLevel", "Write the level", Input::Flag(true)),
            (
                "fontSize",
                "Letters",
                Input::Choice(&[("default", "Usual"), ("small", "Small")]),
            ),
            ("otelFormatting", "Lay out OpenTelemetry records", Input::Flag(false)),
            ("allowDownload", "Offer the lines as a file", Input::Flag(false)),
            ("showTime", "Show the time", Input::Flag(true)),
            ("showLabels", "Show labels", Input::Flag(true)),
            ("wrapLogMessage", "Wrap long lines", Input::Flag(true)),
            ("prettifyLogMessage", "Lay out JSON lines", Input::Flag(false)),
            (
                "sortOrder",
                "Order",
                Input::Choice(&[("Descending", "Newest first"), ("Ascending", "Oldest first")]),
            ),
            (
                "dedupStrategy",
                "Fold repeated lines",
                Input::Choice(&[
                    ("none", "No"),
                    ("exact", "Same text"),
                    ("numbers", "Same apart from numbers"),
                    ("signature", "Same punctuation"),
                ]),
            ),
        ],
        "nodeGraph" => &[
            (
                "nodes.arcs",
                "Arc",
                Input::Rows(&[("field", "Column", Cell::Text), ("color", "Colour", Cell::Text)]),
            ),
            (
                "zoomMode",
                "The wheel zooms",
                Input::Choice(&[("cooperative", "With Ctrl held"), ("greedy", "Always")]),
            ),
            ("nodes.mainStatUnit", "Unit of the first number", Input::Text),
            ("nodes.secondaryStatUnit", "Unit of the second number", Input::Text),
            ("edges.mainStatUnit", "Unit of the first number of a link", Input::Text),
            (
                "edges.secondaryStatUnit",
                "Unit of the second number of a link",
                Input::Text,
            ),
            (
                "layoutAlgorithm",
                "Layout",
                Input::Choice(&[("layered", "Layers"), ("force", "Forces"), ("grid", "Grid")]),
            ),
        ],
        "text" => &[
            ("code.language", "Language of code", Input::Text),
            ("code.showLineNumbers", "Number the lines of code", Input::Flag(false)),
            (
                "code.showMiniMap",
                "Small picture of the code beside it",
                Input::Flag(false),
            ),
            (
                "renderMode",
                "Write the text",
                Input::Choice(&[("once", "Once"), ("perRow", "Once for every row")]),
            ),
            ("frameIndex", "Result whose rows are used", Input::Number),
            ("pageSize", "Most rows written", Input::Number),
        ],
        "traces" => &[
            ("spanFilters.serviceName", "Service of the spans wanted", Input::Text),
            ("spanFilters.spanName", "Name of the spans wanted", Input::Text),
            ("spanFilters.query", "Spans holding these words", Input::Text),
            ("spanFilters.matchesOnly", "Show only those", Input::Flag(false)),
            (
                "spanFilters.criticalPathOnly",
                "Show only the critical path",
                Input::Flag(false),
            ),
        ],
        _ => &[],
    }
}

/// `options.legend`, for every kind that has one, read by `ui::shared::Legend`.
const LEGEND: &[Spec] = &[
    (
        "legend.displayMode",
        "Legend",
        Input::Choice(&[("list", "List"), ("table", "Table"), ("hidden", "Hidden")]),
    ),
    ("legend.showLegend", "Show the legend", Input::Flag(true)),
    ("legend.isVisible", "Legend visible", Input::Flag(true)),
    ("legend.asTable", "Legend as a table", Input::Flag(false)),
    (
        "legend.placement",
        "Legend place",
        Input::Choice(&[("bottom", "Below"), ("right", "Right")]),
    ),
    (
        "legend.width",
        "Width of a legend on the right, in pixels",
        Input::Number,
    ),
    ("legend.calcs", "Legend values, such as min, max, mean", Input::List),
    (
        "legend.sortBy",
        "Order the legend by: Name, Max, Mean and so on",
        Input::Text,
    ),
    ("legend.sortDesc", "Largest first", Input::Flag(false)),
    ("legend.limit", "Most entries in the legend", Input::Number),
    (
        "legend.overflow",
        "Long names",
        Input::Choice(&[("", "As usual"), ("ellipsis", "Cut off"), ("wrap", "Wrapped")]),
    ),
];

/// `options.tooltip`, read by `ui::shared::Tooltip`.
const TOOLTIP: &[Spec] = &[
    (
        "tooltip.mode",
        "Values on hover",
        Input::Choice(&[("multi", "All series"), ("single", "One series"), ("none", "Off")]),
    ),
    (
        "tooltip.sort",
        "Order of the values",
        Input::Choice(&[
            ("none", "As the series"),
            ("asc", "Smallest first"),
            ("desc", "Largest first"),
        ]),
    ),
    ("tooltip.hideZeros", "Leave out zeros", Input::Flag(false)),
    ("tooltip.maxWidth", "Widest tooltip, in pixels", Input::Number),
    ("tooltip.maxHeight", "Tallest tooltip, in pixels", Input::Number),
];

/// The axis settings and where a field is hidden, read by `ui::shared::Axis` and `Hide`.
/// How events are marked, for the kinds drawn over time.
const ANNOTATIONS: &[Spec] = &[
    (
        "annotations.lines.width",
        "Annotation line width, 0 draws none",
        Input::Number,
    ),
    (
        "annotations.regions.opacity",
        "Annotation region opacity, 0 to 1",
        Input::Decimal,
    ),
    (
        "annotations.multiLane",
        "Annotations in lanes under the drawing",
        Input::Flag(false),
    ),
    (
        "annotations.clustering",
        "Join annotations close together",
        Input::Choice(&[("", "No"), ("1", "Yes")]),
    ),
];

const TIMED: &[Spec] = &[
    (
        "legend.facetedFilterPinned",
        "Keep the filter by label open",
        Input::Flag(false),
    ),
    (
        "orientation",
        "Time runs",
        Input::Choice(&[
            ("auto", "Across"),
            ("horizontal", "Always across"),
            ("vertical", "Down"),
        ]),
    ),
    ("timezone", "Time zones the axis is also written in", Input::List),
    (
        "disableKeyboardEvents",
        "No arrow keys on the drawing",
        Input::Flag(false),
    ),
    (
        "timeCompare.timeCompare",
        "Offer to compare with an earlier period",
        Input::Flag(false),
    ),
    (
        "timeCompare.colorMode",
        "Colour of a change against the earlier period",
        Input::Choice(&[
            ("standard", "A rise is good"),
            ("inverted", "A rise is bad"),
            ("same_as_value", "As the series"),
        ]),
    ),
];

const AXIS: &[Spec] = &[
    (
        "fieldConfig.defaults.custom.axisPlacement",
        "Axis",
        Input::Choice(&[("auto", "Left"), ("right", "Right"), ("hidden", "Hidden")]),
    ),
    ("fieldConfig.defaults.custom.axisLabel", "Axis label", Input::Text),
    (
        "fieldConfig.defaults.custom.axisSoftMin",
        "Scale reaches at least down to",
        Input::Decimal,
    ),
    (
        "fieldConfig.defaults.custom.axisSoftMax",
        "Scale reaches at least up to",
        Input::Decimal,
    ),
    (
        "fieldConfig.defaults.custom.axisCenteredZero",
        "Zero in the middle",
        Input::Flag(false),
    ),
    (
        "fieldConfig.defaults.custom.axisWidth",
        "Width of the axis, in pixels",
        Input::Number,
    ),
    (
        "fieldConfig.defaults.custom.axisGridShow",
        "Grid lines",
        Input::Flag(true),
    ),
    (
        "fieldConfig.defaults.custom.axisBorderShow",
        "Line along the axis",
        Input::Flag(false),
    ),
    (
        "fieldConfig.defaults.custom.axisColorMode",
        "Colour of the axis",
        Input::Choice(&[("text", "As the text"), ("series", "As the series")]),
    ),
    (
        "fieldConfig.defaults.custom.hideFrom.viz",
        "Hide in the drawing",
        Input::Flag(false),
    ),
    (
        "fieldConfig.defaults.custom.hideFrom.legend",
        "Hide in the legend",
        Input::Flag(false),
    ),
    (
        "fieldConfig.defaults.custom.hideFrom.tooltip",
        "Hide on hover",
        Input::Flag(false),
    ),
];

/// The number settings of the kinds drawn over numbers.
const FIELD: &[Spec] = &[
    FIELD_MIN_MAX,
    ("fieldConfig.defaults.decimals", "Decimals", Input::Number),
    ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
    ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
];

/// How the lines and points of trend and XY chart are drawn, unless the panel already says.
const POINTS: &[Spec] = &[
    (
        "fieldConfig.defaults.custom.show",
        "Drawn as",
        Input::Choice(&[("points", "Points"), ("lines", "Lines"), ("points+lines", "Both")]),
    ),
    (
        "fieldConfig.defaults.custom.pointShape",
        "Point shape",
        Input::Choice(&[
            ("", "One per series"),
            ("circle", "Circle"),
            ("square", "Square"),
            ("triangle", "Triangle"),
            ("diamond", "Diamond"),
        ]),
    ),
    (
        "fieldConfig.defaults.custom.pointSize.fixed",
        "Point size",
        Input::Number,
    ),
    (
        "fieldConfig.defaults.custom.lineStyle.fill",
        "Line style",
        Input::Choice(&[
            ("", "One per series"),
            ("solid", "Solid"),
            ("dash", "Dashed"),
            ("dot", "Dotted"),
        ]),
    ),
    ("fieldConfig.defaults.custom.lineWidth", "Line width", Input::Number),
];

/// The colour and scale of the kinds that draw bars from a zero line.
const SERIES_SCALE: &[Spec] = &[
    (
        "fieldConfig.defaults.color.seriesBy",
        "Colour of a series follows its",
        Input::Choice(&[
            ("last", "Latest value"),
            ("min", "Lowest value"),
            ("max", "Highest value"),
        ]),
    ),
    (
        "fieldConfig.defaults.custom.scaleDistribution.log",
        "Base of the logarithm",
        Input::Number,
    ),
    (
        "fieldConfig.defaults.custom.scaleDistribution.linearThreshold",
        "Linear around zero up to",
        Input::Decimal,
    ),
];

/// What the two kinds of state rows share.
const STATES: &[Spec] = &[
    (
        "fieldConfig.defaults.fieldMinMax",
        "Each field has its own lowest and highest",
        Input::Flag(false),
    ),
    ("fieldConfig.defaults.min", "Lowest value of the scale", Input::Decimal),
    ("fieldConfig.defaults.max", "Highest value of the scale", Input::Decimal),
    ("fieldConfig.defaults.noValue", "Words for a missing value", Input::Text),
    ("timezone", "Time zones the axis is also written in", Input::List),
];

/// Every kind that writes numbers says how they are named.
const NAMED: &[Spec] = &[("fieldConfig.defaults.displayName", "Name of the values", Input::Text)];

/// What the kinds that show one value per series share.
const VALUES: &[Spec] = &[
    (
        "fieldConfig.defaults.fieldMinMax",
        "Each value has its own scale",
        Input::Flag(false),
    ),
    ("reduceOptions.values", "Every reading on its own", Input::Flag(false)),
    ("reduceOptions.limit", "Most readings shown", Input::Number),
    ("reduceOptions.fields", "Columns read, a pattern", Input::Text),
    ("text.titleSize", "Name size in pixels", Input::Number),
    ("text.valueSize", "Value size in pixels", Input::Number),
];

/// Which reading of a series picks its colour.
const SERIES_BY: &[Spec] = &[(
    "fieldConfig.defaults.color.seriesBy",
    "Colour taken from",
    Input::Choice(&[("last", "Latest"), ("min", "Lowest"), ("max", "Highest")]),
)];

/// The boxes of a kind, its own and the shared ones.
fn boxes(kind: &str) -> impl Iterator<Item = &'static Spec> {
    let values: &[Spec] = match kind {
        "stat" | "gauge" | "bargauge" | "piechart" => VALUES,
        _ => &[],
    };
    let named: &[Spec] = match kind {
        "timeseries" | "barchart" | "histogram" | "status-history" | "stat" | "gauge" | "bargauge" | "piechart"
        | "table" | "state-timeline" => NAMED,
        _ => &[],
    };
    // A kind that gets one of these is added here, not given boxes of its own.
    let legend: &[Spec] = match kind {
        "timeseries" | "trend" | "candlestick" | "xychart" | "barchart" | "histogram" | "state-timeline"
        | "status-history" | "piechart" | "bargauge" => LEGEND,
        _ => &[],
    };
    let tooltip: &[Spec] = match kind {
        "timeseries" | "trend" | "candlestick" | "xychart" | "barchart" | "histogram" | "state-timeline"
        | "status-history" | "piechart" => TOOLTIP,
        _ => &[],
    };
    let axis: &[Spec] = match kind {
        "timeseries" | "trend" | "candlestick" | "xychart" | "barchart" | "histogram" | "state-timeline"
        | "status-history" => AXIS,
        _ => &[],
    };
    let scaled: &[Spec] = match kind {
        "barchart" | "histogram" => SERIES_SCALE,
        _ => &[],
    };
    let states: &[Spec] = match kind {
        "state-timeline" | "status-history" => STATES,
        _ => &[],
    };
    let field: &[Spec] = match kind {
        "xychart" => FIELD,
        _ => &[],
    };
    let scattered: &[Spec] = match kind {
        "xychart" => SCATTER,
        _ => &[],
    };
    let drawn: &[Spec] = match kind {
        "xychart" => POINTS,
        _ => &[],
    };
    let marked: &[Spec] = match kind {
        "timeseries" | "candlestick" | "heatmap" | "state-timeline" | "status-history" => ANNOTATIONS,
        _ => &[],
    };
    let timed: &[Spec] = match kind {
        "timeseries" => TIMED,
        _ => &[],
    };
    // A trend is drawn by the chart over time and takes what that one takes.
    let over: &[Spec] = match kind {
        "trend" | "candlestick" => specs("timeseries"),
        _ => &[],
    };
    let by: &[Spec] = match kind {
        "stat" | "gauge" | "bargauge" | "piechart" | "table" | "logstable" => SERIES_BY,
        _ => &[],
    };
    specs(kind)
        .iter()
        .chain(over)
        .chain(marked)
        .chain(timed)
        .chain(field)
        .chain(drawn)
        .chain(by)
        .chain(scattered)
        .chain(values)
        .chain(named)
        .chain(legend)
        .chain(tooltip)
        .chain(axis)
        .chain(scaled)
        .chain(states)
}

struct Field {
    name: String,
    label: String,
    /// `flag`, `choice`, `number` or `text`.
    control: &'static str,
    value: String,
    checked: bool,
    choices: &'static [(&'static str, &'static str)],
}

#[derive(Template)]
#[template(path = "panel_fields.html")]
struct View<'a> {
    kind: &'a str,
    fields: Vec<Field>,
}

/// The keys that lead from the panel to a spec's value, a number picks from a list.
fn keys(path: &str) -> impl Iterator<Item = &str> {
    let root = (!path.starts_with("fieldConfig.")).then_some("options");
    root.into_iter().chain(path.split('.'))
}

fn get<'a>(panel: &'a Value, path: &str) -> &'a Value {
    keys(path).fold(panel, |v, key| match key.parse::<usize>() {
        Ok(at) => &v[at],
        Err(_) => &v[key],
    })
}

fn inside<'a>(value: &'a Value, path: &str) -> &'a Value {
    path.split('.').fold(value, |v, key| match key.parse::<usize>() {
        Ok(at) => &v[at],
        Err(_) => &v[key],
    })
}

/// The object at `keys`, made on the way when it is missing.
fn slot<'a>(mut slot: &'a mut Value, keys: impl Iterator<Item = &'a str>) -> &'a mut Value {
    for key in keys {
        slot = match key.parse::<usize>() {
            Ok(at) => {
                if !slot.is_array() {
                    *slot = json!([]);
                }
                if let Value::Array(list) = slot
                    && list.len() <= at
                {
                    list.resize(at + 1, Value::Null);
                }
                &mut slot[at]
            }
            Err(_) => {
                if !slot.is_object() {
                    *slot = json!({});
                }
                &mut slot[key]
            }
        };
    }
    slot
}

/// The rows as objects. What a stored row holds beside the boxes stays, an emptied row goes.
fn rows(stored: &Value, path: &str, cells: &[(&str, &str, Cell)], form: &HashMap<String, String>) -> Value {
    let mut out = Vec::new();
    for at in 0..MOST_ROWS {
        let typed = |part: &str| form.get(&format!("o.{path}.{at}.{part}")).map(|v| v.trim());
        // A row the form did not have is left as it was.
        if cells.iter().all(|c| typed(c.0).is_none()) {
            out.extend(stored.get(at).cloned());
            continue;
        }
        if cells.iter().all(|c| typed(c.0).is_none_or(str::is_empty)) {
            continue;
        }
        let mut row = stored
            .get(at)
            .filter(|r| r.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        for (part, _, cell) in cells {
            let text = typed(part).unwrap_or_default();
            if text.is_empty() && inside(&row, part).is_null() {
                continue;
            }
            *slot(&mut row, part.split('.')) = match cell {
                _ if text.is_empty() => Value::Null,
                Cell::Text => json!(text),
                Cell::Decimal => text.parse::<f64>().map_or(Value::Null, |n| json!(n)),
            };
        }
        out.push(row);
    }
    out.extend(stored.as_array().into_iter().flatten().skip(MOST_ROWS).cloned());
    Value::Array(out)
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(list) => list.iter().map(shown).collect::<Vec<_>>().join(", "),
        Value::Bool(flag) => flag.to_string(),
        _ => String::new(),
    }
}

/// The boxes for the panel's kind, empty for kinds handled elsewhere.
pub fn form(panel: &Value) -> askama::Result<String> {
    let kind = panel["type"].as_str().unwrap_or_default();
    if kind == "canvas" {
        return super::canvas::editor(panel);
    }
    let mut fields = Vec::new();
    for (path, label, input) in boxes(kind) {
        let stored = get(panel, path);
        let (control, checked, choices) = match input {
            Input::Flag(default) => ("flag", stored.as_bool().unwrap_or(*default), &[][..]),
            Input::Choice(choices) => ("choice", false, *choices),
            Input::Number => ("number", false, &[][..]),
            Input::Json => ("json", false, &[][..]),
            Input::Text | Input::List | Input::Decimal | Input::Signed => ("text", false, &[][..]),
            Input::Rows(cells) => {
                let have = stored.as_array().map_or(0, Vec::len);
                for at in 0..(have + SPARE_ROWS).min(MOST_ROWS) {
                    for (part, what, _) in *cells {
                        fields.push(Field {
                            name: format!("o.{path}.{at}.{part}"),
                            label: format!("{label} {}: {what}", at + 1),
                            control: "text",
                            value: shown(inside(&stored[at], part)),
                            checked: false,
                            choices: &[],
                        });
                    }
                }
                continue;
            }
        };
        fields.push(Field {
            name: format!("o.{path}"),
            label: (*label).to_owned(),
            control,
            value: match input {
                Input::Json if !stored.is_null() && !stored.is_string() => {
                    serde_json::to_string_pretty(stored).unwrap_or_default()
                }
                _ => shown(stored),
            },
            checked,
            choices,
        });
    }
    if fields.is_empty() {
        return Ok(String::new());
    }
    View { kind, fields }.render()
}

/// The drawing settings of a kind that an override can set for some of its fields, as the property
/// id and its label with the words it takes.
pub(super) fn drawing(kind: &str) -> Vec<(&'static str, String)> {
    specs(kind)
        .iter()
        .filter(|(_, _, input)| !matches!(input, Input::Rows(_)))
        .filter_map(|(path, label, input)| {
            let id = path.strip_prefix("fieldConfig.defaults.")?;
            let words = match input {
                Input::Flag(_) => " (true, false)".to_owned(),
                Input::Choice(choices) => {
                    let values: Vec<&str> = choices.iter().map(|c| c.0).filter(|v| !v.is_empty()).collect();
                    format!(" ({})", values.join(", "))
                }
                _ => String::new(),
            };
            id.starts_with("custom.").then(|| (id, format!("{label}{words}")))
        })
        .collect()
}

/// The stored value of what was typed for such a property, `None` when the setting cannot take it.
pub(super) fn drawn_value(kind: &str, id: &str, typed: &str) -> Option<Value> {
    let (_, _, input) = specs(kind)
        .iter()
        .find(|(path, _, _)| path.strip_prefix("fieldConfig.defaults.") == Some(id))?;
    match input {
        Input::Flag(_) => typed.parse::<bool>().ok().map(Value::Bool),
        Input::Number => typed.parse::<u64>().ok().map(|n| json!(n)),
        Input::Signed => typed.parse::<i64>().ok().map(|n| json!(n)),
        Input::Decimal => typed.parse::<f64>().ok().map(|n| json!(n)),
        Input::Choice(choices) => choices
            .iter()
            .any(|c| c.0 == typed)
            .then(|| typed.parse::<i64>().map_or_else(|_| json!(typed), |n| json!(n))),
        Input::Rows(_) => None,
        Input::Text | Input::List | Input::Json => Some(json!(typed)),
    }
}

/// Writes the boxes into `options`, only when they were drawn for the kind now chosen.
fn quiet(path: &str) -> bool {
    let mut shared = [LEGEND, TOOLTIP, AXIS, ANNOTATIONS, TIMED].into_iter().flatten();
    path.ends_with(".showValues") || path.ends_with(".fieldMinMax") || shared.any(|spec| spec.0 == path)
}

pub fn apply(panel: &mut Value, form: &HashMap<String, String>) {
    let kind = panel["type"].as_str().unwrap_or_default().to_owned();
    if form.get("o-kind") != Some(&kind) {
        return;
    }
    if kind == "canvas" {
        return super::canvas::edit(panel, form);
    }
    for (path, _, input) in boxes(&kind) {
        if let Input::Rows(cells) = input {
            let value = rows(get(panel, path), path, cells, form);
            if value != *get(panel, path) && (!get(panel, path).is_null() || value != json!([])) {
                *slot(panel, keys(path)) = value;
            }
            continue;
        }
        let typed = form.get(&format!("o.{path}")).map(|v| v.trim()).unwrap_or_default();
        // A box left at its default adds nothing to a panel that never had the setting.
        let default = match input {
            // A cleared checkbox is an answer, so it is written. The shared switches are many, so
            // those only when they differ from what the panel does anyway.
            Input::Flag(default) => quiet(path) && typed.is_empty() != *default,
            Input::Choice(choices) => typed.is_empty() || choices.first().is_some_and(|c| c.0 == typed),
            _ => typed.is_empty(),
        };
        if default && get(panel, path).is_null() {
            continue;
        }
        let value = match input {
            Input::Flag(_) => json!(!typed.is_empty()),
            Input::Number => typed.parse::<u64>().map_or(Value::Null, |n| json!(n)),
            Input::Decimal => typed.parse::<f64>().map_or(Value::Null, |n| json!(n)),
            Input::Signed => typed.parse::<i64>().map_or(Value::Null, |n| json!(n)),
            Input::Rows(_) => continue,
            Input::List => json!(
                typed
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
            ),
            Input::Choice(_) => typed.parse::<i64>().map_or_else(|_| json!(typed), |n| json!(n)),
            Input::Text => json!(typed),
            Input::Json if typed.is_empty() => Value::Null,
            Input::Json => serde_json::from_str(typed).unwrap_or_else(|_| json!(typed)),
        };
        *slot(panel, keys(path)) = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_form_shows_comes_back_unchanged() {
        let panel = json!({ "type": "alertlist", "options": {
            "sortOrder": 3, "folder": { "uid": "f" }, "groupBy": ["a", "b"], "stateFilter": { "firing": false } } });
        let html = form(&panel).unwrap();
        assert!(
            html.contains("name=\"o.folder.uid\"") && html.contains("value=\"a, b\""),
            "{html}"
        );
        let sent = [
            ("o-kind", "alertlist"),
            ("o.sortOrder", "3"),
            ("o.folder.uid", "f"),
            ("o.groupBy", "a, b"),
            ("o.stateFilter.pending", "on"),
        ];
        let sent = sent.map(|(k, v)| (k.to_owned(), v.to_owned())).into();
        let mut out = json!({ "type": "alertlist" });
        apply(&mut out, &sent);
        assert_eq!(out["options"]["sortOrder"], 3);
        assert_eq!(out["options"]["folder"]["uid"], "f");
        assert_eq!(out["options"]["groupBy"], json!(["a", "b"]));
        assert_eq!(out["options"]["stateFilter"]["pending"], true);
        assert_eq!(out["options"]["stateFilter"]["firing"], false);
    }

    #[test]
    fn boxes_of_another_kind_change_nothing() {
        let sent = [("o-kind".to_owned(), "dashlist".to_owned())].into();
        let mut panel = json!({ "type": "annolist", "options": { "limit": 5 } });
        apply(&mut panel, &sent);
        assert_eq!(panel["options"], json!({ "limit": 5 }));
        assert!(form(&json!({ "type": "row" })).unwrap().is_empty());
    }

    #[test]
    fn drawing_options_are_offered_and_written_where_panels_keep_them() {
        let mut panel = json!({ "type": "timeseries" });
        assert!(
            form(&panel)
                .unwrap()
                .contains("o.fieldConfig.defaults.custom.stacking.mode")
        );
        let sent: HashMap<String, String> = [
            ("o-kind", "timeseries"),
            ("o.fieldConfig.defaults.custom.stacking.mode", "percent"),
            ("o.fieldConfig.defaults.custom.drawStyle", "line"),
            ("o.fieldConfig.defaults.custom.axisGridShow", "on"),
            ("o.fieldConfig.defaults.min", "-1.5"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        apply(&mut panel, &sent);
        assert_eq!(
            panel["fieldConfig"]["defaults"],
            json!({ "custom": { "spanNulls": false, "stacking": { "mode": "percent" } }, "min": -1.5 })
        );
        let mut stat = json!({ "type": "stat" });
        let sent: HashMap<String, String> = [("o-kind", "stat"), ("o.reduceOptions.calcs.0", "max")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into();
        apply(&mut stat, &sent);
        assert_eq!(stat["options"]["reduceOptions"]["calcs"], json!(["max"]));
    }

    #[test]
    fn every_kind_the_editor_offers_has_boxes() {
        // Profiles read no options, the canvas has an editor of its own.
        let none = ["flamegraph", "canvas"];
        for (kind, _) in crate::ui::dashboards::TYPES {
            assert_eq!(
                boxes(kind).next().is_none(),
                kind == "row" || none.contains(&kind),
                "{kind}"
            );
            let mut paths: Vec<&str> = boxes(kind).map(|b| b.0).collect();
            let all = paths.len();
            paths.sort_unstable();
            paths.dedup();
            assert_eq!(paths.len(), all, "{kind} has a box twice");
        }
    }

    #[test]
    fn a_map_chooses_its_base_layer_in_the_editor() {
        let mut panel = json!({ "type": "geomap" });
        assert!(form(&panel).unwrap().contains("name=\"o.basemap.type\""));
        let sent: HashMap<String, String> = [
            ("o-kind", "geomap"),
            ("o.basemap.type", "esri-xyz"),
            ("o.basemap.config.server", "topo"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        apply(&mut panel, &sent);
        assert_eq!(panel["options"]["basemap"]["type"], "esri-xyz");
        assert_eq!(panel["options"]["basemap"]["config"]["server"], "topo");
    }

    #[test]
    fn rows_are_written_as_objects_and_keep_what_they_do_not_show() {
        let mut panel = json!({ "type": "geomap", "options": { "layers": [
            { "type": "markers", "config": { "size": 3 } }, { "type": "route" }] } });
        assert!(form(&panel).unwrap().contains("name=\"o.layers.3.name\""));
        let sent: HashMap<String, String> = [
            ("o-kind", "geomap"),
            ("o.layers.0.type", "heatmap"),
            ("o.layers.0.filterData.options", "B"),
            ("o.layers.1.type", ""),
            ("o.layers.2.name", "New"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        apply(&mut panel, &sent);
        assert_eq!(
            panel["options"]["layers"],
            json!([{ "type": "heatmap", "config": { "size": 3 }, "filterData": { "options": "B" } }, { "name": "New" }])
        );
    }
}
