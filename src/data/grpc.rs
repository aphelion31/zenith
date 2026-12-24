//! The little of gRPC that asking a server needs: message framing, the status in the trailers and
//! the few protobuf fields of the requests and answers. No code is generated.

use axum::http::{HeaderMap, Response as HttpResponse};
use http_body_util::BodyExt as _;
use reqwest::{Body, RequestBuilder, header::CONTENT_TYPE};

use super::{DataSource, Secrets, http, limits};

/// Sends one message and returns the messages of the answer.
pub(super) async fn call(
    source: &DataSource,
    secrets: &Secrets,
    request: RequestBuilder,
    message: &[u8],
) -> Result<Vec<Vec<u8>>, String> {
    let request = request
        .header(CONTENT_TYPE, "application/grpc")
        .header("te", "trailers")
        .body(frame(message));
    let response = http::dispatch(source, secrets, request).await?;
    if !response.status().is_success() {
        return Err(format!("Data source answered {}", response.status()));
    }
    let (parts, mut body) = HttpResponse::<Body>::from(response).into_parts();
    // A refusal without data says so in the headers.
    status(&parts.headers)?;
    let most = limits().response_bytes;
    let mut bytes = Vec::new();
    while let Some(part) = body.frame().await {
        let part = part.map_err(|_| "The data source stopped in the middle of its answer")?;
        match part.into_data() {
            Ok(data) => {
                if bytes.len() + data.len() > most {
                    return Err("The answer of the data source is too large".into());
                }
                bytes.extend_from_slice(&data);
            }
            Err(part) => {
                if let Ok(trailers) = part.into_trailers() {
                    status(&trailers)?;
                }
            }
        }
    }
    unframe(&bytes)
}

fn status(headers: &HeaderMap) -> Result<(), String> {
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    match text("grpc-status") {
        None | Some("0") => Ok(()),
        Some(code) => Err(format!(
            "Data source answered gRPC status {code}: {}",
            text("grpc-message").unwrap_or_default()
        )),
    }
}

/// One uncompressed message with its length in front.
pub(super) fn frame(message: &[u8]) -> Vec<u8> {
    let mut out = vec![0];
    out.extend_from_slice(&(message.len() as u32).to_be_bytes());
    out.extend_from_slice(message);
    out
}

fn unframe(mut bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let broken = "The data source sent a broken gRPC answer";
    let mut messages = Vec::new();
    while !bytes.is_empty() {
        let (head, rest) = bytes.split_at_checked(5).ok_or(broken)?;
        if head[0] != 0 {
            return Err("The data source compressed its answer".into());
        }
        let length = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let (message, rest) = rest.split_at_checked(length).ok_or(broken)?;
        messages.push(message.to_vec());
        bytes = rest;
    }
    Ok(messages)
}

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A string, bytes or message field.
pub(super) fn bytes_field(out: &mut Vec<u8>, number: u32, value: &[u8]) {
    varint(out, u64::from(number << 3 | 2));
    varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

pub(super) fn int_field(out: &mut Vec<u8>, number: u32, value: u64) {
    varint(out, u64::from(number << 3));
    varint(out, value);
}

/// One field of a message as it lies on the wire.
enum Wire<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

/// The fields of a message in their order. Stops at anything malformed.
fn parse(mut message: &[u8]) -> Vec<(u64, Wire<'_>)> {
    fn read(bytes: &mut &[u8]) -> Option<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = bytes.split_first()?;
            *bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(value);
            }
        }
        None
    }
    let mut found = Vec::new();
    while let Some(tag) = read(&mut message) {
        let skip = match tag & 7 {
            0 => {
                let Some(value) = read(&mut message) else {
                    break;
                };
                found.push((tag >> 3, Wire::Int(value)));
                continue;
            }
            1 => Some(8),
            2 => read(&mut message).map(|length| length as usize),
            5 => Some(4),
            _ => None,
        };
        let Some((value, rest)) = skip.and_then(|length| message.split_at_checked(length)) else {
            break;
        };
        if tag & 7 == 2 {
            found.push((tag >> 3, Wire::Bytes(value)));
        }
        message = rest;
    }
    found
}

/// Every length-delimited field of a message with this number.
pub(super) fn fields(message: &[u8], number: u64) -> Vec<&[u8]> {
    parse(message)
        .into_iter()
        .filter_map(|field| match field {
            (found, Wire::Bytes(bytes)) if found == number => Some(bytes),
            _ => None,
        })
        .collect()
}

/// The first field with this number, empty when it is left out.
pub(super) fn field(message: &[u8], number: u64) -> &[u8] {
    fields(message, number).first().copied().unwrap_or_default()
}

/// A number, 0 when it is left out.
pub(super) fn int(message: &[u8], number: u64) -> u64 {
    parse(message)
        .into_iter()
        .find_map(|field| match field {
            (found, Wire::Int(value)) if found == number => Some(value),
            _ => None,
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_and_fields_are_read_back() {
        let mut message = Vec::new();
        int_field(&mut message, 1, 300);
        bytes_field(&mut message, 1000, b"body");
        assert_eq!(fields(&message, 1000), [b"body"]);
        assert_eq!(unframe(&frame(&message)), Ok(vec![message.clone()]));
        assert!(unframe(&[0, 0, 0, 0, 9, 1]).is_err());
        assert!(fields(&[0x0a, 0xff], 1).is_empty());
    }
}
