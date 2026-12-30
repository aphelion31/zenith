//! The standard field options for a single value drawn by canvas and geomap.
//! Dependencies: options, frame. Main: `look`. Side effects: None.

use super::Panel;
use crate::{
    frame::Values,
    ui::options::{Jump, Options},
};

pub(super) struct Look {
    /// The colour class, from the colour scheme or else from the thresholds.
    pub class: &'static str,
    /// The words of the threshold the value is at.
    pub words: String,
    /// The display name, when the panel sets one.
    pub title: Option<String>,
    /// The first data link of the value: (address, title, in a new tab).
    pub link: Option<(String, String, bool)>,
}

/// How the value of `field`, the `index`th thing drawn, is shown.
pub(super) fn look(panel: &Panel, options: &Options, field: &str, value: Option<f64>, index: usize) -> Look {
    // Percent thresholds and colour ramps without bounds span every number of the panel, or only
    // those of this field when the panel asks for that.
    let own = panel.json["fieldConfig"]["defaults"]["fieldMinMax"] == true;
    let numbers = panel
        .frames
        .iter()
        .flat_map(|(_, frame)| &frame.fields)
        .filter(|f| !own || f.name == field)
        .filter_map(|f| match &f.values {
            Values::Number(v) => Some(v.iter().flatten().copied()),
            _ => None,
        })
        .flatten();
    let options = options.spanned(numbers);
    // A colour ramp may follow the smallest or largest number of the field, not the one shown.
    let by = panel.json["fieldConfig"]["defaults"]["color"]["seriesBy"].as_str();
    let pick = match by {
        Some("min") => Some(f64::min as fn(f64, f64) -> f64),
        Some("max") => Some(f64::max as fn(f64, f64) -> f64),
        _ => None,
    };
    let coloured = pick.and_then(|pick| {
        let fields = panel.frames.iter().flat_map(|(_, frame)| &frame.fields);
        fields
            .filter(|f| f.name == field)
            .filter_map(|f| match &f.values {
                Values::Number(v) => v.iter().flatten().copied().reduce(pick),
                _ => None,
            })
            .reduce(pick)
    });
    let (level, words) = value.map(|v| options.level(v)).unwrap_or_default();
    let title = options.title(field);
    let raw = value.map(|v| v.to_string()).unwrap_or_default();
    let shown = value.map(|v| options.number(v)).unwrap_or_default();
    let link = options.jumps(field, &raw, &shown, &[]).into_iter().next();
    Look {
        class: options.paint(field, coloured.or(value), index).unwrap_or(level.class()),
        words,
        title: (title != field).then_some(title),
        link: link.map(|j: Jump| (j.url, j.title, j.new_tab)),
    }
}
