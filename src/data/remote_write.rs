//! Writes samples to a Prometheus-compatible server: remote write 1.0, a protobuf message in Snappy.

use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE};
use sqlx::PgPool;

use super::{Key, find_uid, http};
use crate::frame::Labels;

/// The most a Snappy literal with a two byte length holds.
const LITERAL: usize = 1 << 16;

/// Stores one value per label set in the data source `uid`, all at `at` milliseconds.
pub async fn write(pool: &PgPool, org_id: i64, uid: &str, series: &[(Labels, f64)], at: i64) -> Result<(), String> {
    let source = find_uid(pool, org_id, uid)
        .await
        .map_err(|_| "The target data source does not exist".to_owned())?;
    if source.kind != "prometheus" {
        return Err("The target data source is not a Prometheus one".into());
    }
    let secrets = Key::from_env()
        .open(&source.owner(), &source.secrets)
        .map_err(|error| error.to_string())?;
    let mut message = Vec::new();
    for (labels, value) in series {
        field(&mut message, 1, &time_series(labels, *value, at));
    }
    if message.is_empty() {
        return Ok(());
    }
    let (client, base) = http::client(&source).await?;
    let request = client
        .post(format!("{base}/api/v1/write"))
        .header(CONTENT_TYPE, "application/x-protobuf")
        .header(CONTENT_ENCODING, "snappy")
        .header("x-prometheus-remote-write-version", "0.1.0")
        .body(snappy(&message));
    http::fetch(&source, &secrets, request).await.map(drop)
}

fn varint(out: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        out.push(number as u8 | 0x80);
        number >>= 7;
    }
    out.push(number as u8);
}

/// A protobuf field of bytes, text or a nested message.
fn field(out: &mut Vec<u8>, number: u8, bytes: &[u8]) {
    out.push(number << 3 | 2);
    varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn time_series(labels: &Labels, value: f64, at: i64) -> Vec<u8> {
    let mut out = Vec::new();
    // The map keeps the names in the order the protocol asks for.
    for (name, text) in labels {
        let mut label = Vec::new();
        field(&mut label, 1, name.as_bytes());
        field(&mut label, 2, text.as_bytes());
        field(&mut out, 1, &label);
    }
    let mut sample = vec![1 << 3 | 1];
    sample.extend_from_slice(&value.to_le_bytes());
    sample.push(2 << 3);
    varint(&mut sample, at as u64);
    field(&mut out, 2, &sample);
    out
}

/// Snappy without compression, which every reader accepts and needs no library.
fn snappy(plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(plain.len() + 16);
    varint(&mut out, plain.len() as u64);
    for chunk in plain.chunks(LITERAL) {
        out.push(61 << 2);
        out.extend_from_slice(&((chunk.len() - 1) as u16).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_is_encoded_as_the_protocol_says() {
        let labels = Labels::from([("__name__".into(), "up".into())]);
        let one = time_series(&labels, 1.0, 300);
        let label = [&[0x0A, 8][..], b"__name__", &[0x12, 2], b"up"].concat();
        let sample = [&[0x09][..], &1.0_f64.to_le_bytes(), &[0x10, 0xAC, 0x02]].concat();
        let wanted = [&[0x0A, 14][..], &label, &[0x12, 12], &sample].concat();
        assert_eq!(one, wanted);
    }

    #[test]
    fn long_messages_are_cut_into_literals() {
        assert_eq!(snappy(b"abc"), [3, 0xF4, 2, 0, b'a', b'b', b'c']);
        let long = snappy(&vec![7; LITERAL + 1]);
        assert_eq!(long[..6], [0x81, 0x80, 0x04, 0xF4, 0xFF, 0xFF]);
        assert_eq!(long[6 + LITERAL..], [0xF4, 0, 0, 7]);
    }
}
