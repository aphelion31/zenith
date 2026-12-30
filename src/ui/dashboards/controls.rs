//! Purpose: The time controls of a dashboard: one step back or forward, zoom, and the refresh that follows the range.
//! Caller: ui::dashboards.
//! Dependencies: None.
//! Main functions: moves, paced. Side effects: None.

use crate::data::query::Range;

/// The narrowest range the zoom goes to, in milliseconds.
const NARROWEST: i64 = 1000;

/// Ranges beside the shown one, as (from, to) in epoch milliseconds.
#[derive(Debug, PartialEq)]
pub struct Moves {
    pub back: (i64, i64),
    pub forward: (i64, i64),
    pub out: (i64, i64),
    pub closer: (i64, i64),
}

/// Half a range to either side, twice as much and half as much around the same middle. A range
/// that ends by now does not move past now, one that already looks ahead may.
pub fn moves(shown: Range, now: i64) -> Moves {
    let (from, to) = (shown.from, shown.to);
    let span = (to - from).max(NARROWEST);
    let within = |from: i64, end: i64| {
        let over = if to <= now { (end - now).max(0) } else { 0 };
        ((from - over).max(0), end - over)
    };
    let quarter = (span / 4).min((span - NARROWEST) / 2);
    Moves {
        back: ((from - span / 2).max(0), (to - span / 2).max(NARROWEST)),
        forward: within(from + span / 2, to + span / 2),
        out: within(from - span / 2, to + span / 2),
        closer: (from + quarter, to - quarter),
    }
}

/// How often a range is worth reading again on a page this many pixels wide: when it has moved
/// by about a pixel. The longest step offered when even that is too short.
pub fn paced(shown: Range, width: i64, steps: &[&'static str]) -> &'static str {
    let pixel = (shown.to - shown.from) / width.clamp(200, 10_000);
    let long_enough = |step: &&&str| crate::alerting::duration(step).is_some_and(|s| s * 1000 >= pixel);
    let found = steps.iter().find(long_enough).or(steps.last());
    found.copied().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_moves_and_zooms_but_not_past_now() {
        let shown = Range {
            from: 100_000,
            to: 140_000,
        };
        let found = moves(shown, 150_000);
        assert_eq!(found.back, (80_000, 120_000));
        assert_eq!(found.forward, (110_000, 150_000), "stops at now");
        assert_eq!(found.out, (70_000, 150_000), "keeps its length");
        assert_eq!(found.closer, (110_000, 130_000));
        assert_eq!(moves(shown, 0).forward, (120_000, 160_000), "it already looks ahead");
        let short = Range { from: 5_000, to: 6_000 };
        assert_eq!(moves(short, 9_000).closer, (5_000, 6_000), "a second is the least");
    }

    #[test]
    fn the_automatic_refresh_follows_the_range_and_the_width() {
        let steps = ["5s", "10s", "30s", "1m", "5m", "1h"];
        let last = |ms: i64| Range { from: 0, to: ms };
        assert_eq!(paced(last(300_000), 1000, &steps), "5s");
        assert_eq!(paced(last(6 * 3_600_000), 1000, &steps), "30s");
        assert_eq!(paced(last(6 * 3_600_000), 2000, &steps), "30s");
        assert_eq!(paced(last(6 * 3_600_000), 4000, &steps), "10s");
        assert_eq!(paced(last(90 * 86_400_000), 1000, &steps), "1h");
        assert_eq!(paced(last(300_000), 1000, &[]), "");
    }
}
