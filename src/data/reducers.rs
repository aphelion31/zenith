//! The calculations a series can be reduced with, by the ids of the public contract. One place for
//! stat panels, legends, table footers and transformations.
//! Dependencies: None. Main functions: apply, label, is_count. Side effects: None.

use std::sync::LazyLock;

/// `p1` to `p99`, so a label can outlive the dashboard it was read from.
static PERCENTILES: LazyLock<Vec<String>> = LazyLock::new(|| (1..100).map(|p| format!("p{p}")).collect());

fn percentile(name: &str) -> Option<usize> {
    PERCENTILES.iter().position(|p| p == name).map(|i| i + 1)
}

/// Whether the result counts readings or answers yes or no, so it takes no unit.
pub fn is_count(name: &str) -> bool {
    matches!(
        name,
        "count" | "countAll" | "changeCount" | "distinctCount" | "allIsNull" | "allIsZero"
    )
}

/// The word for a reducer, `None` for the latest value.
pub fn label(name: &str) -> Option<&'static str> {
    Some(match name {
        "first" | "firstNotNull" => "First",
        "min" => "Lowest",
        "max" => "Highest",
        "mean" => "Mean",
        "median" => "Median",
        "sum" => "Sum",
        "count" => "Count",
        "countAll" => "Count with gaps",
        "range" => "Range",
        "diff" => "Change",
        "diffperc" => "Change in percent",
        "delta" => "Increase",
        "step" => "Smallest step",
        "logmin" => "Lowest above zero",
        "variance" => "Variance",
        "stdDev" => "Standard deviation",
        "changeCount" => "Changes",
        "distinctCount" => "Distinct values",
        "allIsNull" => "All missing",
        "allIsZero" => "All zero",
        _ => return PERCENTILES.get(percentile(name)? - 1).map(String::as_str),
    })
}

/// The increase of a counter. A drop is a reset: nothing is added for it, nor for the first
/// step after it.
fn increase(known: &[f64]) -> f64 {
    let mut rising = true;
    let mut sum = 0.0;
    for pair in known.windows(2) {
        if pair[1] < pair[0] {
            rising = false;
        } else {
            if rising {
                sum += pair[1] - pair[0];
            }
            rising = true;
        }
    }
    sum
}

/// `name` applied to `values`; yes and no are 1 and 0. The outer `None` is a name that is not
/// known, the inner one a series with nothing to say.
pub fn apply(name: &str, values: &[Option<f64>]) -> Option<Option<f64>> {
    let known: Vec<f64> = values.iter().copied().flatten().collect();
    let truth = |yes: bool| Some(Some(f64::from(u8::from(yes))));
    match name {
        "last" => return Some(values.last().copied().flatten()),
        "first" => return Some(values.first().copied().flatten()),
        "count" => return Some(Some(known.len() as f64)),
        "countAll" => return Some(Some(values.len() as f64)),
        "allIsNull" => return truth(known.is_empty()),
        "allIsZero" => return truth(!known.is_empty() && known.iter().all(|v| *v == 0.0)),
        "changeCount" => return Some(Some(known.windows(2).filter(|w| w[0] != w[1]).count() as f64)),
        "distinctCount" => {
            let mut sorted = known;
            sorted.sort_by(f64::total_cmp);
            sorted.dedup();
            return Some(Some(sorted.len() as f64));
        }
        _ => {}
    }
    let low = known.iter().copied().reduce(f64::min);
    let high = known.iter().copied().reduce(f64::max);
    let (first, last) = (known.first().copied(), known.last().copied());
    let count = known.len() as f64;
    let mean = (!known.is_empty()).then(|| known.iter().sum::<f64>() / count);
    let variance = mean.map(|mean| known.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / count);
    let sorted = || {
        let mut sorted = known.clone();
        sorted.sort_by(f64::total_cmp);
        sorted
    };
    let diff = last.zip(first).map(|(last, first)| last - first);
    Some(match name {
        "lastNotNull" => last,
        "firstNotNull" => first,
        "min" => low,
        "max" => high,
        "logmin" => known.iter().copied().filter(|v| *v > 0.0).reduce(f64::min),
        "mean" => mean,
        "variance" => variance,
        "stdDev" => variance.map(f64::sqrt),
        "median" => (!known.is_empty()).then(|| {
            let sorted = sorted();
            (sorted[(sorted.len() - 1) / 2] + sorted[sorted.len() / 2]) / 2.0
        }),
        "sum" => (!known.is_empty()).then(|| known.iter().sum()),
        "range" => high.zip(low).map(|(high, low)| high - low),
        "diff" => diff,
        "diffperc" => diff
            .zip(first)
            .map(|(diff, first)| diff / first * 100.0)
            .filter(|v| v.is_finite()),
        "delta" => (!known.is_empty()).then(|| increase(&known)),
        "step" => known.windows(2).map(|w| w[1] - w[0]).reduce(f64::min),
        _ => {
            let p = percentile(name)?;
            // The nearest reading, not a value between two.
            (!known.is_empty()).then(|| sorted()[((count - 1.0) * p as f64 / 100.0).round() as usize])
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reducer_of_the_list_gives_its_value() {
        let values = [Some(2.0), None, Some(8.0), Some(8.0), Some(3.0), Some(5.0)];
        let mut lines = include_str!("../../docs/parity/reducers.tsv")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .peekable();
        assert!(lines.peek().is_some());
        for line in lines {
            let columns: Vec<&str> = line.split('\t').collect();
            let (name, expected) = (columns[0], columns[2]);
            if columns[1] != "done" {
                continue;
            }
            let found = apply(name, &values).unwrap_or_else(|| panic!("unknown {name}"));
            let expected: f64 = expected.parse().unwrap_or_else(|_| panic!("{name}: {expected}"));
            let found = found.unwrap_or_else(|| panic!("{name} gave nothing"));
            assert!((found - expected).abs() < 1e-9, "{name}: {found} not {expected}");
        }
        assert_eq!(apply("nonsense", &values), None);
        assert_eq!(apply("allIsNull", &[None]), Some(Some(1.0)));
        assert_eq!(apply("allIsZero", &[Some(0.0)]), Some(Some(1.0)));
    }
}
