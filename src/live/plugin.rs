//! The live channels of built-in data sources: `plugin/testdata/<stream>`, made-up readings for
//! each socket that asks. Dependencies: rand. Main functions: known, Feed. Side effects: None.

use std::collections::HashMap;

use serde_json::{Value, json};

/// How often a socket with such a channel looks for what is due, in milliseconds.
pub(super) const TICK: u64 = 50;

struct Pace {
    /// Ticks between two readings.
    every: u64,
    /// The part of the readings that is left out.
    drop: f64,
    labeled: bool,
}

fn pace(channel: &str) -> Option<Pace> {
    let (every, drop, labeled) = match channel.strip_prefix("plugin/testdata/")? {
        "random-2s-stream" => (40, 0.0, false),
        "random-flakey-stream" => (2, 0.9, false),
        "random-labeled-stream" => (4, 0.2, true),
        "random-20Hz-stream" => (1, 0.0, false),
        _ => return None,
    };
    Some(Pace { every, drop, labeled })
}

pub(super) fn known(channel: &str) -> bool {
    pace(channel).is_some() || crate::data::sim_channel(channel).is_some()
}

fn frame(labeled: bool, rows: &[(i64, f64, &str)]) -> Value {
    let column = |name: &str, kind: &str| json!({ "name": name, "type": kind });
    let times: Vec<i64> = rows.iter().map(|row| row.0).collect();
    let walks: Vec<f64> = rows.iter().map(|row| row.1).collect();
    let (fields, values) = match labeled {
        true => {
            let labels: Vec<&str> = rows.iter().map(|row| row.2).collect();
            (
                vec![
                    column("labels", "string"),
                    column("Time", "time"),
                    column("Value", "number"),
                ],
                json!([labels, times, walks]),
            )
        }
        false => {
            let spread = || rand::random::<f64>() * 50.0 + 0.01;
            let low: Vec<f64> = walks.iter().map(|walk| walk - spread()).collect();
            let high: Vec<f64> = walks.iter().map(|walk| walk + spread()).collect();
            (
                vec![
                    column("Time", "time"),
                    column("Value", "number"),
                    column("Min", "number"),
                    column("Max", "number"),
                ],
                json!([times, walks, low, high]),
            )
        }
    };
    let name = if labeled { "labeled" } else { "testdata" };
    json!({ "schema": { "name": name, "fields": fields }, "data": { "values": values } })
}

/// What a channel looks like before its first reading.
pub(super) fn empty(channel: &str) -> Option<Value> {
    pace(channel).map(|pace| frame(pace.labeled, &[]))
}

/// The walks of the channels of one socket.
#[derive(Default)]
pub(super) struct Feed {
    ticks: u64,
    walks: HashMap<String, f64>,
    /// Up to when each simulation channel was read.
    read: HashMap<String, i64>,
}

impl Feed {
    /// The next tick: the frames that are due, by the channel as events name it.
    pub(super) fn due<'a>(
        &mut self,
        org_id: i64,
        channels: impl Iterator<Item = &'a String>,
        now: i64,
    ) -> Vec<(&'a String, Value)> {
        self.ticks += 1;
        let mut due = Vec::new();
        for channel in channels {
            let Some(pace) = pace(channel) else {
                let after = *self.read.entry(channel.clone()).or_insert(now - TICK as i64);
                if let Some(frame) = crate::data::sim_rows(org_id, channel, after, now) {
                    self.read.insert(channel.clone(), now);
                    due.push((channel, frame));
                }
                continue;
            };
            if !self.ticks.is_multiple_of(pace.every) || rand::random::<f64>() < pace.drop {
                continue;
            }
            let walk = self
                .walks
                .entry(channel.clone())
                .or_insert_with(|| rand::random::<f64>() * 100.0);
            *walk += rand::random::<f64>() - 0.5;
            let walk = *walk;
            let made = match pace.labeled {
                true => {
                    let (a, b) = (now / 1000 % 60 / 3, now / 1000 % 60 / 7);
                    let (a, b) = (format!("s=A,s=p{a},x=X"), format!("s=B,s=p{b},x=X"));
                    frame(true, &[(now, walk, &a), (now, walk + 10.0, &b)])
                }
                false => frame(false, &[(now, walk, "")]),
            };
            due.push((channel, made));
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_stream_has_its_pace_and_shape() {
        let channels = ["plugin/testdata/random-2s-stream", "plugin/testdata/random-20Hz-stream"].map(String::from);
        let mut feed = Feed::default();
        let counts: Vec<usize> = (0..40).map(|_| feed.due(1, channels.iter(), 7).len()).collect();
        assert_eq!(counts.iter().sum::<usize>(), 41);
        assert_eq!(counts[39], 2);
        assert!(!known("plugin/testdata/other") && !known("plugin/other/random-2s-stream"));
        let labeled = empty("plugin/testdata/random-labeled-stream").unwrap();
        assert_eq!(labeled["schema"]["fields"][0]["name"], "labels");
    }
}
