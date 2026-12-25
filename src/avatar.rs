//! Pictures of people and teams: a pattern of its own for every address, so none is fetched from
//! another server. The address holds the MD5 of the email.

use axum::{
    Router,
    extract::Path,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};

use crate::{AppState, session::Session};

pub fn router() -> Router<AppState> {
    Router::new().route("/avatar/{hash}", get(show))
}

/// Five by five squares, the left half mirrored, in a colour taken from the hash.
fn draw(hash: &[u8]) -> String {
    let hue = u32::from(hash[0]) * 360 / 256;
    let mut squares = String::new();
    for (at, byte) in hash[1..].iter().enumerate().take(15).filter(|(_, byte)| *byte % 2 == 0) {
        let (row, column) = (at / 3, at % 3);
        for x in [column, 4 - column] {
            squares.push_str(&format!("M{x} {row}h1v1h-1z"));
        }
    }
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"-1 -1 7 7\"><path fill=\"hsl({hue} 30% 92%)\" \
         d=\"M-1-1h7v7h-7z\"/><path fill=\"hsl({hue} 45% 38%)\" d=\"{squares}\"/></svg>"
    )
}

async fn show(_me: Session, Path(hash): Path<String>) -> Response {
    let Some(hash) = hex::decode(&hash).ok().filter(|hash| hash.len() == 16) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let headers = [
        (header::CONTENT_TYPE, "image/svg+xml"),
        (header::CACHE_CONTROL, "private, max-age=86400"),
    ];
    (headers, draw(&hash)).into_response()
}

#[cfg(test)]
mod tests {
    use super::draw;

    #[test]
    fn a_picture_is_mirrored_and_its_own() {
        let one = draw(&[0; 16]);
        assert!(one.contains("M0 0h1v1h-1z") && one.contains("M4 0h1v1h-1z"), "{one}");
        assert!(one.contains("hsl(0 "));
        assert_ne!(one, draw(&[7; 16]));
    }
}
