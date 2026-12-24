//! Transformations: pure functions from frames to frames.

use serde_json::Value;

use crate::frame::Frame;

pub fn apply(frames: Vec<Frame>, _transformations: &[Value]) -> Result<Vec<Frame>, String> {
    Ok(frames)
}

#[cfg(test)]
#[path = "transform_tests.rs"]
mod tests;
