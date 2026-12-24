//! Reading columns by name, for the panels whose frames have a fixed shape.
//! Dependencies: frame. Main: `text`, `number`, `find`. Side effects: None.

use crate::frame::{Frame, Values};

/// The frame that has all the named columns, matched without regard to case.
pub fn find<'a>(frames: &'a [(String, Frame)], names: &[&str]) -> Option<&'a Frame> {
    frames.iter().map(|f| &f.1).find(|f| {
        names
            .iter()
            .all(|n| f.fields.iter().any(|field| field.name.eq_ignore_ascii_case(n)))
    })
}

fn values<'a>(frame: &'a Frame, name: &str) -> Option<&'a Values> {
    let field = frame.fields.iter().find(|f| f.name.eq_ignore_ascii_case(name))?;
    Some(&field.values)
}

/// A cell as text, numbers written the usual way, empty when there is none.
pub fn text(frame: &Frame, name: &str, row: usize) -> String {
    match values(frame, name) {
        Some(Values::Text(v)) => v.get(row).cloned().flatten().unwrap_or_default(),
        Some(Values::Number(v)) => v
            .get(row)
            .copied()
            .flatten()
            .map(crate::ui::chart::number)
            .unwrap_or_default(),
        Some(Values::Bool(v)) => v.get(row).copied().flatten().map(|v| v.to_string()).unwrap_or_default(),
        _ => String::new(),
    }
}

pub fn number(frame: &Frame, name: &str, row: usize) -> Option<f64> {
    match values(frame, name)? {
        Values::Number(v) => v.get(row).copied().flatten().filter(|v| v.is_finite()),
        _ => None,
    }
}

pub fn length(frame: &Frame) -> usize {
    frame
        .fields
        .iter()
        .map(|f| match &f.values {
            Values::Time(v) => v.len(),
            Values::Number(v) => v.len(),
            Values::Text(v) => v.len(),
            Values::Bool(v) => v.len(),
        })
        .max()
        .unwrap_or(0)
}
