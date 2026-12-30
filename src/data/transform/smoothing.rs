//! `smoothing`: a calmer copy of every time series, drawn next to it. The window of the moving
//! average is chosen as the ASAP paper describes: the smoothest curve that keeps the outliers of
//! the data, measured by kurtosis. Main functions: smoothed. Side effects: none.

use serde_json::Value;

use crate::frame::{Field, Frame, Values};

const RESOLUTION: u64 = 100;
const MAX_RESOLUTION: u64 = 1000;

/// The smoothed copies of the series in `frames`.
pub(super) fn smoothed(frames: &[Frame], options: &Value) -> Vec<Frame> {
    let asked = &options["resolution"];
    let asked = asked.as_u64().or_else(|| asked.as_str()?.parse().ok());
    let resolution = asked.unwrap_or(RESOLUTION).clamp(1, MAX_RESOLUTION) as usize;
    frames.iter().filter_map(|frame| copy(frame, resolution)).collect()
}

fn copy(frame: &Frame, resolution: usize) -> Option<Frame> {
    let time = frame.fields.iter().find(|f| matches!(f.values, Values::Time(_)))?;
    let Values::Time(times) = &time.values else { return None };
    let mut fields = vec![time.clone()];
    let mut any = false;
    for field in &frame.fields {
        match &field.values {
            Values::Number(values) => {
                let Some(smooth) = curve(times, values, resolution) else {
                    continue;
                };
                any = true;
                let mut name = field.name.clone();
                if name != "Value" {
                    name.push_str(" smoothed");
                }
                fields.push(Field {
                    name,
                    labels: field.labels.clone(),
                    values: Values::Number(smooth),
                });
            }
            Values::Time(_) => {}
            _ => fields.push(field.clone()),
        }
    }
    any.then(|| {
        let mut copy = Frame::new("Smoothed", fields);
        if !frame.name.is_empty() {
            copy.name = format!("{} smoothed", frame.name);
        }
        copy.ref_id.clone_from(&frame.ref_id);
        copy
    })
}

/// One smoothed value for every time of the series, `None` for a series without a known value.
fn curve(times: &[Option<i64>], values: &[Option<f64>], resolution: usize) -> Option<Vec<Option<f64>>> {
    let mut points: Vec<(f64, f64)> = times
        .iter()
        .zip(values)
        .filter_map(|(t, v)| Some(((*t)? as f64, (*v).filter(|v| v.is_finite())?)))
        .collect();
    if points.is_empty() {
        return None;
    }
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    let kept = averaged(&points, resolution.min(points.len() * 2));
    let ys: Vec<f64> = kept.iter().map(|p| p.1).collect();
    let window = window(&ys);
    let line: Vec<(f64, f64)> = kept
        .windows(window)
        .map(|w| (mean(w.iter().map(|p| p.0)), mean(w.iter().map(|p| p.1))))
        .collect();
    Some(times.iter().map(|t| Some(at(&line, (*t)? as f64))).collect())
}

/// At most `most` points, each the average of its neighbours.
fn averaged(points: &[(f64, f64)], most: usize) -> Vec<(f64, f64)> {
    let size = points.len().div_ceil(most.max(1));
    points
        .chunks(size.max(1))
        .map(|chunk| (mean(chunk.iter().map(|p| p.0)), mean(chunk.iter().map(|p| p.1))))
        .collect()
}

fn mean(values: impl ExactSizeIterator<Item = f64>) -> f64 {
    let count = values.len().max(1) as f64;
    values.sum::<f64>() / count
}

/// The mean of the given power of the distance from the mean.
fn moment(values: &[f64], power: i32) -> f64 {
    let middle = mean(values.iter().copied());
    mean(values.iter().map(|v| (v - middle).powi(power)))
}

fn kurtosis(values: &[f64]) -> f64 {
    let spread = moment(values, 2);
    if spread == 0.0 {
        0.0
    } else {
        moment(values, 4) / (spread * spread)
    }
}

/// How much neighbouring steps differ.
fn roughness(values: &[f64]) -> f64 {
    let steps: Vec<f64> = values.windows(2).map(|w| w[1] - w[0]).collect();
    moment(&steps, 2).sqrt()
}

fn window(values: &[f64]) -> usize {
    let keep = kurtosis(values);
    let mut best = (1, roughness(values));
    for width in 2..=values.len() / 10 {
        let line: Vec<f64> = values.windows(width).map(|w| mean(w.iter().copied())).collect();
        let rough = roughness(&line);
        if rough < best.1 && kurtosis(&line) >= keep {
            best = (width, rough);
        }
    }
    best.0
}

/// The line at time `t`, its ends held level outside of it.
fn at(line: &[(f64, f64)], t: f64) -> f64 {
    let after = line.partition_point(|p| p.0 < t);
    let (Some(&first), Some(&last)) = (line.first(), line.last()) else {
        return 0.0;
    };
    if after == 0 {
        return first.1;
    }
    let Some(&(x1, y1)) = line.get(after) else {
        return last.1;
    };
    let (x0, y0) = line[after - 1];
    if x1 == x0 {
        y1
    } else {
        y0 + (t - x0) / (x1 - x0) * (y1 - y0)
    }
}
