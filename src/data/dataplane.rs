//! Loki log frames in the dataplane "log lines" form: `timestamp`, `body`, `severity`, `id` and a
//! `labels` column. Zenith keeps its own shape inside, only the query API answers with this one, so
//! nothing that reads log frames has to change.

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::frame::{Frame, Values};

/// The level a stream says it has.
const SEVERITY: [&str; 3] = ["level", "detected_level", "severity"];

/// The wire form of a frame, `None` when it is not a frame of log lines.
pub(super) fn logs(frame: &Frame, ref_id: &str) -> Option<Value> {
    let (time, line) = match frame.fields.as_slice() {
        [time, line] => (time, line),
        // The id below holds the time, so the column with the time in full is left out.
        [time, line, exact] if exact.name == "tsNs" => (time, line),
        _ => return None,
    };
    let (Values::Time(times), Values::Text(lines)) = (&time.values, &line.values) else {
        return None;
    };
    let labels = json!(line.labels).to_string();
    let severity = SEVERITY.iter().find_map(|name| line.labels.get(*name));
    // The same line of the same stream keeps its id from one query to the next.
    let ids: Vec<String> = times
        .iter()
        .zip(lines)
        .enumerate()
        .map(|(i, (time, body))| {
            let mut hash = Sha256::new();
            hash.update(&labels);
            hash.update(body.as_deref().unwrap_or_default());
            let time = time.unwrap_or_default();
            // Twins at one instant are told apart by their place.
            let twins = (0..i)
                .rev()
                .take_while(|j| times[*j] == Some(time))
                .filter(|j| lines[*j] == *body)
                .count();
            format!("{time}_{}_{twins}", &hex::encode(hash.finalize())[..16])
        })
        .collect();
    let column = |name: &str, kind: &str| json!({ "name": name, "type": kind, "labels": {} });
    let each = |value: Value| vec![value; times.len()];
    Some(json!({
        "schema": {
            "refId": ref_id,
            "name": frame.name,
            "meta": { "type": "log-lines" },
            "fields": [
                column("timestamp", "time"),
                column("body", "string"),
                column("severity", "string"),
                column("id", "string"),
                column("labels", "other"),
            ],
        },
        "data": { "values": [times, lines, each(json!(severity)), ids, each(json!(line.labels))] },
    }))
}
