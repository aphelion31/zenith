//! The options of each transformation as form boxes, in the shapes of `query_fields`. Lists of
//! rows and settings kept by field name get a row each. A form only writes what changed.
//! Dependencies: query_fields. Main functions: of, inputs, rows, known, apply. Side effects: none.

use std::collections::{BTreeSet, HashMap};

use serde_json::{Map, Value, json};

use super::super::query_fields::{self, Field, Input, Shape};

use Shape::{Choice, Line, List, Number, Tick};

pub(super) enum Rows {
    None,
    /// An array of objects at `path`, with these columns.
    List {
        path: &'static str,
        title: &'static str,
        columns: &'static [Field],
    },
    /// Objects keyed by field name. A column is (object, key inside its entry, label, shape).
    Keyed(&'static [(&'static str, &'static str, &'static str, Shape)]),
}

pub(super) struct Spec {
    pub(super) fields: &'static [Field],
    pub(super) rows: Rows,
}

const fn plain(fields: &'static [Field]) -> Spec {
    Spec {
        fields,
        rows: Rows::None,
    }
}

const MATCHERS: &[(&str, &str)] = &[
    ("", "No rule"),
    ("byName", "Has this name"),
    ("byNames", "Has one of these names"),
    ("byRegexp", "Name matches"),
    ("byType", "Is of this type"),
    ("byFrameRefID", "Comes from this query"),
    ("numeric", "Holds numbers"),
    ("time", "Holds times"),
    ("firstTimeField", "Is the first time field"),
    ("byIndex", "Is the result at this place, from 0"),
];

const INCLUDE_EXCLUDE: &[Field] = &[
    ("include.id", "Keep what", Choice(MATCHERS)),
    ("include.options", "Keep: name, pattern, type or query", Line),
    ("include.options.names", "Keep: names", List),
    ("exclude.id", "Drop what", Choice(MATCHERS)),
    ("exclude.options", "Drop: name, pattern, type or query", Line),
    ("exclude.options.names", "Drop: names", List),
];

/// The lists of places, by the paths dashboards name them with.
const PLACES: &[(&str, &str)] = &[
    ("", "Countries"),
    ("public/gazetteer/usa-states.json", "States of the USA"),
    ("public/gazetteer/airports.geojson", "Airports"),
];

const PLACED: &[(&str, &str)] = &[
    ("", "What the result has"),
    ("coords", "Latitude and longitude"),
    ("geohash", "A geohash"),
    ("lookup", "The name or code of a place"),
];

const BY_NAME: &[Field] = &[
    ("include.names", "Keep these names", List),
    ("include.pattern", "Keep names matching", Line),
    ("exclude.names", "Drop these names", List),
    ("exclude.pattern", "Drop names matching", Line),
];

const ORGANIZE: Rows = Rows::Keyed(&[
    ("renameByName", "", "New name", Line),
    ("excludeByName", "", "Hide", Tick(false)),
    ("indexByName", "", "Position, from 0", Number),
]);

const GROUPS: Rows = Rows::Keyed(&[
    (
        "fields",
        "operation",
        "Use",
        Choice(&[("", "Leave out"), ("groupby", "Group by"), ("aggregate", "Calculate")]),
    ),
    ("fields", "aggregations", "Calculations, such as sum, mean", List),
]);

/// The boxes of a transformation, `None` for one `data::transform` does not know.
pub(super) fn of(id: &str) -> Option<Spec> {
    Some(match id {
        "noop" | "merge" | "seriesToRows" | "ensureColumns" | "append" => plain(&[]),
        // One entry for each query, typed as JSON.
        "timeSeriesTable" => plain(&[]),
        "extractFields" => Spec {
            fields: &[
                ("source", "Field to split", Line),
                (
                    "format",
                    "Read it as",
                    Choice(&[
                        ("", "Find out"),
                        ("json", "JSON"),
                        ("kvp", "Key and value pairs"),
                        ("delimiter", "Parts between a mark"),
                        ("regexp", "Named groups of an expression"),
                    ]),
                ),
                ("delimiter", "Mark between parts", Line),
                ("regExp", "Expression with named groups", Line),
                ("replace", "Keep only the new fields", Tick(false)),
                ("keepTime", "Keep the time field", Tick(false)),
            ],
            rows: Rows::List {
                path: "jsonPaths",
                title: "JSON path",
                columns: &[("path", "Path", Line), ("alias", "New name", Line)],
            },
        },
        "fieldLookup" => plain(&[
            ("lookupField", "Field holding the place", Line),
            ("gazetteer", "Look in", Choice(PLACES)),
        ]),
        "joinByLabels" => plain(&[
            ("value", "Label that names the columns", Line),
            ("join", "Labels that name the rows", List),
        ]),
        "partitionByValues" => plain(&[
            ("fields", "Fields to split by", List),
            ("keepFields", "Keep those fields", Tick(false)),
            ("naming.asLabels", "Add the values as labels", Tick(true)),
            ("naming.withNames", "Name series with the field names too", Tick(false)),
        ]),
        "prepareTimeSeries" => plain(&[(
            "format",
            "Shape",
            Choice(&[
                ("", "One result for each series"),
                ("wide", "One table, a column for each series"),
                ("long", "One table, a column for each label"),
            ]),
        )]),
        "regression" => plain(&[
            ("xFieldName", "Field across", Line),
            ("yFieldName", "Field to follow", Line),
            (
                "modelType",
                "Shape of the line",
                Choice(&[("", "Straight"), ("polynomial", "Curved")]),
            ),
            ("degree", "Degree of the curve", Number),
            ("predictionCount", "Points on the line", Number),
        ]),
        "rowsToFields" => Spec {
            fields: &[
                ("nameField", "Field with the names", Line),
                ("valueField", "Field with the values", Line),
            ],
            rows: Rows::List {
                path: "mappings",
                title: "Mapping",
                columns: &[("fieldName", "Field", Line), ("handlerKey", "Use as", Line)],
            },
        },
        "spatial" => plain(&[
            (
                "action",
                "Do",
                Choice(&[
                    ("", "Add coordinates"),
                    ("calculate", "Measure"),
                    ("modify", "Draw lines"),
                ]),
            ),
            ("source.mode", "Places come from", Choice(PLACED)),
            ("source.latitude", "Field with the latitude", Line),
            ("source.longitude", "Field with the longitude", Line),
            ("source.geohash", "Field with a geohash", Line),
            ("source.lookup", "Field with the name or code of a place", Line),
            ("source.gazetteer", "Look in", Choice(PLACES)),
            ("source.wkt", "Field with a shape, as well-known text", Line),
            (
                "calculate.calc",
                "Measure",
                Choice(&[
                    ("", "Heading to the next row"),
                    ("distance", "Length in metres"),
                    ("area", "Area in square metres"),
                ]),
            ),
            ("calculate.field", "Name of the new field", Line),
            (
                "modify.op",
                "Lines",
                Choice(&[
                    ("", "None"),
                    ("asLine", "One line through all rows"),
                    ("lineBuilder", "From each row to a second place"),
                ]),
            ),
            ("modify.target.mode", "Second place comes from", Choice(PLACED)),
            ("modify.target.latitude", "Second place: field with the latitude", Line),
            (
                "modify.target.longitude",
                "Second place: field with the longitude",
                Line,
            ),
            ("modify.target.geohash", "Second place: field with a geohash", Line),
            (
                "modify.target.lookup",
                "Second place: field with the name or code",
                Line,
            ),
            ("modify.target.gazetteer", "Look the second place up in", Choice(PLACES)),
        ]),
        "heatmap" => plain(&[
            ("xBuckets.value", "Time step, such as 5m", Line),
            (
                "xBuckets.mode",
                "Time step is",
                Choice(&[("", "A number of buckets"), ("size", "A size")]),
            ),
            ("yBuckets.value", "Value step", Line),
            (
                "yBuckets.mode",
                "Value step is",
                Choice(&[("", "A number of buckets"), ("size", "A size")]),
            ),
            ("keepOriginalData", "Keep the original results", Tick(false)),
        ]),
        "convertFrameType" => plain(&[(
            "targetType",
            "Turn series into",
            Choice(&[("", "Leave as they are"), ("exemplar", "Exemplars")]),
        )]),
        "filterFields" | "filterFrames" => plain(INCLUDE_EXCLUDE),
        "smoothing" => plain(&[("resolution", "Points to keep, 1 to 1000, 100 when empty", Number)]),
        "configFromData" => Spec {
            fields: &[
                ("configRefId", "Query with the options, config when empty", Line),
                (
                    "applyTo.id",
                    "Apply to fields that",
                    Choice(&[
                        ("", "Hold numbers"),
                        ("byName", "Have this name"),
                        ("byRegexp", "Have a matching name"),
                        ("byType", "Are of this type"),
                        ("byFrameRefID", "Come from this query"),
                        ("dynamic_field_name", "Are named by a column of the config query"),
                    ]),
                ),
                ("applyTo.options", "Name, pattern, type, query or column", Line),
            ],
            rows: Rows::List {
                path: "mappings",
                title: "Mapping",
                columns: &[
                    ("fieldName", "Config field", Line),
                    (
                        "handlerKey",
                        "Sets",
                        Choice(&[
                            ("", "What the field is named"),
                            ("min", "Minimum"),
                            ("max", "Maximum"),
                            ("unit", "Unit"),
                            ("decimals", "Decimals"),
                            ("displayName", "Display name"),
                            ("color", "Color"),
                            ("threshold1", "A threshold"),
                            ("mappings.value", "Value mappings: values"),
                            ("mappings.text", "Value mappings: texts"),
                            ("mappings.color", "Value mappings: colors"),
                            ("__ignore", "Nothing"),
                        ]),
                    ),
                    ("reducerId", "Calculation, the last value when empty", Line),
                    (
                        "handlerArguments.threshold.color",
                        "Threshold color, red when empty",
                        Line,
                    ),
                ],
            },
        },
        "filterFieldsByName" | "filterByName" => plain(BY_NAME),
        "filterByRefId" => plain(&[
            ("include", "Keep queries matching", Line),
            ("exclude", "Drop queries matching", Line),
        ]),
        "filterByValue" => Spec {
            fields: &[
                (
                    "type",
                    "Matching rows are",
                    Choice(&[("", "Kept"), ("exclude", "Dropped")]),
                ),
                (
                    "match",
                    "A row matches",
                    Choice(&[("", "Any condition"), ("all", "Every condition")]),
                ),
            ],
            rows: Rows::List {
                path: "filters",
                title: "Condition",
                columns: &[
                    ("fieldName", "Field", Line),
                    (
                        "config.id",
                        "Test",
                        Choice(&[
                            ("", "Choose"),
                            ("greater", "Greater than"),
                            ("greaterOrEqual", "At least"),
                            ("lower", "Lower than"),
                            ("lowerOrEqual", "At most"),
                            ("equal", "Equal to"),
                            ("notEqual", "Not equal to"),
                            ("between", "Between"),
                            ("regex", "Matches"),
                            ("isNull", "Is empty"),
                            ("isNotNull", "Is not empty"),
                            ("substring", "Contains"),
                            ("notSubstring", "Does not contain"),
                            ("inSet", "Is one of"),
                        ]),
                    ),
                    ("config.options.value", "Value or pattern", Line),
                    ("config.options.values", "Is one of: values", List),
                    ("config.options.from", "Between: from", Line),
                    ("config.options.to", "Between: to", Line),
                ],
            },
        },
        "organize" | "order" | "rename" => Spec {
            fields: &[],
            rows: ORGANIZE,
        },
        "renameByRegex" => plain(&[
            ("regex", "Pattern", Line),
            ("renamePattern", "New name, $1 is the first group", Line),
        ]),
        "sortBy" => Spec {
            fields: &[],
            rows: Rows::List {
                path: "sort",
                title: "Sort",
                columns: &[("field", "Field", Line), ("desc", "Highest first", Tick(false))],
            },
        },
        "limit" => plain(&[("limitField", "Rows to keep, negative for the last ones", Number)]),
        "groupBy" | "groupToNestedTable" => Spec {
            fields: &[],
            rows: GROUPS,
        },
        "reduce" => plain(&[
            (
                "mode",
                "Result",
                Choice(&[("", "One row per field"), ("reduceFields", "One row, the same fields")]),
            ),
            ("reducers", "Calculations, such as last, mean, max", List),
            ("includeTimeField", "Keep the time field", Tick(false)),
        ]),
        "histogram" => plain(&[
            ("bucketSize", "Bucket size, chosen from the data when empty", Number),
            ("bucketOffset", "Bucket offset", Number),
            ("combine", "Count all series together", Tick(false)),
        ]),
        "joinByField" | "seriesToColumns" | "joinDataFrames" => plain(&[
            ("byField", "Join on field, the time when empty", Line),
            (
                "mode",
                "Keep",
                Choice(&[
                    ("", "Every key"),
                    ("inner", "Keys all have"),
                    ("outerTabular", "Every row of every table"),
                ]),
            ),
        ]),
        "concatenate" | "concat" => plain(&[
            (
                "frameNameMode",
                "Table names go",
                Choice(&[("", "Into field names"), ("label", "Into a label"), ("drop", "Nowhere")]),
            ),
            ("frameNameLabel", "Label name, frame when empty", Line),
        ]),
        "labelsToFields" => plain(&[
            ("mode", "Labels become", Choice(&[("", "Columns"), ("rows", "Rows")])),
            ("valueLabel", "Label that names the value field", Line),
        ]),
        "groupingToMatrix" => plain(&[
            ("columnField", "Column field, Time when empty", Line),
            ("rowField", "Row field, Time when empty", Line),
            ("valueField", "Value field, Value when empty", Line),
        ]),
        "transpose" => plain(&[("firstFieldName", "Name of the first column, Field when empty", Line)]),
        "calculateField" => plain(&[
            (
                "mode",
                "Calculate",
                Choice(&[
                    ("", "One value per row"),
                    ("binary", "Two operands"),
                    ("unary", "One operand"),
                    ("index", "The row number"),
                ]),
            ),
            ("alias", "Name of the new field", Line),
            ("replaceFields", "Drop the other fields", Tick(false)),
            ("reduce.reducer", "Per row: calculation, sum when empty", Line),
            ("reduce.include", "Per row: fields, all numbers when empty", List),
            ("binary.left", "Two operands: left field or number", Line),
            (
                "binary.operator",
                "Two operands: operator",
                Choice(&[("", "+"), ("-", "-"), ("*", "*"), ("/", "/"), ("%", "%"), ("**", "**")]),
            ),
            ("binary.right", "Two operands: right field or number", Line),
            (
                "unary.operator",
                "One operand: operator",
                Choice(&[
                    ("", "Absolute value"),
                    ("exp", "Exponential"),
                    ("ln", "Natural logarithm"),
                    ("floor", "Round down"),
                    ("ceil", "Round up"),
                ]),
            ),
            ("unary.fieldName", "One operand: field", Line),
        ]),
        "convertFieldType" => Spec {
            fields: &[],
            rows: Rows::List {
                path: "conversions",
                title: "Conversion",
                columns: &[
                    ("targetField", "Field", Line),
                    (
                        "destinationType",
                        "Becomes",
                        Choice(&[
                            ("", "Choose"),
                            ("number", "Number"),
                            ("string", "Text"),
                            ("boolean", "True or false"),
                            ("time", "Time"),
                        ]),
                    ),
                ],
            },
        },
        "formatString" => plain(&[
            ("stringField", "Field", Line),
            (
                "outputFormat",
                "Change to",
                Choice(&[
                    ("", "Choose"),
                    ("Upper Case", "Upper case"),
                    ("Lower Case", "Lower case"),
                    ("Sentence Case", "Sentence case"),
                    ("Title Case", "Title case"),
                    ("Pascal Case", "Pascal case"),
                    ("Camel Case", "Camel case"),
                    ("Snake Case", "Snake case"),
                    ("Kebab Case", "Kebab case"),
                    ("Trim", "Trimmed"),
                    ("Substring", "A part"),
                ]),
            ),
            ("substringStart", "Part: from character", Number),
            ("substringEnd", "Part: up to character", Number),
        ]),
        "formatTime" => plain(&[
            ("timeField", "Field", Line),
            ("outputFormat", "Pattern, such as YYYY-MM-DD HH:mm", Line),
        ]),
        _ => return None,
    })
}

/// The names the keyed objects of `options` hold, in the order of the rows.
fn keys(options: &Value, columns: &[(&'static str, &'static str, &'static str, Shape)]) -> Vec<String> {
    let found: BTreeSet<&String> = columns
        .iter()
        .filter_map(|column| options[column.0].as_object())
        .flat_map(Map::keys)
        .collect();
    found.into_iter().cloned().collect()
}

fn entry<'a>(options: &'a Value, map: &str, inside: &str, name: &str) -> &'a Value {
    let found = &options[map][name];
    if inside.is_empty() { found } else { &found[inside] }
}

/// One keyed column as a field on a `{ "v": value }` object, so the shapes apply to it.
fn cell(label: &'static str, shape: Shape) -> [Field; 1] {
    [("v", label, shape)]
}

/// The rows as boxes named `prefix`, each with its heading, and an empty one to add another.
pub(super) fn rows(spec: &Spec, options: &Value, prefix: &str) -> Vec<(String, Vec<Input>)> {
    match spec.rows {
        Rows::None => Vec::new(),
        Rows::List { path, title, columns } => {
            let stored = query_fields::get(options, path).as_array().map_or(0, Vec::len);
            (0..=stored)
                .map(|row| {
                    let value = &query_fields::get(options, path)[row];
                    let heading = format!("{title} {}", row + 1);
                    (
                        heading,
                        query_fields::inputs(columns, value, &format!("{prefix}r{row}.")),
                    )
                })
                .collect()
        }
        Rows::Keyed(columns) => {
            let names = keys(options, columns);
            (0..=names.len())
                .map(|row| {
                    let name = names.get(row).map(String::as_str).unwrap_or_default();
                    let held = json!({ "name": name });
                    let mut boxes =
                        query_fields::inputs(&[("name", "Field", Line)], &held, &format!("{prefix}k{row}."));
                    for (i, &(map, inside, label, shape)) in columns.iter().enumerate() {
                        let held = json!({ "v": entry(options, map, inside, name) });
                        let prefix = format!("{prefix}k{row}.c{i}.");
                        boxes.extend(query_fields::inputs(&cell(label, shape), &held, &prefix));
                    }
                    (format!("Field {}", row + 1), boxes)
                })
                .collect()
        }
    }
}

/// `options` without what no box holds. What is left out of it is shown as JSON.
pub(super) fn known(spec: &Spec, options: &Value) -> (Value, Value) {
    let mut rest = options.clone();
    for &(path, ..) in spec.fields {
        if !query_fields::get(&rest, path).is_null() {
            query_fields::set(&mut rest, path, Value::Null);
        }
    }
    match spec.rows {
        Rows::None => {}
        Rows::List { path, .. } => query_fields::set(&mut rest, path, Value::Null),
        Rows::Keyed(columns) => {
            for column in columns {
                query_fields::set(&mut rest, column.0, Value::Null);
            }
        }
    }
    let rest = match rest {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let mut known = options.as_object().cloned().unwrap_or_default();
    remove(&mut known, &rest);
    (Value::Object(known), Value::Object(rest))
}

/// Takes the leaves of `gone` out of `from`, and the objects that leaves empty.
fn remove(from: &mut Map<String, Value>, gone: &Map<String, Value>) {
    for (key, value) in gone {
        match (from.get_mut(key), value) {
            (Some(Value::Object(inner)), Value::Object(value)) => {
                remove(inner, value);
                if inner.is_empty() {
                    from.remove(key);
                }
            }
            _ => {
                from.remove(key);
            }
        }
    }
}

/// `over` laid on `base`, objects key by key.
pub(super) fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, over) => *base = over,
    }
}

/// Writes the boxes named `prefix` that differ from what `before` showed.
pub(super) fn apply(spec: &Spec, before: &Value, options: &mut Value, form: &HashMap<String, String>, prefix: &str) {
    query_fields::apply_since(spec.fields, before, options, form, prefix);
    match spec.rows {
        Rows::None => {}
        Rows::List { path, columns, .. } => list_rows(path, columns, before, options, form, prefix),
        Rows::Keyed(columns) => keyed_rows(columns, before, options, form, prefix),
    }
    // Emptying the last box leaves nothing, which is still an object of options.
    if !options.is_object() {
        *options = json!({});
    }
}

fn list_rows(
    path: &str,
    columns: &[Field],
    before: &Value,
    options: &mut Value,
    form: &HashMap<String, String>,
    prefix: &str,
) {
    let Some(first) = columns.first() else { return };
    let old = query_fields::get(before, path);
    let mut rows = Vec::new();
    let mut row = 0;
    while form.contains_key(&format!("{prefix}r{row}.{}", first.0)) {
        let own = format!("{prefix}r{row}.");
        let mut value = old[row].clone();
        query_fields::apply_since(columns, &old[row], &mut value, form, &own);
        // A row whose boxes were all emptied is removed, an untouched one stays.
        let emptied = value != old[row] && !query_fields::said(columns, form, &own);
        if !value.is_null() && !emptied {
            rows.push(value);
        }
        row += 1;
    }
    if row > 0 && old.as_array().map(Vec::as_slice).unwrap_or_default() != rows {
        let rows = if rows.is_empty() {
            Value::Null
        } else {
            Value::Array(rows)
        };
        query_fields::set(options, path, rows);
    }
}

fn keyed_rows(
    columns: &[(&'static str, &'static str, &'static str, Shape)],
    before: &Value,
    options: &mut Value,
    form: &HashMap<String, String>,
    prefix: &str,
) {
    let names = keys(before, columns);
    let mut row = 0;
    while let Some(name) = form.get(&format!("{prefix}k{row}.name")) {
        let name = name.trim();
        let old = names.get(row).map(String::as_str);
        let renamed = old != Some(name);
        let values: Vec<Value> = columns
            .iter()
            .enumerate()
            .map(|(i, &(map, inside, label, shape))| {
                let held = json!({ "v": old.map_or(&Value::Null, |old| entry(before, map, inside, old)) });
                let mut now = held.clone();
                let own = format!("{prefix}k{row}.c{i}.");
                query_fields::apply_since(&cell(label, shape), &held, &mut now, form, &own);
                now["v"].take()
            })
            .collect();
        if renamed && let Some(old) = old {
            for column in columns {
                if let Some(map) = options.get_mut(column.0).and_then(Value::as_object_mut) {
                    map.remove(old);
                }
            }
        }
        if !name.is_empty() {
            for (&(map, inside, ..), value) in columns.iter().zip(values) {
                let was = old.map_or(&Value::Null, |old| entry(before, map, inside, old));
                if !renamed && *was == value {
                    continue;
                }
                let path_is_object = options[map].is_object();
                if value.is_null() {
                    if let Some(found) = options.get_mut(map).and_then(|map| map.get_mut(name)) {
                        match found.as_object_mut() {
                            Some(found) if !inside.is_empty() => {
                                found.remove(inside);
                            }
                            _ => {
                                if let Some(map) = options.get_mut(map).and_then(Value::as_object_mut) {
                                    map.remove(name);
                                }
                            }
                        }
                    }
                } else {
                    if !path_is_object {
                        options[map] = json!({});
                    }
                    if inside.is_empty() {
                        options[map][name] = value;
                    } else {
                        options[map][name][inside] = value;
                    }
                }
            }
        }
        row += 1;
    }
    if let Some(options) = options.as_object_mut() {
        options.retain(|key, value| {
            !columns.iter().any(|column| column.0 == key.as_str())
                || value.as_object().is_none_or(|map| !map.is_empty())
        });
    }
}

#[cfg(test)]
mod tests;
